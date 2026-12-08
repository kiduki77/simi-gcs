//! Health, metrics and the audit log on the real binary.

mod common;

use common::{Server, call, first_admin, get, json, send, start};

const PLATFORM: &str = "/api/platform/v1";

fn bearer(server: &Server, path: &str, token: &str) -> common::Reply {
    send(
        server,
        &format!(
            "GET {path} HTTP/1.1\r\nHost: localhost:{}\r\nAuthorization: Bearer {token}\r\n",
            server.port
        ),
        "",
    )
}

#[test]
fn health_metrics_and_audit_on_the_real_binary() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());

    let live = get(&server, "localhost", &format!("{PLATFORM}/health/live"));
    assert_eq!(live.status, 200, "{}", live.body);
    let ready = get(&server, "localhost", &format!("{PLATFORM}/health/ready"));
    assert_eq!(ready.status, 200, "{}", ready.body);
    let ready = json(&ready);
    assert_eq!(ready["ready"], true);
    assert_eq!(ready["store"], "up");
    assert_eq!(ready["listener"], "serving");

    let anonymous = get(&server, "localhost", &format!("{PLATFORM}/metrics"));
    assert_eq!(anonymous.status, 401, "metrics need a credential");
    let wrong = bearer(&server, &format!("{PLATFORM}/metrics"), "not-the-token");
    assert_eq!(wrong.status, 401);
    let token = std::fs::read_to_string(root.path().join("var/metrics-token")).unwrap();
    let scraped = bearer(&server, &format!("{PLATFORM}/metrics"), token.trim());
    assert_eq!(scraped.status, 200, "{}", scraped.body);
    assert!(
        scraped
            .head
            .contains("content-type: text/plain; version=0.0.4")
    );
    assert!(
        scraped.body.contains("\nsimi_ready 1\n"),
        "{}",
        scraped.body
    );
    assert!(scraped.body.contains("\nsimi_store_up 1\n"));
    for line in scraped.body.lines().filter(|line| !line.starts_with('#')) {
        assert!(line.starts_with("simi_"), "unprefixed metric: {line}");
    }

    let admin = first_admin(&server, root.path());
    let detail = call(
        &server,
        "GET",
        &format!("{PLATFORM}/health/detail"),
        Some(&admin),
        "",
    );
    assert_eq!(detail.status, 200, "{}", detail.body);
    assert_eq!(json(&detail)["ready"]["ready"], true);
    let by_admin = call(
        &server,
        "GET",
        &format!("{PLATFORM}/metrics"),
        Some(&admin),
        "",
    );
    assert_eq!(by_admin.status, 200, "an admin session reads metrics too");
    assert!(
        by_admin
            .body
            .contains("route=\"/api/platform/v1/health/detail\""),
        "requests are timed by route template"
    );
    assert!(
        !by_admin.body.contains("user:") && !by_admin.body.contains("\"admin\""),
        "metrics name no user: {}",
        by_admin.body
    );

    let page = call(
        &server,
        "GET",
        &format!("{PLATFORM}/audit?kind=accounts"),
        Some(&admin),
        "",
    );
    assert_eq!(page.status, 200, "{}", page.body);
    let events = json(&page)["events"].as_array().unwrap().clone();
    assert!(
        events
            .iter()
            .any(|event| event["kind"] == "accounts.first_admin" && event["actor"] == "user:admin"),
        "the first admin's creation is in the log: {events:?}"
    );
    let csv = call(
        &server,
        "GET",
        &format!("{PLATFORM}/audit.csv"),
        Some(&admin),
        "",
    );
    assert_eq!(csv.status, 200);
    assert!(csv.head.contains("content-type: text/csv"));
    assert!(
        csv.body.contains("\"accounts.first_admin\""),
        "{}",
        csv.body
    );
    let refused = get(&server, "localhost", &format!("{PLATFORM}/audit"));
    assert_eq!(refused.status, 401);
}
