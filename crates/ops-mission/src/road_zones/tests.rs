use std::sync::Mutex;

use serde_json::json;
use world_api::{LayerCrs, VerticalDatum};

use super::*;

/// Fixed road data, recording which package layers and how often V-World's were read.
struct Fixed {
    package: Vec<(LayerFile, Vec<RoadFeature>)>,
    vworld: Vec<(String, RoadFeature)>,
    covered: bool,
    package_reads: Mutex<Vec<String>>,
    vworld_reads: std::sync::atomic::AtomicUsize,
}

impl RoadData for Fixed {
    fn package_layers(&self) -> Reading<'_, Vec<LayerFile>> {
        Box::pin(async move { Ok(self.package.iter().map(|(l, _)| l.clone()).collect()) })
    }

    fn package_roads<'a>(&'a self, layer: &'a LayerFile) -> Reading<'a, Vec<RoadFeature>> {
        self.package_reads
            .lock()
            .unwrap()
            .push(layer.artifact_id.clone());
        Box::pin(async move {
            Ok(self
                .package
                .iter()
                .find(|(l, _)| l == layer)
                .map(|(_, f)| f.clone())
                .unwrap_or_default())
        })
    }

    fn vworld_roads(&self, _bbox: Bbox) -> Reading<'_, (Vec<(String, RoadFeature)>, bool)> {
        self.vworld_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move { Ok((self.vworld.clone(), self.covered)) })
    }
}

fn point(lat_deg: f64, lon_deg: f64) -> PlanPoint {
    PlanPoint { lat_deg, lon_deg }
}

/// About 300 m by 300 m.
fn area() -> Vec<PlanPoint> {
    vec![
        point(36.35, 127.38),
        point(36.35, 127.3833),
        point(36.3527, 127.3833),
        point(36.3527, 127.38),
    ]
}

/// A centre line across the area, west to east through its middle.
fn link(rank: &str) -> RoadFeature {
    RoadFeature {
        geometry: json!({ "type": "LineString", "coordinates": [[127.379, 36.3513], [127.3843, 36.3513]] }),
        properties: json!({ "road_name": "중앙로", "rd_rank_h": rank }),
    }
}

/// A road polygon 20 m wide across the area, south to north through its middle.
fn polygon() -> RoadFeature {
    let (w, e) = (127.38155, 127.38178);
    RoadFeature {
        geometry: json!({ "type": "Polygon", "coordinates": [[[w, 36.349], [e, 36.349], [e, 36.3537], [w, 36.3537], [w, 36.349]]] }),
        properties: json!({ "dgm_nm": "대로1-1/도시계획" }),
    }
}

/// A package road layer named `id`, in payload `schema` and horizontal CRS `epsg`.
fn layer(id: &str, schema: u32, epsg: u32) -> LayerFile {
    LayerFile {
        package: "pkg".into(),
        artifact_id: id.into(),
        schema,
        crs: Some(LayerCrs {
            horizontal: Crs { epsg },
            vertical: VerticalDatum::Ellipsoid,
            to_frame: None,
        }),
        path: id.into(),
        extent: Vec::new(),
    }
}

/// One readable package road layer holding `package`, or none when it is empty.
fn fixed(package: Vec<RoadFeature>, vworld: Vec<(String, RoadFeature)>, covered: bool) -> Fixed {
    let layers = if package.is_empty() {
        Vec::new()
    } else {
        vec![(layer("roads", ROADS_SCHEMA, 4326), package)]
    };
    with_layers(layers, vworld, covered)
}

fn with_layers(
    package: Vec<(LayerFile, Vec<RoadFeature>)>,
    vworld: Vec<(String, RoadFeature)>,
    covered: bool,
) -> Fixed {
    Fixed {
        package,
        vworld,
        covered,
        package_reads: Default::default(),
        vworld_reads: Default::default(),
    }
}

fn zone_area(zone: &RoadZone) -> f64 {
    let frame = Frame::new(LonLat {
        lon: zone.polygon[0].lon_deg,
        lat: zone.polygon[0].lat_deg,
    });
    Poly::simple(
        zone.polygon
            .iter()
            .map(|p| {
                frame.xy(LonLat {
                    lon: p.lon_deg,
                    lat: p.lat_deg,
                })
            })
            .collect(),
    )
    .area()
}

