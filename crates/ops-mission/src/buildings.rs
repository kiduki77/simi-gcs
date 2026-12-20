//! Buildings for structure capture (spec MIS-39), `POST /missions/world-capture/buildings`: the
//! footprints and heights of the buildings in and around a site, read from data kept on this PC
//! so the operator need not draw them.
//!
//! **Source order.** Imported world packages' building layers first. A package names every
//! building inside its manifest extent, so the V-World building layers kept on this PC (G4-20)
//! add only buildings whose centre lies outside every package extent, and none at all when one
//! extent encloses the area. Each building names its source. A package building layer is read only in payload schema 1 and
//! WGS84 degrees, as roads are (G4-04): a GeoJSON FeatureCollection whose properties give
//! `height_m` in metres or `floors` above ground.
//!
//! **Heights.** A measured height is used as it is. Floors alone give an estimate at
//! [`FLOOR_HEIGHT_M`] a floor, marked as one. V-World's `LT_C_BLDGINFO` gives `height`, where
//! `0` means unknown, never 0 m, and `grnd_flr`; `LT_C_SPBD` gives only `gro_flo_co` (live
//! probe, 2026-12-09). A building with neither is listed apart, by footprint only.
//!
//! **One building, two layers.** V-World keeps most buildings in both layers. A footprint whose
//! centre falls inside one already taken is the same building and is dropped, measured heights
//! taken first, then estimates, then the unknown.
//!
//! **Complete.** The list names every building in the area only when one package extent encloses
//! the area, or when kept V-World regions cover the area with both building layers fetched and
//! nothing left out by the feature cap. Structure capture refuses to plan around neighbours
//! it cannot know (spec appendix C: unknown is never a pass).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use simi_geo::{LonLat, Utmk, ValidPolygon, to_utmk};
use simi_http::{
    ApiError, AssistantClass, Audit, Auth, DomainError, Params, Role, RouteSpec, Routes,
};
use utoipa::ToSchema;
use world_api::{ArtifactKind, Crs};

use crate::plan::PlanPoint;
use crate::vworld::layers::{LayerKind, layers_of};
use crate::vworld::{Bbox, LayerState, Spatial, SpatialError};
use crate::world_import::{LayerFile, WorldImportError, WorldPackages, extent_polygon};

/// The height of one floor when only floors are known.
pub const FLOOR_HEIGHT_M: f64 = 3.3;
/// The building payload schema this GCS reads: a GeoJSON FeatureCollection.
pub const BUILDINGS_SCHEMA: u32 = 1;
/// The tallest building this GCS takes as data; anything taller is a data error.
pub const MAX_HEIGHT_M: f64 = 1_000.0;
/// Buildings just outside the site stand beside its edge rings.
const AREA_MARGIN_M: f64 = 30.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Building {
    /// The outline as a ring, not closed.
    pub footprint: Vec<PlanPoint>,
    pub height: StructureHeight,
    pub source: BuildingSource,
}

