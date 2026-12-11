//! Road avoid zones for the automatic survey (spec MIS-13), `POST /missions/survey/road-zones`:
//! the roads in and around an area as polygons the operator may approve as avoid zones. An avoid
//! zone only costs; a geofence forbids.
//!
//! Roads come from imported world packages' road layers first and from the V-World road layers
//! kept on this PC (G4-20) only when no package road meets the area, so the field PC needs no
//! internet or key. A package road layer is read only in payload schema 1 and WGS84 degrees, as
//! terrain; others are skipped. The answer names the source. As the old `road_data_zones.py`: road polygons as they are, and
//! road centre lines grown to a width by their rank, cut where a polygon already covers them.

use std::future::Future;
use std::pin::Pin;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use i_overlay::mesh::float::outline::offset::OutlineOffset;
use i_overlay::mesh::float::stroke::offset::StrokeOffset;
use i_overlay::mesh::float::style::{LineCap, LineJoin, OutlineStyle, StrokeStyle};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use simi_geo::LonLat;
use simi_http::{
    ApiError, AssistantClass, Audit, Auth, DomainError, Params, Role, RouteSpec, Routes,
};
use utoipa::ToSchema;

use crate::plan::PlanPoint;
use crate::survey::fleet::geom::{Frame, Poly, Region, Xy, intersection, simplify, union};
use crate::vworld::{Bbox, Spatial, SpatialError};
use crate::world_import::{LayerFile, WorldImportError, WorldPackages};
use world_api::{ArtifactKind, Crs};

/// V-World urban planning road polygons.
pub const ROAD_AREA_LAYER: &str = "LT_C_UPISUQ151";
/// V-World standard node-link road centre lines.
pub const ROAD_LINK_LAYER: &str = "LT_L_MOCTLINK";
/// Width by V-World road rank (`rd_rank_h`).
const WIDTH_BY_RANK_M: [(&str, f64); 7] = [
    ("고속국도", 25.0),
    ("도시고속국도", 25.0),
    ("일반국도", 20.0),
    ("특별·광역시도", 20.0),
    ("국가지원지방도", 15.0),
    ("지방도", 15.0),
    ("시·군도", 10.0),
];
const DEFAULT_LINK_WIDTH_M: f64 = 8.0;
/// Roads just outside the area are flown over in transit too.
const AREA_MARGIN_M: f64 = 30.0;
/// Road pieces smaller than this are dropped.
const MIN_PIECE_M2: f64 = 50.0;
/// A centre line within this of a road polygon is that road.
const KNOWN_MARGIN_M: f64 = 3.0;
const SIMPLIFY_M: f64 = 1.0;
/// Chord angle of the round corners of grown shapes.
const ARC_STEP_RAD: f64 = 0.1;
/// The road payload schema this GCS reads: a GeoJSON FeatureCollection.
pub const ROADS_SCHEMA: u32 = 1;

#[derive(Debug, Clone, PartialEq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RoadZonesRequest {
    /// The survey area ring as drawn, not closed, 3 to 200 points.
    pub area: Vec<PlanPoint>,
}

/// Which data the zones came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RoadSource {
    /// Imported world packages' road layers.
    WorldPackage,
    /// V-World road layers kept on this PC.
    Vworld,
    /// Neither covers the area: no package road meets it, and no kept V-World region with
    /// fetched road layers covers it. Fetch the V-World layers for the area first.
    None,
}

/// What a zone was made from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RoadShape {
    /// A road polygon.
    Area,
    /// A centre line grown to its width.
    Link,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RoadZone {
    pub label: String,
    pub shape: RoadShape,
    /// The ring, not closed.
    pub polygon: Vec<PlanPoint>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RoadZones {
    pub source: RoadSource,
    pub zones: Vec<RoadZone>,
}

/// One road feature: a GeoJSON geometry in lon/lat and its properties.
#[derive(Debug, Clone, PartialEq)]
pub struct RoadFeature {
    pub geometry: Value,
    pub properties: Value,
}

/// A road read in flight.
pub type Reading<'a, T> = Pin<Box<dyn Future<Output = Result<T, RoadZonesError>> + Send + 'a>>;

/// Where roads are read.
pub trait RoadData: Send + Sync + 'static {
    /// Every embedded road layer of every imported package, newest package first.
    fn package_layers(&self) -> Reading<'_, Vec<LayerFile>>;
    /// Every feature of one package road layer.
    fn package_roads<'a>(&'a self, layer: &'a LayerFile) -> Reading<'a, Vec<RoadFeature>>;
    /// Kept V-World road features meeting `bbox`, and whether a kept region with fetched road
    /// layers covers `bbox`.
    fn vworld_roads(&self, bbox: Bbox) -> Reading<'_, (Vec<(String, RoadFeature)>, bool)>;
}

