//! G4-22 on the real binary: the two mission safety routes, their OpenAPI shape, and the firmware
//! table against the parameter description bundles.

mod common;

use common::{call, first_admin, json, start};
use fleet_setup::params::metadata::{self, SetId};
use serde_json::{Value, json};
use simi_mavlink::Firmware;

const PREVIEW: &str = "/api/ops/v1/vehicles/1/mission/safety/preview";
const PUSH: &str = "/api/ops/v1/vehicles/1/mission/safety";

fn openapi(server: &common::Server) -> Value {
    json(&call(server, "GET", "/api/gcs/v1/openapi.json", None, ""))
}

/// The schema a `$ref` names, or the schema itself.
fn resolve<'a>(document: &'a Value, schema: &'a Value) -> &'a Value {
    match schema["$ref"].as_str() {
        Some(reference) => {
            let name = reference.rsplit('/').next().unwrap();
            &document["components"]["schemas"][name]
        }
        None => schema,
    }
}

/// T19.
#[test]
fn safety_params_need_no_reboot() {
    // Only these bundles carry the reboot flag.
    let with_reboot = |id: &SetId| match id.firmware {
        Firmware::ArduPilot => (id.major, id.minor) >= (4, 5),
        Firmware::Px4 => (id.major, id.minor) == (1, 16) || (id.major, id.minor) == (1, 17),
    };
    let exceptions = ["BATT_MONITOR", "BAT1_SOURCE"];
    let mut checked = 0;
    for id in metadata::set_ids().filter(with_reboot) {
        let names = ops_mission::safety::params::table_names(id.firmware);
        assert!(names.contains(&"COM_RC_IN_MODE") || names.contains(&"RC_OPTIONS"));
        let set = metadata::set(id);
        for name in names {
            if exceptions.contains(name) {
                continue;
            }
            if let Some(meta) = set.parameters.get(*name) {
                assert!(!meta.reboot, "{name} needs a reboot in {}", set.set);
                checked += 1;
            }
        }
    }
    assert!(
        checked > 50,
        "the table was checked against the bundles: {checked}"
    );
}

/// U1.
#[test]
fn safety_push_route_requires_link_loss() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let cookie = first_admin(&server, root.path());
    for body in [
        json!({ "profile": {} }),
        json!({ "profile": {}, "link_loss": null }),
    ] {
        let reply = call(&server, "POST", PUSH, Some(&cookie), &body.to_string());
        assert_eq!(reply.status, 422, "{body}: {}", reply.body);
        assert_eq!(json(&reply)["code"], "link_loss_required");
    }
    let unknown =
        json!({ "profile": {}, "link_loss": { "action": "rtl", "gcs_timeout_s": 10 }, "x": 1 });
    let reply = call(&server, "POST", PUSH, Some(&cookie), &unknown.to_string());
    assert_eq!(reply.status, 400, "{}", reply.body);
}

/// P28, and the OpenAPI shape of the push (section 4.4).
#[test]
fn safety_push_route() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let document = openapi(&server);
    let post = &document["paths"]["/api/ops/v1/vehicles/{sysid}/mission/safety"]["post"];
    assert!(post.is_object(), "the push route is served");
    let request = resolve(
        &document,
        &post["requestBody"]["content"]["application/json"]["schema"],
    );
    let required: Vec<&str> = request["required"]
        .as_array()
        .expect("required fields")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        required.contains(&"link_loss"),
        "link_loss is required in the schema: {required:?}"
    );
    assert!(required.contains(&"profile"));
    assert!(!required.contains(&"confirm_link_loss"));
    let response = &post["responses"]["200"]["content"]["application/json"]["schema"];
    assert!(
        response["$ref"]
            .as_str()
            .unwrap_or_default()
            .ends_with("/SafetyApplied"),
        "{response}"
    );

    // A vehicle that never connected: refused for a reason the vehicle gives, not a missing route.
    let cookie = first_admin(&server, root.path());
    let body = json!({ "profile": {}, "link_loss": { "action": "rtl", "gcs_timeout_s": 10 } });
    let reply = call(&server, "POST", PUSH, Some(&cookie), &body.to_string());
    assert!(
        [409, 503].contains(&reply.status),
        "{}: {}",
        reply.status,
        reply.body
    );
    assert!(json(&reply)["code"].is_string());
}