#[tokio::test]
async fn a_world_package_comes_before_vworld() {
    let data = fixed(
        vec![link("")],
        vec![(ROAD_AREA_LAYER.into(), polygon())],
        true,
    );
    let zones = zones_for(&data, &area()).await.expect("zones");
    assert_eq!(zones.source, RoadSource::WorldPackage);
    assert_eq!(zones.zones.len(), 1);
    assert_eq!(zones.zones[0].shape, RoadShape::Link);
    assert_eq!(
        data.vworld_reads.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    // 8 m wide by default, clipped to the area grown by 30 m: about 360 m long.
    let size = zone_area(&zones.zones[0]);
    assert!((2_600.0..3_100.0).contains(&size), "{size} m2");
}

#[tokio::test]
async fn kept_vworld_roads_without_a_package() {
    let data = fixed(
        Vec::new(),
        vec![
            (ROAD_LINK_LAYER.into(), link("일반국도")),
            (ROAD_AREA_LAYER.into(), polygon()),
        ],
        true,
    );
    let zones = zones_for(&data, &area()).await.expect("zones");
    assert_eq!(zones.source, RoadSource::Vworld);
    let areas: Vec<&RoadZone> = zones
        .zones
        .iter()
        .filter(|z| z.shape == RoadShape::Area)
        .collect();
    let links: Vec<&RoadZone> = zones
        .zones
        .iter()
        .filter(|z| z.shape == RoadShape::Link)
        .collect();
    assert_eq!(areas.len(), 1);
    assert_eq!(areas[0].label, "대로1-1");
    // The centre line is cut where the polygon covers it: two pieces, 20 m wide by rank.
    assert_eq!(links.len(), 2);
    assert!(links.iter().all(|z| z.label == "중앙로"));
}

#[tokio::test]
async fn no_road_data_says_so() {
    let data = fixed(Vec::new(), Vec::new(), false);
    let zones = zones_for(&data, &area()).await.expect("zones");
    assert_eq!(zones.source, RoadSource::None);
    assert!(zones.zones.is_empty());
    let fetched_but_empty = fixed(Vec::new(), Vec::new(), true);
    let zones = zones_for(&fetched_but_empty, &area()).await.expect("zones");
    assert_eq!(zones.source, RoadSource::Vworld);
}

#[tokio::test]
async fn a_bad_area_is_refused() {
    let data = fixed(Vec::new(), Vec::new(), false);
    assert_eq!(
        zones_for(&data, &area()[..2]).await,
        Err(RoadZonesError::InvalidArea)
    );
}

#[test]
fn a_package_road_layer_is_geojson() {
    let layer = br#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"name":"site road"},"geometry":{"type":"LineString","coordinates":[[127.0005,37.4995],[127.0035,37.4965]]}}]}"#;
    let features = features_of(layer).expect("readable");
    assert_eq!(features.len(), 1);
    assert_eq!(
        features_of(b"not json"),
        Err(RoadZonesError::UnreadablePackage)
    );
}

#[tokio::test]
async fn a_package_for_another_site_leaves_the_area_to_vworld() {
    let seoul = RoadFeature {
        geometry: json!({ "type": "LineString", "coordinates": [[127.0005, 37.4995], [127.0035, 37.4965]] }),
        properties: json!({ "name": "site road" }),
    };
    let data = fixed(vec![seoul], vec![(ROAD_AREA_LAYER.into(), polygon())], true);
    let zones = zones_for(&data, &area()).await.expect("zones");
    assert_eq!(zones.source, RoadSource::Vworld);
    assert_eq!(zones.zones.len(), 1);
    assert_eq!(zones.zones[0].label, "대로1-1");
}

#[tokio::test]
async fn a_package_road_layer_not_in_wgs84_or_schema_1_is_skipped() {
    let data = with_layers(
        vec![
            (layer("projected", ROADS_SCHEMA, 5186), vec![link("")]),
            (
                layer("newer_payload", ROADS_SCHEMA + 1, 4326),
                vec![link("")],
            ),
        ],
        vec![(ROAD_AREA_LAYER.into(), polygon())],
        true,
    );
    let zones = zones_for(&data, &area()).await.expect("zones");
    assert_eq!(zones.source, RoadSource::Vworld);
    assert_eq!(zones.zones.len(), 1);
    assert_eq!(zones.zones[0].shape, RoadShape::Area);
    assert!(data.package_reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_readable_layer_beside_skipped_ones_is_used() {
    let data = with_layers(
        vec![
            (layer("projected", ROADS_SCHEMA, 5186), vec![polygon()]),
            (layer("roads", ROADS_SCHEMA, 4326), vec![link("")]),
        ],
        vec![(ROAD_AREA_LAYER.into(), polygon())],
        true,
    );
    let zones = zones_for(&data, &area()).await.expect("zones");
    assert_eq!(zones.source, RoadSource::WorldPackage);
    assert_eq!(zones.zones.len(), 1);
    assert_eq!(zones.zones[0].shape, RoadShape::Link);
    assert_eq!(*data.package_reads.lock().unwrap(), ["roads"]);
    assert_eq!(
        data.vworld_reads.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}
