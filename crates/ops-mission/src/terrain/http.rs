//! `/api/ops/v1/terrain/elevations`, `/terrain/path` and `/terrain/grid`. A point without a height
//! is a sample with a reason, so a request with unknown points is still a 200.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use simi_geo::LonLat;
use simi_geo::raster::Bounds;
use simi_http::{
    ApiError, AssistantClass, Audit, Auth, DomainError, Params, Role, RouteSpec, Routes,
};
use utoipa::ToSchema;

use super::{
    DEFAULT_GRID_CELLS, Elevation, MAX_GRID_CELLS, MAX_GRID_SPAN_DEG, MAX_PATH_CELLS,
    MAX_PATH_POINTS, MAX_PATH_SAMPLES, MAX_POINTS, MAX_TILES, MIN_SPACING_M, PathLeg, PathSample,
    Terrain, TerrainRefusal, TerrainSourceInfo, sources_of,
};
use crate::plan::PlanPoint;

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ElevationsRequest {
    /// 1 to 500 points.
    pub points: Vec<PlanPoint>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ElevationsReply {
    /// One per point, in order.
    pub elevations: Vec<Elevation>,
    /// Every source a sample names.
    pub sources: Vec<TerrainSourceInfo>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PathRequest {
    /// 2 to 500 points.
    pub points: Vec<PlanPoint>,
    /// The longest gap between two samples, at least 1 m. At most 10,000 samples in all.
    pub max_spacing_m: f64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PathReply {
    pub samples: Vec<PathSample>,
    /// One per pair of consecutive points.
    pub legs: Vec<PathLeg>,
    pub sources: Vec<TerrainSourceInfo>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GridRequest {
    pub south: f64,
    pub west: f64,
    /// At most 0.25 degrees north of `south`.
    pub north: f64,
    /// At most 0.25 degrees east of `west`.
    pub east: f64,
    /// Points a side, 2 to 192. Left out, 96. Fewer when the data is coarser.
    pub cells: Option<u32>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct GridReply {
    pub south: f64,
    pub west: f64,
    pub north: f64,
    pub east: f64,
    pub cols: u32,
    pub rows: u32,
    /// `rows` rows of `cols`, the first row along `south`, each row from `west` to `east`.
    pub elevations: Vec<Elevation>,
    pub sources: Vec<TerrainSourceInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerrainError {
    /// `field` is out of range or the wrong count.
    InvalidRequest(&'static str),
    TooManyTiles {
        needed: usize,
    },
    PathTooLong {
        samples: usize,
        cells: usize,
    },
}

impl From<TerrainRefusal> for TerrainError {
    fn from(refusal: TerrainRefusal) -> Self {
        match refusal {
            TerrainRefusal::TooManyTiles { needed } => Self::TooManyTiles { needed },
            TerrainRefusal::PathTooLong { samples, cells } => Self::PathTooLong { samples, cells },
        }
    }
}

impl DomainError for TerrainError {
    fn code(&self) -> &'static str {
        match self {
            Self::InvalidRequest(_) => "terrain_invalid_request",
            Self::TooManyTiles { .. } => "terrain_area_too_large",
            Self::PathTooLong { .. } => "terrain_path_too_long",
        }
    }

    fn status(&self) -> StatusCode {
        StatusCode::BAD_REQUEST
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        match *self {
            Self::InvalidRequest(field) => {
                params.insert("field".to_owned(), field.into());
            }
            Self::TooManyTiles { needed } => {
                params.insert("tiles".to_owned(), needed.into());
                params.insert("max_tiles".to_owned(), MAX_TILES.into());
            }
            Self::PathTooLong { samples, cells } => {
                params.insert("samples".to_owned(), samples.into());
                params.insert("max_samples".to_owned(), MAX_PATH_SAMPLES.into());
                params.insert("cells".to_owned(), cells.into());
                params.insert("max_cells".to_owned(), MAX_PATH_CELLS.into());
            }
        }
        params
    }

    /// Looking up heights, the old routes and the old dataset checks behind them. A point the
    /// old code refused (no tile, nodata, outside the tile, partial coverage, a failed fetch)
    /// is now a sample with an [`UnknownElevation`](super::UnknownElevation). Mixed tiles are read
    /// together instead of refused. Dataset metadata checks are the raster reader's and the
    /// GLO-30 layout check's: a file that fails them is `unreadable`. Terrain packages are
    /// G4-06; terrain following, clearance and flown tracks are their own units.
    fn situations() -> &'static [&'static str] {
        &[
            "errors_mission_terrain_invalid_request",
            "terrain_grid_get_terrain_grid_terrain_invalid_request",
            "errors_mission_terrain_no_coverage",
            "errors_mission_terrain_nodata",
            "errors_mission_terrain_out_of_bounds",
            "errors_mission_terrain_incomplete_coverage",
            "errors_mission_terrain_fetch_failed",
            "errors_mission_terrain_mosaic_unsupported",
            "errors_mission_terrain_unknown_surface_kind",
            "errors_mission_terrain_crs_mismatch",
            "errors_mission_terrain_unsupported_crs",
            "errors_mission_terrain_unsupported_datum",
            "errors_mission_terrain_unsupported_units",
            "errors_mission_terrain_metadata_missing",
            "errors_mission_terrain_invalid_metadata",
            "errors_mission_terrain_missing_file",
            "errors_mission_terrain_invalid_clearance",
            "errors_mission_terrain_no_positions",
            "terrain_elevation_plan_terrain_altitudes_sync_terrain_empty_route",
        ]
    }
}

impl IntoResponse for TerrainError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}

/// The three terrain routes, for `/api/ops/v1`.
pub fn routes(terrain: Terrain) -> Routes {
    let read = || RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only: a POST only to carry the points"),
        // Only GET routes may be assistant reads.
        assistant: AssistantClass::Forbidden,
    };
    Routes::new()
        .route(simi_http::handler!(elevations), read())
        .route(simi_http::handler!(path), read())
        .route(simi_http::handler!(grid), read())
        .with_state(terrain)
}

fn position(point: PlanPoint, field: &'static str) -> Result<LonLat, TerrainError> {
    let valid =
        (-90.0..=90.0).contains(&point.lat_deg) && (-180.0..=180.0).contains(&point.lon_deg);
    if valid {
        Ok(LonLat {
            lon: point.lon_deg,
            lat: point.lat_deg,
        })
    } else {
        Err(TerrainError::InvalidRequest(field))
    }
}

fn positions(
    points: &[PlanPoint],
    count: std::ops::RangeInclusive<usize>,
) -> Result<Vec<LonLat>, TerrainError> {
    if !count.contains(&points.len()) {
        return Err(TerrainError::InvalidRequest("points"));
    }
    points.iter().map(|&p| position(p, "points")).collect()
}

/// Ground heights at points.
#[utoipa::path(
    post,
    path = "/terrain/elevations",
    request_body = ElevationsRequest,
    responses((status = 200, body = ElevationsReply))
)]
async fn elevations(
    State(terrain): State<Terrain>,
    Json(body): Json<ElevationsRequest>,
) -> Result<Json<ElevationsReply>, TerrainError> {
    let points = positions(&body.points, 1..=MAX_POINTS)?;
    let elevations = terrain.elevations(&points).await?;
    Ok(Json(ElevationsReply {
        sources: sources_of(&elevations),
        elevations,
    }))
}

/// Ground heights along a path, and the highest ground each leg can meet.
#[utoipa::path(
    post,
    path = "/terrain/path",
    request_body = PathRequest,
    responses((status = 200, body = PathReply))
)]
async fn path(
    State(terrain): State<Terrain>,
    Json(body): Json<PathRequest>,
) -> Result<Json<PathReply>, TerrainError> {
    let points = positions(&body.points, 2..=MAX_PATH_POINTS)?;
    if !(body.max_spacing_m >= MIN_SPACING_M && body.max_spacing_m.is_finite()) {
        return Err(TerrainError::InvalidRequest("max_spacing_m"));
    }
    let profile = terrain.path(&points, body.max_spacing_m).await?;
    let sources = sources_of(
        profile
            .samples
            .iter()
            .map(|sample| &sample.elevation)
            .chain(profile.legs.iter().map(|leg| &leg.ceiling)),
    );
    Ok(Json(PathReply {
        samples: profile.samples,
        legs: profile.legs,
        sources,
    }))
}

