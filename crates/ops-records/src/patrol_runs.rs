//! Patrol runs and their comparison (spec MIS-42). A run is one held sortie of this GCS's own
//! vehicles whose plan card names an upload of a patrol route. Its visits come from the sortie's
//! MISSION_ITEM_REACHED and that upload's patrol map; its photos pair by the time they were taken.
//! Nothing is stored: every answer is computed from the index, the derived cache, the archive and
//! the two ports.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use ops_api::Sysid;
use serde::{Deserialize, Serialize};
use simi_http::BoxFuture;
use simi_store::Store;
use utoipa::{IntoParams, ToSchema};

use crate::archive_io::ContextPort;
use crate::cache::SortieCache;
use crate::index::{Archive, SortieKeyRef};
use crate::{RecordOrigin, RecordsError};

/// A mission library key that names a patrol route: 32 lowercase hex digits.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RouteKey(String);

impl RouteKey {
    pub fn parse(_text: &str) -> Option<RouteKey> {
        todo!("G6-16")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The upload records of a patrol route, as the mission side keeps them.
pub trait PatrolUploads: Send + Sync + 'static {
    /// The `uploaded` records of `key` that carry a patrol map, newest first. `None` when they
    /// cannot be read.
    fn of_route(&self, key: RouteKey) -> BoxFuture<'_, Option<Vec<PatrolUpload>>>;
}

/// One `uploaded` record of a patrol route.
#[derive(Debug, Clone, PartialEq)]
pub struct PatrolUpload {
    pub id: i64,
    pub sysid: Sysid,
    pub revision: u32,
    /// Unix milliseconds.
    pub finished_at_ms: i64,
    /// Unix milliseconds at which the vehicle stopped holding it: the start of its vehicle's next
    /// upload that may have changed the mission, or the clear that removed it, whichever is
    /// earlier. `None` while it may still be on board.
    pub until_ms: Option<i64>,
    /// In wire seq order.
    pub map: Vec<MapEntry>,
}

/// Which point and lap one wire item belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapEntry {
    pub seq: u32,
    pub point_id: String,
    pub lap: MapLap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapLap {
    /// Flown in lap `n` only, counted from 1.
    Lap { n: u16 },
    /// Inside a `DO_JUMP` loop, so flown every lap.
    EveryLap,
}

/// What the run's events let this GCS judge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RunVerdict {
    Judged,
    /// The sortie's files are not derived yet.
    NotReady,
    /// The sortie holds no readable `events.jsonl`.
    EventsMissing,
    /// The events cannot be placed in time: the FC boot epoch is unknown.
    EventsUndated,
    /// A loop whose laps the reaches cannot tell apart.
    LapsUncountable,
}

/// Whether every photo of the run was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PhotoState {
    Complete,
    /// Some capture files are not held or not intact.
    Partial,
    /// The photos could not be read at all.
    Unavailable,
}

/// The clock a photo's time came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PhotoClock {
    GnssPps,
    CompanionNtp,
    SystemTimeAnchor,
    ExifClock,
}

/// One held photo of the run.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PhotoRef {
    pub path: String,
    pub sha256: String,
    /// UTC milliseconds. `null` when nothing placed it in time.
    pub taken_at_ms: Option<i64>,
    pub clock: Option<PhotoClock>,
}

/// One run in a route's list.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PatrolRunSummary {
    pub sortie: SortieKeyRef,
    pub sysid: u8,
    pub origin: RecordOrigin,
    /// The upload record the plan card names.
    pub upload_id: i64,
    pub revision: u32,
    /// UTC milliseconds of the arm.
    pub started_at_ms: i64,
    pub duration_s: f64,
    pub verdict: RunVerdict,
    /// Visited (point, lap) pairs.
    pub visited: u32,
    /// Missed (point, lap) pairs.
    pub missed: u32,
}

/// A point the vehicle reached in one lap.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PointVisit {
    pub point_id: String,
    pub lap: u16,
    /// UTC milliseconds of the first reach of the point's items in that lap.
    pub reached_at_ms: i64,
    pub photos: Vec<PhotoRef>,
}

