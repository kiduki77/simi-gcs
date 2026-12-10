use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use super::*;

/// 2026-10-28T05:03:00Z, when the turn started.
const TURN_AT: i64 = 1_793_163_780_000;
/// When the calls' routes answered, unless a test says otherwise.
const READ_AT: i64 = 1_793_163_781_000;
/// When the vehicle reported its battery.
const OBSERVED_AT: i64 = 1_793_163_779_000;

fn fields(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(fields) => fields,
        other => panic!("{other} is not an object"),
    }
}

/// Vehicle 3 is registered as `Hawk`; vehicle 4 is only on a link.
fn known() -> Fleet {
    BTreeMap::from([(3, Some("Hawk".to_owned())), (4, None)])
}

fn call(tool: &str, call: usize, arguments: Value, body: Value) -> ToolRows {
    ToolRows::of(tool, call, fields(arguments), READ_AT, body)
}

fn turn_rows() -> Vec<EvidenceRow> {
    let row = |source_id: &str, value: Value| EvidenceRow {
        source_id: source_id.to_owned(),
        fields: fields(value),
    };
    vec![
        row(
            "turn/now",
            json!({ "now": "2026-10-28T14:03:00+09:00", "utc_offset": "+09:00" }),
        ),
        row(
            "turn/period/1",
            json!({ "asked": "지난주", "start": "2026-10-19", "end": "2026-10-25" }),
        ),
        row(
            "turn/screen",
            json!({ "route": "/gcs/vehicles/44", "sysid": 3 }),
        ),
    ]
}

/// One turn: its rows, its kept calls, and the fleet read at its start.
struct Turn {
    rows: Vec<EvidenceRow>,
    calls: Vec<ToolRows>,
    fleet: Fleet,
}

impl Turn {
    fn with(calls: Vec<ToolRows>) -> Turn {
        Turn {
            rows: turn_rows(),
            calls,
            fleet: known(),
        }
    }

    /// The card at `path` of `source_id`, as the operator receives it.
    fn card(&self, source_id: &str, path: &str) -> Result<Value, EvidenceProblem> {
        let source = FactSource {
            turn_rows: &self.rows,
            turn_at_ms: TURN_AT,
            calls: &self.calls,
            fleet: &self.fleet,
        };
        let address = RawFact {
            source_id: source_id.to_owned(),
            path: path.to_owned(),
        };
        resolve(&source, &address).map(|card| serde_json::to_value(card).unwrap())
    }
}

fn vehicle_body(sysid: u8, state: &str, at: i64) -> Value {
    json!({
        "sysid": sysid,
        "battery": {
            "state": state,
            "value": { "remaining_pct": 77 },
            "at": { "wall_ms": at, "mono_ms": 88 },
        },
        "name": "KARI-7",
        "armed": false,
        "alt_m": 120,
    })
}

#[test]
fn a_cited_leaf_becomes_a_card() {
    let turn = Turn::with(vec![
        call(
            "ops_get_vehicle",
            1,
            json!({ "sysid": 3 }),
            vehicle_body(3, "fresh", OBSERVED_AT),
        ),
        call("ops_get_weather", 2, json!({}), json!({ "wind_mps": 4.5 })),
    ]);

    assert_eq!(
        turn.card("ops_get_vehicle#1", "/battery/value/remaining_pct"),
        Ok(json!({
            "vehicle": 3,
            "source_id": "ops_get_vehicle#1",
            "quantity": { "kind": "field", "path": "/battery/value/remaining_pct" },
            "value": { "type": "number", "value": 77, "unit": "percent" },
            "freshness": { "basis": "observed", "at_ms": OBSERVED_AT, "stale": false },
        }))
    );
    assert_eq!(
        turn.card("ops_get_vehicle#1", "/name"),
        Ok(json!({
            "vehicle": 3,
            "source_id": "ops_get_vehicle#1",
            "quantity": { "kind": "field", "path": "/name" },
            "value": { "type": "text", "value": "KARI-7" },
            "freshness": { "basis": "read", "at_ms": READ_AT },
        })),
        "a string leaf is a text card"
    );
    assert_eq!(
        turn.card("ops_get_vehicle#1", "/armed").unwrap()["value"],
        json!({ "type": "flag", "value": false }),
        "a bool leaf is a flag card"
    );
    assert_eq!(
        turn.card("ops_get_weather#2", "/wind_mps"),
        Ok(json!({
            "vehicle": null,
            "source_id": "ops_get_weather#2",
            "quantity": { "kind": "field", "path": "/wind_mps" },
            "value": { "type": "number", "value": 4.5, "unit": "meters_per_second" },
            "freshness": { "basis": "read", "at_ms": READ_AT },
        })),
        "a leaf with no enclosing sysid names no vehicle"
    );
}

