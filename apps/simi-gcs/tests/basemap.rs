//! The basemap routes on the real binary. No V-World key is stored, so nothing leaves the PC.

mod common;

use common::{call, first_admin, json, start};
use serde_json::json;

#[test]
fn tiles_need_the_session_cookie_and_downloads_keep_a_region() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let cookie = first_admin(&server, root.path());
    assert!(root.path().join("var/basemap.mbtiles").is_file());

    let tile = "/api/ops/v1/basemap/satellite/16/55897/25393";
    let anonymous = call(&server, "GET", tile, None, "");
    assert_eq!(anonymous.status, 401, "{}", anonymous.body);
    let missing = call(&server, "GET", tile, Some(&cookie), "");
    assert_eq!(missing.status, 404, "{}", missing.body);
    assert_eq!(json(&missing)["code"], "basemap_tile_not_found");

    let empty = json(&call(
        &server,
        "GET",
        "/api/ops/v1/basemap/regions",
        Some(&cookie),
        "",
    ));
    assert_eq!(empty["regions"], json!([]));
    assert_eq!(
        empty["path"], "var/basemap.mbtiles",
        "the path carries no account name"
    );

    let request = json!({ "name": " 현장 ", "layers": ["base", "satellite"], "max_zoom": 14,
        "bbox": { "west": 127.0, "south": 37.5, "east": 127.01, "north": 37.51 } });
    let started = call(
        &server,
        "POST",
        "/api/ops/v1/basemap/downloads",
        Some(&cookie),
        &request.to_string(),
    );
    assert_eq!(started.status, 202, "{}", started.body);
    assert_eq!(json(&started)["name"], "현장");
    let id = json(&started)["id"].as_i64().unwrap();

    // With no key the download ends at once, keeping a partial region.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let region = loop {
        let listed = json(&call(
            &server,
            "GET",
            "/api/ops/v1/basemap/regions",
            Some(&cookie),
            "",
        ));
        let region = listed["regions"][0].clone();
        if region["status"] != "downloading" || std::time::Instant::now() > deadline {
            break region;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_eq!(region["id"], id);
    assert_eq!(region["status"], "partial");
    assert_eq!(region["layers"], json!(["base", "satellite"]));

    let cancelled = call(
        &server,
        "DELETE",
        &format!("/api/ops/v1/basemap/downloads/{id}"),
        Some(&cookie),
        "",
    );
    assert_eq!(cancelled.status, 202, "{}", cancelled.body);
    let deleted = call(
        &server,
        "DELETE",
        &format!("/api/ops/v1/basemap/regions/{id}"),
        Some(&cookie),
        "",
    );
    assert_eq!(deleted.status, 204, "{}", deleted.body);
}
