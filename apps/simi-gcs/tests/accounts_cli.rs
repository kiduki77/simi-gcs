//! `simi-gcs reset-password` against a running `simi-gcs serve` on the same
//! root, both as real processes.

mod common;

use std::process::Command;
use std::time::{Duration, Instant};

use common::{call, first_admin, json, start};

const ADMIN_PASSWORD: &str = "correct horse battery staple";

fn login(server: &common::Server, password: &str) -> common::Reply {
    let body = serde_json::json!({ "username": "admin", "password": password });
    call(
        server,
        "POST",
        "/api/auth/v1/login",
        None,
        &body.to_string(),
    )
}

#[test]
fn cli_reset_while_running_revokes_sessions() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let cookie = first_admin(&server, root.path());
    assert_eq!(
        call(&server, "GET", "/api/auth/v1/me", Some(&cookie), "").status,
        200
    );

    let output = Command::new(env!("CARGO_BIN_EXE_simi-gcs"))
        .args(["reset-password", "admin", "--root"])
        .arg(root.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let temporary = stdout
        .lines()
        .find_map(|line| line.strip_prefix("temporary password for admin: "))
        .expect("the temporary password is printed")
        .trim()
        .to_owned();

    // The server rereads the session table every 30 s.
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        let me = call(&server, "GET", "/api/auth/v1/me", Some(&cookie), "");
        if me.status == 401 {
            assert_eq!(json(&me)["code"], "session_expired");
            break;
        }
        assert!(Instant::now() < deadline, "the session outlived the resync");
        std::thread::sleep(Duration::from_millis(500));
    }

    assert_eq!(
        json(&login(&server, ADMIN_PASSWORD))["code"],
        "invalid_credentials"
    );
    let forced = login(&server, &temporary);
    assert_eq!(forced.status, 200, "{}", forced.body);
    assert_eq!(json(&forced)["must_change"], true);
    let cookie = forced.cookie.clone().unwrap();
    let blocked = call(&server, "GET", "/api/auth/v1/users", Some(&cookie), "");
    assert_eq!(blocked.status, 403);
    assert_eq!(json(&blocked)["code"], "password_change_required");

    let change = serde_json::json!({ "current_password": temporary, "new_password": "a new admin password" });
    let changed = call(
        &server,
        "POST",
        "/api/auth/v1/me/password",
        Some(&cookie),
        &change.to_string(),
    );
    assert_eq!(changed.status, 200, "{}", changed.body);
    assert_eq!(json(&changed)["must_change"], false);
    assert_eq!(
        call(&server, "GET", "/api/auth/v1/users", Some(&cookie), "").status,
        200
    );

    let db = simi_store::rusqlite::Connection::open(root.path().join("var/gcs.db")).unwrap();
    let actor: String = db
        .query_row(
            "SELECT actor FROM audit_events WHERE kind = 'accounts.cli_password_reset'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(actor, simi_http::LOCAL_ACTOR);
}

#[test]
fn cli_reset_of_an_unknown_account_fails_and_changes_nothing() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    first_admin(&server, root.path());
    let output = Command::new(env!("CARGO_BIN_EXE_simi-gcs"))
        .args(["reset-password", "nobody", "--root"])
        .arg(root.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no account named \"nobody\""));
    assert_eq!(login(&server, ADMIN_PASSWORD).status, 200);
}
