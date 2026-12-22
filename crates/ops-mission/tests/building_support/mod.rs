//! Building data for world capture tests: a fake of the kept world package and V-World building
//! layers, and outlines laid out in metres east and north of one point.

#![allow(dead_code)]

use std::sync::{Arc, Mutex};

use ops_api::link::BoxFuture;
use ops_api::{AglLimit, AltitudeLimit, LimitUnreadable};
use ops_mission::buildings::{
    BuildingData, BuildingFeature, KeptVworld, PackageBuildings, Reading,
};
use ops_mission::plan::PlanPoint;
use ops_mission::survey::world_capture::CaptureWorld;
use ops_mission::terrain::Terrain;
use ops_mission::vworld::Bbox;
use serde_json::{Value, json};
use simi_geo::{LonLat, Utmk, ValidPolygon, from_utmk, to_utmk};

/// The south-west corner of the test buildings, north-east of the upload rig's home.
pub const ORIGIN: PlanPoint = PlanPoint {
    lat_deg: 37.501,
    lon_deg: 127.442,
};
pub const FETCHED_AT: i64 = 1_760_000_000_000;

/// The point `east_m` east and `north_m` north of [`ORIGIN`] on UTM-K.
pub fn at(east_m: f64, north_m: f64) -> PlanPoint {
    let origin = utmk(ORIGIN);
    let p = from_utmk(Utmk {
        x: origin.x + east_m,
        y: origin.y + north_m,
    });
    PlanPoint {
        lat_deg: p.lat,
        lon_deg: p.lon,
    }
}

pub fn utmk(p: PlanPoint) -> Utmk {
    to_utmk(LonLat {
        lon: p.lon_deg,
        lat: p.lat_deg,
    })
}

/// The rectangle from `(west, south)` to `(east, north)`, metres from [`ORIGIN`].
pub fn rect(west: f64, south: f64, east: f64, north: f64) -> Vec<PlanPoint> {
    vec![
        at(west, south),
        at(east, south),
        at(east, north),
        at(west, north),
    ]
}

/// A GeoJSON polygon of the outline, closed.
pub fn geometry(outline: &[PlanPoint]) -> Value {
    let mut ring: Vec<Value> = outline
        .iter()
        .map(|p| json!([p.lon_deg, p.lat_deg]))
        .collect();
    ring.push(ring[0].clone());
    json!({ "type": "Polygon", "coordinates": [ring] })
}

pub fn feature(outline: &[PlanPoint], properties: Value) -> BuildingFeature {
    BuildingFeature {
        geometry: geometry(outline),
        properties,
    }
}

#[derive(Default)]
struct Held {
    packages: Vec<PackageBuildings>,
    vworld: KeptVworld,
}

/// Building data that answers what the test put in it.
#[derive(Clone, Default)]
pub struct FakeBuildings(Arc<Mutex<Held>>);

impl FakeBuildings {
    /// No package, and V-World regions that cover everything with no building.
    pub fn none_around() -> FakeBuildings {
        let fake = FakeBuildings::default();
        fake.0.lock().unwrap().vworld.covered = true;
        fake
    }

    /// Nothing kept: no package and no V-World region.
    pub fn unknown() -> FakeBuildings {
        FakeBuildings::default()
    }

    /// A package whose extent reaches a kilometre around [`ORIGIN`].
    pub fn package(&self, id: &str, features: Vec<BuildingFeature>) -> &Self {
        self.package_within(id, &rect(-1000.0, -1000.0, 1000.0, 1000.0), features)
    }

    pub fn package_within(
        &self,
        id: &str,
        extent: &[PlanPoint],
        features: Vec<BuildingFeature>,
    ) -> &Self {
        let extent = ValidPolygon::from_ring(
            extent
                .iter()
                .map(|p| LonLat {
                    lon: p.lon_deg,
                    lat: p.lat_deg,
                })
                .collect(),
        )
        .expect("an extent");
        self.0.lock().unwrap().packages.push(PackageBuildings {
            id: id.to_owned(),
            extent,
            features,
        });
        self
    }

    pub fn vworld(&self, layer: &str, feature_id: &str, feature: BuildingFeature) -> &Self {
        self.0.lock().unwrap().vworld.features.push((
            layer.to_owned(),
            feature_id.to_owned(),
            FETCHED_AT,
            feature,
        ));
        self
    }

    pub fn covered(&self, covered: bool) -> &Self {
        self.0.lock().unwrap().vworld.covered = covered;
        self
    }

    /// The world with the default altitude limit, 150 m.
    pub fn world(&self, terrain: &Terrain) -> CaptureWorld {
        self.world_limited(terrain, Some(150))
    }

    /// The world with the altitude limit `limit_m`, or one that cannot be read.
    pub fn world_limited(&self, terrain: &Terrain, limit_m: Option<u32>) -> CaptureWorld {
        CaptureWorld {
            terrain: terrain.clone(),
            buildings: Arc::new(self.clone()),
            limit: Arc::new(Limit(limit_m.and_then(AglLimit::new))),
        }
    }
}

struct Limit(Option<AglLimit>);

impl AltitudeLimit for Limit {
    fn max_agl(&self) -> BoxFuture<'_, Result<AglLimit, LimitUnreadable>> {
        let limit = self.0.ok_or(LimitUnreadable);
        Box::pin(async move { limit })
    }
}

impl BuildingData for FakeBuildings {
    fn package_buildings(&self) -> Reading<'_, Vec<PackageBuildings>> {
        let packages = self.0.lock().unwrap().packages.clone();
        Box::pin(async move { Ok(packages) })
    }

    fn vworld_buildings(&self, _: Bbox) -> Reading<'_, KeptVworld> {
        let kept = self.0.lock().unwrap().vworld.clone();
        Box::pin(async move { Ok(kept) })
    }
}
