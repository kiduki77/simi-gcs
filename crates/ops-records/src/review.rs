//! One held sortie in depth (spec REC-06..REC-10): what its files say, the plan it flew, its time
//! series, its terrain clearance and its inefficient stretches. Every route reads the index and
//! the derived cache; none reads the archive. A sortie the cache has not derived yet answers
//! `not_ready`, never an empty flight.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use record_api::archive::{ContextPart, ContextStatus, FlownPlan};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use simi_store::rusqlite::{Connection, OptionalExtension, params};
use simi_store::{Durability, Store, StoreError};
use utoipa::{IntoParams, ToSchema};

use crate::archive_io::{ContextPort, FlownPlanAnswer};
use crate::cache::SortieCache;
use crate::clearance::{self, Fix, SortieTerrain, TerrainClearance};
use crate::index::{self, DeviceId, EndReason, IndexedSortie, SortieId, SortieKey};
use crate::inefficiency::{
    self, PlanRoute, PlanStep, RouteCheck, SegmentKind, StepKind, TrackPoint,
};
use crate::lineage::{self, HeldPlan, Unreadable};
use crate::series::{
    self, ChannelName, ChannelSeries, ChannelState, ItemReached, PositionSample, StatusSample,
    VehicleEvent, VehicleFacts, VelocitySample,
};
use crate::{RecordOrigin, RecordsError};

/// Old `DEFAULT_TRACK_POINTS` and `MAX_TRACK_POINTS`.
const DEFAULT_POINTS: u32 = 1500;
const MAX_POINTS: u32 = 20_000;
/// The track the clearance samples, as the old terrain routes read it.
const CLEARANCE_POINTS: usize = 1500;
/// The track the inefficiency reads: as dense as any answer.
const INEFFICIENCY_POINTS: usize = MAX_POINTS as usize;
/// Old `DEFAULT_GRID_CELLS` and `MAX_GRID_CELLS`.
const DEFAULT_CELLS: u32 = 96;
const MAX_CELLS: u32 = 192;
/// Stretches beyond this many keep the longest. Old `MAX_EFFICIENCY_SEGMENTS`.
const MAX_SEGMENTS: usize = 40;
/// Navigation commands are 16 to 95; the rest name no place the vehicle reaches.
pub(crate) const MAV_CMD_NAV_LAST: u16 = 95;
const MAV_CMD_NAV_WAYPOINT: u16 = 16;
const MAV_CMD_NAV_LOITER: [u16; 4] = [17, 18, 19, 31];
const MAV_CMD_NAV_RETURN_TO_LAUNCH: u16 = 20;
const MAV_CMD_NAV_LAND: u16 = 21;
const MAV_CMD_NAV_DELAY: u16 = 93;
pub(crate) const MAV_CMD_DO_JUMP: u16 = 177;

#[derive(Clone)]
pub(crate) struct Review {
    pub(crate) index: Store,
    pub(crate) cache: SortieCache,
    pub(crate) context: Arc<dyn ContextPort>,
    pub(crate) terrain: Arc<dyn SortieTerrain>,
}

pub(crate) fn key_of(device_id: &str, sortie_id: &str) -> Result<SortieKey, RecordsError> {
    DeviceId::parse(device_id)
        .zip(SortieId::parse(sortie_id))
        .map(|(device, sortie)| SortieKey { device, sortie })
        .ok_or(RecordsError::SortieNotHeld)
}

pub(crate) async fn held(index: &Store, key: SortieKey) -> Result<IndexedSortie, RecordsError> {
    index
        .read(move |conn| index::get(conn, &key))
        .await
        .map_err(|error| {
            tracing::warn!(%error, "sortie index unreadable");
            RecordsError::RecordsUnavailable
        })?
        .ok_or(RecordsError::SortieNotHeld)
}

/// Reads derived rows of `sortie` at its held generation.
pub(crate) async fn derived<T: Send + 'static>(
    cache: &SortieCache,
    sortie: &IndexedSortie,
    read: impl FnOnce(&Connection, &IndexedSortie) -> Result<T, StoreError> + Send + 'static,
) -> Result<T, RecordsError> {
    let sortie = sortie.clone();
    cache
        .store()
        .read(move |conn| read(conn, &sortie))
        .await
        .map_err(|error| {
            tracing::warn!(%error, "sortie cache unreadable");
            RecordsError::RecordsUnavailable
        })
}