#[test]
fn observed_values_carry_their_time_and_staleness() {
    let old = OBSERVED_AT - 60_000;
    let turn = Turn::with(vec![
        call(
            "ops_get_vehicle",
            1,
            json!({ "sysid": 4 }),
            vehicle_body(4, "stale", old),
        ),
        call(
            "ops_get_vehicle",
            2,
            json!({ "sysid": 3 }),
            json!({ "sysid": 3, "battery": { "state": "unknown" } }),
        ),
    ]);

    let card = turn
        .card("ops_get_vehicle#1", "/battery/value/remaining_pct")
        .unwrap();
    assert_eq!(
        card["freshness"],
        json!({ "basis": "observed", "at_ms": old, "stale": true }),
        "a link loss shows as stale, with the time the value was last observed"
    );
    assert_eq!(card["vehicle"], 4);
    assert_eq!(
        turn.card("ops_get_vehicle#2", "/battery/state"),
        Err(EvidenceProblem::NotAFact),
        "an unknown observation is not a fact"
    );
    assert!(
        turn.card("ops_get_vehicle#2", "/battery/value/remaining_pct")
            .is_err(),
        "nothing under an unknown observation becomes a card"
    );
}

#[test]
fn unwrapped_values_carry_the_read_time() {
    let later = READ_AT + 5_000;
    let turn = Turn::with(vec![
        call(
            "ops_get_vehicle",
            1,
            json!({ "sysid": 3 }),
            vehicle_body(3, "fresh", OBSERVED_AT),
        ),
        ToolRows::of(
            "ops_get_vehicle",
            2,
            fields(json!({ "sysid": 4 })),
            later,
            vehicle_body(4, "fresh", OBSERVED_AT),
        ),
    ]);

    assert_eq!(
        turn.card("ops_get_vehicle#1", "/alt_m").unwrap()["freshness"],
        json!({ "basis": "read", "at_ms": READ_AT })
    );
    assert_eq!(
        turn.card("ops_get_vehicle#2", "/alt_m").unwrap()["freshness"],
        json!({ "basis": "read", "at_ms": later }),
        "each call carries the time its own route answered"
    );
    assert_eq!(
        turn.card("turn/now", "/utc_offset"),
        Ok(json!({
            "vehicle": null,
            "source_id": "turn/now",
            "quantity": { "kind": "field", "path": "/utc_offset" },
            "value": { "type": "text", "value": "+09:00" },
            "freshness": { "basis": "read", "at_ms": TURN_AT },
        })),
        "a turn row is read at the turn's start"
    );
}

#[test]
fn sysid_and_clock_leaves_are_not_facts() {
    let turn = Turn::with(vec![
        call(
            "ops_get_vehicle",
            1,
            json!({ "sysid": 3 }),
            json!({
                "sysid": 3,
                "leader_sysid": 4,
                "mono_ms": 812,
                "sysids": [3, 4],
                "group": { "sysids": { "lead": 3 } },
                "battery": {
                    "state": "fresh",
                    "value": { "remaining_pct": 77 },
                    "at": { "wall_ms": OBSERVED_AT, "mono_ms": 88 },
                },
            }),
        ),
        call("ops_list_sysids", 2, json!({}), json!([3, 77])),
        call(
            "ops_get_groups",
            3,
            json!({}),
            json!({ "sysids": [{ "id": 3 }, { "id": 4 }] }),
        ),
    ]);

    for path in [
        "/sysid",
        "/leader_sysid",
        "/mono_ms",
        "/sysids/0",
        "/group/sysids/lead",
        "/battery/state",
        "/battery/at/wall_ms",
        "/battery/at/mono_ms",
    ] {
        assert_eq!(
            turn.card("ops_get_vehicle#1", path),
            Err(EvidenceProblem::NotAFact),
            "{path}"
        );
    }
    assert_eq!(
        turn.card("ops_list_sysids#2/1", "/value"),
        Err(EvidenceProblem::NotAFact),
        "every item row of a tool whose name ends in sysids"
    );
    assert_eq!(
        turn.card("ops_get_groups#3/sysids/0", "/id"),
        Err(EvidenceProblem::NotAFact),
        "item rows of a list named sysids"
    );
}

