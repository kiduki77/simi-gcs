use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};
use simi_geo::LonLat;
use simi_http::BoxFuture;
use world_api::{BlobSink, Sha256};

use super::*;
use crate::terrain::{
    Download, Elevation, Glo30Remote, TerrainConfig, TerrainSource, UnknownElevation,
};

const MINIMAL: &[u8] = include_bytes!("../../../world-api/tests/fixtures/minimal.simiworld");

/// Inside the fixture DTM, a quarter of the way into its second column: 50 m + 1.5 m.
const ON_DTM: LonLat = LonLat {
    lon: 127.0015,
    lat: 37.498,
};
const OFF_DTM: LonLat = LonLat {
    lon: 127.1,
    lat: 37.498,
};

struct Offline;

impl Glo30Remote for Offline {
    fn enabled(&self) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }

    fn download<'a>(&'a self, _: &'a str, _: &'a Path) -> BoxFuture<'a, Result<Download, String>> {
        Box::pin(async { Err("offline".to_owned()) })
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    var: PathBuf,
    store: Store,
    terrain: Terrain,
    packages: WorldPackages,
}

impl Fixture {
    async fn new() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store.migrate(&[crate::MIGRATIONS]).await.unwrap();
        let terrain = Terrain::new(
            TerrainConfig::glo30(dir.path().join("glo30")),
            Arc::new(Offline),
        );
        let var = dir.path().join("world-packages");
        let packages = open(&store, &var, &terrain).await;
        Fixture {
            _dir: dir,
            var,
            store,
            terrain,
            packages,
        }
    }

    async fn import(&self, archive: &[u8]) -> Result<(WorldPackageView, bool), WorldImportError> {
        let upload = self.packages.incoming_path();
        std::fs::write(&upload, archive).unwrap();
        let imported = self.packages.import(&upload, "admin".into()).await;
        std::fs::remove_file(&upload).unwrap();
        imported
    }

    async fn height(&self, p: LonLat) -> Elevation {
        self.terrain.elevations(&[p]).await.unwrap()[0]
    }

    /// Names in `var/world-packages`.
    fn on_disk(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.var)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

async fn open(store: &Store, var: &Path, terrain: &Terrain) -> WorldPackages {
    WorldPackages::open(
        store.clone(),
        WorldPackagesConfig {
            dir: var.to_owned(),
            max_upload_bytes: DEFAULT_MAX_UPLOAD_BYTES,
        },
        terrain.clone(),
    )
    .await
    .unwrap()
}

#[derive(Default)]
struct Collect(Vec<Vec<u8>>);

impl BlobSink for Collect {
    fn put(&mut self, _: &Sha256, blob: &mut dyn Read) -> io::Result<()> {
        let mut bytes = Vec::new();
        blob.read_to_end(&mut bytes)?;
        self.0.push(bytes);
        Ok(())
    }
}

/// The fixture's manifest as JSON and its blobs.
fn minimal_parts() -> (Value, Vec<Vec<u8>>) {
    let mut blobs = Collect::default();
    let package = world_api::verify(Cursor::new(MINIMAL), &mut blobs).unwrap();
    (
        serde_json::from_slice(&package.manifest_json).unwrap(),
        blobs.0,
    )
}

fn archive(manifest: &Value, blobs: &[Vec<u8>]) -> Vec<u8> {
    let blobs: Vec<&[u8]> = blobs.iter().map(Vec::as_slice).collect();
    world_api::write(Vec::new(), &serde_json::to_vec(manifest).unwrap(), &blobs).unwrap()
}

fn assert_glo30_answers(height: Elevation) {
    assert_eq!(
        height,
        Elevation::Unknown {
            reason: UnknownElevation::FallbackOff
        }
    );
}

