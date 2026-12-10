//! Rows added after verifications 1 and 2: a time argument the call's route may have normalized
//! (C25, C26), a time echoed in the shared canonical form (C27), and echoes the first argument
//! comparison missed.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use super::*;

const TURN_AT: i64 = 1_793_163_780_000;
const READ_AT: i64 = 1_793_163_781_000;

fn fields(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(fields) => fields,
        other => panic!("{other} is not an object"),
    }
}

fn card(call: &ToolRows, path: &str) -> Result<Value, EvidenceProblem> {
    let fleet = BTreeMap::from([(3, Some("Hawk".to_owned())), (4, None)]);
    let calls = [call.clone()];
    let source = FactSource {
        turn_rows: &[],
        turn_at_ms: TURN_AT,
        calls: &calls,
        fleet: &fleet,
    };
    let address = RawFact {
        source_id: format!("{}#{}", call.tool, call.call),
        path: path.to_owned(),
    };
    resolve(&source, &address).map(|card| serde_json::to_value(card).unwrap())
}

fn mounts(at: &str) -> ToolRows {
    ToolRows::of(
        "fleet_vehicle_mounts",
        1,
        fields(json!({ "sysid": 3, "at": at })),
        READ_AT,
        json!({
            "sysid": 3,
            "at": "2026-10-19T15:00:00.000Z",
            "updated_at": 1_792_335_600_000_i64,
            "note": "2026-10-01 점검",
            "label": "KARI-7",
            "alt_m": 120,
        }),
    )
}

#[test]
fn a_time_argument_that_is_no_real_instant_makes_no_time_card() {
    for at in [
        "2026-10-19T24:00:00+09:00",
        "2026-02-30T00:00:00+09:00",
        "2026-10-19T23:59:60+09:00",
        "2026-10-19",
    ] {
        let call = mounts(at);
        for path in ["/at", "/updated_at", "/note"] {
            assert_eq!(
                card(&call, path),
                Err(EvidenceProblem::NotAFact),
                "the route may have normalized {at}, so {path} may be the model's time"
            );
        }
        assert_eq!(
            card(&call, "/alt_m").unwrap()["value"]["value"],
            120,
            "{at}: values that are not times still show"
        );
        assert_eq!(
            card(&call, "/label").unwrap()["value"],
            json!({ "type": "text", "value": "KARI-7" })
        );
    }
    let valid = mounts("2026-10-01T00:00:00+09:00");
    assert_eq!(
        card(&valid, "/updated_at").unwrap()["value"],
        json!({ "type": "instant", "at_ms": 1_792_335_600_000_i64 }),
        "a strict RFC 3339 argument leaves the call's other times as cards"
    );
}

#[test]
fn echoes_in_another_form_are_not_facts() {
    let millis = ToolRows::of(
        "ops_list_events",
        1,
        fields(json!({ "from": 1_792_335_600_000_i64, "kind": "Arm" })),
        READ_AT,
        json!({ "since": "2026-10-18T15:00:00.000Z", "kind": "arm", "count": 4 }),
    );
    assert_eq!(
        card(&millis, "/since"),
        Err(EvidenceProblem::NotAFact),
        "a milliseconds argument echoed as an RFC 3339 string"
    );
    assert_eq!(
        card(&millis, "/kind"),
        Err(EvidenceProblem::NotAFact),
        "a string argument echoed in another case"
    );
    assert_eq!(card(&millis, "/count").unwrap()["value"]["value"], 4);
}

#[test]
fn a_sysid_written_as_text_still_names_its_vehicle() {
    let call = |sysid: &str| {
        ToolRows::of(
            "ops_get_vehicle",
            1,
            Map::new(),
            READ_AT,
            json!({ "sysid": sysid, "alt_m": 5 }),
        )
    };
    assert_eq!(card(&call("77"), "/alt_m"), Err(EvidenceProblem::NotAFact));
    assert_eq!(card(&call("3"), "/alt_m").unwrap()["vehicle"], 3);
}

/// C26. An argument finer than a millisecond is not canonical, so the call gives no time card,
/// whatever the route made of it.
#[test]
fn a_time_argument_finer_than_a_millisecond_makes_no_time_card() {
    for (at, echoed) in [
        ("2026-10-19T00:00:00.0009+09:00", "2026-10-18T15:00:00.001Z"),
        ("2026-10-18T15:00:00.0005Z", "2026-10-18T15:00:00.001Z"),
    ] {
        let call = ToolRows::of(
            "fleet_vehicle_mounts",
            1,
            fields(json!({ "sysid": 3, "at": at })),
            READ_AT,
            json!({ "sysid": 3, "at": echoed, "alt_m": 120 }),
        );
        assert_eq!(card(&call, "/at"), Err(EvidenceProblem::NotAFact), "{at}");
        assert_eq!(card(&call, "/alt_m").unwrap()["value"]["value"], 120);
    }
}

/// C27. The route answers with `simi_http::canonical_instant` of its argument, and the same
/// function decides that the leaf is the argument.
#[test]
fn a_time_echoed_in_the_canonical_form_is_not_a_fact() {
    for at in [
        "2026-10-19T00:00:00+09:00",
        "2026-10-18T15:00:00.5Z",
        "2026-10-19T06:00:00+15:00",
    ] {
        let echoed = simi_http::canonical_instant(at).unwrap();
        let call = ToolRows::of(
            "fleet_vehicle_mounts",
            1,
            fields(json!({ "sysid": 3, "at": at })),
            READ_AT,
            json!({ "sysid": 3, "at": echoed.as_str(), "at_ms": echoed.unix_ms() }),
        );
        assert_eq!(card(&call, "/at"), Err(EvidenceProblem::NotAFact), "{at}");
        assert_eq!(
            card(&call, "/at_ms"),
            Err(EvidenceProblem::NotAFact),
            "{at}"
        );
    }
}
