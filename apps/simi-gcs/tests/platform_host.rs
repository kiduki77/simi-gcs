//! The system check, adapters, install token, and VWorld key on the real binary.

mod common;

use std::path::Path;

use common::{call, first_admin, json, start};
use serde_json::{Value, json};

const KEY: &str = "SECRETKEY-0123-4567-89AB";

fn files_under(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(files_under(&path));
        } else {
            files.push(path);
        }
    }
    files
}

#[test]
fn the_host_is_reported_by_code() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    assert_eq!(
        call(&server, "GET", "/api/platform/v1/system-check", None, "").status,
        401
    );
    let admin = first_admin(&server, root.path());

    let report = call(
        &server,
        "GET",
        "/api/platform/v1/system-check",
        Some(&admin),
        "",
    );
    assert_eq!(report.status, 200, "{}", report.body);
    let checks = json(&report)["checks"].as_array().unwrap().clone();
    let find = |code: &str| checks.iter().find(|check| check["code"] == code);
    assert!(find("database_ok").is_some(), "{checks:?}");
    assert!(
        checks
            .iter()
            .any(|check| check["code"].as_str().unwrap().starts_with("disk_space_"))
    );
    assert!(find("wal_size_ok").is_some(), "{checks:?}");
    let http = checks
        .iter()
        .find(|check| check["params"]["role"] == "http")
        .expect("an http port row");
    assert_eq!(http["code"], "port_held_by_gcs", "{http}");
    assert_eq!(http["params"]["port"], server.port);
    for check in &checks {
        assert!(
            ["ok", "warning", "failed"].contains(&check["status"].as_str().unwrap()),
            "{check}"
        );
    }
    assert!(
        checks
            .iter()
            .any(|check| check["code"].as_str().unwrap().starts_with("clock_"))
    );

    let adapters = json(&call(
        &server,
        "GET",
        "/api/platform/v1/network-adapters",
        Some(&admin),
        "",
    ));
    let loopback = adapters["adapters"]
        .as_array()
        .unwrap()
        .iter()
        .find(|adapter| adapter["loopback"] == true)
        .expect("a loopback adapter");
    assert!(
        loopback["addresses"]
            .as_array()
            .unwrap()
            .iter()
            .any(|address| address["ip"] == "127.0.0.1"),
        "{loopback}"
    );

    let token_path = root.path().join("var/install-token");
    assert!(
        !token_path.exists(),
        "creating the first admin retires the token"
    );
    let token = json(&call(
        &server,
        "GET",
        "/api/platform/v1/install-token",
        Some(&admin),
        "",
    ));
    assert_eq!(token["state"], "absent", "{token}");
    assert_eq!(
        token["path"], "var/install-token",
        "the path carries no account name"
    );
}

#[test]
fn the_vworld_key_never_leaves_the_secrets_file() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let admin = first_admin(&server, root.path());
    let path = "/api/platform/v1/vworld-key";
    let read = || json(&call(&server, "GET", path, Some(&admin), ""));

    assert_eq!(read(), json!({ "stored": null }));
    let malformed = call(
        &server,
        "PUT",
        path,
        Some(&admin),
        &json!({ "key": "has spaces in it 0000" }).to_string(),
    );
    assert_eq!(malformed.status, 422);
    assert_eq!(json(&malformed)["code"], "vworld_key_malformed");
    assert!(!malformed.body.contains("has spaces"));

    let put = call(
        &server,
        "PUT",
        path,
        Some(&admin),
        &json!({ "key": KEY }).to_string(),
    );
    assert_eq!(put.status, 200, "{}", put.body);
    assert_eq!(json(&put)["stored"]["version"], 1);
    assert!(!put.body.contains(KEY));
    assert_eq!(read()["stored"]["version"], 1);
    let secrets = std::fs::read_to_string(root.path().join("var/gcs-secrets.json")).unwrap();
    let stored: Value = serde_json::from_str(&secrets).unwrap();
    assert_eq!(stored["secret://vworld/key"]["value"], KEY);

    let deleted = call(&server, "DELETE", path, Some(&admin), "");
    assert_eq!(deleted.status, 200, "{}", deleted.body);
    assert_eq!(read(), json!({ "stored": null }));
    let tested = json(&call(
        &server,
        "POST",
        &format!("{path}/test"),
        Some(&admin),
        "",
    ));
    assert_eq!(tested, json!({ "outcome": "no_key", "http_status": null }));

    // The store writer may commit the last audit result after its response arrived, and
    // dropping the server kills the process, so wait for that commit first.
    let db = root.path().join("var/gcs.db");
    for _ in 0..200 {
        if rusqlite_rows(&db)
            .iter()
            .all(|(_, result)| result != "result_unknown")
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    drop(server);
    let mut leaked = Vec::new();
    for dir in ["var", "logs"] {
        for file in files_under(&root.path().join(dir)) {
            let bytes = std::fs::read(&file).unwrap();
            if bytes
                .windows(KEY.len())
                .any(|window| window == KEY.as_bytes())
            {
                leaked.push(file);
            }
        }
    }
    assert!(leaked.is_empty(), "the key is in {leaked:?}");
    assert_eq!(
        rusqlite_rows(&db),
        [
            ("platform.vworld_key.put".to_owned(), "rejected".to_owned()),
            ("platform.vworld_key.put".to_owned(), "accepted".to_owned()),
            (
                "platform.vworld_key.delete".to_owned(),
                "accepted".to_owned()
            ),
        ],
        "every attempt is audited, without the key"
    );
}

fn rusqlite_rows(db: &Path) -> Vec<(String, String)> {
    let conn = simi_store::rusqlite::Connection::open(db).unwrap();
    let mut statement = conn
        .prepare(
            "SELECT kind, result FROM audit_events WHERE kind LIKE 'platform.vworld_key.%' ORDER BY id",
        )
        .unwrap();
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}
