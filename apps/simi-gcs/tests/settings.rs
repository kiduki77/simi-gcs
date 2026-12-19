//! The settings document on the real binary.

mod common;

use common::{Server, call, first_admin, json, start};
use serde_json::{Value, json};

const GENERAL: &str = "/api/platform/v1/settings/general";

fn put(server: &Server, cookie: &str, path: &str, body: &Value) -> common::Reply {
    call(server, "PUT", path, Some(cookie), &body.to_string())
}

fn general(base_version: u64, gcs_name: &str) -> Value {
    json!({
        "base_version": base_version,
        "settings": { "section": "general", "doc": { "gcs_name": gcs_name } },
    })
}

/// Signs up `name`, approves it as an operator, and logs in as it.
fn operator(server: &Server, admin: &str, name: &str) -> String {
    let password = "operator password 1234";
    let signup = json!({ "username": name, "password": password, "name": name, "contact": "x" });
    let asked = call(
        server,
        "POST",
        "/api/auth/v1/signup",
        None,
        &signup.to_string(),
    );
    assert_eq!(asked.status, 201, "{}", asked.body);
    let directory = json(&call(server, "GET", "/api/auth/v1/users", Some(admin), ""));
    let id = directory["signup_requests"][0]["id"].as_i64().unwrap();
    let path = format!("/api/auth/v1/signup-requests/{id}/approve");
    let approved = call(server, "POST", &path, Some(admin), "");
    assert_eq!(approved.status, 201, "{}", approved.body);
    let login = json!({ "username": name, "password": password });
    let reply = call(
        server,
        "POST",
        "/api/auth/v1/login",
        None,
        &login.to_string(),
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    reply.cookie.unwrap()
}

#[test]
fn settings_put_audited() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let admin = first_admin(&server, root.path());

    assert_eq!(call(&server, "GET", GENERAL, None, "").status, 401);
    let fresh = json(&call(&server, "GET", GENERAL, Some(&admin), ""));
    assert_eq!(
        fresh,
        json!({ "version": 0, "settings": { "section": "general", "doc": { "gcs_name": "Simi GCS" } } }),
        "a section nobody saved is its defaults at version 0"
    );

    let preview = call(
        &server,
        "POST",
        &format!("{GENERAL}/preview"),
        Some(&admin),
        &general(0, " Field GCS ").to_string(),
    );
    assert_eq!(preview.status, 200, "{}", preview.body);
    assert_eq!(
        json(&preview),
        json!({
            "errors": [],
            "changes": [{ "field": "gcs_name", "before": "Simi GCS", "after": "Field GCS" }],
        })
    );
    assert_eq!(
        json(&call(&server, "GET", GENERAL, Some(&admin), ""))["version"],
        0,
        "a preview saves nothing"
    );

    let saved = put(&server, &admin, GENERAL, &general(0, " Field GCS "));
    assert_eq!(saved.status, 200, "{}", saved.body);
    assert_eq!(json(&saved)["version"], 1);
    assert_eq!(json(&saved)["settings"]["doc"]["gcs_name"], "Field GCS");

    let stale = put(&server, &admin, GENERAL, &general(0, "Other"));
    assert_eq!(stale.status, 409, "{}", stale.body);
    assert_eq!(json(&stale)["code"], "settings_version_conflict");
    assert_eq!(json(&stale)["params"]["current_version"], 1);

    let invalid = put(&server, &admin, GENERAL, &general(1, "   "));
    assert_eq!(invalid.status, 422, "{}", invalid.body);
    assert_eq!(json(&invalid)["code"], "invalid_settings");
    assert_eq!(
        json(&invalid)["params"]["errors"],
        json!([{ "field": "gcs_name", "code": "required", "params": {} }])
    );
    let invalid_preview = call(
        &server,
        "POST",
        &format!("{GENERAL}/preview"),
        Some(&admin),
        &general(1, "   ").to_string(),
    );
    assert_eq!(json(&invalid_preview)["changes"], json!([]));
    assert_eq!(json(&invalid_preview)["errors"][0]["code"], "required");

    let mismatch = put(
        &server,
        &admin,
        "/api/platform/v1/settings/map",
        &general(0, "Field GCS"),
    );
    assert_eq!(mismatch.status, 422);
    assert_eq!(json(&mismatch)["code"], "settings_section_mismatch");

    let unchanged = put(&server, &admin, GENERAL, &general(1, "Field GCS"));
    assert_eq!(unchanged.status, 200);
    assert_eq!(
        json(&unchanged)["version"],
        1,
        "the same document changes nothing"
    );

    let operator = operator(&server, &admin, "pilot");
    let read = call(&server, "GET", GENERAL, Some(&operator), "");
    assert_eq!(read.status, 200, "an operator reads settings");
    assert_eq!(json(&read)["settings"]["doc"]["gcs_name"], "Field GCS");
    let refused = put(&server, &operator, GENERAL, &general(1, "Pilot GCS"));
    assert_eq!(refused.status, 403, "only an admin saves settings");
    drop(server);

    let server = start(root.path());
    let after_restart = call(&server, "GET", GENERAL, Some(&admin), "");
    assert_eq!(json(&after_restart)["version"], 1);
    assert_eq!(
        json(&after_restart)["settings"]["doc"]["gcs_name"],
        "Field GCS"
    );
    drop(server);

    let db = simi_store::rusqlite::Connection::open(root.path().join("var/gcs.db")).unwrap();
    let rows: Vec<(String, String, String, String, String)> = db
        .prepare(
            "SELECT actor, kind, target, result, params_json FROM audit_events
             WHERE kind = 'platform.settings.put' ORDER BY id",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows.len(), 1, "one row per change that committed: {rows:?}");
    let (actor, _, target, result, params) = &rows[0];
    assert_eq!(actor, "user:admin");
    assert_eq!(target, GENERAL);
    assert_eq!(result, "accepted");
    assert_eq!(
        serde_json::from_str::<Value>(params).unwrap(),
        json!({
            "section": "general",
            "version": 1,
            "changes": [{ "field": "gcs_name", "before": "Simi GCS", "after": "Field GCS" }],
        })
    );
}

/// G6-10b row T2. The backup section's retention policy is bounded per field, `null` keeps a
/// class forever, and a valid change is audited like any settings change.
#[test]
fn backup_retention_settings_are_bounded() {
    const BACKUP: &str = "/api/platform/v1/settings/backup";
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let admin = first_admin(&server, root.path());
    let backup = |version: u64, flight: Value, audit: Value, gib: Value| {
        json!({
            "base_version": version,
            "settings": { "section": "backup", "doc": { "retention": {
                "flight_events_days": flight,
                "audit_events_days": audit,
                "disk_low_below_gib": gib,
            } } },
        })
    };

    let fresh = json(&call(&server, "GET", BACKUP, Some(&admin), ""));
    assert_eq!(
        fresh,
        json!({ "version": 0, "settings": { "section": "backup", "doc": {
            "retention": {
                "flight_events_days": 365, "audit_events_days": 1095, "disk_low_below_gib": 20,
            },
            "schedule": { "enabled": true, "include_sortie_archives": false },
        } } })
    );

    let invalid = put(
        &server,
        &admin,
        BACKUP,
        &backup(0, json!(89), json!(3651), json!(0)),
    );
    assert_eq!(invalid.status, 422, "{}", invalid.body);
    assert_eq!(json(&invalid)["code"], "invalid_settings");
    let mut errors = json(&invalid)["params"]["errors"]
        .as_array()
        .unwrap()
        .clone();
    errors.sort_by(|a, b| a["field"].as_str().cmp(&b["field"].as_str()));
    assert_eq!(
        errors,
        [
            json!({ "field": "retention.audit_events_days", "code": "out_of_range",
                "params": { "min": 365, "max": 3650 } }),
            json!({ "field": "retention.disk_low_below_gib", "code": "out_of_range",
                "params": { "min": 1, "max": 1024 } }),
            json!({ "field": "retention.flight_events_days", "code": "out_of_range",
                "params": { "min": 90, "max": 3650 } }),
        ]
    );

    let forever = put(
        &server,
        &admin,
        BACKUP,
        &backup(0, Value::Null, Value::Null, json!(20)),
    );
    assert_eq!(forever.status, 200, "{}", forever.body);
    assert_eq!(json(&forever)["version"], 1);
    let edges = put(
        &server,
        &admin,
        BACKUP,
        &backup(1, json!(90), json!(3650), json!(1024)),
    );
    assert_eq!(edges.status, 200, "{}", edges.body);
    assert_eq!(json(&edges)["version"], 2);
    drop(server);

    let db = simi_store::rusqlite::Connection::open(root.path().join("var/gcs.db")).unwrap();
    let audited: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM audit_events
             WHERE kind = 'platform.settings.put' AND target = ?1 AND result = 'accepted'",
            [BACKUP],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(audited, 2, "one row per change");
}