/// R9, R12.
#[test]
fn safety_preview_route() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let document = openapi(&server);
    let post = &document["paths"]["/api/ops/v1/vehicles/{sysid}/mission/safety/preview"]["post"];
    assert!(post.is_object(), "the preview route is served");
    let response = &post["responses"]["200"]["content"]["application/json"]["schema"];
    assert!(
        response["$ref"]
            .as_str()
            .unwrap_or_default()
            .ends_with("/SafetyPreview"),
        "{response}"
    );
    let preview = &document["components"]["schemas"]["SafetyPreview"];
    for field in [
        "firmware",
        "current",
        "suggested",
        "choice",
        "writes",
        "warnings",
        "targets",
    ] {
        assert!(
            preview["properties"].get(field).is_some(),
            "SafetyPreview.{field}"
        );
    }

    let cookie = first_admin(&server, root.path());
    let unknown = json!({ "plan": { "library_key": "nowhere", "revision": 1 } });
    let reply = call(
        &server,
        "POST",
        PREVIEW,
        Some(&cookie),
        &unknown.to_string(),
    );
    assert_eq!(reply.status, 404, "{}", reply.body);
    assert_eq!(json(&reply)["code"], "unknown_mission");

    let plan = json!({
        "version": 1, "name": "preview", "fences": [], "safety": {}, "lanes": [],
        "head": [
            { "id": "t", "item": { "kind": "takeoff", "alt": { "m": 20.0, "frame": "relative" } } },
            { "id": "w", "item": { "kind": "waypoint", "at": { "lat_deg": 36.351, "lon_deg": 127.381 },
                                   "alt": { "m": 30.0, "frame": "relative" }, "hold_s": 0, "accept_radius_m": 0 } },
        ],
        "tail": [{ "id": "end", "item": { "kind": "rtl" } }],
    });
    let saved = call(
        &server,
        "POST",
        "/api/ops/v1/missions",
        Some(&cookie),
        &json!({ "folder": null, "plan": plan }).to_string(),
    );
    assert_eq!(saved.status, 200, "{}", saved.body);
    let key = json(&saved)["key"].as_str().unwrap().to_owned();
    let stale = json!({ "plan": { "library_key": key, "revision": 9 } });
    let reply = call(&server, "POST", PREVIEW, Some(&cookie), &stale.to_string());
    assert_eq!(reply.status, 404, "{}", reply.body);
    assert_eq!(json(&reply)["code"], "unknown_revision");
}

/// An operator account, signed up and approved by the admin.
fn operator(server: &common::Server, admin: &str) -> String {
    let signup = json!({ "username": "pilot", "password": "correct horse battery staple", "name": "pilot", "contact": "x" });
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
    let login = json!({ "username": "pilot", "password": "correct horse battery staple" });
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

/// R13. Accounts are admins and operators only, so the lowest caller the routes can meet is one
/// without a session: both routes refuse it, and both let an operator through to the vehicle.
#[test]
fn safety_routes_need_operator() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let push = json!({ "profile": {}, "link_loss": { "action": "rtl", "gcs_timeout_s": 10 } });
    for (path, body) in [(PREVIEW, json!({})), (PUSH, push.clone())] {
        let reply = call(&server, "POST", path, None, &body.to_string());
        assert_eq!(reply.status, 401, "{path}: {}", reply.body);
    }
    let document = openapi(&server);
    for path in [
        "/api/ops/v1/vehicles/{sysid}/mission/safety/preview",
        "/api/ops/v1/vehicles/{sysid}/mission/safety",
    ] {
        let security = &document["paths"][path]["post"]["security"];
        assert!(security.is_array(), "{path} needs a session: {security}");
    }
    let admin = first_admin(&server, root.path());
    let pilot = operator(&server, &admin);
    for (path, body) in [(PREVIEW, json!({})), (PUSH, push)] {
        let reply = call(&server, "POST", path, Some(&pilot), &body.to_string());
        assert!(
            ![401, 403, 404, 405].contains(&reply.status),
            "{path}: an operator reaches the vehicle: {} {}",
            reply.status,
            reply.body
        );
    }
}