// --- detail -------------------------------------------------------------------------------------

/// A file the archive holds for the sortie.
#[derive(Debug, Serialize, ToSchema)]
pub struct HeldFile {
    pub path: String,
    pub role: String,
    pub bytes: u64,
}

/// What the sortie's own files state, once the cache has derived them.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SortieFacts {
    Ready {
        channel_state: ChannelState,
        /// The vehicle's events, in time order.
        events: Vec<VehicleEvent>,
        /// Mission items reached, in time order.
        reaches: Vec<ItemReached>,
        /// Whether it ran a mission. `null` when its files cannot tell.
        flew_mission: Option<bool>,
    },
    /// Not derived yet, or the archive check found its files missing.
    NotReady,
}

/// One event the GCS recorded about the vehicle during the sortie.
#[derive(Debug, Serialize, ToSchema)]
pub struct SortieGcsEvent {
    /// UTC milliseconds.
    pub at_ms: i64,
    /// The GCS event kind. An imported sortie may carry kinds of another GCS version.
    pub kind: String,
    pub origin: RecordOrigin,
    #[schema(value_type = Object)]
    pub params: Value,
}

/// The GCS's own events about the vehicle between arm and disarm.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SortieGcsEvents {
    /// In time order. An imported sortie lists what its archive carried.
    Listed { events: Vec<SortieGcsEvent> },
    /// The sortie has no sysid or no arm time to bound the window.
    NoWindow,
    /// The imported archive did not carry them.
    NotIncluded,
}

/// The detail parts of `GET /sorties/{device_id}/{sortie_id}` beyond the summary.
pub(crate) struct DetailParts {
    pub(crate) files: Vec<HeldFile>,
    pub(crate) facts: SortieFacts,
    pub(crate) gcs_events: SortieGcsEvents,
}

pub(crate) async fn detail_parts(
    index: &Store,
    cache: &SortieCache,
    sortie: &IndexedSortie,
) -> Result<DetailParts, RecordsError> {
    let facts = match derived(cache, sortie, series::facts).await? {
        Some(facts) => SortieFacts::Ready {
            channel_state: facts.channel_state,
            events: facts.events,
            reaches: facts.reaches,
            flew_mission: facts.flew_mission,
        },
        None => SortieFacts::NotReady,
    };
    let row = sortie.clone();
    let gcs_events = index
        .read(move |conn| gcs_events(conn, &row))
        .await
        .map_err(|_| RecordsError::RecordsUnavailable)?;
    Ok(DetailParts {
        files: sortie
            .files
            .iter()
            .map(|file| HeldFile {
                path: file.path.clone(),
                role: file.role.clone(),
                bytes: file.bytes,
            })
            .collect(),
        facts,
        gcs_events,
    })
}

fn gcs_events(conn: &Connection, sortie: &IndexedSortie) -> Result<SortieGcsEvents, Unreadable> {
    let key = &sortie.row.key;
    let archived = conn
        .query_row(
            "SELECT json_extract(sortie_json, '$.context.gcs_events'), gcs_events
             FROM sortie_context WHERE device_id = ?1 AND sortie_id = ?2 AND generation = ?3",
            params![
                key.device.as_str(),
                key.sortie.as_str(),
                index::generation_column(sortie.row.generation)?
            ],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            },
        )
        .optional()
        .map_err(StoreError::from)?;
    let lines = match archived {
        Some((part, text)) => {
            let part: Option<ContextPart> = part.and_then(|part| serde_json::from_str(&part).ok());
            match (part.map(|part| part.status), text) {
                (Some(ContextStatus::Included), Some(text)) => {
                    crate::archive_io::parse_events(&text).ok_or(Unreadable)?
                }
                _ => return Ok(SortieGcsEvents::NotIncluded),
            }
        }
        None => {
            let (Some(sysid), Some(armed)) = (sortie.row.sysid, sortie.row.armed_at_ms) else {
                return Ok(SortieGcsEvents::NoWindow);
            };
            let end = sortie.row.disarmed_at_ms.unwrap_or(armed).max(armed);
            crate::archive_io::window_events(conn, sysid, armed, end)?
        }
    };
    Ok(SortieGcsEvents::Listed {
        events: lines
            .into_iter()
            .map(|line| SortieGcsEvent {
                at_ms: line.at_wall,
                kind: line.kind,
                origin: crate::archive_io::record_origin(line.origin),
                params: line.params,
            })
            .collect(),
    })
}

