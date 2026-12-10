//! World packages on the real binary: an admin imports the shared minimal fixture, and the terrain
//! route answers from it where GLO-30 has nothing on this PC.

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;

use common::{Server, call, first_admin, json, start};
use serde_json::json;

const MINIMAL: &[u8] = include_bytes!("../../../crates/world-api/tests/fixtures/minimal.simiworld");
const BOUNDARY: &str = "simi-world-boundary";

fn upload(server: &Server, cookie: &str, archive: &[u8]) -> (u16, serde_json::Value) {
    let mut body = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; \
         filename=\"minimal.simiworld\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(archive);
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    write!(
        stream,
        "POST /api/ops/v1/world-packages HTTP/1.1\r\nHost: localhost:{}\r\nCookie: {cookie}\r\n\
         Content-Type: multipart/form-data; boundary={BOUNDARY}\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n",
        server.port,
        body.len()
    )
    .unwrap();
    stream.write_all(&body).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    (
        head[9..12].parse().unwrap(),
        serde_json::from_str(body).unwrap(),
    )
}

#[test]
fn imported_package_terrain_answers_offline() {
    let root = tempfile::tempdir().unwrap();
    let server = start(root.path());
    let cookie = first_admin(&server, root.path());
    let off = json!({
        "base_version": json(&call(&server, "GET", "/api/platform/v1/settings/map", Some(&cookie), ""))["version"],
        "settings": { "section": "map", "doc": { "terrain": { "online_fallback": false } } },
    });
    let put = call(
        &server,
        "PUT",
        "/api/platform/v1/settings/map",
        Some(&cookie),
        &off.to_string(),
    );
    assert_eq!(put.status, 200, "{}", put.body);

    let (status, view) = upload(&server, &cookie, MINIMAL);
    assert_eq!(status, 201, "{view}");
    let id = view["id"].as_str().unwrap().to_owned();
    assert_eq!(view["external"][0]["id"], "splat");
    let (again, _) = upload(&server, &cookie, MINIMAL);
    assert_eq!(again, 200);

    let mut damaged = MINIMAL.to_vec();
    let at = damaged
        .windows(9)
        .position(|window| window == b"site road")
        .unwrap();
    damaged[at] = b'S';
    let (status, refused) = upload(&server, &cookie, &damaged);
    assert_eq!(status, 422, "{refused}");
    assert_eq!(refused["code"], "world_package_checksum_mismatch");

    let points = json!({ "points": [{ "lat_deg": 37.498, "lon_deg": 127.0015 }] });
    let reply = call(
        &server,
        "POST",
        "/api/ops/v1/terrain/elevations",
        Some(&cookie),
        &points.to_string(),
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    let body = json(&reply);
    assert_eq!(body["elevations"][0]["source"], "world_package_dtm");
    let amsl_m = body["elevations"][0]["amsl_m"].as_f64().unwrap();
    assert!((amsl_m - 51.5).abs() < 1e-6, "{amsl_m}");

    let list = json(&call(
        &server,
        "GET",
        "/api/ops/v1/world-packages",
        Some(&cookie),
        "",
    ));
    assert_eq!(list["packages"].as_array().unwrap().len(), 1);
    let deleted = call(
        &server,
        "DELETE",
        &format!("/api/ops/v1/world-packages/{id}"),
        Some(&cookie),
        "",
    );
    assert_eq!(deleted.status, 204, "{}", deleted.body);
    let after = json(&call(
        &server,
        "POST",
        "/api/ops/v1/terrain/elevations",
        Some(&cookie),
        &points.to_string(),
    ));
    assert_eq!(after["elevations"][0]["status"], "unknown");
}