/// Above the ground the building stands on.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StructureHeight {
    pub m: f64,
    pub basis: HeightBasis,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HeightBasis {
    Measured,
    /// `floors` times [`FLOOR_HEIGHT_M`]: an estimate.
    EstimatedFromFloors {
        floors: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BuildingSource {
    /// An imported world package's building layer, by package id.
    WorldPackage { id: String },
    /// A V-World building layer kept on this PC, fetched at `fetched_at` (Unix milliseconds).
    Vworld {
        layer: String,
        feature_id: String,
        fetched_at: i64,
    },
    /// Drawn by the operator.
    Manual,
}

/// Which data the buildings came from first. Each building names its own source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BuildingsFrom {
    /// A package extent encloses the area or a package building meets it; V-World buildings
    /// outside the package extents may follow.
    WorldPackage,
    Vworld,
    /// No package building meets the area and no kept V-World building does.
    None,
}

/// A building the data names without a height.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct UnmeasuredBuilding {
    pub footprint: Vec<PlanPoint>,
    pub source: BuildingSource,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct BuildingCandidates {
    pub source: BuildingsFrom,
    pub buildings: Vec<Building>,
    /// Footprints with no height in the data. Draw one as a manual building to capture it.
    pub unknown_height: Vec<UnmeasuredBuilding>,
    /// Whether the data names every building in the area. See the module notes.
    pub complete: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildingsRequest {
    /// The site ring as drawn, not closed.
    pub site: Vec<PlanPoint>,
}

/// One building feature: a GeoJSON geometry in lon/lat and its properties.
#[derive(Debug, Clone, PartialEq)]
pub struct BuildingFeature {
    pub geometry: Value,
    pub properties: Value,
}

/// One imported package's building layer.
#[derive(Debug, Clone, PartialEq)]
pub struct PackageBuildings {
    pub id: String,
    /// Where the package names every building: its manifest extent.
    pub extent: ValidPolygon,
    pub features: Vec<BuildingFeature>,
}

/// The kept V-World building features meeting a box.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct KeptVworld {
    /// Layer, feature id, fetch time and the feature.
    pub features: Vec<(String, String, i64, BuildingFeature)>,
    /// Kept regions cover the box with every building layer fetched.
    pub covered: bool,
    /// The feature cap left some out.
    pub truncated: bool,
}

pub type Reading<'a, T> = Pin<Box<dyn Future<Output = Result<T, BuildingsError>> + Send + 'a>>;

/// Where buildings are read.
pub trait BuildingData: Send + Sync + 'static {
    /// Every readable package building layer, newest package first.
    fn package_buildings(&self) -> Reading<'_, Vec<PackageBuildings>>;
    /// The kept V-World building features meeting `bbox`.
    fn vworld_buildings(&self, bbox: Bbox) -> Reading<'_, KeptVworld>;
}

#[derive(Debug, Clone, PartialEq)]
pub enum BuildingsError {
    InvalidSite,
    /// A package's building layer is not GeoJSON.
    UnreadablePackage,
    Storage,
}

impl DomainError for BuildingsError {
    fn code(&self) -> &'static str {
        match self {
            BuildingsError::InvalidSite => "survey_area_invalid",
            BuildingsError::UnreadablePackage => "building_layer_unreadable",
            BuildingsError::Storage => "storage_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            BuildingsError::InvalidSite | BuildingsError::UnreadablePackage => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            BuildingsError::Storage => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn params(&self) -> Params {
        Params::new()
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

impl IntoResponse for BuildingsError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}

impl From<WorldImportError> for BuildingsError {
    fn from(error: WorldImportError) -> Self {
        tracing::error!(?error, "world package buildings");
        BuildingsError::Storage
    }
}

impl From<SpatialError> for BuildingsError {
    fn from(error: SpatialError) -> Self {
        tracing::error!(?error, "kept V-World buildings");
        BuildingsError::Storage
    }
}

/// The buildings kept on this PC: world packages and V-World layers.
pub struct KeptBuildings {
    pub packages: WorldPackages,
    pub spatial: Spatial,
}

impl BuildingData for KeptBuildings {
    fn package_buildings(&self) -> Reading<'_, Vec<PackageBuildings>> {
        Box::pin(async move {
            let layers = self.packages.layer_files(&ArtifactKind::Buildings).await?;
            let mut out = Vec::new();
            for layer in layers.iter().filter(|layer| readable(layer)) {
                let Some(extent) = extent_polygon(&layer.extent) else {
                    tracing::error!(package = %layer.package, "package extent is not a polygon");
                    continue;
                };
                let bytes = tokio::fs::read(&layer.path).await.map_err(|error| {
                    tracing::error!(%error, path = %layer.path.display(), "package building layer");
                    BuildingsError::Storage
                })?;
                out.push(PackageBuildings {
                    id: layer.package.clone(),
                    extent,
                    features: features_of(&bytes)?,
                });
            }
            Ok(out)
        })
    }

    fn vworld_buildings(&self, bbox: Bbox) -> Reading<'_, KeptVworld> {
        Box::pin(async move {
            let regions = self.spatial.regions().await?;
            let covered = regions.regions.iter().any(|region| {
                covers(region.bbox, bbox)
                    && layers_of(LayerKind::Building).all(|layer| {
                        region.layers.iter().any(|view| {
                            view.layer == layer.id
                                && matches!(
                                    view.state,
                                    LayerState::Fetched { status, .. }
                                        if status == crate::vworld::store::FetchStatus::Complete
                                )
                        })
                    })
            });
            let kept = self.spatial.features(LayerKind::Building, bbox).await?;
            Ok(KeptVworld {
                features: kept
                    .features
                    .into_iter()
                    .map(|f| {
                        (
                            f.layer,
                            f.feature_id,
                            f.fetched_at,
                            BuildingFeature {
                                geometry: f.geometry,
                                properties: f.properties,
                            },
                        )
                    })
                    .collect(),
                covered,
                truncated: kept.truncated,
            })
        })
    }
}

