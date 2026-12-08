//! The first-run wizard on the real binary, from an empty `var/` to a restart.

mod common;

use std::time::{Duration, Instant};

use common::{Reply, Server, call, first_admin, json, start};
use serde_json::json;

const FIRST_RUN: &str = "/api/platform/v1/first-run";

fn post(server: &Server, admin: &str, step: &str, body: &serde_json::Value) -> Reply {
    call(
        server,
        "POST",
        &format!("{FIRST_RUN}/{step}"),
        Some(admin),
        &body.to_string(),
    )
}

fn code(reply: &Reply) -> String {
    json(reply)["code"].as_str().unwrap_or_default().to_owned()
}

#[test]
fn an_admin_walks_the_wizard_from_an_empty_install_and_restarts_it() {
    let root = tempfile::tempdir().unwrap();
    let mut server = start(root.path());
    let token = std::fs::read_to_string(root.path().join("var/install-token")).unwrap();

    let before = call(&server, "GET", &format!("{FIRST_RUN}/admin"), None, "");
    assert_eq!(before.status, 200, "{}", before.body);
    let view = json(&before);
    assert_eq!(view["admin_needed"], true);
    assert_eq!(view["install_token"]["state"], "private", "{view}");
    assert_eq!(
        view["install_token"]["path"], "var/install-token",
        "relative to the root, so no account name goes out"
    );
    assert!(
        view["install_token"].get("exposed_to").is_none(),
        "readers are listed only when the token is exposed: {view}"
    );
    assert!(
        !before.body.contains(token.trim()),
        "the token's location goes out, never its value"
    );
    assert_eq!(call(&server, "GET", FIRST_RUN, None, "").status, 401);
    assert_eq!(
        call(&server, "POST", &format!("{FIRST_RUN}/admin"), None, "{}").status,
        401
    );

    let admin = first_admin(&server, root.path());
    let after = json(&call(
        &server,
        "GET",
        &format!("{FIRST_RUN}/admin"),
        None,
        "",
    ));
    assert_eq!(
        after,
        json!({ "admin_needed": false, "install_token": null })
    );

    let early = post(
        &server,
        &admin,
        "network",
        &json!({ "listen": "127.0.0.1", "hostnames": [] }),
    );
    assert_eq!(
        (early.status, code(&early)),
        (409, "first_run_step_out_of_order".into())
    );
    assert_eq!(json(&early)["params"]["next"], "admin");
    let unacknowledged = post(
        &server,
        &admin,
        "admin",
        &json!({ "security_acknowledged": false }),
    );
    assert_eq!(unacknowledged.status, 422, "{}", unacknowledged.body);
    let progress = post(
        &server,
        &admin,
        "admin",
        &json!({ "security_acknowledged": true }),
    );
    assert_eq!(progress.status, 200, "{}", progress.body);
    assert_eq!(json(&progress)["next"], "network");

    let foreign = post(
        &server,
        &admin,
        "network",
        &json!({ "listen": "203.0.113.9", "hostnames": [] }),
    );
    assert_eq!(
        (foreign.status, code(&foreign)),
        (422, "invalid_network".into())
    );
    assert_eq!(json(&foreign)["params"]["field"], "listen");
    let same = post(
        &server,
        &admin,
        "network",
        &json!({ "listen": "127.0.0.1", "hostnames": ["GCS-PC"] }),
    );
    assert_eq!(same.status, 200, "{}", same.body);
    assert_eq!(
        json(&same)["restart_required"],
        false,
        "the binding it started with"
    );
    let renamed = post(
        &server,
        &admin,
        "network",
        &json!({ "listen": "127.0.0.1", "hostnames": ["gcs-pc", "field-gcs"] }),
    );
    assert_eq!(json(&renamed)["restart_required"], true);
    assert_eq!(json(&renamed)["next"], "link");
    let config: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(root.path().join("var/gcs-config.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(config["hostnames"], json!(["gcs-pc", "field-gcs"]));
    assert_eq!(config["http_port"], server.port, "the other fields stay");

    let endpoint = json!({ "transport": "tcp_client", "host": "127.0.0.1", "port": 9 });
    let linked = post(&server, &admin, "link", &json!({ "endpoints": [endpoint] }));
    assert_eq!(linked.status, 200, "{}", linked.body);
    let links = json(&call(&server, "GET", "/api/ops/v1/links", Some(&admin), ""));
    let fixed = &links["links"][0];
    assert_eq!(fixed["origin"], "fixed", "{links}");
    assert_eq!(fixed["endpoint"], endpoint, "started without a restart");
    let removal = call(
        &server,
        "DELETE",
        &format!("/api/ops/v1/links/{}", fixed["id"]),
        Some(&admin),
        "",
    );
    assert_eq!(
        (removal.status, code(&removal)),
        (403, "unmanaged_link".into()),
        "a fixed link is removed only by the link step, through the guard"
    );

    let public = post(
        &server,
        &admin,
        "video",
        &json!({ "enabled": true, "advertise_address": "8.8.8.8" }),
    );
    assert_eq!(
        (public.status, code(&public)),
        (422, "invalid_settings".into())
    );
    let video = json!({ "enabled": true, "advertise_address": "192.168.0.10" });
    assert_eq!(post(&server, &admin, "video", &video).status, 200);
    let saved = json(&call(
        &server,
        "GET",
        "/api/platform/v1/settings/video",
        Some(&admin),
        "",
    ));
    assert_eq!(saved["settings"]["doc"], video);

    let map = post(&server, &admin, "map", &json!({ "vworld_key": null }));
    assert_eq!(map.status, 200, "{}", map.body);
    assert_eq!(json(&map)["test"], serde_json::Value::Null);
    let done = post(&server, &admin, "done", &json!({}));
    assert_eq!(done.status, 200, "{}", done.body);
    assert_eq!(json(&done)["next"], serde_json::Value::Null);
    let closed = post(&server, &admin, "link", &json!({ "endpoints": [] }));
    assert_eq!(
        (closed.status, code(&closed)),
        (409, "first_run_complete".into())
    );

    let reset = post(&server, &admin, "reset", &json!({}));
    assert_eq!(reset.status, 200, "{}", reset.body);
    assert_eq!(json(&reset)["next"], "admin");
    assert_eq!(
        json(&call(&server, "GET", "/api/ops/v1/links", Some(&admin), ""))["links"][0]["origin"],
        "fixed",
        "a reset keeps what the steps applied"
    );

    let restart = post(&server, &admin, "restart", &json!({}));
    assert_eq!(restart.status, 202, "{}", restart.body);
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = server.child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "simi-gcs did not stop to restart"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(
        status.code(),
        Some(75),
        "the service manager restarts on 75"
    );
}
