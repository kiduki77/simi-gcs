//! G4-36 rows S1, S2 and S4: the altitude limit setting `map.altitude.default_max_agl_m` on the
//! real binary. 150 m above the ground unless an admin changes it, 1 to 10 000 whole metres, and
//! every change audited.

mod common;

use common::{Server, call, first_admin, json, operator_session, start};
use serde_json::{Value, json};

const MAP: &str = "/api/platform/v1/settings/map";
const FIELD: &str = "altitude.default_max_agl_m";

fn put_map(server: &Server, cookie: &str, base_version: u64, doc: &Value) -> common::Reply {
    let body = json!({
        "base_version": base_version,
        "settings": { "section": "map", "doc": doc },
    });
    call(server, "PUT", MAP, Some(cookie), &body.to_string())
}

fn map_doc(limit_m: &Value) -> Value {
    json!({
        "terrain": { "online_fallback": true },
        "airspace": { "max_age_days": 28 },
        "altitude": { "default_max_agl_m": limit_m },
    })
}

fn map_doc_before_g4_36() -> Value {
    json!({
        "terrain": { "online_fallback": true },
        "airspace": { "max_age_days": 28 },
    })
}

fn get_map(server: &Server, cookie: &str) -> Value {
    let reply = call(server, "GET", MAP, Some(cookie), "");
    assert_eq!(reply.status, 200, "{}", reply.body);
    json(&reply)
}

/// The params of every committed settings change to the map section, oldest first.
fn map_changes(root: &std::path::Path) -> Vec<Value> {
    let db = simi_store::rusqlite::Connection::open(root.join("var/gcs.db")).unwrap();
    db.prepare(
        "SELECT params_json FROM audit_events
         WHERE kind = 'platform.settings.put' AND target = ?1 AND result = 'accepted'
         ORDER BY id",
    )
    .unwrap()
    .query_map([MAP], |row| row.get::<_, String>(0))
    .unwrap()
    .map(|params| serde_json::from_str(&params.unwrap()).unwrap())
    .collect()
}

/// The change to the altitude limit one audit row names.
fn limit_change(params: &Value) -> Option<&Value> {
    params["changes"]
        .as_array()?
        .iter()
        .find(|change| change["field"] == FIELD)
}

/// S1. A fresh store reads 150, and so does a map document saved before the field existed.
#[test]
fn altitude_limit_defaults_to_150() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let admin = first_admin(&server, root.path());
    let fresh = get_map(&server, &admin);
    assert_eq!(fresh["version"], 0);
    assert_eq!(
        fresh["settings"]["doc"]["altitude"]["default_max_agl_m"], 150,
        "{fresh}"
    );
    drop(server);

    let db = simi_store::rusqlite::Connection::open(root.path().join("var/gcs.db")).unwrap();
    let older = json!({
        "terrain": { "online_fallback": false },
        "airspace": { "max_age_days": 28 },
    });
    db.execute(
        "INSERT INTO settings (section, version, doc_json) VALUES ('map', 1, ?1)",
        [older.to_string()],
    )
    .unwrap();
    drop(db);

    let server = start(root.path());
    let read = get_map(&server, &admin);
    assert_eq!(read["version"], 1, "{read}");
    assert_eq!(
        read["settings"]["doc"]["terrain"]["online_fallback"], false,
        "the saved document: {read}"
    );
    assert_eq!(
        read["settings"]["doc"]["altitude"]["default_max_agl_m"], 150,
        "{read}"
    );
}

/// S2. Only an admin changes the limit, within 1 to 10 000 whole metres, and the change is
/// audited.
#[test]
fn altitude_limit_admin_only_audited() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let admin = first_admin(&server, root.path());
    let operator = operator_session(&server, &admin, "pilot");

    let refused = put_map(&server, &operator, 0, &map_doc(&json!(400)));
    assert_eq!(refused.status, 403, "{}", refused.body);

    let saved = put_map(&server, &admin, 0, &map_doc(&json!(400)));
    assert_eq!(saved.status, 200, "{}", saved.body);
    assert_eq!(json(&saved)["version"], 1);
    let read = get_map(&server, &operator);
    assert_eq!(
        read["settings"]["doc"]["altitude"]["default_max_agl_m"], 400,
        "an operator reads it: {read}"
    );

    for limit_m in [0, 10_001] {
        let invalid = put_map(&server, &admin, 1, &map_doc(&json!(limit_m)));
        assert_eq!(invalid.status, 422, "{limit_m}: {}", invalid.body);
        assert_eq!(json(&invalid)["code"], "invalid_settings");
        assert_eq!(
            json(&invalid)["params"]["errors"],
            json!([{ "field": FIELD, "code": "out_of_range", "params": { "min": 1, "max": 10_000 } }]),
            "{limit_m}"
        );
    }
    let fraction = put_map(&server, &admin, 1, &map_doc(&json!(150.5)));
    assert_eq!(fraction.status, 422, "whole metres: {}", fraction.body);
    assert_eq!(json(&fraction)["code"], "invalid_settings");
    assert_eq!(
        get_map(&server, &admin)["version"],
        1,
        "nothing invalid saved"
    );

    let highest = put_map(&server, &admin, 1, &map_doc(&json!(10_000)));
    assert_eq!(highest.status, 200, "{}", highest.body);
    drop(server);

    let changes = map_changes(root.path());
    assert_eq!(
        changes.len(),
        2,
        "one row per committed change: {changes:?}"
    );
    assert_eq!(
        limit_change(&changes[0]),
        Some(&json!({ "field": FIELD, "before": 150, "after": 400 })),
        "{changes:?}"
    );
    assert_eq!(
        limit_change(&changes[1]),
        Some(&json!({ "field": FIELD, "before": 400, "after": 10_000 })),
        "{changes:?}"
    );
}

/// S4. A map document saved without the field resets the limit to 150, and the audit row says
/// so, even when that raises a lower limit.
#[test]
fn put_without_altitude_resets_and_audits() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let admin = first_admin(&server, root.path());

    let lowered = put_map(&server, &admin, 0, &map_doc(&json!(100)));
    assert_eq!(lowered.status, 200, "{}", lowered.body);
    let without = put_map(&server, &admin, 1, &map_doc_before_g4_36());
    assert_eq!(without.status, 200, "{}", without.body);
    let read = get_map(&server, &admin);
    assert_eq!(read["version"], 2, "{read}");
    assert_eq!(
        read["settings"]["doc"]["altitude"]["default_max_agl_m"], 150,
        "{read}"
    );
    drop(server);

    let changes = map_changes(root.path());
    assert_eq!(changes.len(), 2, "{changes:?}");
    assert_eq!(
        limit_change(&changes[1]),
        Some(&json!({ "field": FIELD, "before": 100, "after": 150 })),
        "{changes:?}"
    );
}