fn readable(layer: &LayerFile) -> bool {
    layer.schema == BUILDINGS_SCHEMA && layer.crs.map(|crs| crs.horizontal) == Some(Crs::WGS84)
}

fn covers(outer: Bbox, inner: Bbox) -> bool {
    outer.west <= inner.west
        && outer.south <= inner.south
        && outer.east >= inner.east
        && outer.north >= inner.north
}

fn features_of(bytes: &[u8]) -> Result<Vec<BuildingFeature>, BuildingsError> {
    let doc: Value =
        serde_json::from_slice(bytes).map_err(|_| BuildingsError::UnreadablePackage)?;
    let features = doc
        .get("features")
        .and_then(Value::as_array)
        .ok_or(BuildingsError::UnreadablePackage)?;
    Ok(features
        .iter()
        .filter_map(|f| {
            Some(BuildingFeature {
                geometry: f.get("geometry")?.clone(),
                properties: f.get("properties").cloned().unwrap_or(Value::Null),
            })
        })
        .collect())
}

/// The buildings in and around the site, from the first source that has any.
pub async fn buildings_in(
    site: &[PlanPoint],
    data: &dyn BuildingData,
) -> Result<BuildingCandidates, BuildingsError> {
    let ring: Vec<LonLat> = site.iter().map(|p| lonlat(*p)).collect();
    let polygon = ValidPolygon::from_ring(ring).map_err(|_| BuildingsError::InvalidSite)?;
    let plane: Vec<Utmk> = polygon.plane().to_vec();
    let mut candidates = buildings_near(&plane, AREA_MARGIN_M, data).await?;
    let near = |footprint: &[PlanPoint]| {
        footprint.iter().any(|p| {
            let at = to_utmk(lonlat(*p));
            polygon.covers(at) || polygon.boundary_distance(at) <= AREA_MARGIN_M
        })
    };
    candidates.buildings.retain(|b| near(&b.footprint));
    candidates.unknown_height.retain(|b| near(&b.footprint));
    Ok(candidates)
}

/// The buildings meeting the box around `points` grown by `margin_m`: package buildings, and
/// kept V-World buildings outside every package extent unless one extent encloses the box.
pub(crate) async fn buildings_near(
    points: &[Utmk],
    margin_m: f64,
    data: &dyn BuildingData,
) -> Result<BuildingCandidates, BuildingsError> {
    let bbox = bbox_of(points, margin_m);
    let packages = data.package_buildings().await?;
    let mut taken = Taken::default();
    for package in &packages {
        for feature in &package.features {
            if !meets(&feature.geometry, bbox) {
                continue;
            }
            let height = package_height(&feature.properties);
            for footprint in footprints(&feature.geometry) {
                taken.offer(
                    footprint,
                    height,
                    BuildingSource::WorldPackage {
                        id: package.id.clone(),
                    },
                );
            }
        }
    }
    let area = area_of(points, margin_m);
    if packages.iter().any(|p| encloses(&p.extent, &area)) {
        return Ok(taken.into_candidates(BuildingsFrom::WorldPackage, true));
    }
    let from_packages = !taken.is_empty();
    taken.claimed = packages.into_iter().map(|p| p.extent).collect();

    let kept = data.vworld_buildings(bbox).await?;
    let mut offers: Vec<(Vec<PlanPoint>, Option<StructureHeight>, BuildingSource)> = Vec::new();
    for (layer, feature_id, fetched_at, feature) in &kept.features {
        let height = vworld_height(layer, &feature.properties);
        for footprint in footprints(&feature.geometry) {
            offers.push((
                footprint,
                height,
                BuildingSource::Vworld {
                    layer: layer.clone(),
                    feature_id: feature_id.clone(),
                    fetched_at: *fetched_at,
                },
            ));
        }
    }
    offers.sort_by_key(|(_, height, _)| match height {
        Some(StructureHeight {
            basis: HeightBasis::Measured,
            ..
        }) => 0,
        Some(_) => 1,
        None => 2,
    });
    for (footprint, height, source) in offers {
        taken.offer(footprint, height, source);
    }
    let source = if from_packages {
        BuildingsFrom::WorldPackage
    } else if taken.is_empty() && !kept.covered {
        BuildingsFrom::None
    } else {
        BuildingsFrom::Vworld
    };
    Ok(taken.into_candidates(source, kept.covered && !kept.truncated))
}