/// A point the vehicle should have reached in one lap and did not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct MissedPoint {
    pub point_id: String,
    pub lap: u16,
}

/// One run in depth.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PatrolRun {
    pub summary: PatrolRunSummary,
    pub route_key: String,
    /// `null` for a loop flown until stopped.
    pub laps_planned: Option<u16>,
    pub visits: Vec<PointVisit>,
    pub missed: Vec<MissedPoint>,
    pub photos: PhotoState,
    /// Photos no visit's window holds, or that no GNSS-backed clock placed.
    pub unplaced_photos: Vec<PhotoRef>,
}

/// A page of a route's runs, newest arm first.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PatrolRunPage {
    pub runs: Vec<PatrolRunSummary>,
    pub next_cursor: Option<String>,
    /// Candidates this page walked whose plan card could not be read.
    pub unresolved: u32,
}

/// One side of a compared point.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PointSide {
    /// That run's upload has no such point.
    NotPlanned,
    /// That run was not judged.
    Unknown,
    Judged {
        visits: Vec<PointVisit>,
        missed_laps: Vec<u16>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ComparedPoint {
    pub point_id: String,
    pub a: PointSide,
    pub b: PointSide,
}

/// Two runs of one route, point by point.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PatrolCompare {
    pub route_key: String,
    pub a: PatrolRunSummary,
    pub b: PatrolRunSummary,
    pub a_photos: PhotoState,
    pub b_photos: PhotoState,
    /// Points of `a` in map order, then points only `b` plans.
    pub points: Vec<ComparedPoint>,
}

#[derive(Clone)]
pub struct PatrolRuns {
    pub index: Store,
    pub cache: SortieCache,
    pub archive: Archive,
    pub context: Arc<dyn ContextPort>,
    pub uploads: Arc<dyn PatrolUploads>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct RunsQuery {
    /// 1 to 500. Default 50.
    pub limit: Option<u32>,
    /// `next_cursor` of the page before.
    pub cursor: Option<String>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct CompareQuery {
    /// `device_id/sortie_id`.
    pub a: Option<String>,
    /// `device_id/sortie_id`.
    pub b: Option<String>,
}

#[utoipa::path(get, path = "/patrols/{route_key}/runs",
    params(("route_key" = String, Path), RunsQuery),
    responses(
        (status = 200, body = PatrolRunPage),
        (status = 400, description = "invalid_query"),
        (status = 422, description = "invalid_route_key"),
        (status = 503, description = "records_unavailable"),
    ))]
pub(crate) async fn patrol_runs(
    State(_runs): State<PatrolRuns>,
    Path(_route_key): Path<String>,
    Query(_query): Query<RunsQuery>,
) -> Result<Json<PatrolRunPage>, RecordsError> {
    todo!("G6-16")
}

#[utoipa::path(get, path = "/patrols/{route_key}/runs/{device_id}/{sortie_id}",
    params(("route_key" = String, Path), ("device_id" = String, Path), ("sortie_id" = String, Path)),
    responses(
        (status = 200, body = PatrolRun),
        (status = 404, description = "sortie_not_held, patrol_run_not_found"),
        (status = 422, description = "invalid_route_key"),
        (status = 503, description = "records_unavailable"),
    ))]
pub(crate) async fn patrol_run(
    State(_runs): State<PatrolRuns>,
    Path((_route_key, _device_id, _sortie_id)): Path<(String, String, String)>,
) -> Result<Json<PatrolRun>, RecordsError> {
    todo!("G6-16")
}

#[utoipa::path(get, path = "/patrols/{route_key}/compare",
    params(("route_key" = String, Path), CompareQuery),
    responses(
        (status = 200, body = PatrolCompare),
        (status = 400, description = "invalid_query"),
        (status = 404, description = "sortie_not_held, patrol_run_not_found"),
        (status = 422, description = "invalid_route_key, invalid_sortie_key"),
        (status = 503, description = "records_unavailable"),
    ))]
pub(crate) async fn patrol_compare(
    State(_runs): State<PatrolRuns>,
    Path(_route_key): Path<String>,
    Query(_query): Query<CompareQuery>,
) -> Result<Json<PatrolCompare>, RecordsError> {
    todo!("G6-16")
}
