//! A terrain world built from a height function, laid out as GLO-30 tiles, and plans flown over
//! it, for the return checks in `safety_premises.rs`.

#![allow(dead_code)]

use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ops_mission::plan::PlanPoint;
use ops_mission::terrain::{
    Download, Glo30Remote, RETRY_AFTER, Terrain, TerrainConfig, glo30_tile_name,
};
use ops_mission::terrain_follow::{FollowConfig, Followed, HomeSource, follow, home_ground};
use ops_mission::{MissionPlan, expand};
use serde_json::{Value, json};
use simi_geo::LonLat;
use simi_http::BoxFuture;
use simi_mavlink::Firmware;
use tempfile::TempDir;
use tiff::encoder::{TiffEncoder, colortype};
use tiff::tags::Tag;

/// A GLO-30-laid-out tile at `ppd` posts a degree.
fn tile_bytes(lat: i16, lon: i16, ppd: u32, height: &dyn Fn(LonLat) -> f32) -> Vec<u8> {
    let step = 1.0 / f64::from(ppd);
    let mut values = Vec::with_capacity((ppd * ppd) as usize);
    for row in 0..ppd {
        for col in 0..ppd {
            values.push(height(LonLat {
                lon: f64::from(lon) + f64::from(col) * step,
                lat: f64::from(lat) + 1.0 - f64::from(row) * step,
            }));
        }
    }
    let mut bytes = Cursor::new(Vec::new());
    let mut encoder = TiffEncoder::new(&mut bytes).unwrap();
    let mut image = encoder
        .new_image::<colortype::Gray32Float>(ppd, ppd)
        .unwrap();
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
    tags.write_tag(Tag::GdalNodata, "-32768").unwrap();
    image.rows_per_strip(3).unwrap();
    image.write_data(&values).unwrap();
    bytes.into_inner()
}

/// No online fallback: the tile on disk is all there is.
struct Offline;

impl Glo30Remote for Offline {
    fn enabled(&self) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }

    fn download<'a>(&'a self, _: &'a str, _: &'a Path) -> BoxFuture<'a, Result<Download, String>> {
        Box::pin(async { Err("offline".to_owned()) })
    }
}

pub struct World {
    pub terrain: Terrain,
    _dir: TempDir,
}

/// The tile N37 E127 at `ppd` posts a degree, its heights from `height`.
pub fn world(ppd: u32, height: impl Fn(LonLat) -> f32) -> World {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join(format!("{}.tif", glo30_tile_name(37, 127)));
    std::fs::write(path, tile_bytes(37, 127, ppd, &height)).unwrap();
    let terrain = Terrain::new(
        TerrainConfig {
            dir: dir.path().to_owned(),
            posts_per_degree: ppd,
            memory_budget_bytes: 64 << 20,
            online_wait: Duration::from_millis(300),
            retry_after: RETRY_AFTER,
        },
        Arc::new(Offline),
    );
    World { terrain, _dir: dir }
}

pub fn step(id: &str, item: Value) -> Value {
    let mut step = json!({ "id": id });
    step["item"] = item;
    step
}

/// A v1 plan of `head` steps, then `end` (`rtl` or `land`).
pub fn plan(head: &[Value], end: &str) -> MissionPlan {
    serde_json::from_value(json!({
        "version": 1, "name": "returns", "fences": [], "safety": {},
        "head": head, "lanes": [], "tail": [step("end", json!({ "kind": end }))],
    }))
    .expect("a v1 plan")
}

/// A vehicle home that reports `reported_amsl_m`.
pub fn vehicle_home(reported_amsl_m: f64) -> HomeSource {
    HomeSource::VehicleHome {
        at: ops_api::Stamp::now(),
        reported_amsl_m,
    }
}

/// The mission items of `head` and `end`, as the plan holds them.
pub fn items(head: &[Value], end: &str) -> Vec<ops_mission::plan::MissionItem> {
    head.iter()
        .map(|step| step["item"].clone())
        .chain([json!({ "kind": end })])
        .map(|item| serde_json::from_value(item).expect("a mission item"))
        .collect()
}

/// The path `plan` flies for `firmware` from `home`, which reports `home_amsl_m`, over the world.
pub async fn flown(
    world: &World,
    plan: &MissionPlan,
    firmware: Firmware,
    home: PlanPoint,
    home_amsl_m: f64,
) -> Followed {
    let expanded = expand(plan, firmware, None, home)
        .expect("the plan checks")
        .items;
    let ground = home_ground(&world.terrain, home, 0.0, vehicle_home(home_amsl_m))
        .await
        .expect("home has ground");
    follow(&expanded, &ground, &world.terrain, &FollowConfig::default())
        .await
        .expect("the outbound path clears the ground")
}