#[test]
fn the_nearest_sysid_labels_the_card() {
    let turn = Turn::with(vec![call(
        "ops_get_formation",
        1,
        json!({}),
        json!({
            "sysid": 3,
            "alt_m": 10,
            "escort": { "sysid": 4, "alt_m": 20, "leader_sysid": 3 },
            "peer": { "leader_sysid": 4, "alt_m": 30 },
        }),
    )]);

    assert_eq!(
        turn.card("ops_get_formation#1", "/alt_m").unwrap()["vehicle"],
        3
    );
    assert_eq!(
        turn.card("ops_get_formation#1", "/escort/alt_m").unwrap()["vehicle"],
        4
    );
    assert_eq!(
        turn.card("ops_get_formation#1", "/peer/alt_m").unwrap()["vehicle"],
        3,
        "a *_sysid key labels nothing"
    );
}

#[test]
fn rows_of_an_unknown_vehicle_are_not_facts() {
    let mut turn = Turn::with(vec![
        call(
            "ops_get_vehicle",
            1,
            json!({ "sysid": 77 }),
            json!({ "sysid": 77, "alt_m": 5 }),
        ),
        call(
            "ops_get_vehicle",
            2,
            json!({ "sysid": 5 }),
            json!({ "sysid": 5, "alt_m": 6 }),
        ),
        call(
            "ops_vehicle_sorties",
            3,
            json!({ "sysid": 9 }),
            json!({ "sysid": 9, "flight_time_s": 340 }),
        ),
        call(
            "ops_get_vehicle",
            4,
            json!({ "sysid": 4 }),
            json!({ "sysid": 4, "alt_m": 7 }),
        ),
    ]);
    turn.fleet = BTreeMap::from([(3, Some("Hawk".to_owned())), (4, None)]);

    assert_eq!(
        turn.card("ops_get_vehicle#1", "/alt_m"),
        Err(EvidenceProblem::NotAFact),
        "a tool that echoes sysid 77 makes no vehicle 77"
    );
    assert_eq!(
        turn.card("ops_get_vehicle#2", "/alt_m"),
        Err(EvidenceProblem::NotAFact),
        "vehicle 5 joined after the turn started"
    );
    assert_eq!(
        turn.card("ops_vehicle_sorties#3", "/flight_time_s"),
        Err(EvidenceProblem::NotAFact),
        "a removed vehicle's sortie record"
    );
    assert_eq!(
        turn.card("ops_get_vehicle#4", "/alt_m").unwrap()["vehicle"],
        4,
        "vehicle 4 was known at turn start, even if it has left since"
    );
}

#[test]
fn split_list_items_carry_their_parents_vehicle() {
    let turn = Turn::with(vec![
        call(
            "fleet_setup_get_vehicle_params",
            3,
            json!({ "sysid": 3 }),
            json!({ "sysid": 3, "params": [
                { "name": "FS_THR_ENABLE", "value": 1 },
                { "name": "BATT_LOW_VOLT", "value": 14.2 },
            ] }),
        ),
        call(
            "fleet_setup_get_vehicle_params",
            4,
            json!({ "sysid": 77 }),
            json!({ "sysid": 77, "params": [{ "name": "FS_THR_ENABLE", "value": 1 }] }),
        ),
    ]);

    assert_eq!(
        turn.card("fleet_setup_get_vehicle_params#3/params/1", "/value"),
        Ok(json!({
            "vehicle": 3,
            "source_id": "fleet_setup_get_vehicle_params#3/params/1",
            "quantity": { "kind": "field", "path": "/value" },
            "value": { "type": "number", "value": 14.2, "unit": null },
            "freshness": { "basis": "read", "at_ms": READ_AT },
        }))
    );
    assert_eq!(
        turn.card("fleet_setup_get_vehicle_params#4/params/0", "/value"),
        Err(EvidenceProblem::NotAFact),
        "an item under an unknown vehicle is not a fact"
    );
}