// --- flown plan ---------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlanFirmware {
    Ardupilot,
    Px4,
}

/// A mission library revision, as `/lineage/mission_revision/{mission_key}.{revision}` names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct PlanRevision {
    pub mission_key: String,
    pub revision: u32,
}

/// One `MISSION_ITEM_INT` as uploaded. A float that is not a number ("leave as is") is `null`.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PlanItem {
    pub seq: u16,
    pub frame: u8,
    pub command: u16,
    pub current: u8,
    pub autocontinue: u8,
    pub param1: Option<f64>,
    pub param2: Option<f64>,
    pub param3: Option<f64>,
    pub param4: Option<f64>,
    /// Latitude times 1e7 in a global frame.
    pub x: i32,
    /// Longitude times 1e7 in a global frame.
    pub y: i32,
    pub z: Option<f64>,
    pub mission_type: u8,
}

/// How far the flight got through the plan.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PlanProgress {
    Counted {
        /// Items of the plan, without ArduPilot's home.
        item_count: u32,
        /// Items the vehicle reports reaching: navigation items except delays. The denominator.
        reachable_item_count: u32,
        /// Arrivals, a DO_JUMP loop counted each time round, so it can exceed the plan.
        reach_count: u32,
        /// The plan ended in RTL or land, the vehicle was on it and the sortie ended at disarm.
        /// That last item reports no arrival of its own.
        final_return_executed: bool,
    },
    /// The sortie's files are not derived yet.
    NotReady,
}

/// The mission card: the plan the sortie flew.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum FlownPlanCard {
    Flown {
        firmware: PlanFirmware,
        /// UTC milliseconds.
        uploaded_at_ms: i64,
        /// The library revision it was uploaded from. `null` for a plan never saved.
        source: Option<PlanRevision>,
        /// Whether `source` is a revision this GCS's library holds, so the card can open it.
        in_library: bool,
        /// The upload record it was sent in (`GET /vehicles/{sysid}/mission/uploads`). `null` for
        /// an imported sortie.
        upload_id: Option<i64>,
        items: Vec<PlanItem>,
        progress: PlanProgress,
    },
    /// No plan was uploaded for the flight, or it never ran a mission.
    NoPlan,
    /// Nobody can say which plan it flew.
    Unavailable,
}

/// The plan `sortie` flew, `NoPlan` when its files show it never ran a mission.
async fn plan_of(
    review: &Review,
    sortie: &IndexedSortie,
    facts: Option<&VehicleFacts>,
) -> Result<HeldPlan, RecordsError> {
    let key = sortie.row.key.clone();
    let plan = review
        .index
        .read(move |conn| Ok::<_, StoreError>(lineage::plan_of(conn, &key)))
        .await
        .map_err(|_| RecordsError::RecordsUnavailable)?
        .map_err(|_| RecordsError::RecordsUnavailable)?
        .ok_or(RecordsError::SortieNotHeld)?;
    if facts.is_some_and(|facts| facts.flew_mission == Some(false)) {
        return Ok(HeldPlan {
            plan: FlownPlanAnswer::NoPlan,
            in_library: false,
            upload_id: None,
        });
    }
    Ok(lineage::flown_plan(review.context.as_ref(), plan).await)
}

/// ArduPilot uploads its home as seq 0; its plan starts at seq 1.
fn is_home(plan: &FlownPlan, item: &record_api::archive::MissionItem) -> bool {
    plan.firmware == record_api::archive::Firmware::Ardupilot && item.seq == 0
}

