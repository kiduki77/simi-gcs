//! Patrol runs and their comparison (spec MIS-42). A run is one held sortie of this GCS's own
//! vehicles whose plan card names an upload of a patrol route. Its visits come from the sortie's
//! MISSION_ITEM_REACHED and that upload's patrol map; its photos pair by the time they were taken.
//! Nothing is stored: every answer is computed from the index, the derived cache, the archive and
//! the two ports.

use std::fs::File;
use std::io::BufReader;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use ops_api::Sysid;
use record_api::capture::TimeSource;
use serde::{Deserialize, Serialize};
use simi_http::BoxFuture;
use simi_store::{Store, StoreError};
use utoipa::{IntoParams, ToSchema};

use crate::archive_io::{
    ANCHOR_READ_MARGIN_MS, ContextPort, FlownPlanAnswer, FlownUpload, MissionItem,
    own_flown_upload, window_anchors,
};
use crate::cache::SortieCache;
use crate::capture_join::{self, JoinInput};
use crate::check::{Hashed, hash_file};
use crate::index::{
    self, Archive, ArchiveState, DeviceId, Holding, IndexedSortie, SortieFile, SortieId,
    SortieIndexRow, SortieKey, SortieKeyRef,
};
use crate::lineage::{self, PlanOf};
use crate::query::SortKey;
use crate::review::{MAV_CMD_DO_JUMP, MAV_CMD_NAV_LAST, derived, held, key_of};
use crate::series::{self, CHANNEL_INDEX_FILE, EVENTS_FILE, ItemReached, VehicleFacts};
use crate::{RecordOrigin, RecordsError};

/// A mission library key that names a patrol route: 32 lowercase hex digits.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RouteKey(String);

