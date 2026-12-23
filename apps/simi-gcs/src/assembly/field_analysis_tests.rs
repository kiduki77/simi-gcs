//! G6-20 F21 (frozen): a field request reaches G4-34 intake as `field`, and nothing becomes a
//! mission or an upload without an operator's approval.

use std::sync::Arc;

use ops_api::{AglLimit, AltitudeLimit, LimitUnreadable};
use ops_mission::buildings::{BuildingData, KeptVworld, PackageBuildings, Reading};
use ops_mission::reshoot::{Geoid, ReshootInputs, reshoots};
use ops_mission::terrain::{Download, Glo30Remote, Terrain, TerrainConfig};
use ops_mission::vworld::client::ApiKey;
use ops_mission::vworld::store::SpatialStore;
use ops_mission::vworld::{Bbox, SpatialHost};
use ops_mission::{Library, PlanFences};
use ops_records::field_analysis::{ReshootSink, SinkAnswer};
use serde_json::{Value, json};
use simi_http::BoxFuture;
use simi_store::{Store, StoreError};

use super::FieldReshootSink;

struct Offline;

impl Glo30Remote for Offline {
    fn enabled(&self) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }

    fn download<'a>(
        &'a self,
        _: &'a str,
        _: &'a std::path::Path,
    ) -> BoxFuture<'a, Result<Download, String>> {
        Box::pin(async { Err("offline".to_owned()) })
    }
}

struct NoBuildings;

impl BuildingData for NoBuildings {
    fn package_buildings(&self) -> Reading<'_, Vec<PackageBuildings>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn vworld_buildings(&self, _: Bbox) -> Reading<'_, KeptVworld> {
        Box::pin(async {
            Ok(KeptVworld {
                features: Vec::new(),
                covered: true,
                truncated: false,
            })
        })
    }
}

struct NoKey;

impl SpatialHost for NoKey {
    fn key(&self) -> BoxFuture<'_, Option<ApiKey>> {
        Box::pin(async { None })
    }

    fn max_age_days(&self) -> BoxFuture<'_, u32> {
        Box::pin(async { 30 })
    }
}

/// The fence registry not loaded yet: a request stays `received` (G4-34 I3).
struct FencesNotLoaded;

impl ops_mission::http::FenceSource for FencesNotLoaded {
    fn plan_fences(&self) -> PlanFences {
        PlanFences::NotLoaded
    }
}

struct Unreadable;

impl AltitudeLimit for Unreadable {
    fn max_agl(&self) -> BoxFuture<'_, Result<AglLimit, LimitUnreadable>> {
        Box::pin(async { Err(LimitUnreadable) })
    }
}

struct SeaLevel;

impl Geoid for SeaLevel {
    fn undulation_m(&self, _: f64, _: f64) -> Option<f64> {
        Some(25.0)
    }
}

/// A request as the field analyser files it: two places near Seoul, seen once each.
fn field_request() -> Value {
    let target = |id: &str, lat: f64| {
        let lon = 127.0;
        let d = 0.0001;
        json!({
            "id": id,
            "region": [
                { "lat": lat - d, "lon": lon - d }, { "lat": lat - d, "lon": lon + d },
                { "lat": lat + d, "lon": lon + d }, { "lat": lat + d, "lon": lon - d },
            ],
            "centroid": { "lat": lat, "lon": lon, "h_ellipsoid_m": 55.0 },
            "reason": { "kind": "few_views", "have": 1 },
            "confidence": 0.7,
            "min_new_views": 3,
            "stereo_angle_deg": [8.0, 60.0],
            "views": [{
                "position": { "lat": lat, "lon": lon, "h_ellipsoid_m": 105.0 },
                "look": { "heading_deg": 0.0, "pitch_deg": -45.0 },
                "gsd_m_per_px": 0.01,
            }],
            "strips": [],
        })
    };
    json!({
        "id": "6a1f0c3e-58d2-8b4a-9c7e-0123456789ab",
        "world": null,
        "capture": "field-0123456789abcdef",
        "round": 1,
        "created_at": 1_766_390_400_000_i64,
        "source": {
            "kind": "gcs_field",
            "gcs": "gcs-field-1",
            "sorties": ["dx-0123456789ABCDEF/3-20261208T101500Z"],
        },
        "analysis": ["geometry", "preview_sfm"],
        "budget": {
            "max_images": 200, "max_path_m": 3000.0, "max_time_s": 600.0,
            "alt_agl_m": [20.0, 120.0],
        },
        "basis": {
            "camera": {
                "label": "test__mapper", "sensor_width_mm": 13.2, "sensor_height_mm": 8.8,
                "focal_length_mm": 8.8, "image_width_px": 5472, "image_height_px": 3648,
            },
            "exposure": { "shutter_max_s": 0.002, "iso_max": 800 },
            "targets": {
                "gsd_m_per_px": 0.02, "front_overlap": 0.8, "side_overlap": 0.6,
                "min_views": 3, "stereo_angle_deg": [8.0, 60.0],
            },
        },
        "targets": [target("t1", 37.5), target("t2", 37.501)],
    })
}

async fn count(store: &Store, sql: &'static str) -> i64 {
    store
        .read(move |conn| Ok::<_, StoreError>(conn.query_row(sql, [], |row| row.get(0))?))
        .await
        .unwrap()
}

#[tokio::test]
async fn field_request_waits_for_operator_approval() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, ops_mission::MIGRATIONS])
        .await
        .unwrap();
    let inputs = ReshootInputs {
        terrain: Terrain::new(
            TerrainConfig::glo30(dir.path().join("terrain")),
            Arc::new(Offline),
        ),
        buildings: Arc::new(NoBuildings),
        spatial: SpatialStore::new(store.clone()),
        spatial_host: Arc::new(NoKey),
        fences: Arc::new(FencesNotLoaded),
        limit: Arc::new(Unreadable),
        geoid: Arc::new(SeaLevel),
    };
    let (intake, _decisions) = reshoots(store.clone(), inputs, Library::new(store.clone()));
    let sink = FieldReshootSink::new(intake);

    let request = serde_json::from_value(field_request()).expect("a well formed request");
    let answer = sink.submit(request).await;
    assert!(
        matches!(answer, SinkAnswer::Received | SinkAnswer::Planned),
        "{answer:?}"
    );
    let again = sink
        .submit(serde_json::from_value(field_request()).unwrap())
        .await;
    assert_eq!(again, answer, "the same request is the same request");

    let rows: Vec<(String, String)> = store
        .read(|conn| {
            let mut statement = conn.prepare("SELECT source, status FROM reshoot_requests")?;
            let rows = statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok::<_, StoreError>(rows)
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, "field", "taken in as the field analyser's");
    assert!(
        rows[0].1 == "received" || rows[0].1 == "planned",
        "{rows:?}"
    );
    assert_eq!(
        count(&store, "SELECT COUNT(*) FROM missions").await,
        0,
        "no mission before an approval"
    );
    assert_eq!(
        count(&store, "SELECT COUNT(*) FROM reshoot_approvals").await,
        0,
        "no approval"
    );
}
