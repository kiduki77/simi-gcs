//! Retention on the real binary (G6-10b rows T1, T4, T14): what `main` wires, including the
//! backup port that reports no backup until G8-01.

mod common;

use std::path::Path;
use std::time::Duration;

use common::{Server, call, first_admin, json, login, operator_session, start};
use serde_json::Value;

const RETENTION: &str = "/api/platform/v1/retention";
const RUN: &str = "/api/platform/v1/retention/run";
const DAY_MS: i64 = 86_400_000;

fn class<'a>(status: &'a Value, class: &str) -> &'a Value {
    status["classes"]
        .as_array()
        .and_then(|classes| classes.iter().find(|view| view["class"] == class))
        .unwrap_or_else(|| panic!("no class {class} in {status}"))
}

fn db(root: &Path) -> simi_store::rusqlite::Connection {
    simi_store::rusqlite::Connection::open(root.join("var/gcs.db")).unwrap()
}

fn count(root: &Path, sql: &str) -> i64 {
    db(root).query_row(sql, [], |row| row.get(0)).unwrap()
}

/// T1. The policy of a fresh GCS.
#[test]
fn retention_defaults() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let admin = first_admin(&server, root.path());

    let reply = call(&server, "GET", RETENTION, Some(&admin), "");
    assert_eq!(reply.status, 200, "{}", reply.body);
    let status = json(&reply);
    let classes: Vec<&Value> = status["classes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|view| &view["class"])
        .collect();
    assert_eq!(
        classes.len(),
        4,
        "flight_events, audit_events, sorties, data_lineage: {status}"
    );
    assert_eq!(
        class(&status, "flight_events"),
        &serde_json::json!({
            "class": "flight_events", "keep_days": 365, "default_days": 365,
            "min_days": 90, "max_days": 3650, "adjustable": true,
        })
    );
    assert_eq!(
        class(&status, "audit_events"),
        &serde_json::json!({
            "class": "audit_events", "keep_days": 1095, "default_days": 1095,
            "min_days": 365, "max_days": 3650, "adjustable": true,
        })
    );
    for fixed in ["sorties", "data_lineage"] {
        assert_eq!(
            class(&status, fixed),
            &serde_json::json!({
                "class": fixed, "keep_days": null, "default_days": null,
                "min_days": null, "max_days": null, "adjustable": false,
            })
        );
    }
}

/// T4. With no backup (the G6-10 port), the schedule records a deferral, a person's run is
/// refused, and no row is deleted.
#[test]
fn retention_never_runs_without_a_backup() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    first_admin(&server, root.path());
    drop(server);

    let old = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        - 4000 * DAY_MS;
    db(root.path())
        .execute_batch(&format!(
            "INSERT INTO gcs_events (at_wall, at_mono, sysid, kind, params_json)
                 VALUES ({old}, 0, NULL, 'events_dropped', '{{\"count\":1}}');
             INSERT INTO message_log (sysid, component, severity, text, at_wall, at_mono)
                 VALUES (3, 1, 6, 'x', {old}, 0);
             INSERT INTO audit_events (at, actor, kind, target, params_json, result)
                 VALUES (strftime('%Y-%m-%dT%H:%M:%fZ', {old} / 1000.0, 'unixepoch'), 'user:x',
                     'test.old', '/x', '{{}}', 'accepted');"
        ))
        .unwrap();

    let server: Server = start(root.path());
    let admin = login(&server);
    let status = loop {
        let reply = call(&server, "GET", RETENTION, Some(&admin), "");
        assert_eq!(reply.status, 200, "{}", reply.body);
        let status = json(&reply);
        if !status["last_run"].is_null() {
            break status;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let last = &status["last_run"];
    assert_eq!(
        last["trigger"], "schedule",
        "the monitor ticks at start: {status}"
    );
    assert_eq!(last["outcome"], "deferred", "{status}");
    assert_eq!(last["deferred"], "backup_missing", "{status}");
    assert_eq!(status["blocked"], "backup_missing", "{status}");

    let refused = call(&server, "POST", RUN, Some(&admin), "");
    assert_eq!(refused.status, 409, "{}", refused.body);
    assert_eq!(json(&refused)["code"], "retention_deferred");
    assert_eq!(
        json(&refused)["params"],
        serde_json::json!({ "reason": "backup_missing" })
    );
    drop(server);

    assert_eq!(
        count(
            root.path(),
            &format!("SELECT COUNT(*) FROM gcs_events WHERE at_wall = {old}")
        ),
        1
    );
    assert_eq!(
        count(
            root.path(),
            &format!("SELECT COUNT(*) FROM message_log WHERE at_wall = {old}")
        ),
        1
    );
    assert_eq!(
        count(
            root.path(),
            "SELECT COUNT(*) FROM audit_events WHERE kind = 'test.old'"
        ),
        1
    );
    assert_eq!(
        count(
            root.path(),
            "SELECT COUNT(*) FROM audit_events WHERE kind = 'platform.retention_batch'"
        ),
        0
    );
}

/// T14. Retention is for admins only.
#[test]
fn retention_routes_are_admin_only() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let admin = first_admin(&server, root.path());
    let operator = operator_session(&server, &admin, "pilot");

    assert_eq!(call(&server, "GET", RETENTION, None, "").status, 401);
    let read = call(&server, "GET", RETENTION, Some(&operator), "");
    assert_eq!(read.status, 403, "{}", read.body);
    let run = call(&server, "POST", RUN, Some(&operator), "");
    assert_eq!(run.status, 403, "{}", run.body);
    assert_eq!(
        call(&server, "GET", RETENTION, Some(&admin), "").status,
        200,
        "the admin reads it"
    );
}