#[tokio::test]
async fn imported_terrain_comes_before_glo30() {
    let fixture = Fixture::new().await;
    assert_glo30_answers(fixture.height(ON_DTM).await);
    let (view, created) = fixture.import(MINIMAL).await.unwrap();
    assert!(created);
    assert_eq!(
        view.id,
        "64a210cbc339e266ba46b88734066da45d60b30b84ba384b062245cbe570eed5"
    );
    let Elevation::Known { amsl_m, source } = fixture.height(ON_DTM).await else {
        panic!("the package covers this point");
    };
    assert!((amsl_m - 51.5).abs() < 1e-9, "{amsl_m}");
    assert_eq!(source, TerrainSource::WorldPackageDtm);
    assert_glo30_answers(fixture.height(OFF_DTM).await);

    let profile = fixture
        .terrain
        .path(
            &[
                ON_DTM,
                LonLat {
                    lon: 127.0035,
                    lat: 37.4965,
                },
            ],
            50.0,
        )
        .await
        .unwrap();
    assert_eq!(
        profile.legs[0].ceiling,
        Elevation::Known {
            amsl_m: 54.0,
            source: TerrainSource::WorldPackageDtm
        }
    );
}

#[tokio::test]
async fn kept_packages_survive_a_restart_and_reimport_changes_nothing() {
    let fixture = Fixture::new().await;
    fixture.import(MINIMAL).await.unwrap();
    let (again, created) = fixture.import(MINIMAL).await.unwrap();
    assert!(!created);
    assert_eq!(fixture.packages.list().await.unwrap().packages, [again]);

    let terrain = Terrain::new(
        TerrainConfig::glo30(fixture.var.join("unused")),
        Arc::new(Offline),
    );
    open(&fixture.store, &fixture.var, &terrain).await;
    assert!(matches!(
        terrain.elevations(&[ON_DTM]).await.unwrap()[0],
        Elevation::Known { .. }
    ));
}

#[tokio::test]
async fn world_package_rejects_bad_checksum() {
    let fixture = Fixture::new().await;
    let (mut manifest, blobs) = minimal_parts();
    manifest["artifacts"][1]["sha256"] = json!(Sha256::of(b"other roads").to_string());
    manifest["artifacts"][1]["storage"]["path"] = json!(Sha256::of(b"other roads").blob_path());
    let mut damaged = archive(&manifest, &blobs);
    // Put the honest roads under the name the manifest now expects.
    let honest = Sha256::of(&blobs[1]).to_string();
    let wanted = Sha256::of(b"other roads").to_string();
    let at = damaged
        .windows(honest.len())
        .position(|window| window == honest.as_bytes())
        .unwrap();
    damaged[at..at + wanted.len()].copy_from_slice(wanted.as_bytes());
    fix_header_checksum(&mut damaged, at);
    assert_eq!(
        fixture.import(&damaged).await,
        Err(WorldImportError::ChecksumMismatch {
            artifact_id: "roads".into()
        })
    );
}

/// Rewrites the checksum of the tar header holding byte `at`.
fn fix_header_checksum(archive: &mut [u8], at: usize) {
    let start = at - at % 512;
    let header = &mut archive[start..start + 512];
    header[148..156].fill(b' ');
    let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
}

#[tokio::test]
async fn world_package_all_or_nothing() {
    let fixture = Fixture::new().await;
    let (manifest, blobs) = minimal_parts();
    // The DTM verifies and is written to staging before the roads blob turns out the wrong size.
    let mut wrong_size = manifest.clone();
    wrong_size["artifacts"][1]["size"] = json!(blobs[1].len() + 1);
    let truncated = archive(&wrong_size, &blobs);
    let refused = fixture.import(&truncated).await.unwrap_err();
    assert_eq!(
        refused,
        WorldImportError::Invalid {
            reason: "size_mismatch",
            artifact_id: Some("roads".into())
        }
    );

    let mut geoid = manifest.clone();
    geoid["artifacts"][0]["crs"]["vertical"] = json!("kn_geoid18");
    fixture.import(&archive(&geoid, &blobs)).await.unwrap_err();

    assert_eq!(fixture.on_disk(), Vec::<String>::new());
    assert!(fixture.packages.list().await.unwrap().packages.is_empty());
    assert_glo30_answers(fixture.height(ON_DTM).await);
}

