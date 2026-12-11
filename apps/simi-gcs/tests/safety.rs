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
    // Read only (I8). Amendment A13 adds the second and later battery monitors, A14 the throttle
    // channel map, A20 the tenth to sixteenth battery monitors (Q23).
    let exceptions = [
        "BATT_MONITOR",
        "BAT1_SOURCE",
        "BATT2_MONITOR",
        "BATT3_MONITOR",
        "BATT4_MONITOR",
        "BATT5_MONITOR",
        "BATT6_MONITOR",
        "BATT7_MONITOR",
        "BATT8_MONITOR",
        "BATT9_MONITOR",
        "BAT2_SOURCE",
        "BAT3_SOURCE",
        "RCMAP_THROTTLE",
        "BATTA_MONITOR",
        "BATTB_MONITOR",
        "BATTC_MONITOR",
        "BATTD_MONITOR",
        "BATTE_MONITOR",
        "BATTF_MONITOR",
        "BATTG_MONITOR",
    ];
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

/// The design's machine table (G4-22 section 4.12), copied verbatim into the ops-mission
/// fixture: `(release, name, exempt)`, names in braces spelled out.
fn machine_table() -> Vec<(String, String, bool)> {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../crates/ops-mission/tests/fixtures/safety_table.tsv"
    ))
    .expect("the fixture is in the repository");
    let mut rows = Vec::new();
    for line in text.lines().filter(|line| !line.starts_with('#')) {
        let cells: Vec<&str> = line.split('\t').collect();
        assert_eq!(cells.len(), 4, "{line:?}");
        let names = match (cells[1].find('{'), cells[1].find('}')) {
            (Some(open), Some(close)) => {
                let (low, high) = cells[1][open + 1..close].split_once("..").unwrap();
                let (low, high): (u32, u32) = (low.parse().unwrap(), high.parse().unwrap());
                (low..=high)
                    .map(|n| format!("{}{n}{}", &cells[1][..open], &cells[1][close + 1..]))
                    .collect()
            }
            _ => vec![cells[1].to_owned()],
        };
        for release in cells[0].split(',') {
            for name in &names {
                rows.push((release.to_owned(), name.clone(), cells[2] == "exempt"));
            }
        }
    }
    rows
}

/// Every parameter name a release lists: the copter description bundles, and for PX4 1.18,
/// which has no bundle, the name list taken from its source.
fn release_names(release: &str) -> std::collections::BTreeSet<String> {
    let copter = |minor| {
        metadata::set(SetId {
            firmware: Firmware::ArduPilot,
            major: 4,
            minor,
        })
        .parameters
        .keys()
        .cloned()
        .collect()
    };
    match release {
        "copter-4.5" => copter(5),
        "copter-4.6" => copter(6),
        "copter-4.7" => copter(7),
        "px4-1.18" => std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../crates/ops-mission/tests/fixtures/px4-1.18-params.txt"
        ))
        .expect("the PX4 1.18 names are in the repository")
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .map(str::to_owned)
        .collect(),
        other => panic!("an unknown release: {other}"),
    }
}

/// Q18. A name spelled wrong on both sides of the lever (Q3) would be skipped as unlisted (Q6):
/// every table name, every renamed pair, and every exempt name that is not a prefix exists in its
/// release.
#[test]
fn table_names_exist_in_release_metadata() {
    use ops_mission::safety::table::{Release, table};

    let rows = machine_table();
    let releases = ["copter-4.5", "copter-4.6", "copter-4.7", "px4-1.18"];
    for release in releases {
        let names = release_names(release);
        assert!(names.len() > 500, "{release}: {} names", names.len());
        let absent: Vec<&str> = rows
            .iter()
            .filter(|(at, name, exempt)| at == release && !(*exempt && name.ends_with('*')))
            .map(|(_, name, _)| name.as_str())
            .filter(|name| !names.contains(*name))
            .collect();
        assert!(
            absent.is_empty(),
            "{release}: not in the release: {absent:?}"
        );
    }

    // A pair is the spelling of another release of the same firmware.
    for release in Release::ALL {
        let family: std::collections::BTreeSet<String> = releases
            .iter()
            .filter(|other| other.split('-').next() == release.id().split('-').next())
            .flat_map(|other| release_names(other))
            .collect();
        for row in table(release) {
            if let Some(pair) = &row.pair {
                assert!(
                    family.contains(pair.as_str()),
                    "{}: the pair {} of {} exists in no release",
                    release.id(),
                    pair.as_str(),
                    row.name.as_str()
                );
            }
        }
    }
}

/// M8, and contract changes C5 and C6: the safety-only push takes the same acknowledgements as
/// the mission upload, an optional field.
#[test]
fn safety_push_takes_ack_warnings() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let document = openapi(&server);
    let post = &document["paths"]["/api/ops/v1/vehicles/{sysid}/mission/safety"]["post"];
    let request = resolve(
        &document,
        &post["requestBody"]["content"]["application/json"]["schema"],
    );
    let field = &request["properties"]["ack_warnings"];
    assert!(field.is_object(), "ack_warnings in {request}");
    let required: Vec<&str> = request["required"]
        .as_array()
        .expect("required fields")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(!required.contains(&"ack_warnings"), "{required:?}");
    let ack = resolve(&document, &field["items"]);
    let values: Vec<&str> = ack["enum"]
        .as_array()
        .unwrap_or_else(|| panic!("an enum: {ack}"))
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for value in [
        "mission_end_ignores_link_loss",
        "rtl_fence_not_judged",
        "rtl_hover_forever",
    ] {
        assert!(values.contains(&value), "{value} in {values:?}");
    }
    let applied = &document["components"]["schemas"]["SafetyApplied"];
    assert!(
        applied["required"]
            .as_array()
            .is_some_and(|fields| fields.contains(&json!("firmware_build"))),
        "{applied}"
    );

    let cookie = first_admin(&server, root.path());
    let link_loss = json!({ "action": "rtl", "gcs_timeout_s": 10 });
    let bogus = json!({ "profile": {}, "link_loss": link_loss, "ack_warnings": ["bogus"] });
    let reply = call(&server, "POST", PUSH, Some(&cookie), &bogus.to_string());
    assert_eq!(reply.status, 400, "{}", reply.body);
    let acked =
        json!({ "profile": {}, "link_loss": link_loss, "ack_warnings": ["rtl_hover_forever"] });
    let reply = call(&server, "POST", PUSH, Some(&cookie), &acked.to_string());
    assert!(
        [409, 503].contains(&reply.status),
        "the field is taken: {} {}",
        reply.status,
        reply.body
    );
}