/// The terrain surface over a box, for the 3D view.
#[utoipa::path(
    post,
    path = "/terrain/grid",
    request_body = GridRequest,
    responses((status = 200, body = GridReply))
)]
async fn grid(
    State(terrain): State<Terrain>,
    Json(body): Json<GridRequest>,
) -> Result<Json<GridReply>, TerrainError> {
    let south_west = position(
        PlanPoint {
            lat_deg: body.south,
            lon_deg: body.west,
        },
        "south_west",
    )?;
    let north_east = position(
        PlanPoint {
            lat_deg: body.north,
            lon_deg: body.east,
        },
        "north_east",
    )?;
    let fits = |low: f64, high: f64| low < high && high - low <= MAX_GRID_SPAN_DEG;
    if !fits(south_west.lat, north_east.lat) || !fits(south_west.lon, north_east.lon) {
        return Err(TerrainError::InvalidRequest("bounds"));
    }
    let cells = body.cells.unwrap_or(DEFAULT_GRID_CELLS);
    if !(2..=MAX_GRID_CELLS).contains(&cells) {
        return Err(TerrainError::InvalidRequest("cells"));
    }
    let bounds = Bounds {
        south: south_west.lat,
        west: south_west.lon,
        north: north_east.lat,
        east: north_east.lon,
    };
    let heights = terrain.grid(bounds, cells).await?;
    Ok(Json(GridReply {
        south: bounds.south,
        west: bounds.west,
        north: bounds.north,
        east: bounds.east,
        cols: heights.grid.cols,
        rows: heights.grid.rows,
        sources: sources_of(&heights.elevations),
        elevations: heights.elevations,
    }))
}

#[cfg(test)]
mod situation_tests {
    use super::*;

    #[test]
    fn every_situation_is_a_mission_row_of_the_table() {
        let table = include_str!("../../../../parity/error_semantics/table.tsv");
        for situation in TerrainError::situations() {
            assert!(
                table.lines().any(|line| {
                    let columns: Vec<&str> = line.split('\t').collect();
                    columns[0] == *situation && columns[3] == "mission"
                }),
                "{situation} is not a mission row of table.tsv"
            );
        }
    }
}