#[tokio::test]
async fn unknown_artifact_kind_ignored() {
    let fixture = Fixture::new().await;
    let (mut manifest, mut blobs) = minimal_parts();
    let points = b"a point cloud this GCS cannot read".to_vec();
    manifest["artifacts"].as_array_mut().unwrap().push(json!({
        "id": "lidar",
        "kind": { "type": "point_cloud", "density_per_m2": 40 },
        "schema": 1,
        "sha256": Sha256::of(&points).to_string(),
        "size": points.len(),
        "storage": { "type": "embedded", "path": Sha256::of(&points).blob_path() }
    }));
    manifest["artifacts"][0]["schema"] = json!(2);
    blobs.push(points);
    let (view, _) = fixture.import(&archive(&manifest, &blobs)).await.unwrap();
    assert_eq!(view.ignored, ["dtm", "lidar"]);
    assert_eq!(
        view.embedded
            .iter()
            .map(|a| a.id.as_str())
            .collect::<Vec<_>>(),
        ["roads"]
    );
    // A DTM in a payload schema this GCS does not read is never read.
    assert_glo30_answers(fixture.height(ON_DTM).await);
}

#[tokio::test]
async fn external_artifact_hash_recorded() {
    let fixture = Fixture::new().await;
    fixture.import(MINIMAL).await.unwrap();
    let list = fixture.packages.list().await.unwrap();
    let external = &list.packages[0].external;
    assert_eq!(external.len(), 1);
    assert_eq!(external[0].id, "splat");
    assert_eq!(external[0].kind, "gaussian");
    assert_eq!(external[0].sha256, Sha256::of(b"not in this package"));
    assert_eq!(external[0].size, 19);
}

#[tokio::test]
async fn gcs_terrain_must_be_egm2008() {
    let fixture = Fixture::new().await;
    let (manifest, blobs) = minimal_parts();
    for datum in ["ellipsoid", "kn_geoid18"] {
        let mut other = manifest.clone();
        other["artifacts"][0]["crs"]["vertical"] = json!(datum);
        assert_eq!(
            fixture.import(&archive(&other, &blobs)).await,
            Err(WorldImportError::TerrainDatumUnsupported {
                artifact_id: "dtm".into(),
                datum: Some(serde_json::from_value(json!(datum)).unwrap()),
            })
        );
    }
    let mut projected = manifest.clone();
    projected["artifacts"][0]["crs"]["horizontal"] = json!({ "epsg": 5186 });
    assert_eq!(
        fixture.import(&archive(&projected, &blobs)).await,
        Err(WorldImportError::TerrainCrsUnsupported {
            artifact_id: "dtm".into()
        })
    );
    // An external terrain layer is never read, so its datum refuses nothing.
    let mut external = manifest.clone();
    external["artifacts"][0]["storage"] = json!({ "type": "external" });
    external["artifacts"][0]["crs"]["vertical"] = json!("ellipsoid");
    fixture
        .import(&archive(&external, &blobs[1..]))
        .await
        .unwrap();
}

#[tokio::test]
async fn terrain_that_is_not_a_geotiff_refused() {
    let fixture = Fixture::new().await;
    let (mut manifest, mut blobs) = minimal_parts();
    blobs[0] = b"not a tiff".to_vec();
    manifest["artifacts"][0]["sha256"] = json!(Sha256::of(&blobs[0]).to_string());
    manifest["artifacts"][0]["size"] = json!(blobs[0].len());
    manifest["artifacts"][0]["storage"]["path"] = json!(Sha256::of(&blobs[0]).blob_path());
    assert_eq!(
        fixture.import(&archive(&manifest, &blobs)).await,
        Err(WorldImportError::TerrainUnreadable {
            artifact_id: "dtm".into()
        })
    );
    assert_eq!(fixture.on_disk(), Vec::<String>::new());
}

#[tokio::test]
async fn only_gcs_profile_imported() {
    let fixture = Fixture::new().await;
    let (mut manifest, blobs) = minimal_parts();
    manifest["profile"] = json!({ "type": "full" });
    assert_eq!(
        fixture.import(&archive(&manifest, &blobs)).await,
        Err(WorldImportError::ProfileUnsupported { profile: "full" })
    );
}

