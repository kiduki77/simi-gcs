use std::io::Cursor;
use std::path::PathBuf;

use serde_json::{Value, json};
use tiff::encoder::{TiffEncoder, colortype};
use tiff::tags::Tag;
use world_api::{
    ArtifactKind, Discard, ManifestError, PackageError, PackageProfile, Sha256, Storage,
    VerticalDatum, read_manifest, verify, write,
};

/// The package id of `tests/fixtures/minimal.simiworld`. Studio's writer must reproduce it.
const MINIMAL_ID: &str = "64a210cbc339e266ba46b88734066da45d60b30b84ba384b062245cbe570eed5";

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/minimal.simiworld")
}

/// 5 by 5 posts 0.001 degrees apart, the north-west one at 37.5N 127E, heights over EGM2008
/// rising 1 m every 0.001 degrees east from 50 m.
fn dtm_geotiff() -> Vec<u8> {
    let step = 0.001;
    let mut values = Vec::new();
    for _row in 0..5 {
        for col in 0..5u8 {
            values.push(50.0f32 + f32::from(col));
        }
    }
    let mut bytes = Cursor::new(Vec::new());
    let mut encoder = TiffEncoder::new(&mut bytes).unwrap();
    let mut image = encoder.new_image::<colortype::Gray32Float>(5, 5).unwrap();
    let tags = image.encoder();
    tags.write_tag(Tag::ModelPixelScaleTag, &[step, step, 0.0][..])
        .unwrap();
    tags.write_tag(
        Tag::ModelTiepointTag,
        &[0.0, 0.0, 0.0, 127.0, 37.5, 0.0][..],
    )
    .unwrap();
    // Geographic, PixelIsPoint, EPSG:4326.
    let keys: [u16; 16] = [1, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 2, 2048, 0, 1, 4326];
    tags.write_tag(Tag::GeoKeyDirectoryTag, &keys[..]).unwrap();
    tags.write_tag(Tag::GdalNodata, "-32768").unwrap();
    image.write_data(&values).unwrap();
    bytes.into_inner()
}

const ROADS: &[u8] = br#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"name":"site road"},"geometry":{"type":"LineString","coordinates":[[127.0005,37.4995],[127.0035,37.4965]]}}]}"#;

fn license() -> Value {
    json!({
        "code": "LicenseRef-simi-internal",
        "source_url": "https://example.invalid/simi/world-engine",
        "checked_at": "2026-12-09"
    })
}

fn embedded(id: &str, kind: &str, bytes: &[u8]) -> Value {
    let sha256 = Sha256::of(bytes);
    json!({
        "id": id,
        "kind": { "type": kind },
        "schema": 1,
        "sha256": sha256.to_string(),
        "size": bytes.len(),
        "storage": { "type": "embedded", "path": sha256.blob_path() },
        "crs": wgs84("egm2008"),
        "produced_by": {
            "step": "export_gcs",
            "engine": { "id": "simi-world", "version": "0.1.0", "license": license() },
            "mode": "standard"
        },
        "depends_on": []
    })
}

fn wgs84(vertical: &str) -> Value {
    json!({ "horizontal": { "epsg": 4326 }, "vertical": vertical })
}

/// The manifest of the minimal package: a DTM, roads, and an external Gaussian layer.
fn minimal_manifest() -> Value {
    let dtm = dtm_geotiff();
    json!({
        "format": "simi-world",
        "version": 1,
        "world": { "world_id": "fixture-site", "version": 1 },
        "profile": { "type": "gcs" },
        "frame": {
            "origin": { "lat": 37.498, "lon": 127.002, "h_ellipsoid_m": 73.25 },
            "axes": "enu",
            "unit": "metre"
        },
        "extent": [
            { "lat": 37.496, "lon": 127.0 },
            { "lat": 37.496, "lon": 127.004 },
            { "lat": 37.5, "lon": 127.004 },
            { "lat": 37.5, "lon": 127.0 }
        ],
        "artifacts": [
            embedded("dtm", "dtm", &dtm),
            embedded("roads", "roads", ROADS),
            {
                "id": "splat",
                "kind": { "type": "gaussian", "engine": "3dgrut" },
                "schema": 1,
                "sha256": Sha256::of(b"not in this package").to_string(),
                "size": 19,
                "storage": { "type": "external" },
                "crs": wgs84("ellipsoid"),
                "depends_on": ["dtm"]
            }
        ],
        "licenses": [license()]
    })
}

fn package(manifest: &Value, blobs: &[&[u8]]) -> Vec<u8> {
    let json = serde_json::to_vec_pretty(manifest).unwrap();
    write(Vec::new(), &json, blobs).unwrap()
}

fn minimal_package() -> Vec<u8> {
    package(&minimal_manifest(), &[&dtm_geotiff(), ROADS])
}

#[test]
fn fixture_is_current() {
    let built = minimal_package();
    if std::env::var_os("SIMI_REGENERATE_FIXTURES").is_some() {
        std::fs::write(fixture_path(), &built).unwrap();
    }
    let committed = std::fs::read(fixture_path()).unwrap();
    assert!(
        committed == built,
        "minimal.simiworld is stale; rerun with SIMI_REGENERATE_FIXTURES=1"
    );
}