#[derive(Debug, Clone, PartialEq)]
pub enum RoadZonesError {
    /// `reason` as `survey_area_invalid`.
    InvalidArea,
    /// A package's road layer is not GeoJSON.
    UnreadablePackage,
    Storage,
}

impl DomainError for RoadZonesError {
    fn code(&self) -> &'static str {
        match self {
            RoadZonesError::InvalidArea => "survey_area_invalid",
            RoadZonesError::UnreadablePackage => "road_layer_unreadable",
            RoadZonesError::Storage => "storage_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            RoadZonesError::InvalidArea => StatusCode::UNPROCESSABLE_ENTITY,
            RoadZonesError::UnreadablePackage => StatusCode::UNPROCESSABLE_ENTITY,
            RoadZonesError::Storage => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn params(&self) -> Params {
        Params::new()
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

impl IntoResponse for RoadZonesError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}

/// The roads kept on this PC: world packages and V-World layers.
pub struct KeptRoads {
    pub packages: WorldPackages,
    pub spatial: Spatial,
}

impl From<WorldImportError> for RoadZonesError {
    fn from(error: WorldImportError) -> Self {
        tracing::error!(?error, "world package roads");
        RoadZonesError::Storage
    }
}

impl From<SpatialError> for RoadZonesError {
    fn from(error: SpatialError) -> Self {
        tracing::error!(?error, "kept V-World roads");
        RoadZonesError::Storage
    }
}

fn covers(outer: Bbox, inner: Bbox) -> bool {
    outer.west <= inner.west
        && outer.south <= inner.south
        && outer.east >= inner.east
        && outer.north >= inner.north
}

impl RoadData for KeptRoads {
    fn package_layers(&self) -> Reading<'_, Vec<LayerFile>> {
        Box::pin(async move { Ok(self.packages.layer_files(&ArtifactKind::Roads).await?) })
    }

    fn package_roads<'a>(&'a self, layer: &'a LayerFile) -> Reading<'a, Vec<RoadFeature>> {
        Box::pin(async move {
            let bytes = tokio::fs::read(&layer.path).await.map_err(|error| {
                tracing::error!(%error, path = %layer.path.display(), "package road layer");
                RoadZonesError::Storage
            })?;
            features_of(&bytes)
        })
    }

    fn vworld_roads(&self, bbox: Bbox) -> Reading<'_, (Vec<(String, RoadFeature)>, bool)> {
        Box::pin(async move {
            let regions = self.spatial.regions().await?;
            let covered = regions.regions.iter().any(|region| {
                covers(region.bbox, bbox)
                    && region.layers.iter().any(|l| {
                        [ROAD_AREA_LAYER, ROAD_LINK_LAYER].contains(&l.layer)
                            && matches!(l.state, crate::vworld::LayerState::Fetched { .. })
                    })
            });
            let kept = self
                .spatial
                .features(crate::vworld::layers::LayerKind::Road, bbox)
                .await?;
            let features = kept
                .features
                .into_iter()
                .map(|f| {
                    (
                        f.layer,
                        RoadFeature {
                            geometry: f.geometry,
                            properties: f.properties,
                        },
                    )
                })
                .collect();
            Ok((features, covered))
        })
    }
}

/// The features of a GeoJSON FeatureCollection.
fn features_of(bytes: &[u8]) -> Result<Vec<RoadFeature>, RoadZonesError> {
    let doc: Value =
        serde_json::from_slice(bytes).map_err(|_| RoadZonesError::UnreadablePackage)?;
    let features = doc
        .get("features")
        .and_then(Value::as_array)
        .ok_or(RoadZonesError::UnreadablePackage)?;
    Ok(features
        .iter()
        .filter_map(|f| {
            Some(RoadFeature {
                geometry: f.get("geometry")?.clone(),
                properties: f.get("properties").cloned().unwrap_or(Value::Null),
            })
        })
        .collect())
}