#[tokio::test]
async fn license_info_never_rejects() {
    let fixture = Fixture::new().await;
    let (mut manifest, blobs) = minimal_parts();
    manifest["licenses"] = json!([
        { "code": "", "source_url": "", "checked_at": "never" },
        { "code": "LicenseRef-research-only", "weights": "non-commercial",
          "source_url": "-", "checked_at": "2026-12-09" }
    ]);
    let (view, created) = fixture.import(&archive(&manifest, &blobs)).await.unwrap();
    assert!(created);
    assert_eq!(view.licenses.len(), 2);
}

#[tokio::test]
async fn deleting_a_package_returns_its_area_to_glo30() {
    let fixture = Fixture::new().await;
    let (view, _) = fixture.import(MINIMAL).await.unwrap();
    fixture.packages.delete(&view.id).await.unwrap();
    assert_glo30_answers(fixture.height(ON_DTM).await);
    assert_eq!(
        fixture.packages.delete(&view.id).await,
        Err(WorldImportError::UnknownPackage)
    );
    assert!(fixture.packages.list().await.unwrap().packages.is_empty());
}

#[tokio::test]
async fn leftovers_of_an_interrupted_import_are_removed_on_open() {
    let fixture = Fixture::new().await;
    let orphan = "0".repeat(64);
    std::fs::create_dir_all(fixture.var.join(&orphan)).unwrap();
    std::fs::create_dir_all(fixture.var.join(".staging-1")).unwrap();
    std::fs::write(fixture.var.join(".incoming-1"), b"half an upload").unwrap();
    open(&fixture.store, &fixture.var, &fixture.terrain).await;
    assert_eq!(fixture.on_disk(), Vec::<String>::new());
}

#[tokio::test]
async fn roads_listed_for_road_avoidance() {
    let fixture = Fixture::new().await;
    let (view, _) = fixture.import(MINIMAL).await.unwrap();
    let roads = fixture
        .packages
        .layer_files(&ArtifactKind::Roads)
        .await
        .unwrap();
    assert_eq!(roads.len(), 1);
    assert_eq!(roads[0].package, view.id);
    let text = std::fs::read_to_string(&roads[0].path).unwrap();
    assert!(text.contains("\"LineString\""));
}

/// A 5 by 5 GeoTIFF on the fixture DTM's posts: 0.001 degrees apart, the north-west one at 37.5N
/// 127E. `rows[0]` is the north row.
fn dtm(rows: [[f32; 5]; 5], nodata: Option<&str>) -> Vec<u8> {
    use tiff::encoder::{TiffEncoder, colortype};
    use tiff::tags::Tag;
    let values: Vec<f32> = rows.into_iter().flatten().collect();
    let mut bytes = Cursor::new(Vec::new());
    let mut encoder = TiffEncoder::new(&mut bytes).unwrap();
    let mut image = encoder.new_image::<colortype::Gray32Float>(5, 5).unwrap();
    let tags = image.encoder();
    tags.write_tag(Tag::ModelPixelScaleTag, &[0.001, 0.001, 0.0][..])
        .unwrap();
    tags.write_tag(
        Tag::ModelTiepointTag,
        &[0.0, 0.0, 0.0, 127.0, 37.5, 0.0][..],
    )
    .unwrap();
    // Geographic, PixelIsPoint, EPSG:4326.
    let keys: [u16; 16] = [1, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 2, 2048, 0, 1, 4326];
    tags.write_tag(Tag::GeoKeyDirectoryTag, &keys[..]).unwrap();
    if let Some(nodata) = nodata {
        tags.write_tag(Tag::GdalNodata, nodata).unwrap();
    }
    image.write_data(&values).unwrap();
    bytes.into_inner()
}

/// The fixture's heights, 50 m rising 1 m a column east.
fn slope() -> [[f32; 5]; 5] {
    [[50.0, 51.0, 52.0, 53.0, 54.0]; 5]
}

/// The fixture with its DTM replaced by `dtm`.
fn with_dtm(dtm: Vec<u8>) -> (Value, Vec<Vec<u8>>) {
    let (mut manifest, mut blobs) = minimal_parts();
    let sha256 = Sha256::of(&dtm);
    manifest["artifacts"][0]["sha256"] = json!(sha256.to_string());
    manifest["artifacts"][0]["size"] = json!(dtm.len());
    manifest["artifacts"][0]["storage"]["path"] = json!(sha256.blob_path());
    blobs[0] = dtm;
    (manifest, blobs)
}

