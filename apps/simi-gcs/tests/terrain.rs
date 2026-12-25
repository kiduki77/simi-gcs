//! The terrain routes on the real binary, with the online fallback turned off so the test never
//! reaches the internet: a cached GLO-30 tile answers, and a place without one says why.

mod common;

use std::path::Path;

use common::{call, first_admin, json, start};
use serde_json::json;
use tiff::encoder::{Compression, DeflateLevel, TiffEncoder, colortype};
use tiff::tags::Tag;

/// A flat 120 m GLO-30 tile at full size, 3600 by 3600 posts.
fn write_flat_tile(dir: &Path, lat: i16, lon: i16) {
    const PPD: u32 = 3600;
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(format!(
        "{}.tif",
        ops_mission::terrain::glo30_tile_name(lat, lon)
    ));
    let file = std::fs::File::create(path).unwrap();
    let mut encoder = TiffEncoder::new(std::io::BufWriter::new(file))
        .unwrap()
        .with_compression(Compression::Deflate(DeflateLevel::Fast));
    let mut image = encoder
        .new_image::<colortype::Gray32Float>(PPD, PPD)
        .unwrap();
    let step = 1.0 / f64::from(PPD);
    let tags = image.encoder();
    tags.write_tag(Tag::ModelPixelScaleTag, &[step, step, 0.0][..])
        .unwrap();
    tags.write_tag(
        Tag::ModelTiepointTag,
        &[0.0, 0.0, 0.0, f64::from(lon), f64::from(lat) + 1.0, 0.0][..],
    )
    .unwrap();
    let keys: [u16; 16] = [1, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 2, 2048, 0, 1, 4326];
    tags.write_tag(Tag::GeoKeyDirectoryTag, &keys[..]).unwrap();
    image.rows_per_strip(256).unwrap();
    image
        .write_data(&vec![120.0f32; (PPD * PPD) as usize])
        .unwrap();
}

#[test]
fn cached_tiles_answer_and_missing_ones_say_why() {
    let root = tempfile::tempdir().unwrap();
    write_flat_tile(&root.path().join("var/terrain/glo30"), 37, 127);
    let server = start(root.path());
    let cookie = first_admin(&server, root.path());

    let map = json(&call(
        &server,
        "GET",
        "/api/platform/v1/settings/map",
        Some(&cookie),
        "",
    ));
    assert_eq!(
        map["settings"]["doc"],
        json!({
            "terrain": { "online_fallback": true },
            "airspace": { "max_age_days": 28 },
            "altitude": { "default_max_agl_m": 150 },
            "field_analysis": {
                "auto": true,
                "time_budget_s": 600,
                "reshoot": {
                    "max_images": 200,
                    "max_path_m": 3000.0,
                    "max_time_s": 600.0,
                    "alt_agl_m": [20.0, 120.0],
                },
                "predictor": false,
            },
        })
    );
    let off = json!({
        "base_version": map["version"],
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

    let points = json!({ "points": [
        { "lat_deg": 37.5, "lon_deg": 127.5 },
        { "lat_deg": 35.5, "lon_deg": 127.5 },
    ]});
    let reply = call(
        &server,
        "POST",
        "/api/ops/v1/terrain/elevations",
        Some(&cookie),
        &points.to_string(),
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    let body = json(&reply);
    assert_eq!(
        body["elevations"],
        json!([
            { "status": "known", "amsl_m": 120.0, "source": "copernicus_glo30" },
            { "status": "unknown", "reason": "fallback_off" },
        ])
    );
    assert_eq!(body["sources"][0]["vertical_datum"], "egm2008");
    assert_eq!(body["sources"][0]["surface"], "dsm");

    let path = json!({ "points": [
        { "lat_deg": 37.5, "lon_deg": 127.5 }, { "lat_deg": 37.51, "lon_deg": 127.52 },
    ], "max_spacing_m": 500.0 });
    let reply = call(
        &server,
        "POST",
        "/api/ops/v1/terrain/path",
        Some(&cookie),
        &path.to_string(),
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    let body = json(&reply);
    assert_eq!(body["legs"][0]["ceiling"]["amsl_m"], 120.0);
    assert_eq!(body["samples"].as_array().unwrap().len(), 6);

    let grid = json!({ "south": 37.5, "west": 127.5, "north": 37.51, "east": 127.51, "cells": 4 });
    let reply = call(
        &server,
        "POST",
        "/api/ops/v1/terrain/grid",
        Some(&cookie),
        &grid.to_string(),
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    let body = json(&reply);
    assert_eq!(
        (body["cols"].clone(), body["rows"].clone()),
        (json!(4), json!(4))
    );
    assert_eq!(body["elevations"].as_array().unwrap().len(), 16);

    let too_wide = json!({ "south": 37.0, "west": 127.0, "north": 37.5, "east": 127.1 });
    let reply = call(
        &server,
        "POST",
        "/api/ops/v1/terrain/grid",
        Some(&cookie),
        &too_wide.to_string(),
    );
    assert_eq!(reply.status, 400);
    assert_eq!(json(&reply)["code"], "terrain_invalid_request");
    assert_eq!(
        call(
            &server,
            "POST",
            "/api/ops/v1/terrain/elevations",
            None,
            &points.to_string()
        )
        .status,
        401
    );
}