impl RouteKey {
    pub fn parse(text: &str) -> Option<RouteKey> {
        (text.len() == 32 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
            .then(|| RouteKey(text.to_owned()))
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
    State(runs): State<PatrolRuns>,
    Path(route_key): Path<String>,
    Query(query): Query<RunsQuery>,
) -> Result<Json<PatrolRunPage>, RecordsError> {
    let key = route_key_of(&route_key)?;
    let after = query.cursor.as_deref().map(SortKey::parse).transpose()?;
    let limit = crate::page_limit(query.limit) as usize;
    let uploads = runs.uploads_of(key).await?;
    let rows = runs
        .index
        .read(index::rows)
        .await
        .map_err(|error| unavailable(&error))?;
    let mut candidates: Vec<(SortKey, SortieIndexRow)> = rows
        .into_iter()
        .filter(|row| held_aboard(row, &uploads))
        .map(|row| (SortKey::of(&row), row))
        .collect();
    candidates.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let first = after.map_or(0, |after| {
        candidates.partition_point(|(sort, _)| *sort <= after)
    });
    let mut page = PatrolRunPage {
        runs: Vec::new(),
        next_cursor: None,
        unresolved: 0,
    };
    let mut last_listed = None;
    for (sort, row) in &candidates[first..] {
        if page.runs.len() == limit {
            page.next_cursor = last_listed.map(SortKey::to_cursor);
            break;
        }
        let member = match runs.membership(&row.key, &uploads).await? {
            Membership::Run(member) => member,
            Membership::NotRun => continue,
            Membership::Unresolved => {
                page.unresolved += 1;
                continue;
            }
        };
        let sortie = match held(&runs.index, row.key.clone()).await {
            Ok(sortie) => sortie,
            Err(RecordsError::SortieNotHeld) => continue,
            Err(error) => return Err(error),
        };
        if let Some(judgment) = runs.judgment(&sortie, &member).await? {
            page.runs.push(summary(&sortie.row, &member, &judgment)?);
            last_listed = Some(sort);
        }
    }
    Ok(Json(page))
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
    State(runs): State<PatrolRuns>,
    Path((route_key, device_id, sortie_id)): Path<(String, String, String)>,
) -> Result<Json<PatrolRun>, RecordsError> {
    let key = route_key_of(&route_key)?;
    let sortie = key_of(&device_id, &sortie_id)?;
    let uploads = runs.uploads_of(key.clone()).await?;
    Ok(Json(runs.run(&key, sortie, &uploads).await?.run))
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
    State(runs): State<PatrolRuns>,
    Path(route_key): Path<String>,
    Query(query): Query<CompareQuery>,
) -> Result<Json<PatrolCompare>, RecordsError> {
    let key = route_key_of(&route_key)?;
    let (Some(a), Some(b)) = (query.a, query.b) else {
        return Err(RecordsError::InvalidQuery);
    };
    let (a, b) = (sortie_key_of(&a)?, sortie_key_of(&b)?);
    let uploads = runs.uploads_of(key.clone()).await?;
    let a = runs.run(&key, a.clone(), &uploads).await?;
    let b = if b == a.key {
        a.clone()
    } else {
        runs.run(&key, b, &uploads).await?
    };
    let mut point_ids: Vec<&str> = Vec::new();
    for entry in a.map.iter().chain(&b.map) {
        if !point_ids.contains(&entry.point_id.as_str()) {
            point_ids.push(&entry.point_id);
        }
    }
    let points = point_ids
        .into_iter()
        .map(|point_id| ComparedPoint {
            point_id: point_id.to_owned(),
            a: a.side(point_id),
            b: b.side(point_id),
        })
        .collect();
    Ok(Json(PatrolCompare {
        route_key: key.as_str().to_owned(),
        a_photos: a.run.photos,
        b_photos: b.run.photos,
        a: a.run.summary,
        b: b.run.summary,
        points,
    }))
}

/// A photo this long after a point's last arrival is still the point's: a guess at the trigger's
/// latency.
const PHOTO_GRACE_MS: i64 = 3_000;

fn unavailable(error: &StoreError) -> RecordsError {
    tracing::warn!(%error, "patrol runs unreadable");
    RecordsError::RecordsUnavailable
}

fn route_key_of(text: &str) -> Result<RouteKey, RecordsError> {
    RouteKey::parse(text).ok_or_else(|| RecordsError::InvalidRouteKey {
        value: text.to_owned(),
    })
}

/// `device_id/sortie_id`.
fn sortie_key_of(text: &str) -> Result<SortieKey, RecordsError> {
    text.split_once('/')
        .and_then(|(device, sortie)| DeviceId::parse(device).zip(SortieId::parse(sortie)))
        .map(|(device, sortie)| SortieKey { device, sortie })
        .ok_or_else(|| RecordsError::InvalidSortieKey {
            value: text.to_owned(),
        })
}

fn not_a_run(key: &SortieKey) -> RecordsError {
    RecordsError::PatrolRunNotFound {
        device_id: key.device.to_string(),
        sortie_id: key.sortie.to_string(),
    }
}

/// Whether `row` armed while one of `uploads` was its vehicle's mission, so its plan card may
/// name it.
fn held_aboard(row: &SortieIndexRow, uploads: &[PatrolUpload]) -> bool {
    let (Some(sysid), Some(armed)) = (row.sysid, row.armed_at_ms) else {
        return false;
    };
    uploads.iter().any(|upload| {
        upload.sysid == sysid
            && upload.finished_at_ms <= armed
            && upload.until_ms.is_none_or(|until| armed < until)
    })
}

/// A sortie whose plan card names an upload of the route, with what that upload sent.
#[derive(Clone)]
struct Member {
    upload: PatrolUpload,
    items: Vec<MissionItem>,
}

enum Membership {
    Run(Member),
    NotRun,
    /// Its plan card cannot be read.
    Unresolved,
}

/// What the sortie's own files let this GCS say about the run.
enum Evidence {
    Unjudged(RunVerdict),
    /// Its dated events show no mission.
    NotFlown,
    Dated(VehicleFacts),
}

/// What reading the event file without a known boot epoch found.
enum Dating {
    Dated,
    Undated,
    Unreadable,
}

/// The (point, lap) pairs of one run.
#[derive(Clone)]
struct Judgment {
    verdict: RunVerdict,
    visits: Vec<Visit>,
    missed: Vec<MissedPoint>,
}

impl Judgment {
    fn unjudged(verdict: RunVerdict) -> Judgment {
        Judgment {
            verdict,
            visits: Vec::new(),
            missed: Vec::new(),
        }
    }
}

/// A visit and the half-open window, UTC milliseconds, its photos are taken in.
#[derive(Clone)]
struct Visit {
    point_id: String,
    lap: u16,
    from_ms: i64,
    until_ms: i64,
}

/// One run in depth, with the map its points are named by.
#[derive(Clone)]
struct Detail {
    key: SortieKey,
    run: PatrolRun,
    map: Vec<MapEntry>,
}

impl Detail {
    fn side(&self, point_id: &str) -> PointSide {
        if !self.map.iter().any(|entry| entry.point_id == point_id) {
            return PointSide::NotPlanned;
        }
        if self.run.summary.verdict != RunVerdict::Judged {
            return PointSide::Unknown;
        }
        let mut visits: Vec<PointVisit> = self
            .run
            .visits
            .iter()
            .filter(|visit| visit.point_id == point_id)
            .cloned()
            .collect();
        visits.sort_by_key(|visit| (visit.lap, visit.reached_at_ms));
        let mut missed_laps: Vec<u16> = self
            .run
            .missed
            .iter()
            .filter(|missed| missed.point_id == point_id)
            .map(|missed| missed.lap)
            .collect();
        missed_laps.sort_unstable();
        PointSide::Judged {
            visits,
            missed_laps,
        }
    }
}

impl PatrolRuns {
    async fn uploads_of(&self, key: RouteKey) -> Result<Vec<PatrolUpload>, RecordsError> {
        self.uploads.of_route(key).await.ok_or_else(|| {
            tracing::warn!("the patrol route's upload records are unreadable");
            RecordsError::RecordsUnavailable
        })
    }

    /// Whether the plan card of the sortie at `key` names one of `uploads`. An imported sortie
    /// never does: only this GCS's own upload records name an upload.
    async fn membership(
        &self,
        key: &SortieKey,
        uploads: &[PatrolUpload],
    ) -> Result<Membership, RecordsError> {
        let at = key.clone();
        let plan = self
            .index
            .read(move |conn| Ok::<_, StoreError>(lineage::plan_of(conn, &at)))
            .await
            .map_err(|error| unavailable(&error))?;
        let row = match plan {
            Ok(Some(PlanOf::Own(row))) => row,
            Ok(Some(PlanOf::Archived { .. }) | None) => return Ok(Membership::NotRun),
            Err(_) => return Ok(Membership::Unresolved),
        };
        let FlownUpload { plan, upload_id } = own_flown_upload(self.context.as_ref(), &row).await;
        Ok(match (plan, upload_id) {
            (FlownPlanAnswer::Flown(plan), Some(id)) => uploads
                .iter()
                .find(|upload| upload.id == id && Some(upload.sysid) == row.sysid)
                .map_or(Membership::NotRun, |upload| {
                    Membership::Run(Member {
                        upload: upload.clone(),
                        items: plan.items,
                    })
                }),
            (FlownPlanAnswer::Unavailable, _) => Membership::Unresolved,
            _ => Membership::NotRun,
        })
    }

    /// The run's visits and misses, `None` when its dated events show it flew no mission.
    async fn judgment(
        &self,
        sortie: &IndexedSortie,
        member: &Member,
    ) -> Result<Option<Judgment>, RecordsError> {
        Ok(match self.evidence(sortie).await? {
            Evidence::Unjudged(verdict) => Some(Judgment::unjudged(verdict)),
            Evidence::NotFlown => None,
            Evidence::Dated(facts) => {
                Some(judge(&member.upload.map, &member.items, &facts.reaches))
            }
        })
    }

    async fn evidence(&self, sortie: &IndexedSortie) -> Result<Evidence, RecordsError> {
        let Some(facts) = derived(&self.cache, sortie, series::facts).await? else {
            return Ok(Evidence::Unjudged(RunVerdict::NotReady));
        };
        let holds = |path: &str| sortie.files.iter().any(|file| file.path == path);
        if !holds(EVENTS_FILE) {
            return Ok(Evidence::Unjudged(RunVerdict::EventsMissing));
        }
        let dir = self
            .archive
            .generation_dir(&sortie.row.key, sortie.row.generation);
        let indexed = holds(CHANNEL_INDEX_FILE);
        let dating = tokio::task::spawn_blocking(move || dating(&dir, indexed))
            .await
            .map_err(|error| {
                tracing::error!(%error, "the event dating stopped");
                RecordsError::RecordsUnavailable
            })?;
        Ok(match dating {
            Dating::Unreadable => Evidence::Unjudged(RunVerdict::EventsMissing),
            Dating::Undated => Evidence::Unjudged(RunVerdict::EventsUndated),
            Dating::Dated if facts.flew_mission != Some(true) => Evidence::NotFlown,
            Dating::Dated => Evidence::Dated(facts),
        })
    }

    /// The run of route `key` the held sortie at `sortie` is, with its photos.
    async fn run(
        &self,
        key: &RouteKey,
        sortie: SortieKey,
        uploads: &[PatrolUpload],
    ) -> Result<Detail, RecordsError> {
        let held = held(&self.index, sortie.clone()).await?;
        let member = match self.membership(&sortie, uploads).await? {
            Membership::Run(member) => member,
            Membership::NotRun => return Err(not_a_run(&sortie)),
            Membership::Unresolved => return Err(RecordsError::RecordsUnavailable),
        };
        let judgment = self
            .judgment(&held, &member)
            .await?
            .ok_or_else(|| not_a_run(&sortie))?;
        let (photos, refs) = self.photos(&held, member.upload.id).await?;
        let mut visits: Vec<PointVisit> = judgment
            .visits
            .iter()
            .map(|visit| PointVisit {
                point_id: visit.point_id.clone(),
                lap: visit.lap,
                reached_at_ms: visit.from_ms,
                photos: Vec::new(),
            })
            .collect();
        let mut unplaced_photos = Vec::new();
        for (paired_at_ns, photo) in refs {
            let window = paired_at_ns.and_then(|at_ns| {
                judgment
                    .visits
                    .iter()
                    .enumerate()
                    .filter(|(_, visit)| {
                        visit.from_ms.saturating_mul(1_000_000) <= at_ns
                            && at_ns < visit.until_ms.saturating_mul(1_000_000)
                    })
                    .max_by_key(|(_, visit)| visit.from_ms)
                    .map(|(index, _)| index)
            });
            match window {
                Some(index) => visits[index].photos.push(photo),
                None => unplaced_photos.push(photo),
            }
        }
        Ok(Detail {
            key: sortie,
            run: PatrolRun {
                summary: summary(&held.row, &member, &judgment)?,
                route_key: key.as_str().to_owned(),
                laps_planned: laps_planned(&member.upload.map, &member.items),
                visits,
                missed: judgment.missed,
                photos,
                unplaced_photos,
            },
            map: member.upload.map,
        })
    }

    /// The sortie's photos, each with the UTC nanoseconds it may pair at: only a GNSS-backed
    /// clock places a photo. A capture file the archive check found missing or changed is left
    /// out, so no visit pairs it.
    async fn photos(
        &self,
        sortie: &IndexedSortie,
        upload_id: i64,
    ) -> Result<(PhotoState, Vec<(Option<i64>, PhotoRef)>), RecordsError> {
        let row = &sortie.row;
        let anchors = match (row.sysid, row.armed_at_ms, row.disarmed_at_ms) {
            (Some(sysid), Some(armed), Some(disarmed)) => self
                .index
                .read(move |conn| {
                    window_anchors(
                        conn,
                        sysid,
                        armed.saturating_sub(ANCHOR_READ_MARGIN_MS),
                        disarmed.saturating_add(ANCHOR_READ_MARGIN_MS),
                    )
                })
                .await
                .map_err(|error| unavailable(&error))?,
            _ => Vec::new(),
        };
        let mut sortie = sortie.clone();
        let dir = self
            .archive
            .generation_dir(&sortie.row.key, sortie.row.generation);
        let joined = tokio::task::spawn_blocking(move || {
            if sortie.row.archive != ArchiveState::Ok {
                sortie
                    .files
                    .retain(|file| file.role != "capture" || intact(&dir, file));
            }
            capture_join::join(&JoinInput {
                sortie,
                dir,
                cameras: Vec::new(),
                anchors,
                flown_upload_id: Some(upload_id),
            })
        })
        .await
        .map_err(|error| {
            tracing::error!(%error, "the capture join stopped");
            RecordsError::RecordsUnavailable
        })?;
        let set = match joined {
            Ok(set) => set,
            Err(error) => {
                tracing::warn!(sortie = %row.key.sortie, ?error, "patrol run photos unavailable");
                return Ok((PhotoState::Unavailable, Vec::new()));
            }
        };
        let state = if row.holding == Holding::All && row.archive == ArchiveState::Ok {
            PhotoState::Complete
        } else {
            PhotoState::Partial
        };
        let photos = set
            .records
            .into_iter()
            .map(|record| {
                let clock = record.time.map(|time| match time.source {
                    TimeSource::GnssPps => PhotoClock::GnssPps,
                    TimeSource::CompanionNtp => PhotoClock::CompanionNtp,
                    TimeSource::SystemTimeAnchor => PhotoClock::SystemTimeAnchor,
                    TimeSource::ExifClock => PhotoClock::ExifClock,
                });
                let at_ns = record.time.map(|time| time.utc_ns);
                let pairs = clock.is_some_and(|clock| clock != PhotoClock::ExifClock);
                (
                    at_ns.filter(|_| pairs),
                    PhotoRef {
                        path: record.image.name,
                        sha256: record.image.sha256,
                        taken_at_ms: at_ns.map(|ns| ns.div_euclid(1_000_000)),
                        clock,
                    },
                )
            })
            .collect();
        Ok((state, photos))
    }
}

fn summary(
    row: &SortieIndexRow,
    member: &Member,
    judgment: &Judgment,
) -> Result<PatrolRunSummary, RecordsError> {
    let (Some(sysid), Some(armed)) = (row.sysid, row.armed_at_ms) else {
        return Err(not_a_run(&row.key));
    };
    Ok(PatrolRunSummary {
        sortie: SortieKeyRef {
            device_id: row.key.device.to_string(),
            sortie_id: row.key.sortie.to_string(),
        },
        sysid: sysid.get(),
        origin: row.origin,
        upload_id: member.upload.id,
        revision: member.upload.revision,
        started_at_ms: armed,
        duration_s: row.disarmed_at_ms.map_or(0.0, |disarmed| {
            disarmed.saturating_sub(armed) as f64 / 1000.0
        }),
        verdict: judgment.verdict,
        visited: judgment.visits.len() as u32,
        missed: judgment.missed.len() as u32,
    })
}

/// Whether the archive's copy of `file` is still what the index holds.
fn intact(dir: &std::path::Path, file: &SortieFile) -> bool {
    matches!(
        hash_file(&dir.join(&file.path), file, u64::MAX, &|| false),
        Hashed::Done(None)
    )
}

/// Reads the boot epoch, and without one whether every reach and mode change is stamped in GPS
/// UTC. Blocking.
fn dating(dir: &std::path::Path, indexed: bool) -> Dating {
    let epoch = indexed
        .then(|| File::open(dir.join(CHANNEL_INDEX_FILE)).and_then(series::boot_epoch))
        .and_then(Result::ok)
        .flatten();
    if epoch.is_some() {
        return Dating::Dated;
    }
    let undated = File::open(dir.join(EVENTS_FILE))
        .and_then(|file| series::mission_events_undated(BufReader::new(file)));
    match undated {
        Ok(false) => Dating::Dated,
        Ok(true) => Dating::Undated,
        Err(_) => Dating::Unreadable,
    }
}

/// Laps the upload plans: the highest lap its map names, or for a loop its `DO_JUMP` repeat
/// plus one. `None` for a loop flown until stopped.
fn laps_planned(map: &[MapEntry], items: &[MissionItem]) -> Option<u16> {
    let loop_end = map
        .iter()
        .filter(|entry| entry.lap == MapLap::EveryLap)
        .map(|entry| entry.seq)
        .max();
    let Some(loop_end) = loop_end else {
        return map
            .iter()
            .filter_map(|entry| match entry.lap {
                MapLap::Lap { n } => Some(n),
                MapLap::EveryLap => None,
            })
            .max();
    };
    let jump = items
        .iter()
        .find(|item| u32::from(item.seq) == loop_end + 1)
        .filter(|item| item.command == MAV_CMD_DO_JUMP)?;
    (jump.param2 >= 0.0).then(|| (jump.param2 as u16).saturating_add(1))
}

/// One (point, lap) of the map and its navigation seqs, in seq order. A looped group's lap is
/// [`MapLap::EveryLap`].
struct Group<'a> {
    point_id: &'a str,
    lap: MapLap,
    seqs: Vec<i64>,
}

/// The map's groups that hold a navigation item, in map order.
fn groups<'a>(map: &'a [MapEntry], items: &[MissionItem]) -> Vec<Group<'a>> {
    let mut groups: Vec<Group<'a>> = Vec::new();
    for entry in map {
        let navigates = items
            .iter()
            .any(|item| u32::from(item.seq) == entry.seq && item.command <= MAV_CMD_NAV_LAST);
        if !navigates {
            continue;
        }
        let seq = i64::from(entry.seq);
        match groups
            .iter_mut()
            .find(|group| group.point_id == entry.point_id && group.lap == entry.lap)
        {
            Some(group) => group.seqs.push(seq),
            None => groups.push(Group {
                point_id: &entry.point_id,
                lap: entry.lap,
                seqs: vec![seq],
            }),
        }
    }
    groups
}