fn assert_package_height(height: Elevation, expected: f64) {
    let Elevation::Known { amsl_m, source } = height else {
        panic!("the package covers this point: {height:?}");
    };
    assert!((amsl_m - expected).abs() < 1e-6, "{amsl_m}");
    assert_eq!(source, TerrainSource::WorldPackageDtm);
}

#[tokio::test]
async fn terrain_without_nodata_refused() {
    let fixture = Fixture::new().await;
    let (manifest, blobs) = with_dtm(dtm(slope(), None));
    assert_eq!(
        fixture.import(&archive(&manifest, &blobs)).await,
        Err(WorldImportError::TerrainNodataMissing {
            artifact_id: "dtm".into()
        })
    );
    assert_eq!(fixture.on_disk(), Vec::<String>::new());
    // A float raster may say its voids are NaN.
    let (manifest, blobs) = with_dtm(dtm(slope(), Some("nan")));
    fixture.import(&archive(&manifest, &blobs)).await.unwrap();
}

#[tokio::test]
async fn fill_outside_extent_falls_back() {
    let fixture = Fixture::new().await;
    // A rectangular raster over a site that ends at 127.0025E, the east columns filled with 0
    // and no nodata value of 0.
    let mut heights = slope();
    for row in &mut heights {
        row[3] = 0.0;
        row[4] = 0.0;
    }
    let (mut manifest, blobs) = with_dtm(dtm(heights, Some("-32768")));
    manifest["extent"] = json!([
        { "lat": 37.496, "lon": 127.0 },
        { "lat": 37.496, "lon": 127.0025 },
        { "lat": 37.5, "lon": 127.0025 },
        { "lat": 37.5, "lon": 127.0 }
    ]);
    fixture.import(&archive(&manifest, &blobs)).await.unwrap();
    assert_package_height(fixture.height(ON_DTM).await, 51.5);
    let east = LonLat {
        lon: 127.0035,
        lat: 37.498,
    };
    assert_glo30_answers(fixture.height(east).await);
    let profile = fixture.terrain.path(&[ON_DTM, east], 50.0).await.unwrap();
    assert_glo30_answers(profile.legs[0].ceiling);
}

#[tokio::test]
async fn implausible_height_is_void() {
    let fixture = Fixture::new().await;
    let mut heights = slope();
    heights[2][1] = -9999.0;
    heights[0][4] = 12_000.0;
    let (manifest, blobs) = with_dtm(dtm(heights, Some("-32768")));
    fixture.import(&archive(&manifest, &blobs)).await.unwrap();
    assert_glo30_answers(fixture.height(ON_DTM).await);
    assert_glo30_answers(
        fixture
            .height(LonLat {
                lon: 127.004,
                lat: 37.5,
            })
            .await,
    );
    assert_package_height(
        fixture
            .height(LonLat {
                lon: 127.003,
                lat: 37.497,
            })
            .await,
        53.0,
    );
}

#[tokio::test]
async fn extent_must_be_a_polygon_on_the_map() {
    let fixture = Fixture::new().await;
    let (mut manifest, blobs) = minimal_parts();
    manifest["extent"] = json!([
        { "lat": 37.496, "lon": 127.0 },
        { "lat": 37.5, "lon": 127.004 },
        { "lat": 37.496, "lon": 127.004 },
        { "lat": 37.5, "lon": 127.0 }
    ]);
    assert_eq!(
        fixture.import(&archive(&manifest, &blobs)).await,
        Err(WorldImportError::Invalid {
            reason: "extent_invalid",
            artifact_id: None
        })
    );
}

#[tokio::test]
async fn a_point_off_the_map_is_never_a_package_height() {
    let fixture = Fixture::new().await;
    fixture.import(MINIMAL).await.unwrap();
    for p in [
        LonLat {
            lon: f64::NAN,
            lat: f64::NAN,
        },
        LonLat {
            lon: 127.0015 + 360.0,
            lat: 37.498,
        },
    ] {
        assert!(
            !matches!(fixture.height(p).await, Elevation::Known { .. }),
            "{p:?}"
        );
    }
}