#[test]
fn operator_text_is_not_a_fact() {
    let turn = Turn::with(Vec::new());
    for (source_id, path) in [
        ("turn/screen", "/route"),
        ("turn/screen", "/sysid"),
        ("turn/period/1", "/asked"),
    ] {
        assert_eq!(
            turn.card(source_id, path),
            Err(EvidenceProblem::NotAFact),
            "{source_id} {path}"
        );
    }
    assert_eq!(
        turn.card("turn/period/1", "/start"),
        Ok(json!({
            "vehicle": null,
            "source_id": "turn/period/1",
            "quantity": { "kind": "field", "path": "/start" },
            "value": { "type": "text", "value": "2026-10-19" },
            "freshness": { "basis": "read", "at_ms": TURN_AT },
        })),
        "the period's dates are the server's own"
    );
}

#[test]
fn a_cited_list_is_its_returned_length() {
    let missions = || json!([{ "key": "survey-a" }, { "key": "patrol" }, { "key": "map" }]);
    let turn = Turn::with(vec![
        call(
            "ops_list_missions",
            4,
            json!({}),
            json!({ "missions": missions(), "total": 9 }),
        ),
        call("ops_list_missions", 5, json!({}), missions()),
        call(
            "ops_list_vehicles",
            6,
            json!({}),
            json!({ "vehicles": [{ "sysid": 3 }] }),
        ),
    ]);

    assert_eq!(
        turn.card("ops_list_missions#4", "/missions"),
        Ok(json!({
            "vehicle": null,
            "source_id": "ops_list_missions#4",
            "quantity": { "kind": "list_length", "list": "missions" },
            "value": { "type": "number", "value": 3, "unit": null },
            "freshness": { "basis": "read", "at_ms": READ_AT },
        })),
        "the length of the list this call returned, not the total over pages"
    );
    assert_eq!(
        turn.card("ops_list_missions#5", ""),
        Ok(json!({
            "vehicle": null,
            "source_id": "ops_list_missions#5",
            "quantity": { "kind": "list_length", "list": "missions" },
            "value": { "type": "number", "value": 3, "unit": null },
            "freshness": { "basis": "read", "at_ms": READ_AT },
        })),
        "a list the tool returned whole has no base row, and its length is still citable"
    );
    assert_eq!(
        turn.card("ops_list_vehicles#6", "/vehicles").unwrap()["value"],
        json!({ "type": "number", "value": 1, "unit": null }),
        "an object whose only field is a list has no base row either"
    );
    assert_eq!(
        turn.card("ops_list_missions#5", "/missions"),
        Err(EvidenceProblem::UnknownFact),
        "a base id with no row may be cited only for its list's length"
    );
    assert_eq!(
        turn.card("ops_list_missions#5", "/key"),
        Err(EvidenceProblem::UnknownFact)
    );
}

#[test]
fn a_list_length_equal_to_an_argument_is_not_a_fact() {
    let three = || json!({ "events": [{ "kind": "a" }, { "kind": "b" }, { "kind": "c" }] });
    let turn = Turn::with(vec![
        call("ops_list_events", 1, json!({ "limit": 3 }), three()),
        call("ops_list_events", 2, json!({ "limit": "3" }), three()),
        call("ops_list_events", 3, json!({ "limit": 10 }), three()),
    ]);

    assert_eq!(
        turn.card("ops_list_events#1", "/events"),
        Err(EvidenceProblem::NotAFact),
        "a list cut at the limit the model chose would show the model's number"
    );
    assert_eq!(
        turn.card("ops_list_events#2", "/events"),
        Err(EvidenceProblem::NotAFact),
        "the limit is compared as the text the request carried"
    );
    assert_eq!(
        turn.card("ops_list_events#3", "/events").unwrap()["value"]["value"],
        3
    );
}

