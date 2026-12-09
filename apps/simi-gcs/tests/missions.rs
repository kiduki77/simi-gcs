//! The mission plan routes on the real binary: the firmware table, a plan checked against the
//! registered fences, and the library refusing the second of two edits from one revision.

mod common;

use common::{call, eventually, first_admin, json, start};
use serde_json::json;

#[test]
fn plans_are_checked_against_firmware_and_registered_fences() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let cookie = first_admin(&server, root.path());

    let table = call(
        &server,
        "GET",
        "/api/ops/v1/missions/firmware-support",
        Some(&cookie),
        "",
    );
    assert_eq!(table.status, 200, "{}", table.body);
    let firmwares = json(&table)["firmwares"].clone();
    assert_eq!(firmwares[0]["firmware"], "ardupilot");
    assert!(
        firmwares[0]["commands"]
            .as_array()
            .unwrap()
            .contains(&json!(22)),
        "takeoff"
    );

    let pond = json!({
        "kind": "keep_out",
        "polygon": { "type": "Polygon", "coordinates": [[
            [127.3805, 36.3505], [127.3815, 36.3505], [127.3815, 36.3515], [127.3805, 36.3515], [127.3805, 36.3505]
        ]]},
    });
    eventually("the fence registry is read", || {
        json(&call(
            &server,
            "GET",
            "/api/ops/v1/fences",
            Some(&cookie),
            "",
        ))["state"]
            == "loaded"
    });
    let put = call(
        &server,
        "PUT",
        "/api/ops/v1/fences/pond",
        Some(&cookie),
        &pond.to_string(),
    );
    assert_eq!(put.status, 200, "{}", put.body);

    let alt = |m: f64| json!({ "m": m, "frame": "relative" });
    let plan = json!({
        "version": 1, "name": "pond", "fences": [], "safety": {}, "lanes": [],
        "head": [
            { "id": "t", "item": { "kind": "takeoff", "alt": alt(20.0) } },
            { "id": "w", "item": { "kind": "waypoint", "at": { "lat_deg": 36.351, "lon_deg": 127.381 },
                                   "alt": alt(30.0), "hold_s": 0, "accept_radius_m": 0 } },
        ],
        "tail": [{ "id": "end", "item": { "kind": "loiter_turns", "at": { "lat_deg": 36.352, "lon_deg": 127.38 },
                                          "alt": alt(30.0), "turns": 2, "radius_m": 10 } }],
    });
    let body = json!({ "plan": plan, "firmware": "px4", "launch": { "lat_deg": 36.35, "lon_deg": 127.38 } });
    let answer = call(
        &server,
        "POST",
        "/api/ops/v1/missions/validate",
        Some(&cookie),
        &body.to_string(),
    );
    assert_eq!(answer.status, 200, "{}", answer.body);
    let reply = json(&answer);
    assert_eq!(
        reply["checked"],
        json!(["plan", "firmware_support", "fences"])
    );
    let issues: Vec<_> = reply["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|issue| {
            (
                issue["code"].as_str().unwrap(),
                issue["slot"]["kind"].as_str().unwrap(),
                issue["step_index"].as_u64().unwrap(),
            )
        })
        .collect();
    assert!(issues.contains(&("inside_keep_out", "head", 1)), "{reply}");
    assert!(
        issues.contains(&("path_crosses_keep_out", "head", 1)),
        "{reply}"
    );
    assert!(
        issues.contains(&("firmware_unsupported", "tail", 0)),
        "{reply}"
    );
    assert!(
        issues.contains(&("end_missing", "tail", 0)),
        "loiter turns does not end a mission: {reply}"
    );

    let refused = call(
        &server,
        "POST",
        "/api/ops/v1/missions/validate",
        None,
        &body.to_string(),
    );
    assert_eq!(refused.status, 401);
}

#[test]
fn two_windows_editing_one_mission_get_a_conflict() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let cookie = first_admin(&server, root.path());
    let alt = |m: f64| json!({ "m": m, "frame": "relative" });
    let plan = |waypoint_alt: f64| {
        json!({
            "version": 1, "name": "patrol", "fences": [], "safety": {}, "lanes": [],
            "head": [
                { "id": "t", "item": { "kind": "takeoff", "alt": alt(20.0) } },
                { "id": "w", "item": { "kind": "waypoint", "at": { "lat_deg": 36.351, "lon_deg": 127.381 },
                                       "alt": alt(waypoint_alt), "hold_s": 0.0, "accept_radius_m": 0.0 } },
            ],
            "tail": [{ "id": "end", "item": { "kind": "rtl" } }],
        })
    };
    let created = call(
        &server,
        "POST",
        "/api/ops/v1/missions",
        Some(&cookie),
        &json!({ "folder": null, "plan": plan(30.0) }).to_string(),
    );
    assert_eq!(created.status, 200, "{}", created.body);
    let path = format!(
        "/api/ops/v1/missions/{}",
        json(&created)["key"].as_str().unwrap()
    );
    let edit = |waypoint_alt: f64| {
        call(
            &server,
            "PATCH",
            &path,
            Some(&cookie),
            &json!({ "base_revision": 1, "plan": plan(waypoint_alt) }).to_string(),
        )
    };
    let first = edit(40.0);
    assert_eq!(first.status, 200, "{}", first.body);
    let second = edit(50.0);
    assert_eq!(second.status, 409, "{}", second.body);
    assert_eq!(json(&second)["code"], "revision_conflict");
    assert_eq!(json(&second)["params"]["current_revision"], 2);

    let qgc = call(
        &server,
        "GET",
        &format!("{path}/export?format=qgc"),
        Some(&cookie),
        "",
    );
    assert_eq!(qgc.status, 200, "{}", qgc.body);
    assert_eq!(json(&qgc)["mission"]["items"][1]["Altitude"], 40.0);
}
