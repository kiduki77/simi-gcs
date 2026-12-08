//! Runs the real binary against a temporary root and talks raw HTTP/1.1 to
//! it, so the `Host` header can be anything.

mod common;

use std::time::{Duration, Instant};

use common::{get, json, start};

#[test]
fn serves_static_and_openapi() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let host = format!("localhost:{}", server.port);

    let index = get(&server, &host, "/gcs/");
    assert_eq!(index.status, 200);
    assert_eq!(index.body, "<div id=\"root\"></div>");
    assert!(index.head.contains("cache-control: no-cache"));

    let deep_link = get(&server, &host, "/gcs/ops");
    assert_eq!(deep_link.status, 200);
    assert_eq!(deep_link.body, index.body);

    let asset = get(&server, &host, "/gcs/assets/app-1234.js");
    assert_eq!(asset.status, 200);
    assert!(asset.head.contains("immutable"));

    let missing = get(&server, &host, "/gcs/assets/gone-5678.js");
    assert_eq!(missing.status, 404);
    assert_eq!(json(&missing)["code"], "not_found");
    assert!(!missing.head.contains("immutable"));

    let openapi = get(&server, &host, "/api/gcs/v1/openapi.json");
    assert_eq!(openapi.status, 200);
    let paths = &json(&openapi)["paths"];
    assert!(paths["/api/auth/v1/login"]["post"].is_object());
    assert!(paths["/api/gcs/v1/openapi.json"]["get"].is_object());
    assert!(paths["/api/fleet/v1/probe"]["post"].is_object());
    assert!(paths["/api/ops/v1/vehicles/{sysid}/diagnostics"]["get"].is_object());
    assert!(
        root.path().join("var/gcs-identity.key").is_file(),
        "the GCS identity is created on first start"
    );

    let unknown = get(&server, &host, "/api/nowhere");
    assert_eq!(json(&unknown)["code"], "not_found");
}

#[test]
fn refuses_hosts_it_does_not_answer_to() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let port = server.port;

    for host in [format!("127.0.0.1:{port}"), format!("GCS-PC:{port}")] {
        assert_eq!(get(&server, &host, "/gcs/").status, 200, "{host}");
    }
    for path in ["/gcs/", "/api/auth/v1/first-admin", "/api/nowhere"] {
        let reply = get(&server, &format!("rebound.example:{port}"), path);
        assert_eq!(reply.status, 421, "{path}");
        assert_eq!(json(&reply)["code"], "host_not_allowed", "{path}");
    }
}

#[test]
fn first_start_writes_the_install_token_and_logs() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let reply = get(
        &server,
        &format!("localhost:{}", server.port),
        "/api/auth/v1/first-admin",
    );
    assert_eq!(json(&reply)["needed"], true);
    let token = std::fs::read_to_string(root.path().join("var/install-token")).unwrap();
    assert!(token.len() >= 32);
    let log_path = root.path().join("logs/gcs.jsonl");
    let deadline = Instant::now() + Duration::from_secs(10);
    let log = loop {
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        if log.contains("\"serving\"") {
            break log;
        }
        assert!(Instant::now() < deadline, "no serving line in {log:?}");
        std::thread::sleep(Duration::from_millis(50));
    };
    drop(server);
    for line in log.lines() {
        let line: serde_json::Value = serde_json::from_str(line).unwrap();
        assert!(line["level"].is_string() && line["message"].is_string());
    }
    assert!(!log.contains(token.trim()), "the token is never logged");
}