/// The visits and misses `reaches` show on the upload's map. Items before the first reach were
/// skipped by a resume and are neither visited nor missed. A loop's k-th time round is lap k,
/// so a loop with one navigation item, whose arrivals fold into one, or one resumed past its
/// first item cannot be numbered.
fn judge(map: &[MapEntry], items: &[MissionItem], reaches: &[ItemReached]) -> Judgment {
    let mut reaches = reaches.to_vec();
    reaches.sort_by_key(|reach| reach.at_ms);
    let start = reaches
        .iter()
        .find(|reach| items.iter().any(|item| i64::from(item.seq) == reach.seq))
        .map(|reach| reach.seq);
    let window = |seqs: &[i64], first: usize, last: usize| {
        let from_ms = reaches[first].at_ms;
        let grace = reaches[last]
            .at_ms
            .max(from_ms)
            .saturating_add(PHOTO_GRACE_MS);
        let until_ms = reaches[first + 1..]
            .iter()
            .find(|next| !seqs.contains(&next.seq))
            .map_or(grace, |next| next.at_ms.min(grace));
        (from_ms, until_ms)
    };
    let visit = |group: &Group<'_>, lap: u16, (first, last): (usize, usize)| {
        let (from_ms, until_ms) = window(&group.seqs, first, last);
        Visit {
            point_id: group.point_id.to_owned(),
            lap,
            from_ms,
            until_ms,
        }
    };
    let missed = |group: &Group<'_>, lap: u16| MissedPoint {
        point_id: group.point_id.to_owned(),
        lap,
    };
    let (looped, unrolled): (Vec<Group<'_>>, Vec<Group<'_>>) = groups(map, items)
        .into_iter()
        .partition(|group| group.lap == MapLap::EveryLap);
    let mut judgment = Judgment::unjudged(RunVerdict::Judged);

    for group in &unrolled {
        let MapLap::Lap { n } = group.lap else {
            continue;
        };
        let mut hits = (0..reaches.len()).filter(|&i| group.seqs.contains(&reaches[i].seq));
        match hits.next() {
            Some(first) => {
                let last = hits.next_back().unwrap_or(first);
                judgment.visits.push(visit(group, n, (first, last)));
            }
            None if start.is_none_or(|start| group.seqs.iter().any(|&seq| seq >= start)) => {
                judgment.missed.push(missed(group, n));
            }
            None => {}
        }
    }

    if !looped.is_empty() {
        let mut loop_seqs: Vec<i64> = looped.iter().flat_map(|group| group.seqs.clone()).collect();
        loop_seqs.sort_unstable();
        if loop_seqs.len() < 2 || start.is_some_and(|start| start > loop_seqs[0]) {
            return Judgment::unjudged(RunVerdict::LapsUncountable);
        }
        let mut arrivals: Vec<(usize, u16, (usize, usize))> = Vec::new();
        let (mut lap, mut previous) = (0u16, None);
        for (i, reach) in reaches.iter().enumerate() {
            let Some(group) = looped
                .iter()
                .position(|group| group.seqs.contains(&reach.seq))
            else {
                continue;
            };
            if previous.is_none_or(|previous| reach.seq < previous) {
                lap = lap.saturating_add(1);
            }
            previous = Some(reach.seq);
            match arrivals
                .iter_mut()
                .find(|(g, l, _)| *g == group && *l == lap)
            {
                Some((_, _, (_, last))) => *last = i,
                None => arrivals.push((group, lap, (i, i))),
            }
        }
        for (group, lap, span) in &arrivals {
            judgment.visits.push(visit(&looped[*group], *lap, *span));
        }
        let expected = laps_planned(map, items).unwrap_or(lap);
        for n in 1..=expected {
            for (g, group) in looped.iter().enumerate() {
                if !arrivals.iter().any(|(at, l, _)| *at == g && *l == n) {
                    judgment.missed.push(missed(group, n));
                }
            }
        }
    }
    judgment.visits.sort_by_key(|visit| visit.from_ms);
    judgment
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAYPOINT: u16 = 16;
    const LOITER_TIME: u16 = 19;

    fn item(seq: u16, command: u16, param2: f64) -> MissionItem {
        MissionItem {
            seq,
            frame: 3,
            command,
            current: 0,
            autocontinue: 1,
            param1: 0.0,
            param2,
            param3: 0.0,
            param4: 0.0,
            x: 0,
            y: 0,
            z: 20.0,
            mission_type: 0,
        }
    }

    fn entry(seq: u32, point_id: &str) -> MapEntry {
        MapEntry {
            seq,
            point_id: point_id.to_owned(),
            lap: MapLap::EveryLap,
        }
    }

    fn reaches(seqs: &[i64]) -> Vec<ItemReached> {
        seqs.iter()
            .enumerate()
            .map(|(i, &seq)| ItemReached {
                at_ms: i as i64 * 10_000,
                seq,
            })
            .collect()
    }

    fn laps(judgment: &Judgment) -> Vec<(&str, u16)> {
        judgment
            .visits
            .iter()
            .map(|visit| (visit.point_id.as_str(), visit.lap))
            .collect()
    }

    #[test]
    fn a_repeat_split_by_a_foreign_reach_is_one_arrival() {
        let items = [
            item(1, WAYPOINT, 0.0),
            item(2, WAYPOINT, 0.0),
            item(3, MAV_CMD_DO_JUMP, 1.0),
        ];
        let map = [entry(1, "A"), entry(2, "B")];
        let judgment = judge(&map, &items, &reaches(&[1, 42, 1, 2, 1, 2]));
        assert_eq!(judgment.verdict, RunVerdict::Judged);
        assert_eq!(laps(&judgment), [("A", 1), ("B", 1), ("A", 2), ("B", 2)]);
        assert_eq!(judgment.missed, []);
        assert_eq!(
            judgment.visits[0].until_ms, 10_000,
            "A's window ends at the foreign reach"
        );
    }

    #[test]
    fn a_repeated_reach_of_a_written_out_lap_is_one_visit() {
        let items = [item(1, WAYPOINT, 0.0), item(2, WAYPOINT, 0.0)];
        let map = [
            MapEntry {
                seq: 1,
                point_id: "A".to_owned(),
                lap: MapLap::Lap { n: 1 },
            },
            MapEntry {
                seq: 2,
                point_id: "A".to_owned(),
                lap: MapLap::Lap { n: 2 },
            },
        ];
        let judgment = judge(&map, &items, &reaches(&[1, 42, 1, 2]));
        assert_eq!(laps(&judgment), [("A", 1), ("A", 2)]);
        assert_eq!(judgment.missed, []);
        assert_eq!(
            judgment.visits[0].from_ms, 0,
            "the first reach dates the visit"
        );
    }

    #[test]
    fn a_dwelling_point_alone_in_a_loop_counts_its_laps() {
        let items = [
            item(1, WAYPOINT, 0.0),
            item(2, LOITER_TIME, 0.0),
            item(3, MAV_CMD_DO_JUMP, 2.0),
        ];
        let map = [entry(1, "A"), entry(2, "A")];
        let judgment = judge(&map, &items, &reaches(&[1, 2, 1, 2]));
        assert_eq!(laps(&judgment), [("A", 1), ("A", 2)]);
        assert_eq!(
            judgment.missed,
            [MissedPoint {
                point_id: "A".to_owned(),
                lap: 3
            }]
        );
        assert_eq!(laps_planned(&map, &items), Some(3));
    }

    #[test]
    fn a_loop_without_its_jump_plans_no_count() {
        let items = [item(1, WAYPOINT, 0.0), item(2, WAYPOINT, 0.0)];
        assert_eq!(laps_planned(&[entry(1, "A"), entry(2, "B")], &items), None);
    }

    #[test]
    fn route_keys_are_32_lowercase_hex_digits() {
        assert!(RouteKey::parse("0123456789abcdef0123456789abcdef").is_some());
        for bad in [
            "",
            "0123456789ABCDEF0123456789ABCDEF",
            "0123456789abcdef0123456789abcde",
            "0123456789abcdef0123456789abcdeg",
        ] {
            assert!(RouteKey::parse(bad).is_none(), "{bad}");
        }
    }
}