fn progress(plan: &FlownPlan, facts: &VehicleFacts, end: EndReason) -> PlanProgress {
    let items: Vec<&record_api::archive::MissionItem> = plan
        .items
        .iter()
        .filter(|item| !is_home(plan, item))
        .collect();
    let reachable = items
        .iter()
        .filter(|item| item.command <= MAV_CMD_NAV_LAST && item.command != MAV_CMD_NAV_DELAY)
        .count();
    let executed = end == EndReason::Disarm
        && items.last().is_some_and(|last| {
            [MAV_CMD_NAV_RETURN_TO_LAUNCH, MAV_CMD_NAV_LAND].contains(&last.command)
                && facts.mission_seqs.contains(&i64::from(last.seq))
                && facts
                    .reaches
                    .iter()
                    .all(|reach| reach.seq != i64::from(last.seq))
        });
    PlanProgress::Counted {
        item_count: items.len() as u32,
        reachable_item_count: reachable as u32,
        reach_count: (facts.reaches.len() + usize::from(executed)) as u32,
        final_return_executed: executed,
    }
}

#[utoipa::path(get, path = "/sorties/{device_id}/{sortie_id}/flown-plan",
    params(("device_id" = String, Path), ("sortie_id" = String, Path)),
    responses(
        (status = 200, body = FlownPlanCard),
        (status = 404, description = "sortie_not_held"),
        (status = 503, description = "records_unavailable"),
    ))]
pub(crate) async fn flown_plan(
    State(review): State<Review>,
    Path((device_id, sortie_id)): Path<(String, String)>,
) -> Result<Json<FlownPlanCard>, RecordsError> {
    let sortie = held(&review.index, key_of(&device_id, &sortie_id)?).await?;
    let facts = derived(&review.cache, &sortie, series::facts).await?;
    let HeldPlan {
        plan: answer,
        in_library,
        upload_id,
    } = plan_of(&review, &sortie, facts.as_ref()).await?;
    let number = |value: f64| (!value.is_nan()).then_some(value);
    Ok(Json(match answer {
        FlownPlanAnswer::Flown(plan) => FlownPlanCard::Flown {
            firmware: match plan.firmware {
                record_api::archive::Firmware::Ardupilot => PlanFirmware::Ardupilot,
                record_api::archive::Firmware::Px4 => PlanFirmware::Px4,
            },
            uploaded_at_ms: plan.uploaded_at_ms,
            source: plan.source.as_ref().map(|source| PlanRevision {
                mission_key: source.library_key.clone(),
                revision: source.revision,
            }),
            in_library: in_library && plan.source.is_some(),
            upload_id,
            progress: match &facts {
                Some(facts) => progress(&plan, facts, sortie.row.end),
                None => PlanProgress::NotReady,
            },
            items: plan
                .items
                .iter()
                .map(|item| PlanItem {
                    seq: item.seq,
                    frame: item.frame,
                    command: item.command,
                    current: item.current,
                    autocontinue: item.autocontinue,
                    param1: number(item.param1),
                    param2: number(item.param2),
                    param3: number(item.param3),
                    param4: number(item.param4),
                    x: item.x,
                    y: item.y,
                    z: number(item.z),
                    mission_type: item.mission_type,
                })
                .collect(),
        },
        FlownPlanAnswer::NoPlan => FlownPlanCard::NoPlan,
        FlownPlanAnswer::Unavailable => FlownPlanCard::Unavailable,
    }))
}

// --- channels -----------------------------------------------------------------------------------

/// One channel of the sortie, thinned to at most `max_points` samples.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ChannelAnswer {
    Ready {
        /// Samples the channel holds. Thinning hides peaks, so it is never left out.
        total: u64,
        /// Every `stride`th sample from the first is served.
        stride: u64,
        series: ChannelSeries,
    },
    /// The sortie holds no such channel.
    NotHeld,
    /// Not derived yet, or the archive check found its files missing.
    NotReady,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct ChannelQuery {
    /// 1 to 20000. Default 1500.
    max_points: Option<u32>,
}

fn stride(total: usize, max_points: usize) -> usize {
    if total <= max_points {
        1
    } else {
        total.div_ceil(max_points)
    }
}

#[utoipa::path(get, path = "/sorties/{device_id}/{sortie_id}/channels/{name}",
    params(
        ("device_id" = String, Path),
        ("sortie_id" = String, Path),
        ("name" = inline(ChannelName), Path),
        ChannelQuery,
    ),
    responses(
        (status = 200, body = ChannelAnswer),
        (status = 404, description = "sortie_not_held"),
        (status = 400, description = "invalid_query"),
        (status = 503, description = "records_unavailable"),
    ))]