fn coords(value: &Value) -> Option<Vec<LonLat>> {
    value
        .as_array()?
        .iter()
        .map(|p| {
            let p = p.as_array()?;
            Some(LonLat {
                lon: p.first()?.as_f64()?,
                lat: p.get(1)?.as_f64()?,
            })
        })
        .collect()
}

/// Polygons (outer rings with holes) and lines of a geometry, on the frame's plane.
fn shapes(geometry: &Value, frame: &Frame) -> (Vec<Poly>, Vec<Vec<Xy>>) {
    let plane = |ring: Vec<LonLat>| -> Vec<Xy> {
        let mut ring: Vec<Xy> = ring.into_iter().map(|p| frame.xy(p)).collect();
        if ring.len() > 1 && ring.first() == ring.last() {
            ring.pop();
        }
        ring
    };
    let polygon = |rings: &Value| -> Option<Poly> {
        let mut rings = rings
            .as_array()?
            .iter()
            .map(|r| coords(r).map(&plane))
            .collect::<Option<Vec<_>>>()?;
        if rings.is_empty() || rings[0].len() < 3 {
            return None;
        }
        let outer = rings.remove(0);
        Some(Poly {
            outer,
            holes: rings.into_iter().filter(|h| h.len() >= 3).collect(),
        })
    };
    let line = |points: &Value| -> Option<Vec<Xy>> {
        let pts: Vec<Xy> = coords(points)?.into_iter().map(|p| frame.xy(p)).collect();
        (pts.len() >= 2).then_some(pts)
    };
    let c = geometry.get("coordinates");
    match (geometry.get("type").and_then(Value::as_str), c) {
        (Some("Polygon"), Some(c)) => (polygon(c).into_iter().collect(), Vec::new()),
        (Some("MultiPolygon"), Some(c)) => (
            c.as_array()
                .map(|all| all.iter().filter_map(polygon).collect())
                .unwrap_or_default(),
            Vec::new(),
        ),
        (Some("LineString"), Some(c)) => (Vec::new(), line(c).into_iter().collect()),
        (Some("MultiLineString"), Some(c)) => (
            Vec::new(),
            c.as_array()
                .map(|all| all.iter().filter_map(line).collect())
                .unwrap_or_default(),
        ),
        _ => (Vec::new(), Vec::new()),
    }
}

fn contour(ring: &[Xy], ccw: bool) -> Vec<[f64; 2]> {
    let area: f64 = (0..ring.len())
        .map(|i| {
            let (a, b) = (ring[i], ring[(i + 1) % ring.len()]);
            a.x * b.y - b.x * a.y
        })
        .sum();
    let mut out: Vec<[f64; 2]> = ring.iter().map(|p| [p.x, p.y]).collect();
    if (area > 0.0) != ccw {
        out.reverse();
    }
    out
}

fn region_of(shapes: Vec<Vec<Vec<[f64; 2]>>>) -> Region {
    let ring = |c: Vec<[f64; 2]>| -> Vec<Xy> { c.into_iter().map(|[x, y]| Xy { x, y }).collect() };
    Region {
        polys: shapes
            .into_iter()
            .filter(|s| !s.is_empty())
            .map(|mut s| {
                let outer = ring(s.remove(0));
                Poly {
                    outer,
                    holes: s.into_iter().map(ring).collect(),
                }
            })
            .collect(),
    }
}

/// The region grown by `r` with round corners.
fn grow(region: &Region, r: f64) -> Region {
    let style = OutlineStyle::new(r).line_join(LineJoin::Round(ARC_STEP_RAD));
    let mut out = Region::default();
    for poly in &region.polys {
        let mut shape = vec![contour(&poly.outer, true)];
        shape.extend(poly.holes.iter().map(|h| contour(h, false)));
        out.polys.extend(region_of(shape.outline(&style)).polys);
    }
    union(&out.polys)
}

/// A line grown `width / 2` each side with flat ends and round joins.
fn stroke(line: &[Xy], width: f64) -> Region {
    let style = StrokeStyle::new(width)
        .line_join(LineJoin::Round(ARC_STEP_RAD))
        .start_cap(LineCap::Butt)
        .end_cap(LineCap::Butt);
    let path: Vec<[f64; 2]> = line.iter().map(|p| [p.x, p.y]).collect();
    region_of(path.stroke(style, false))
}

