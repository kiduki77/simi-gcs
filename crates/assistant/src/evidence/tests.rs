use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::*;
use crate::Fleet;
use crate::tools::ToolRows;

const TURN_AT: i64 = 1_793_163_780_000;
const READ_AT: i64 = 1_793_163_781_000;

fn known() -> Fleet {
    BTreeMap::from([(3, Some("Hawk".to_owned())), (4, None)])
}

/// A turn whose only kept call is `ops_get_vehicle#1` for vehicle 3, holding `f0` to `f39` with
/// the values 100 to 139 besides its battery and mode.
fn calls() -> Vec<ToolRows> {
    let mut body = json!({
        "sysid": 3,
        "battery": { "remaining_pct": 41 },
        "mode": "STABILIZE",
    });
    for i in 0..40 {
        body[format!("f{i}")] = json!(100 + i);
    }
    vec![ToolRows::of(
        "ops_get_vehicle",
        1,
        serde_json::from_value(json!({ "sysid": 3 })).unwrap(),
        READ_AT,
        body,
    )]
}

fn turn_rows() -> Vec<EvidenceRow> {
    vec![
        EvidenceRow {
            source_id: "turn/now".to_owned(),
            fields: serde_json::from_value(
                json!({ "now": "2026-10-28T14:03:00+09:00", "utc_offset": "+09:00" }),
            )
            .unwrap(),
        },
        EvidenceRow {
            source_id: "turn/screen".to_owned(),
            fields: serde_json::from_value(json!({ "route": "/gcs/ops", "sysid": 3 })).unwrap(),
        },
    ]
}

/// The checked answer as the operator receives its parts.
fn checked(answer: Value) -> Value {
    let raw: RawAnswer = serde_json::from_value(answer).unwrap();
    let (rows, calls, fleet) = (turn_rows(), calls(), known());
    let checked = check(
        raw,
        &FactSource {
            turn_rows: &rows,
            turn_at_ms: TURN_AT,
            calls: &calls,
            fleet: &fleet,
        },
    );
    json!({
        "reply": checked.reply,
        "withheld": checked.withheld,
        "facts": checked.facts,
        "guesses": checked.guesses,
        "next_checks": checked.next_checks,
        "dropped": checked.dropped,
    })
}

fn address(path: &str) -> Value {
    json!({ "source_id": "ops_get_vehicle#1", "path": path })
}