pub(crate) async fn sortie_channel(
    State(review): State<Review>,
    Path((device_id, sortie_id, name)): Path<(String, String, String)>,
    Query(query): Query<ChannelQuery>,
) -> Result<Json<ChannelAnswer>, RecordsError> {
    let name = ChannelName::parse(&name).ok_or(RecordsError::InvalidQuery)?;
    let max_points = query.max_points.unwrap_or(DEFAULT_POINTS);
    if !(1..=MAX_POINTS).contains(&max_points) {
        return Err(RecordsError::InvalidQuery);
    }
    let sortie = held(&review.index, key_of(&device_id, &sortie_id)?).await?;
    let found = derived(&review.cache, &sortie, move |conn, sortie| {
        Ok(match series::facts(conn, sortie)? {
            None => None,
            Some(_) => Some(series::channel(conn, sortie, name)?),
        })
    })
    .await?;
    Ok(Json(match found {
        None => ChannelAnswer::NotReady,
        Some(None) => ChannelAnswer::NotHeld,
        Some(Some(series)) => {
            let total = series.len();
            let stride = stride(total, max_points as usize);
            ChannelAnswer::Ready {
                total: total as u64,
                stride: stride as u64,
                series: series.thinned(stride),
            }
        }
    }))
}

/// The position samples picked at `stride`, each with the velocity and status samples the vehicle
/// had by then. A following channel is read at the latest position time seen so far, not at the
/// picked sample's own (old `sample_track`).
fn merged_track(
    position: &[PositionSample],
    velocity: &[VelocitySample],
    status: &[StatusSample],
    max_points: usize,
) -> Vec<TrackPoint> {
    let stride = stride(position.len(), max_points);
    let mut latest = i64::MIN;
    let mut bounds = Vec::new();
    for (i, sample) in position.iter().enumerate() {
        latest = latest.max(sample.t_ms);
        if i % stride == 0 {
            bounds.push((i, latest));
        }
    }
    let (mut speed_at, mut status_at) = (0, 0);
    bounds
        .into_iter()
        .map(|(i, bound)| {
            while speed_at < velocity.len() && velocity[speed_at].t_ms <= bound {
                speed_at += 1;
            }
            while status_at < status.len() && status[status_at].t_ms <= bound {
                status_at += 1;
            }
            let sample = &position[i];
            let state = status_at.checked_sub(1).map(|row| &status[row]);
            TrackPoint {
                at_ms: sample.t_ms,
                lat: sample.lat,
                lon: sample.lon,
                alt_rel_m: sample.alt_rel_m,
                ground_speed_m_s: speed_at
                    .checked_sub(1)
                    .and_then(|row| velocity[row].ground_speed_m_s),
                armed: state.and_then(|state| state.armed),
                mode: state.and_then(|state| state.mode.clone()),
            }
        })
        .collect()
}

/// The facts and the merged track of `sortie`, or `None` when the cache has not derived it.
async fn track(
    cache: &SortieCache,
    sortie: &IndexedSortie,
    max_points: usize,
) -> Result<Option<(VehicleFacts, Vec<TrackPoint>)>, RecordsError> {
    derived(cache, sortie, move |conn, sortie| {
        let Some(facts) = series::facts(conn, sortie)? else {
            return Ok(None);
        };
        let read = |name| series::channel(conn, sortie, name);
        let position = match read(ChannelName::Position)? {
            Some(ChannelSeries::Position(samples)) => samples,
            _ => Vec::new(),
        };
        let velocity = match read(ChannelName::Velocity)? {
            Some(ChannelSeries::Velocity(samples)) => samples,
            _ => Vec::new(),
        };
        let status = match read(ChannelName::Status)? {
            Some(ChannelSeries::Status(samples)) => samples,
            _ => Vec::new(),
        };
        Ok(Some((
            facts,
            merged_track(&position, &velocity, &status, max_points),
        )))
    })
    .await
}

// --- terrain clearance --------------------------------------------------------------------------

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct ClearanceQuery {
    /// Points a side of the 3D surface, 2 to 192. Default 96.
    cells: Option<u32>,
}