/// The box around `points` grown by `margin_m` on UTM-K, counter-clockwise.
fn area_of(points: &[Utmk], margin_m: f64) -> [Utmk; 4] {
    let (mut west, mut south) = (f64::INFINITY, f64::INFINITY);
    let (mut east, mut north) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    for p in points {
        west = west.min(p.x - margin_m);
        east = east.max(p.x + margin_m);
        south = south.min(p.y - margin_m);
        north = north.max(p.y + margin_m);
    }
    [
        Utmk { x: west, y: south },
        Utmk { x: east, y: south },
        Utmk { x: east, y: north },
        Utmk { x: west, y: north },
    ]
}

/// Whether the box lies inside the extent: an extent has no holes, so its edges suffice.
fn encloses(extent: &ValidPolygon, area: &[Utmk; 4]) -> bool {
    (0..4).all(|n| {
        extent
            .inside_spans(area[n], area[(n + 1) % 4])
            .complement()
            .without_shorter_than(1e-6)
            .is_empty()
    })
}

/// Buildings taken so far, each by footprint on UTM-K.
#[derive(Default)]
struct Taken {
    /// Package extents: their buildings are all taken already.
    claimed: Vec<ValidPolygon>,
    kept: Vec<(
        ValidPolygon,
        Vec<PlanPoint>,
        Option<StructureHeight>,
        BuildingSource,
    )>,
}

impl Taken {
    fn is_empty(&self) -> bool {
        self.kept.is_empty()
    }

    /// Keeps the footprint unless it is not a polygon or its centre falls inside one taken or a
    /// claimed extent.
    fn offer(
        &mut self,
        footprint: Vec<PlanPoint>,
        height: Option<StructureHeight>,
        source: BuildingSource,
    ) {
        let Ok(polygon) = ValidPolygon::from_ring(footprint.iter().map(|p| lonlat(*p)).collect())
        else {
            return;
        };
        let centre = centroid(polygon.plane());
        if self.claimed.iter().any(|extent| extent.covers(centre))
            || self.kept.iter().any(|(other, ..)| other.covers(centre))
        {
            return;
        }
        self.kept.push((polygon, footprint, height, source));
    }

    fn into_candidates(self, source: BuildingsFrom, complete: bool) -> BuildingCandidates {
        let mut candidates = BuildingCandidates {
            source,
            buildings: Vec::new(),
            unknown_height: Vec::new(),
            complete,
        };
        for (_, footprint, height, source) in self.kept {
            match height {
                Some(height) => candidates.buildings.push(Building {
                    footprint,
                    height,
                    source,
                }),
                None => candidates
                    .unknown_height
                    .push(UnmeasuredBuilding { footprint, source }),
            }
        }
        candidates
    }
}

pub(crate) fn centroid(ring: &[Utmk]) -> Utmk {
    let (mut cx, mut cy, mut twice) = (0.0, 0.0, 0.0);
    let origin = ring[0];
    for (n, a) in ring.iter().enumerate() {
        let b = ring[(n + 1) % ring.len()];
        let (ax, ay, bx, by) = (
            a.x - origin.x,
            a.y - origin.y,
            b.x - origin.x,
            b.y - origin.y,
        );
        let cross = ax * by - bx * ay;
        twice += cross;
        cx += (ax + bx) * cross;
        cy += (ay + by) * cross;
    }
    Utmk {
        x: origin.x + cx / (3.0 * twice),
        y: origin.y + cy / (3.0 * twice),
    }
}

fn package_height(properties: &Value) -> Option<StructureHeight> {
    measured(number(properties, "height_m")).or_else(|| floors(number(properties, "floors")))
}