#[test]
fn only_scalar_leaves_resolve() {
    let turn = Turn::with(vec![call(
        "ops_get_vehicle",
        1,
        json!({ "sysid": 3 }),
        json!({ "sysid": 3, "note": null, "tags": ["a"], "battery": { "remaining_pct": 77 } }),
    )]);

    for (source_id, path) in [
        ("ops_get_vehicle#1", "/note"),
        ("ops_get_vehicle#1", "/battery"),
        ("ops_get_vehicle#1", "/tags"),
        ("ops_get_vehicle#1", "/tags/5"),
        ("ops_get_vehicle#1", "/missing"),
        ("ops_get_vehicle#1", "battery"),
        ("ops_get_vehicle#2", "/battery/remaining_pct"),
        ("vehicle/3", "/battery/remaining_pct"),
    ] {
        assert_eq!(
            turn.card(source_id, path),
            Err(EvidenceProblem::UnknownFact),
            "{source_id} {path}"
        );
    }
    assert_eq!(
        turn.card("ops_get_vehicle#1", "/tags/0").unwrap()["value"],
        json!({ "type": "text", "value": "a" })
    );
}

#[test]
fn integers_past_two_to_the_53_are_digit_strings() {
    let turn = Turn::with(vec![call(
        "ops_get_vehicle",
        1,
        json!({ "sysid": 3 }),
        json!({
            "sysid": 3,
            "serial": 18_446_744_073_709_551_615_u64,
            "offset": -9_007_199_254_740_993_i64,
            "edge": 9_007_199_254_740_991_i64,
            "neg_edge": -9_007_199_254_740_991_i64,
            "ratio": 1e300,
            "registered_at": 9_007_199_254_740_993_i64,
        }),
    )]);
    let value = |path| turn.card("ops_get_vehicle#1", path).unwrap()["value"].clone();

    assert_eq!(
        value("/serial"),
        json!({ "type": "big_integer", "digits": "18446744073709551615", "unit": null })
    );
    assert_eq!(
        value("/offset"),
        json!({ "type": "big_integer", "digits": "-9007199254740993", "unit": null })
    );
    assert_eq!(
        value("/edge"),
        json!({ "type": "number", "value": 9_007_199_254_740_991_i64, "unit": null })
    );
    assert_eq!(
        value("/neg_edge"),
        json!({ "type": "number", "value": -9_007_199_254_740_991_i64, "unit": null })
    );
    assert_eq!(
        value("/ratio"),
        json!({ "type": "number", "value": 1e300, "unit": null })
    );
    assert_eq!(
        value("/registered_at"),
        json!({ "type": "big_integer", "digits": "9007199254740993", "unit": null }),
        "a wall time past 2^53 is no instant either: no card carries such a JSON integer"
    );
}

#[test]
fn wall_times_are_instants_not_millis() {
    let t = 1_793_163_000_000_i64;
    let turn = Turn::with(vec![call(
        "ops_get_vehicle",
        1,
        json!({ "sysid": 3 }),
        json!({
            "sysid": 3,
            "updated": { "wall_ms": t, "mono_ms": 5 },
            "link": { "last_heartbeat": { "wall_ms": t + 1, "mono_ms": 6 } },
            "server_time": { "wall_ms": t + 2, "mono_ms": 7 },
            "pending": { "arm": { "deadline": { "wall_ms": t + 3, "mono_ms": 8 } } },
            "fetched_at": t + 4,
            "registered_at": t + 5,
            "started_at_ms": t + 6,
            "at_ms": t + 7,
            "at_wall": t + 8,
            "observed_at_unix_ms": t + 9,
            "at_mono": 123_456_789,
            "duration_ms": 1500,
        }),
    )]);
    let card = |path| turn.card("ops_get_vehicle#1", path);

    for (path, at_ms) in [
        ("/updated/wall_ms", t),
        ("/link/last_heartbeat/wall_ms", t + 1),
        ("/server_time/wall_ms", t + 2),
        ("/pending/arm/deadline/wall_ms", t + 3),
        ("/fetched_at", t + 4),
        ("/registered_at", t + 5),
        ("/started_at_ms", t + 6),
        ("/at_ms", t + 7),
        ("/at_wall", t + 8),
        ("/observed_at_unix_ms", t + 9),
    ] {
        assert_eq!(
            card(path).unwrap()["value"],
            json!({ "type": "instant", "at_ms": at_ms }),
            "{path}"
        );
    }
    assert_eq!(
        card("/at_mono"),
        Err(EvidenceProblem::NotAFact),
        "a monotonic clock reading means nothing to the operator"
    );
    assert_eq!(
        card("/duration_ms").unwrap()["value"],
        json!({ "type": "number", "value": 1500, "unit": "millis" }),
        "a duration is a number in its unit, not an instant"
    );
    for key in [
        "wall_ms",
        "at_ms",
        "fetched_at",
        "started_at_ms",
        "at_wall",
        "observed_at_unix_ms",
    ] {
        assert!(is_instant_key(key), "{key}");
    }
    for key in ["duration_ms", "alt_m", "mono_ms", "at_mono", "sysid"] {
        assert!(!is_instant_key(key), "{key}");
    }
}