#[utoipa::path(get, path = "/sorties/{device_id}/{sortie_id}/terrain-clearance",
    params(("device_id" = String, Path), ("sortie_id" = String, Path), ClearanceQuery),
    responses(
        (status = 200, body = TerrainClearance),
        (status = 404, description = "sortie_not_held"),
        (status = 400, description = "invalid_query"),
        (status = 503, description = "records_unavailable"),
    ))]
pub(crate) async fn terrain_clearance(
    State(review): State<Review>,
    Path((device_id, sortie_id)): Path<(String, String)>,
    Query(query): Query<ClearanceQuery>,
) -> Result<Json<TerrainClearance>, RecordsError> {
    let cells = query.cells.unwrap_or(DEFAULT_CELLS);
    if !(2..=MAX_CELLS).contains(&cells) {
        return Err(RecordsError::InvalidQuery);
    }
    let sortie = held(&review.index, key_of(&device_id, &sortie_id)?).await?;
    let sources_key = review.terrain.sources_key().await;
    let wanted = sources_key.clone();
    if let Some(answer) = derived(&review.cache, &sortie, move |conn, sortie| {
        clearance::kept(conn, sortie, cells, &wanted)
    })
    .await?
    {
        return Ok(Json(answer));
    }
    let Some((_, points)) = track(&review.cache, &sortie, CLEARANCE_POINTS).await? else {
        return Ok(Json(TerrainClearance::NotReady));
    };
    let fixes: Vec<Fix> = points
        .iter()
        .map(|point| Fix {
            at_ms: point.at_ms,
            lat: point.lat,
            lon: point.lon,
            alt_rel_m: point.alt_rel_m,
        })
        .collect();
    let (answer, settled) = clearance::clearance(review.terrain.as_ref(), &fixes, cells).await;
    if settled {
        let kept = answer.clone();
        let written = review
            .cache
            .store()
            .write(Durability::Normal, move |tx| {
                clearance::keep(tx, &sortie, cells, &sources_key, &kept)
            })
            .await;
        if let Err(error) = written {
            tracing::warn!(%error, "a terrain clearance could not be kept");
        }
    }
    Ok(Json(answer))
}

// --- inefficiency -------------------------------------------------------------------------------

/// One inefficient stretch, as fact. Why it happened is not known.
#[derive(Debug, Serialize, ToSchema)]
pub struct InefficientSegment {
    /// `<kind>-<n>`, numbered per kind in time order before any is left out.
    pub segment_id: String,
    pub kind: SegmentKind,
    /// UTC milliseconds.
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub duration_s: f64,
    /// Horizontal distance flown inside the stretch.
    pub distance_m: f64,
    /// `backtrack`: the retraced length. `off_route`: the farthest distance from the plan line.
    /// `altitude_churn`: the summed climbs and sinks. `null` for `hover`.
    pub measure_m: Option<f64>,
    /// `hover` only: whether it stopped where the plan holds. `null` without a plan.
    pub planned_hold: Option<bool>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum InefficiencyAnswer {
    Ready {
        /// Located samples read. 0 means no track to look at, not a clean flight.
        sample_count: u64,
        airborne_s: f64,
        flown_distance_m: f64,
        /// `null` when there is no plan line to compare with; `route_check` says why.
        planned_distance_m: Option<f64>,
        route_check: RouteCheck,
        /// Every stretch found, kept or not.
        segment_total: u64,
        /// The 40 longest at most, in time order.
        segments: Vec<InefficientSegment>,
    },
    /// Not derived yet, or the archive check found its files missing.
    NotReady,
}

/// The plan as steps the inefficiency reads: ArduPilot's home left out, a position only for a
/// navigation item that names a place.
fn plan_steps(plan: &FlownPlan) -> Vec<PlanStep> {
    plan.items
        .iter()
        .filter(|item| !is_home(plan, item))
        .map(|item| PlanStep {
            kind: match item.command {
                MAV_CMD_DO_JUMP => StepKind::DoJump,
                command if MAV_CMD_NAV_LOITER.contains(&command) => StepKind::Loiter,
                MAV_CMD_NAV_RETURN_TO_LAUNCH => StepKind::Rtl,
                _ => StepKind::Other,
            },
            position: (item.command <= MAV_CMD_NAV_LAST
                && item.command != MAV_CMD_NAV_RETURN_TO_LAUNCH
                && (item.x, item.y) != (0, 0))
                .then(|| (f64::from(item.x) / 1e7, f64::from(item.y) / 1e7)),
            hold_s: (item.command == MAV_CMD_NAV_WAYPOINT).then_some(item.param1),
        })
        .collect()
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

#[utoipa::path(get, path = "/sorties/{device_id}/{sortie_id}/inefficiency",
    params(("device_id" = String, Path), ("sortie_id" = String, Path)),
    responses(
        (status = 200, body = InefficiencyAnswer),
        (status = 404, description = "sortie_not_held"),
        (status = 503, description = "records_unavailable"),
    ))]