fn vworld_height(layer: &str, properties: &Value) -> Option<StructureHeight> {
    let known = layers_of(LayerKind::Building)
        .find(|kind| kind.id == layer)?
        .properties;
    measured(known.height_m.and_then(|key| number(properties, key)))
        .or_else(|| floors(known.floors.and_then(|key| number(properties, key))))
}

fn measured(m: Option<f64>) -> Option<StructureHeight> {
    m.filter(|m| *m > 0.0 && *m <= MAX_HEIGHT_M)
        .map(|m| StructureHeight {
            m,
            basis: HeightBasis::Measured,
        })
}

fn floors(floors: Option<f64>) -> Option<StructureHeight> {
    let floors = floors
        .filter(|f| f.fract() == 0.0 && *f >= 1.0 && *f * FLOOR_HEIGHT_M <= MAX_HEIGHT_M)?
        as u32;
    Some(StructureHeight {
        m: f64::from(floors) * FLOOR_HEIGHT_M,
        basis: HeightBasis::EstimatedFromFloors { floors },
    })
}

/// A property as a number, whether the data wrote it as one or as text.
fn number(properties: &Value, key: &str) -> Option<f64> {
    match properties.get(key)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
    .filter(|n: &f64| n.is_finite())
}

/// The outer rings of a Polygon or MultiPolygon, not closed.
fn footprints(geometry: &Value) -> Vec<Vec<PlanPoint>> {
    let ring = |rings: &Value| -> Option<Vec<PlanPoint>> {
        let mut points: Vec<PlanPoint> = rings
            .as_array()?
            .first()?
            .as_array()?
            .iter()
            .map(|p| {
                let p = p.as_array()?;
                Some(PlanPoint {
                    lon_deg: p.first()?.as_f64()?,
                    lat_deg: p.get(1)?.as_f64()?,
                })
            })
            .collect::<Option<_>>()?;
        if points.len() > 1 && points.first() == points.last() {
            points.pop();
        }
        (points.len() >= 3).then_some(points)
    };
    let coordinates = geometry.get("coordinates");
    match (geometry.get("type").and_then(Value::as_str), coordinates) {
        (Some("Polygon"), Some(c)) => ring(c).into_iter().collect(),
        (Some("MultiPolygon"), Some(c)) => c
            .as_array()
            .map(|all| all.iter().filter_map(ring).collect())
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn bbox_of(points: &[Utmk], margin_m: f64) -> Bbox {
    let mut bbox = Bbox {
        west: f64::INFINITY,
        south: f64::INFINITY,
        east: f64::NEG_INFINITY,
        north: f64::NEG_INFINITY,
    };
    for p in points {
        for (dx, dy) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
            let at = simi_geo::from_utmk(Utmk {
                x: p.x + dx * margin_m,
                y: p.y + dy * margin_m,
            });
            bbox.west = bbox.west.min(at.lon);
            bbox.east = bbox.east.max(at.lon);
            bbox.south = bbox.south.min(at.lat);
            bbox.north = bbox.north.max(at.lat);
        }
    }
    bbox
}

/// Whether the box around the geometry's coordinates meets `bbox`.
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

fn lonlat(p: PlanPoint) -> LonLat {
    LonLat {
        lon: p.lon_deg,
        lat: p.lat_deg,
    }
}

#[derive(Clone)]
struct BuildingsState(Arc<dyn BuildingData>);

/// `POST /missions/world-capture/buildings`, for `/api/ops/v1`.
pub fn routes(data: Arc<dyn BuildingData>) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(world_capture_buildings),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only: a POST only to carry the site"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(BuildingsState(data))
}

/// The buildings in and around a world capture site with their footprints, heights and sources:
/// imported world packages' building layers first, else the V-World building layers kept on this
/// PC. Never calls V-World.
#[utoipa::path(post, path = "/missions/world-capture/buildings", request_body = BuildingsRequest,
    responses(
        (status = 200, body = BuildingCandidates),
        (status = 422, description = "`survey_area_invalid` or `building_layer_unreadable`"),
    ))]
async fn world_capture_buildings(
    State(state): State<BuildingsState>,
    Json(body): Json<BuildingsRequest>,
) -> Result<Json<BuildingCandidates>, BuildingsError> {
    buildings_in(&body.site, state.0.as_ref()).await.map(Json)
}