#[test]
fn an_echoed_argument_is_not_a_fact() {
    let turn = Turn::with(vec![
        call(
            "fleet_vehicle_mounts",
            1,
            json!({ "sysid": 3, "at": "2026-10-19T00:00:00+09:00", "limit": 10, "name": "KARI-7" }),
            json!({
                "sysid": 3,
                "at": "2026-10-18T15:00:00.000Z",
                "count": 10,
                "label": "KARI-7",
                "other": "KARI-8",
                "mode_number": 3,
                "alt_m": 120,
            }),
        ),
        call(
            "fleet_vehicle_mounts",
            2,
            json!({ "sysid": 3, "at": "2026-10-19T00:00:00.0004+09:00" }),
            json!({ "sysid": 3, "at": "2026-10-18T15:00:00.000Z" }),
        ),
        call(
            "ops_list_events",
            3,
            json!({ "since": "2026-10-19T00:00:00+09:00", "limit": "10" }),
            json!({ "from_at": 1_792_335_600_000_i64, "count": 10, "page": "10" }),
        ),
        call(
            "ops_list_events",
            4,
            json!({ "limit": 10 }),
            json!({ "label": "10", "next": "11" }),
        ),
    ]);
    let card = |source_id, path| turn.card(source_id, path);

    for path in ["/at", "/count", "/label"] {
        assert_eq!(
            card("fleet_vehicle_mounts#1", path),
            Err(EvidenceProblem::NotAFact),
            "a value the model chose comes back from the route: {path}"
        );
    }
    assert_eq!(
        card("fleet_vehicle_mounts#1", "/other").unwrap()["value"],
        json!({ "type": "text", "value": "KARI-8" })
    );
    assert_eq!(
        card("fleet_vehicle_mounts#1", "/mode_number").unwrap()["value"]["value"],
        3,
        "a sysid argument is not compared"
    );
    assert_eq!(
        card("fleet_vehicle_mounts#2", "/at"),
        Err(EvidenceProblem::NotAFact),
        "instants compare at whole milliseconds, truncated as the route truncates"
    );
    assert_eq!(
        card("ops_list_events#3", "/from_at"),
        Err(EvidenceProblem::NotAFact),
        "an instant leaf in Unix milliseconds equals an RFC 3339 argument"
    );
    assert_eq!(
        card("ops_list_events#3", "/count"),
        Err(EvidenceProblem::NotAFact),
        "an argument sent as \"10\" equals the number 10"
    );
    assert_eq!(
        card("ops_list_events#3", "/page"),
        Err(EvidenceProblem::NotAFact)
    );
    assert_eq!(
        card("ops_list_events#4", "/label"),
        Err(EvidenceProblem::NotAFact),
        "the number 10 is sent as the text 10"
    );
    assert_eq!(
        card("ops_list_events#4", "/next").unwrap()["value"],
        json!({ "type": "text", "value": "11" })
    );
}

#[test]
fn a_card_carries_the_canonical_pointer() {
    let turn = Turn::with(vec![call(
        "ops_get_vehicle",
        1,
        json!({ "sysid": 3 }),
        json!({ "sysid": 3, "a/b~c": 5 }),
    )]);

    assert_eq!(
        turn.card("ops_get_vehicle#1", "/a~1b~0c").unwrap()["quantity"],
        json!({ "kind": "field", "path": "/a~1b~0c" })
    );
    match turn.card("ops_get_vehicle#1", "/a~1b~c") {
        Err(problem) => assert_eq!(problem, EvidenceProblem::UnknownFact),
        Ok(card) => assert_eq!(
            card["quantity"],
            json!({ "kind": "field", "path": "/a~1b~0c" }),
            "the card carries the pointer re-encoded from the leaf it found, never the model's string"
        ),
    }
}
