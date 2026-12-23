//! G4-30 mission templates on the real binary: the routes need a session, and an operator saves a
//! template and inserts it at another anchor.

mod common;

use common::{call, first_admin, json, operator_session, start};
use serde_json::json;

#[test]
fn templates_mount_on_the_binary() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let admin = first_admin(&server, root.path());
    let operator = operator_session(&server, &admin, "pilot");

    let refused = call(&server, "GET", "/api/ops/v1/mission-templates", None, "");
    assert_eq!(refused.status, 401, "{}", refused.body);

    let anchor = json!({ "lat_deg": 36.35, "lon_deg": 127.38 });
    let template = json!({
        "anchor": anchor,
        "steps": [
            { "id": "w", "item": { "kind": "waypoint", "at": anchor,
                                   "alt": { "m": 30.0, "frame": "relative" },
                                   "hold_s": 0.0, "accept_radius_m": 0.0 } },
            { "id": "d", "item": { "kind": "delay", "delay_s": 2.0 } },
        ],
    });
    let created = call(
        &server,
        "POST",
        "/api/ops/v1/mission-templates",
        Some(&operator),
        &json!({ "name": "hover", "template": template }).to_string(),
    );
    assert_eq!(created.status, 200, "{}", created.body);
    let key = json(&created)["key"].as_str().unwrap().to_owned();

    let site = json!({ "lat_deg": 37.5, "lon_deg": 127.0 });
    let inserted = call(
        &server,
        "POST",
        &format!("/api/ops/v1/mission-templates/{key}/instantiate"),
        Some(&operator),
        &json!({ "anchor": site }).to_string(),
    );
    assert_eq!(inserted.status, 200, "{}", inserted.body);
    let steps = json(&inserted);
    assert_eq!(steps.as_array().unwrap().len(), 2, "{steps}");
    let at = &steps[0]["item"]["at"];
    let (lat, lon) = (
        at["lat_deg"].as_f64().unwrap(),
        at["lon_deg"].as_f64().unwrap(),
    );
    assert!(
        (lat - 37.5).abs() < 1e-9 && (lon - 127.0).abs() < 1e-9,
        "a waypoint on the anchor lands on the new anchor: {at}"
    );
    assert_eq!(steps[1]["item"], json!({ "kind": "delay", "delay_s": 2.0 }));
}