pub(crate) async fn sortie_inefficiency(
    State(review): State<Review>,
    Path((device_id, sortie_id)): Path<(String, String)>,
) -> Result<Json<InefficiencyAnswer>, RecordsError> {
    let sortie = held(&review.index, key_of(&device_id, &sortie_id)?).await?;
    let Some((facts, points)) = track(&review.cache, &sortie, INEFFICIENCY_POINTS).await? else {
        return Ok(Json(InefficiencyAnswer::NotReady));
    };
    let answer = plan_of(&review, &sortie, Some(&facts)).await?.plan;
    let steps;
    let route = match &answer {
        FlownPlanAnswer::Flown(plan) => {
            steps = plan_steps(plan);
            PlanRoute::Steps(&steps)
        }
        FlownPlanAnswer::NoPlan => PlanRoute::NoPlan,
        FlownPlanAnswer::Unavailable => PlanRoute::Unavailable,
    };
    let analysis = inefficiency::analyze(&points, route);
    let mut counts = std::collections::HashMap::new();
    let mut numbered: Vec<(String, inefficiency::Segment)> = analysis
        .segments
        .into_iter()
        .map(|segment| {
            let n = counts.entry(segment.kind).or_insert(0u32);
            *n += 1;
            (format!("{}-{n}", segment.kind.as_str()), segment)
        })
        .collect();
    let total = numbered.len();
    numbered.sort_by(|a, b| b.1.duration_s.total_cmp(&a.1.duration_s));
    numbered.truncate(MAX_SEGMENTS);
    numbered.sort_by(|a, b| a.1.started_at_ms.total_cmp(&b.1.started_at_ms));
    Ok(Json(InefficiencyAnswer::Ready {
        sample_count: analysis.sample_count as u64,
        airborne_s: round1(analysis.airborne_s),
        flown_distance_m: round1(analysis.flown_distance_m),
        planned_distance_m: analysis.planned_distance_m.map(round1),
        route_check: analysis.route_check,
        segment_total: total as u64,
        segments: numbered
            .into_iter()
            .map(|(segment_id, segment)| InefficientSegment {
                segment_id,
                kind: segment.kind,
                started_at_ms: segment.started_at_ms.floor() as i64,
                ended_at_ms: segment.ended_at_ms.floor() as i64,
                duration_s: round1(segment.duration_s),
                distance_m: round1(segment.distance_m),
                measure_m: segment.measure_m.map(round1),
                planned_hold: segment.planned_hold,
            })
            .collect(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn position(t_ms: i64) -> PositionSample {
        PositionSample {
            t_ms,
            lat: Some(37.0),
            lon: Some(127.0),
            alt_rel_m: Some(10.0),
        }
    }

    #[test]
    fn following_channels_are_read_at_the_latest_position_time() {
        let position: Vec<PositionSample> = [10, 30, 20, 40].into_iter().map(position).collect();
        let velocity = vec![
            VelocitySample {
                t_ms: 15,
                ground_speed_m_s: Some(1.0),
            },
            VelocitySample {
                t_ms: 25,
                ground_speed_m_s: Some(2.0),
            },
        ];
        let status = vec![StatusSample {
            t_ms: 35,
            armed: Some(true),
            mode: Some("auto_mission".to_owned()),
        }];
        let track = merged_track(&position, &velocity, &status, 10);
        let speeds: Vec<Option<f64>> = track.iter().map(|p| p.ground_speed_m_s).collect();
        assert_eq!(speeds, [None, Some(2.0), Some(2.0), Some(2.0)]);
        assert_eq!(
            track[2].armed, None,
            "the sample at 20 follows one already seen at 30"
        );
        assert_eq!(track[3].armed, Some(true));

        let thinned = merged_track(&position, &velocity, &status, 2);
        assert_eq!(
            thinned.iter().map(|p| p.at_ms).collect::<Vec<_>>(),
            [10, 20]
        );
        assert_eq!(thinned[1].ground_speed_m_s, Some(2.0));
    }

    fn item(
        seq: u16,
        command: u16,
        x: i32,
        y: i32,
        param1: f64,
    ) -> record_api::archive::MissionItem {
        record_api::archive::MissionItem {
            seq,
            frame: 3,
            command,
            current: 0,
            autocontinue: 1,
            param1,
            param2: 0.0,
            param3: 0.0,
            param4: 0.0,
            x,
            y,
            z: 30.0,
            mission_type: 0,
        }
    }

    fn plan(
        firmware: record_api::archive::Firmware,
        items: Vec<record_api::archive::MissionItem>,
    ) -> FlownPlan {
        FlownPlan {
            firmware,
            uploaded_at_ms: 0,
            source: None,
            items,
        }
    }

    fn facts(reaches: &[i64], mission_seqs: &[i64]) -> VehicleFacts {
        VehicleFacts {
            channel_state: ChannelState::Present,
            events: Vec::new(),
            reaches: reaches
                .iter()
                .map(|&seq| ItemReached { at_ms: 0, seq })
                .collect(),
            mission_seqs: mission_seqs.to_vec(),
            flew_mission: Some(true),
        }
    }

    #[test]
    fn progress_counts_navigation_items_and_the_unreported_final_return() {
        use record_api::archive::Firmware;
        let ardupilot = plan(
            Firmware::Ardupilot,
            vec![
                item(0, 16, 375_000_000, 1_270_000_000, 0.0),
                item(1, 22, 0, 0, 0.0),
                item(2, 16, 375_010_000, 1_270_000_000, 0.0),
                item(3, 178, 0, 0, 5.0),
                item(4, 93, 0, 0, 3.0),
                item(5, 20, 0, 0, 0.0),
            ],
        );
        let counted = |facts: &VehicleFacts, end| match progress(&ardupilot, facts, end) {
            PlanProgress::Counted {
                item_count,
                reachable_item_count,
                reach_count,
                final_return_executed,
            } => (
                item_count,
                reachable_item_count,
                reach_count,
                final_return_executed,
            ),
            PlanProgress::NotReady => unreachable!(),
        };
        assert_eq!(
            counted(&facts(&[1, 2], &[1, 2, 5]), EndReason::Disarm),
            (5, 3, 3, true)
        );
        assert_eq!(
            counted(&facts(&[1, 2], &[1, 2, 5]), EndReason::DisarmUnseen),
            (5, 3, 2, false),
            "without the disarm the return is not known to have finished"
        );
        assert_eq!(
            counted(&facts(&[1, 2, 5], &[1, 2, 5]), EndReason::Disarm),
            (5, 3, 3, false),
            "a firmware that reports the last arrival is not counted twice"
        );
        assert_eq!(
            counted(&facts(&[1], &[1, 2]), EndReason::Disarm),
            (5, 3, 1, false)
        );
    }

    #[test]
    fn plan_steps_place_navigation_items_only() {
        use record_api::archive::Firmware;
        let px4 = plan(
            Firmware::Px4,
            vec![
                item(0, 22, 0, 0, 0.0),
                item(1, 16, 375_000_000, 1_270_000_000, 10.0),
                item(2, 19, 375_010_000, 1_270_010_000, 30.0),
                item(3, 177, 1, 2, 0.0),
                item(4, 20, 0, 0, 0.0),
            ],
        );
        let steps = plan_steps(&px4);
        assert_eq!(steps.len(), 5, "PX4 has no home item to leave out");
        assert_eq!(steps[0].position, None);
        assert_eq!(steps[1].position, Some((37.5, 127.0)));
        assert_eq!(steps[1].hold_s, Some(10.0));
        assert_eq!(steps[2].kind, StepKind::Loiter);
        assert_eq!(steps[3].kind, StepKind::DoJump);
        assert_eq!(steps[3].position, None, "a DO command names no place");
        assert_eq!(steps[4].kind, StepKind::Rtl);
    }
}