/// The stretches of a line outside a region, as lines.
fn outside(line: &[Xy], region: &Region) -> Vec<Vec<Xy>> {
    let mut pieces: Vec<Vec<Xy>> = Vec::new();
    let mut open = false;
    for w in line.windows(2) {
        let (a, b) = (w[0], w[1]);
        let at = |t: f64| Xy {
            x: a.x + t * (b.x - a.x),
            y: a.y + t * (b.y - a.y),
        };
        let free = region.inside_spans(a, b).complement();
        let mut reached_end = false;
        for &(t0, t1) in free.intervals() {
            if t1 <= t0 {
                continue;
            }
            if open && t0 == 0.0 {
                pieces.last_mut().expect("an open piece").push(at(t1));
            } else {
                pieces.push(vec![at(t0), at(t1)]);
            }
            reached_end = t1 == 1.0;
        }
        open = reached_end;
    }
    pieces
}

fn label_of(properties: &Value, keys: &[&str], default: &str) -> String {
    keys.iter()
        .find_map(|k| {
            properties
                .get(*k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(default)
        .to_owned()
}

fn width_of(properties: &Value) -> f64 {
    if let Some(width) = properties.get("width_m").and_then(Value::as_f64)
        && width > 0.0
    {
        return width;
    }
    let rank = properties
        .get("rd_rank_h")
        .and_then(Value::as_str)
        .unwrap_or("");
    WIDTH_BY_RANK_M
        .iter()
        .find(|(name, _)| *name == rank)
        .map_or(DEFAULT_LINK_WIDTH_M, |(_, w)| *w)
}

/// Road polygons and grown centre lines clipped to the area grown by 30 m.
pub fn road_zones(area: &[PlanPoint], features: &[RoadFeature]) -> Vec<RoadZone> {
    let lonlat = |p: &PlanPoint| LonLat {
        lon: p.lon_deg,
        lat: p.lat_deg,
    };
    let frame = Frame::new(lonlat(&area[0]));
    let clip = grow(
        &Region::single(Poly::simple(
            area.iter().map(|p| frame.xy(lonlat(p))).collect(),
        )),
        AREA_MARGIN_M,
    );
    let ring_of = |poly: &Poly| -> Vec<PlanPoint> {
        simplify(&Region::single(poly.clone()), SIMPLIFY_M).polys[0]
            .outer
            .iter()
            .map(|&p| crate::survey::fleet::plan_point(frame.lonlat(p)))
            .collect()
    };
    let mut zones = Vec::new();
    let mut covered: Vec<Poly> = Vec::new();
    let mut links: Vec<(Vec<Xy>, &Value)> = Vec::new();
    for feature in features {
        let (polys, lines) = shapes(&feature.geometry, &frame);
        let label = label_of(&feature.properties, &["dgm_nm", "name"], "도시계획 도로")
            .split('/')
            .next()
            .unwrap_or("")
            .to_owned();
        for poly in polys {
            let road = intersection(&union(&[poly]), &clip);
            for piece in road.polys.into_iter().filter(|p| p.area() >= MIN_PIECE_M2) {
                zones.push(RoadZone {
                    label: label.clone(),
                    shape: RoadShape::Area,
                    polygon: ring_of(&piece),
                });
                covered.push(piece);
            }
        }
        links.extend(lines.into_iter().map(|l| (l, &feature.properties)));
    }
    let known = (!covered.is_empty()).then(|| grow(&union(&covered), KNOWN_MARGIN_M));
    for (line, properties) in links {
        let pieces = match &known {
            Some(known) => outside(&line, known),
            None => vec![line],
        };
        let width = width_of(properties);
        let label = label_of(properties, &["road_name", "name", "rd_rank_h"], "도로");
        for piece in pieces {
            let road = intersection(&stroke(&piece, width), &clip);
            zones.extend(
                road.polys
                    .into_iter()
                    .filter(|p| p.area() >= MIN_PIECE_M2)
                    .map(|p| RoadZone {
                        label: label.clone(),
                        shape: RoadShape::Link,
                        polygon: ring_of(&p),
                    }),
            );
        }
    }
    zones
}

fn area_bbox(area: &[PlanPoint]) -> Bbox {
    let mut bbox = Bbox {
        west: f64::INFINITY,
        south: f64::INFINITY,
        east: f64::NEG_INFINITY,
        north: f64::NEG_INFINITY,
    };
    for p in area {
        bbox.west = bbox.west.min(p.lon_deg);
        bbox.east = bbox.east.max(p.lon_deg);
        bbox.south = bbox.south.min(p.lat_deg);
        bbox.north = bbox.north.max(p.lat_deg);
    }
    // The area grown by its margin, as degrees at its latitude.
    let dlat = AREA_MARGIN_M / 111_320.0;
    let dlon = dlat / ((bbox.south + bbox.north) / 2.0).to_radians().cos();
    Bbox {
        west: bbox.west - dlon,
        south: bbox.south - dlat,
        east: bbox.east + dlon,
        north: bbox.north + dlat,
    }
}

/// Whether the road layer is in a payload and CRS this GCS reads.
fn readable(layer: &LayerFile) -> bool {
    layer.schema == ROADS_SCHEMA && layer.crs.map(|crs| crs.horizontal) == Some(Crs::WGS84)
}

/// Whether some coordinate pair of the geometry, or the box around them, meets `bbox`.
fn meets(geometry: &Value, bbox: Bbox) -> bool {
    fn walk(value: &Value, out: &mut Bbox) {
        let Some(items) = value.as_array() else {
            return;
        };
        if let [lon, lat, ..] = items.as_slice()
            && let (Some(lon), Some(lat)) = (lon.as_f64(), lat.as_f64())
        {
            out.west = out.west.min(lon);
            out.east = out.east.max(lon);
            out.south = out.south.min(lat);
            out.north = out.north.max(lat);
            return;
        }
        for item in items {
            walk(item, out);
        }
    }
    let mut own = Bbox {
        west: f64::INFINITY,
        south: f64::INFINITY,
        east: f64::NEG_INFINITY,
        north: f64::NEG_INFINITY,
    };
    if let Some(coordinates) = geometry.get("coordinates") {
        walk(coordinates, &mut own);
    }
    own.west <= bbox.east
        && own.east >= bbox.west
        && own.south <= bbox.north
        && own.north >= bbox.south
}

/// The road zones of an area from the first source that has roads meeting it.
pub async fn zones_for(
    data: &dyn RoadData,
    area: &[PlanPoint],
) -> Result<RoadZones, RoadZonesError> {
    if !(3..=crate::survey::fleet::MAX_RING_POINTS).contains(&area.len())
        || area.iter().any(|p| {
            !simi_geo::in_area(LonLat {
                lon: p.lon_deg,
                lat: p.lat_deg,
            })
        })
    {
        return Err(RoadZonesError::InvalidArea);
    }
    let bbox = area_bbox(area);
    let mut package = Vec::new();
    for layer in data.package_layers().await?.iter().filter(|l| readable(l)) {
        let roads = data.package_roads(layer).await?;
        package.extend(roads.into_iter().filter(|f| meets(&f.geometry, bbox)));
    }
    if !package.is_empty() {
        return Ok(RoadZones {
            source: RoadSource::WorldPackage,
            zones: road_zones(area, &package),
        });
    }
    let (kept, covered) = data.vworld_roads(bbox).await?;
    // Road polygons first, so centre lines they already cover are cut.
    let mut features: Vec<RoadFeature> = Vec::new();
    for layer in [ROAD_AREA_LAYER, ROAD_LINK_LAYER] {
        features.extend(
            kept.iter()
                .filter(|(l, _)| l == layer)
                .map(|(_, f)| f.clone()),
        );
    }
    Ok(RoadZones {
        source: if covered || !features.is_empty() {
            RoadSource::Vworld
        } else {
            RoadSource::None
        },
        zones: road_zones(area, &features),
    })
}

#[derive(Clone)]
struct RoadZonesState(std::sync::Arc<dyn RoadData>);

/// `POST /missions/survey/road-zones`, for `/api/ops/v1`.
pub fn routes(data: std::sync::Arc<dyn RoadData>) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(survey_road_zones),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only: a POST only to carry the area"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(RoadZonesState(data))
}

/// Roads in and around the area as candidate avoid zones, from imported world packages' road
/// layers when one meets the area, else from the V-World road layers kept on this PC. Never calls V-World.
#[utoipa::path(post, path = "/missions/survey/road-zones", request_body = RoadZonesRequest,
    responses(
        (status = 200, body = RoadZones),
        (status = 422, description = "`survey_area_invalid` or `road_layer_unreadable`"),
    ))]
async fn survey_road_zones(
    State(state): State<RoadZonesState>,
    Json(body): Json<RoadZonesRequest>,
) -> Result<Json<RoadZones>, RoadZonesError> {
    zones_for(state.0.as_ref(), &body.area).await.map(Json)
}

#[cfg(test)]
mod tests;
