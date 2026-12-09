//! The spatial routes on the real binary. No V-World key is stored, so a fetch ends before any
//! request leaves the PC.

mod common;

use common::{call, first_admin, json, start};
use serde_json::json;

#[test]
fn regions_are_checked_kept_and_forgotten_without_a_key() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let cookie = first_admin(&server, root.path());

    let empty = call(
        &server,
        "GET",
        "/api/ops/v1/spatial/regions",
        Some(&cookie),
        "",
    );
    assert_eq!(empty.status, 200, "{}", empty.body);
    assert_eq!(json(&empty), json!({ "regions": [], "max_age_days": 28 }));

    let too_large = json!({ "name": "too large",
        "bbox": { "west": 127.0, "south": 37.0, "east": 127.2, "north": 37.2 } });
    let refused = call(
        &server,
        "POST",
        "/api/ops/v1/spatial/regions",
        Some(&cookie),
        &too_large.to_string(),
    );
    assert_eq!(refused.status, 422, "{}", refused.body);
    assert_eq!(json(&refused)["code"], "spatial_invalid_region");
    assert_eq!(json(&refused)["params"]["reason"], "too_large");

    let small = json!({ "name": "  Gimpo  ",
        "bbox": { "west": 126.79, "south": 37.55, "east": 126.81, "north": 37.56 } });
    let created = call(
        &server,
        "POST",
        "/api/ops/v1/spatial/regions",
        Some(&cookie),
        &small.to_string(),
    );
    assert_eq!(created.status, 200, "{}", created.body);
    let region = json(&created);
    assert_eq!(region["name"], "Gimpo");
    assert_eq!(region["layers"].as_array().unwrap().len(), 15);
    assert_eq!(region["layers"][0]["layer"], "LT_C_AISPRHC");
    assert_eq!(region["layers"][0]["kind"], "airspace_blocking");
    assert_eq!(region["layers"][0]["state"], "not_fetched");
    let id = region["id"].as_i64().unwrap();

    // The job fails for want of a key; every layer stays unknown.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let deleted = loop {
        let reply = call(
            &server,
            "DELETE",
            &format!("/api/ops/v1/spatial/regions/{id}"),
            Some(&cookie),
            "",
        );
        if reply.status != 409 || std::time::Instant::now() > deadline {
            break reply;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let listed = json(&call(
        &server,
        "GET",
        "/api/ops/v1/spatial/regions",
        Some(&cookie),
        "",
    ));
    assert_eq!(deleted.status, 204, "{}", deleted.body);
    assert_eq!(listed["regions"], json!([]));

    let features = call(
        &server,
        "GET",
        "/api/ops/v1/spatial/features?kind=building&bbox=126.79,37.55,126.81,37.56",
        Some(&cookie),
        "",
    );
    assert_eq!(features.status, 200, "{}", features.body);
    assert_eq!(json(&features)["features"], json!([]));
    let bad = call(
        &server,
        "GET",
        "/api/ops/v1/spatial/features?kind=building&bbox=1,2,3",
        Some(&cookie),
        "",
    );
    assert_eq!(bad.status, 422, "{}", bad.body);
    assert_eq!(json(&bad)["code"], "spatial_invalid_query");
}