#[test]
fn minimal_fixture_verifies() {
    let bytes = std::fs::read(fixture_path()).unwrap();
    let package = verify(Cursor::new(bytes), &mut Discard).unwrap();
    assert_eq!(package.id.to_string(), MINIMAL_ID);
    assert_eq!(package.manifest.profile, PackageProfile::Gcs);
    let kinds: Vec<_> = package.manifest.artifacts.iter().map(|a| &a.kind).collect();
    assert_eq!(
        kinds,
        [
            &ArtifactKind::Dtm,
            &ArtifactKind::Roads,
            &ArtifactKind::Gaussian {
                engine: "3dgrut".into()
            }
        ]
    );
    let dtm = &package.manifest.artifacts[0];
    assert_eq!(dtm.crs.unwrap().vertical, VerticalDatum::Egm2008);
    assert_eq!(package.manifest.artifacts[2].storage, Storage::External);
}

#[test]
fn id_is_over_content_not_layout() {
    let manifest = minimal_manifest();
    let compact = serde_json::to_vec(&manifest).unwrap();
    let pretty = serde_json::to_vec_pretty(&manifest).unwrap();
    assert_eq!(
        read_manifest(&compact).unwrap().0,
        read_manifest(&pretty).unwrap().0
    );
}

#[test]
fn world_package_rejects_bad_checksum() {
    let dtm = dtm_geotiff();
    let mut damaged = dtm.clone();
    let last = damaged.len() - 1;
    damaged[last] ^= 1;
    let json = serde_json::to_vec(&minimal_manifest()).unwrap();
    // `write` names a blob by its own hash, so put the damaged bytes under the honest name.
    let mut archive = write(Vec::new(), &json, &[&dtm, ROADS]).unwrap();
    let at = archive
        .windows(dtm.len())
        .position(|window| window == dtm.as_slice())
        .unwrap();
    archive[at..at + dtm.len()].copy_from_slice(&damaged);
    assert_eq!(
        verify(Cursor::new(archive), &mut Discard),
        Err(PackageError::ChecksumMismatch {
            artifact_id: "dtm".into()
        })
    );
}

#[test]
fn every_embedded_blob_must_be_there_once() {
    let manifest = minimal_manifest();
    assert_eq!(
        verify(
            Cursor::new(package(&manifest, &[&dtm_geotiff()])),
            &mut Discard
        ),
        Err(PackageError::MissingBlob {
            artifact_id: "roads".into()
        })
    );
    let stray = package(&manifest, &[&dtm_geotiff(), ROADS, b"stray"]);
    assert!(matches!(
        verify(Cursor::new(stray), &mut Discard),
        Err(PackageError::UnexpectedMember(path)) if path.starts_with("blobs/sha256/")
    ));
}

#[test]
fn manifest_comes_first() {
    let archive = write(Vec::new(), ROADS, &[]).unwrap();
    assert!(matches!(
        verify(Cursor::new(archive), &mut Discard),
        Err(PackageError::Manifest(ManifestError::NotWorldPackage))
    ));
    assert_eq!(
        verify(Cursor::new(b"not a tar".repeat(100)), &mut Discard),
        Err(PackageError::NotArchive)
    );
}

#[test]
fn embedded_path_is_the_blob_name() {
    let mut manifest = minimal_manifest();
    manifest["artifacts"][1]["storage"]["path"] = json!("../../roads.geojson");
    assert_eq!(
        read_manifest(&serde_json::to_vec(&manifest).unwrap()).unwrap_err(),
        ManifestError::BadBlobPath("roads".into())
    );
}

#[test]
fn other_versions_are_refused() {
    let mut manifest = minimal_manifest();
    manifest["version"] = json!(2);
    assert_eq!(
        read_manifest(&serde_json::to_vec(&manifest).unwrap()).unwrap_err(),
        ManifestError::UnsupportedVersion(2)
    );
}

#[test]
fn unknown_artifact_kind_ignored() {
    let mut manifest = minimal_manifest();
    manifest["artifacts"].as_array_mut().unwrap().push(json!({
        "id": "lidar",
        "kind": { "type": "point_cloud", "density_per_m2": 40 },
        "schema": 3,
        "sha256": Sha256::of(b"points").to_string(),
        "size": 6,
        "storage": { "type": "external" }
    }));
    let (_, read) = read_manifest(&serde_json::to_vec(&manifest).unwrap()).unwrap();
    assert_eq!(read.artifacts[3].kind, ArtifactKind::Unknown);
}

#[test]
fn license_info_never_rejects() {
    let mut manifest = minimal_manifest();
    manifest["licenses"] = json!([
        { "code": "", "source_url": "", "checked_at": "unknown" },
        { "code": "GPL-3.0-only", "weights": "research only, no commercial use",
          "source_url": "not a url", "checked_at": "2026-13-45", "note": "check before delivery" }
    ]);
    manifest["artifacts"][0]["produced_by"]["engine"]["license"] =
        json!({ "code": "proprietary", "source_url": "", "checked_at": "" });
    let (_, read) = read_manifest(&serde_json::to_vec(&manifest).unwrap()).unwrap();
    assert_eq!(read.licenses.len(), 2);
}