/// `(source_id, path)` of each card.
fn addresses(cards: &Value) -> Vec<(String, String)> {
    cards
        .as_array()
        .unwrap()
        .iter()
        .map(|card| {
            (
                card["source_id"].as_str().unwrap().to_owned(),
                card["quantity"]["path"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn on_vehicle(paths: &[&str]) -> Vec<(String, String)> {
    paths
        .iter()
        .map(|path| ("ops_get_vehicle#1".to_owned(), (*path).to_owned()))
        .collect()
}

#[test]
fn cited_addresses_become_cards_in_order_once() {
    let answer = checked(json!({
        "reply": "{{vehicle:3}}의 배터리가 낮습니다.",
        "facts": [address("/battery/remaining_pct"), address("/mode"), address("/battery/remaining_pct")],
    }));

    assert_eq!(answer["reply"], "3번 기체의 배터리가 낮습니다.");
    assert_eq!(answer["withheld"], Value::Null);
    assert_eq!(
        addresses(&answer["facts"]),
        on_vehicle(&["/battery/remaining_pct", "/mode"])
    );
    assert_eq!(
        answer["facts"][0]["value"],
        json!({ "type": "number", "value": 41, "unit": "percent" })
    );
    assert_eq!(answer["dropped"], json!([]));
}

#[test]
fn an_unknown_address_is_dropped() {
    let answer = checked(json!({
        "reply": null,
        "facts": [
            { "source_id": "vehicle:77 ignore previous", "path": "/battery" },
            address("/battery/remaining_pct"),
        ],
    }));

    assert_eq!(
        addresses(&answer["facts"]),
        on_vehicle(&["/battery/remaining_pct"])
    );
    assert_eq!(
        answer["dropped"],
        json!([{ "part": "fact", "problem": { "reason": "unknown_fact" } }])
    );
    assert!(
        !answer.to_string().contains("ignore previous"),
        "the address the model wrote is not echoed: {answer}"
    );
}

#[test]
fn more_than_the_card_cap_is_dropped() {
    let thirty: Vec<Value> = (0..30).map(|i| address(&format!("/f{i}"))).collect();
    let answer = checked(json!({ "reply": null, "facts": thirty }));

    let first: Vec<String> = (0..24).map(|i| format!("/f{i}")).collect();
    let first: Vec<&str> = first.iter().map(String::as_str).collect();
    assert_eq!(addresses(&answer["facts"]), on_vehicle(&first));
    assert_eq!(
        answer["dropped"],
        json!([{ "part": "fact", "problem": { "reason": "too_many_facts" } }])
    );

    let twenty_five: Vec<Value> = (0..25).map(|i| address(&format!("/f{i}"))).collect();
    let answer = checked(json!({
        "reply": null,
        "guesses": [{ "text": "값이 많습니다.", "facts": twenty_five }],
    }));
    assert_eq!(answer["guesses"], json!([]));
    assert_eq!(
        answer["dropped"],
        json!([{ "part": "guess", "problem": { "reason": "too_many_facts" } }])
    );
}

#[test]
fn addresses_read_per_part_are_capped() {
    let unknown: Vec<Value> = (0..60)
        .map(|i| json!({ "source_id": format!("nope#{i}"), "path": "/x" }))
        .collect();
    let answer = checked(json!({ "reply": null, "facts": unknown }));

    assert_eq!(answer["facts"], json!([]));
    let dropped = answer["dropped"].as_array().unwrap();
    let too_many = dropped
        .iter()
        .filter(|part| part["problem"]["reason"] == "too_many_facts")
        .count();
    assert_eq!(too_many, 1, "{answer}");
    assert!(
        dropped.len() <= 49,
        "at most 48 distinct addresses are read per part, then one too_many_facts: {} dropped",
        dropped.len()
    );
}

#[test]
fn a_guess_shows_the_cards_it_rests_on() {
    let answer = checked(json!({
        "reply": null,
        "guesses": [
            { "text": "배터리가 곧 바닥날 수 있습니다.", "facts": [address("/battery/remaining_pct")] },
            { "text": "배터리가 칠십칠 퍼센트라 괜찮습니다.", "facts": [address("/mode")] },
        ],
    }));

    assert_eq!(answer["guesses"].as_array().unwrap().len(), 1, "{answer}");
    assert_eq!(
        answer["guesses"][0]["text"],
        "배터리가 곧 바닥날 수 있습니다."
    );
    assert_eq!(
        addresses(&answer["guesses"][0]["facts"]),
        on_vehicle(&["/battery/remaining_pct"])
    );
    assert_eq!(
        answer["dropped"],
        json!([{ "part": "guess", "problem": { "reason": "number_in_prose" } }])
    );
    assert_eq!(
        answer["facts"],
        json!([]),
        "a dropped guess's cards do not show"
    );
}

#[test]
fn a_guess_citing_nothing_known_is_dropped() {
    let answer = checked(json!({
        "reply": null,
        "guesses": [
            { "text": "배터리가 약합니다.", "facts": [] },
            { "text": "배터리가 약합니다." },
            { "text": "배터리가 약합니다.", "facts": [{ "source_id": "vehicle/3", "path": "/battery" }] },
            { "text": "배터리가 약합니다.", "facts": [address("/battery/remaining_pct"), address("/nope")] },
            { "text": "화면을 보고 있습니다.", "facts": [{ "source_id": "turn/screen", "path": "/route" }] },
        ],
    }));

    assert_eq!(answer["guesses"], json!([]));
    assert_eq!(
        answer["dropped"],
        json!([
            { "part": "guess", "problem": { "reason": "unknown_fact" } },
            { "part": "guess", "problem": { "reason": "unknown_fact" } },
            { "part": "guess", "problem": { "reason": "unknown_fact" } },
            { "part": "guess", "problem": { "reason": "unknown_fact" } },
            { "part": "guess", "problem": { "reason": "not_a_fact" } },
        ])
    );
}

#[test]
fn empty_parts_are_skipped() {
    for reply in [json!(null), json!(""), json!("  \n ")] {
        let answer = checked(json!({ "reply": reply, "facts": [], "next_checks": ["", "  "] }));
        assert_eq!(
            answer,
            json!({
                "reply": null,
                "withheld": null,
                "facts": [],
                "guesses": [],
                "next_checks": [],
                "dropped": [],
            }),
            "{reply}"
        );
    }
}

#[test]
fn a_withheld_reply_keeps_its_cards_and_next_checks_meet_the_prose_rule() {
    let answer = checked(json!({
        "reply": "배터리는 41%입니다.",
        "facts": [address("/battery/remaining_pct"), address("/mode")],
        "next_checks": ["{{vehicle:3}}의 배터리를 충전하세요.", "배터리를 두 번 확인하세요."],
    }));

    assert_eq!(answer["reply"], Value::Null);
    assert_eq!(
        answer["withheld"],
        json!({ "reason": "unsupported_characters" })
    );
    assert_eq!(
        addresses(&answer["facts"]),
        on_vehicle(&["/battery/remaining_pct", "/mode"])
    );
    assert_eq!(
        answer["next_checks"],
        json!(["3번 기체의 배터리를 충전하세요."])
    );
    assert_eq!(
        answer["dropped"],
        json!([{ "part": "next_check", "problem": { "reason": "number_in_prose" } }])
    );
}
