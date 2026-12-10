//! The video plane on the real binary, with no MediaMTX executable on its root.

mod common;

use common::{Server, call, eventually, first_admin, json, send, start};
use serde_json::{Value, json};

const HOOK: &str = ops_video::MEDIA_AUTH_PATH;

fn hook(server: &Server, extra_headers: &str, body: &str) -> common::Reply {
    send(
        server,
        &format!(
            "POST {HOOK} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{extra_headers}Content-Type: application/json\r\nContent-Length: {}\r\n",
            server.port,
            body.len()
        ),
        body,
    )
}

fn video_of(server: &Server, cookie: &str, sysid: u8) -> Value {
    let reply = call(
        server,
        "GET",
        &format!("/api/ops/v1/vehicles/{sysid}/video"),
        Some(cookie),
        "",
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    json(&reply)
}

#[test]
fn video_is_off_until_the_settings_turn_it_on() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let admin = first_admin(&server, root.path());
    assert_eq!(
        call(&server, "GET", "/api/ops/v1/vehicles/3/video", None, "").status,
        401
    );
    eventually("video reads as off", || {
        video_of(&server, &admin, 3) == json!({ "state": "none", "reason": "off" })
    });

    let on = json!({
        "base_version": 0,
        "settings": { "section": "video", "doc": { "enabled": true, "advertise_address": null } },
    });
    let saved = call(
        &server,
        "PUT",
        "/api/platform/v1/settings/video",
        Some(&admin),
        &on.to_string(),
    );
    assert_eq!(saved.status, 200, "{}", saved.body);
    eventually("video reads as unreachable without a restart", || {
        video_of(&server, &admin, 3) == json!({ "state": "none", "reason": "server_unreachable" })
    });
    assert!(
        root.path().join("var/mediamtx.yml").is_file(),
        "the config is written before the executable is looked for"
    );
}

#[test]
fn the_hook_answers_mediamtx_on_loopback_only() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let publish = json!({
        "ip": "127.0.0.1", "action": "publish", "path": "vehicle-3", "protocol": "rtsp",
        "user": "", "password": "", "token": "", "id": "", "query": "",
    })
    .to_string();
    assert_eq!(hook(&server, "", &publish).status, 204);

    let read =
        json!({ "ip": "127.0.0.1", "action": "read", "path": "vehicle-3", "protocol": "webrtc" });
    let refused = hook(&server, "", &read.to_string());
    assert_eq!(refused.status, 401, "{}", refused.body);
    assert_eq!(json(&refused)["code"], "session_missing");

    let proxied = hook(&server, "X-Forwarded-For: 192.168.0.5\r\n", &publish);
    assert_eq!(proxied.status, 403);
    assert_eq!(json(&proxied)["code"], "media_auth_hook_local_only");

    let junk = hook(&server, "", "[1, 2]");
    assert_eq!(junk.status, 400);
    assert_eq!(json(&junk)["code"], "media_auth_request_invalid");
    let huge = hook(
        &server,
        "",
        &" ".repeat(ops_video::auth_hook::MAX_BODY_BYTES + 1),
    );
    assert_eq!(huge.status, 400);
}

#[test]
fn auth_hook_path_shared_constant() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let document = json(&call(&server, "GET", "/api/gcs/v1/openapi.json", None, ""));
    for path in [
        HOOK,
        "/api/ops/v1/vehicles/{sysid}/video",
        "/api/platform/v1/video/test",
    ] {
        assert!(document["paths"].get(path).is_some(), "{path} is served");
    }

    let admin = first_admin(&server, root.path());
    let on = json!({
        "base_version": 0,
        "settings": { "section": "video", "doc": { "enabled": true, "advertise_address": null } },
    });
    call(
        &server,
        "PUT",
        "/api/platform/v1/settings/video",
        Some(&admin),
        &on.to_string(),
    );
    let conf = root.path().join("var/mediamtx.yml");
    eventually("the config is written", || conf.is_file());
    let conf: Value = serde_json::from_str(&std::fs::read_to_string(conf).unwrap()).unwrap();
    assert_eq!(
        conf["authHTTPAddress"],
        format!("http://127.0.0.1:{}{HOOK}", server.port)
    );
}

#[test]
fn the_video_test_checks_api_whep_and_rtsp_and_tries_no_outside_address() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let admin = first_admin(&server, root.path());
    let test = |body: Value| {
        let reply = call(
            &server,
            "POST",
            "/api/platform/v1/video/test",
            Some(&admin),
            &body.to_string(),
        );
        assert_eq!(reply.status, 200, "{}", reply.body);
        json(&reply)["checks"].clone()
    };
    let outside = test(json!({ "advertise_address": "8.8.8.8" }));
    let targets: Vec<&str> = outside
        .as_array()
        .unwrap()
        .iter()
        .map(|check| check["target"].as_str().unwrap())
        .collect();
    assert_eq!(targets, ["api", "whep", "rtsp"]);
    assert_eq!(outside[1]["outcome"], "address_not_allowed");
    assert_eq!(outside[2]["outcome"], "address_not_allowed");
    assert_eq!(outside[1]["address"], "8.8.8.8:8889");

    let own = test(json!({ "advertise_address": null }));
    assert_eq!(own[1]["address"], "127.0.0.1:8889");
    assert_eq!(own[2]["address"], "127.0.0.1:8554");
}
