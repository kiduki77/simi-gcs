//! A rehearsal before the upload (MIS-44): one lane of a saved plan revision, made for one vehicle
//! by the upload's own steps, flown by the paired Studio in simulation. Nothing is written to the
//! vehicle. Each rehearsal leaves a row in `rehearsals` before Studio is called; the upload of the
//! same revision, lane and vehicle carries the newest result and asks for an acknowledgement after
//! a failure.
//!
//! The paired Studio, the vehicle's linked design and the imported world packages are ports the
//! assembly plugs in.

pub mod http;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::http::StatusCode;
use design_api::VehicleDesignRef;
use ops_api::Sysid;
use ops_api::link::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sim_api::rehearsal::{
    self as studio, FenceKind, FirmwareFamily, RehearsalError, RehearsalFence, RehearsalFirmware,
    RehearsalHome, RehearsalId, RehearsalItem, RehearsalParam, RehearsalPort, RehearsalProgress,
    RehearsalRally, RehearsalRequest, RehearsalResult, RehearsalZone, WindA1, ZoneBound,
};
use simi_geo::{LonLat, ValidPolygon, to_utmk};
use simi_http::{Actor, ApiError, DomainError, EventKind, Params, Routes, record_audit};
use simi_store::rusqlite::{self, OptionalExtension, params};
use simi_store::{Durability, Store, StoreError};
use tokio::sync::watch;
use tokio::time::Instant;
use utoipa::ToSchema;
use world_api::manifest::GeoPoint;

use crate::airspace::{self, Coverage, ExpandedPath, VerticalBound, ZonesNear, zones_near};
use crate::library::MissionKey;
use crate::plan::PlanPoint;
use crate::safety::{ExactValue, FirmwareName, SafetyError, left_by_push, version_text};
use crate::upload::http::UploadApi;
use crate::upload::{
    UploadError, actor_name, encode_for_vehicle, flown_items, now_ms, ordered_for_vehicle,
    plan_fences, resolved_firmware, uploaded_items,
};
use crate::validate::applicable_fences;
use crate::vworld::Bbox;

/// How often a running rehearsal rechecks the pairing and reads Studio's progress.
pub const POLL_EVERY: Duration = Duration::from_secs(5);
/// One exchange with Studio gives up after this.
pub const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(10);
/// Exchanges in a row without an answer, `start` included, that end a rehearsal
/// `studio_unreachable`. A count, not a time.
pub const UNREACHABLE_GRACE: u32 = 12;
/// A rehearsal still unfinished this long after its request ends `rehearsal_timeout`.
pub const DEADLINE: Duration = Duration::from_secs(2 * 60 * 60);
/// Airspace zones in the path's box a request may carry. More is refused, never truncated.
pub const MAX_ZONES: usize = 1000;
/// The largest request Studio is sent, as the studio-link listener takes a check body.
pub const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;
/// The largest answer read from Studio.
pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
/// Finished rehearsals the stream's book keeps besides every running one.
const BOOK_FINISHED: usize = 50;
/// How far a return or a turn may take the vehicle past the path: the public base world covers
/// this much around it.
const WORLD_MARGIN_M: f64 = 500.0;

const REHEARSAL: EventKind = EventKind::setting("ops.mission.rehearsal");

// ---------------------------------------------------------------------------------------------
// Ports.

/// The Studio this GCS paired with, as the rehearsal reaches it.
pub trait StudioPairing: Send + Sync {
    /// The newest live pairing.
    fn paired(&self) -> BoxFuture<'_, Result<Pairing, PairingUnavailable>>;

    /// Studio's rehearsal operations at `studio.addr`, over mutual TLS pinned to
    /// `studio.fingerprint`.
    fn port(&self, studio: &PairedStudio) -> Box<dyn RehearsalPort>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pairing {
    /// No live pairing.
    None,
    /// A live pairing whose Studio announced no rehearsal listener.
    NoAddress,
    Paired(PairedStudio),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedStudio {
    /// The pairing's Studio name.
    pub name: String,
    /// Hex SHA-256 of the Studio certificate pinned at pairing.
    pub fingerprint: String,
    pub addr: SocketAddr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairingUnavailable;

/// The vehicle design the registry links to a vehicle.
pub trait RehearsalDesigns: Send + Sync {
    fn linked(
        &self,
        sysid: Sysid,
    ) -> BoxFuture<'_, Result<Option<VehicleDesignRef>, DesignUnavailable>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesignUnavailable;

/// The imported world packages.
pub trait RehearsalWorlds: Send + Sync {
    fn packages(&self) -> BoxFuture<'_, Result<Vec<WorldPackage>, WorldsUnavailable>>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct WorldPackage {
    pub id: String,
    pub extent: Vec<GeoPoint>,
    /// Unix milliseconds.
    pub imported_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorldsUnavailable;

/// What the routes need: the upload's vehicle, terrain, fences, airspace and safety, and the
/// rehearsal's own ports. Cheap to clone.
#[derive(Clone)]
pub struct RehearsalApi {
    pub upload: UploadApi,
    pub pairing: Arc<dyn StudioPairing>,
    pub designs: Arc<dyn RehearsalDesigns>,
    pub worlds: Arc<dyn RehearsalWorlds>,
}

// ---------------------------------------------------------------------------------------------
// The view.

/// One rehearsal as `GET /missions/{key}/rehearsals` lists it, `POST` answers it, and the stream
/// sends it as `ops` `rehearsal`.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RehearsalView {
    pub id: RehearsalId,
    pub library_key: String,
    pub revision: u32,
    pub lane_id: Option<String>,
    pub sysid: u8,
    /// The paired Studio's name.
    pub studio: String,
    /// The user name of who asked.
    pub requested_by: String,
    /// Unix milliseconds.
    pub requested_at_ms: i64,
    /// Unix milliseconds. `null` while `running` or `interrupted`.
    pub finished_at_ms: Option<i64>,
    /// `unverified`: Studio got no zone the GCS could not check, so a pass says nothing about the
    /// airspace.
    pub airspace_coverage: AirspaceCoverage,
    pub status: RehearsalStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AirspaceCoverage {
    Verified,
    Unverified,
}

impl AirspaceCoverage {
    fn column(self) -> &'static str {
        match self {
            AirspaceCoverage::Verified => "verified",
            AirspaceCoverage::Unverified => "unverified",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RehearsalStatus {
    Running {
        phase: RunningPhase,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        elapsed_s: Option<f64>,
    },
    Passed {
        result: RehearsalResult,
    },
    Failed {
        result: RehearsalResult,
        reasons: Vec<FailReason>,
    },
    Error {
        code: String,
        /// `studio_refused`: Studio's own code.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        studio_code: Option<String>,
        /// `studio_refused`: Studio's HTTP status.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    Interrupted,
}

impl RehearsalStatus {
    fn error(code: &str) -> RehearsalStatus {
        RehearsalStatus::Error {
            code: code.to_owned(),
            studio_code: None,
            status: None,
            detail: None,
        }
    }

    /// The `status` column.
    fn column(&self) -> &'static str {
        match self {
            RehearsalStatus::Running { .. } => "running",
            RehearsalStatus::Passed { .. } => "passed",
            RehearsalStatus::Failed { .. } => "failed",
            RehearsalStatus::Error { .. } => "error",
            RehearsalStatus::Interrupted => "interrupted",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunningPhase {
    Sending,
    Queued,
    Flying,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FailReason {
    Incomplete,
    FenceBreach,
    AirspaceHit,
    TerrainClearance,
    StructureClearance,
}

/// Every rehearsal this process moved, as the stream sends them: every running one and the
/// newest finished ones, in the order they were asked for.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RehearsalBook {
    views: Vec<RehearsalView>,
}

impl RehearsalBook {
    pub fn views(&self) -> &[RehearsalView] {
        &self.views
    }

    fn put(&mut self, view: RehearsalView) {
        match self.views.iter_mut().find(|kept| kept.id == view.id) {
            Some(kept) => *kept = view,
            None => self.views.push(view),
        }
        let running = |view: &RehearsalView| matches!(view.status, RehearsalStatus::Running { .. });
        let mut finished = self.views.iter().filter(|view| !running(view)).count();
        self.views.retain(|view| {
            if finished > BOOK_FINISHED && !running(view) {
                finished -= 1;
                return false;
            }
            true
        });
    }

    fn running(&self, id: &RehearsalId) -> Option<RehearsalStatus> {
        self.views
            .iter()
            .find(|view| &view.id == id)
            .map(|view| view.status.clone())
            .filter(|status| matches!(status, RehearsalStatus::Running { .. }))
    }
}

// ---------------------------------------------------------------------------------------------
// The verdict.

/// The one judgment of a result Studio reported: `passed` only when the run landed with nothing
/// breached and room above the ground and every structure. Every other result fails with each
/// reason. `blocking` tells whether a zone the request carried needs an approval number.
pub fn verdict(result: &RehearsalResult, blocking: impl Fn(&str) -> bool) -> Vec<FailReason> {
    let mut reasons = Vec::new();
    let landed = matches!(result.outcome, studio::RehearsalOutcome::Completed)
        && result.landing_battery_pct.is_some();
    if !landed {
        reasons.push(FailReason::Incomplete);
    }
    if !result.fence_breaches.is_empty() {
        reasons.push(FailReason::FenceBreach);
    }
    if result.airspace_hits.iter().any(|hit| blocking(&hit.zone)) {
        reasons.push(FailReason::AirspaceHit);
    }
    if result.min_terrain_clearance_m <= 0.0 {
        reasons.push(FailReason::TerrainClearance);
    }
    if result
        .min_structure_clearance_m
        .is_some_and(|clearance| clearance <= 0.0)
    {
        reasons.push(FailReason::StructureClearance);
    }
    reasons
}

/// A result fit to judge: every number finite, the battery a percentage, and every fence and
/// zone it names one the request carried.
fn well_formed(result: &RehearsalResult, request: &RehearsalRequest) -> bool {
    let point = |at: &GeoPoint| at.lat.is_finite() && at.lon.is_finite();
    result.min_terrain_clearance_m.is_finite()
        && result.min_structure_clearance_m.is_none_or(f64::is_finite)
        && result
            .landing_battery_pct
            .is_none_or(|pct| (0.0..=100.0).contains(&pct))
        && result.duration_s.is_finite()
        && result.duration_s >= 0.0
        && result.fence_breaches.iter().all(|breach| {
            point(&breach.at) && request.fences.iter().any(|f| f.name == breach.fence)
        })
        && result
            .airspace_hits
            .iter()
            .all(|hit| point(&hit.at) && request.airspace_zones.iter().any(|z| z.id == hit.zone))
}

fn judged(result: RehearsalResult, request: &RehearsalRequest) -> RehearsalStatus {
    if !well_formed(&result, request) {
        return RehearsalStatus::error("studio_bad_response");
    }
    let blocking = |id: &str| {
        request
            .airspace_zones
            .iter()
            .any(|zone| zone.id == id && zone.blocking)
    };
    let reasons = verdict(&result, blocking);
    if reasons.is_empty() {
        RehearsalStatus::Passed { result }
    } else {
        RehearsalStatus::Failed { result, reasons }
    }
}

// ---------------------------------------------------------------------------------------------
// Refusals.

/// Why a rehearsal was refused before its row, beyond the upload's own refusals.
#[derive(Debug, Clone, PartialEq)]
pub enum RequestError {
    /// No live pairing, or none whose Studio announced its listener.
    NotPaired {
        no_address: bool,
    },
    /// The same revision, lane and vehicle is being rehearsed.
    Running {
        rehearsal_id: RehearsalId,
    },
    DesignUnlinked,
    DesignUnavailable,
    TooManyZones {
        zones: usize,
    },
    TooManyBytes {
        bytes: usize,
    },
    WindInvalid {
        field: &'static str,
    },
    Storage,
}

impl DomainError for RequestError {
    fn code(&self) -> &'static str {
        match self {
            Self::NotPaired { .. } => "studio_not_paired",
            Self::Running { .. } => "rehearsal_running",
            Self::DesignUnlinked => "vehicle_design_unlinked",
            Self::DesignUnavailable => "design_unavailable",
            Self::TooManyZones { .. } | Self::TooManyBytes { .. } => "rehearsal_too_large",
            Self::WindInvalid { .. } => "wind_invalid",
            Self::Storage => "storage_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::NotPaired { .. } | Self::Running { .. } | Self::DesignUnlinked => {
                StatusCode::CONFLICT
            }
            Self::DesignUnavailable | Self::Storage => StatusCode::SERVICE_UNAVAILABLE,
            Self::TooManyZones { .. } | Self::TooManyBytes { .. } | Self::WindInvalid { .. } => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
        }
    }

    fn params(&self) -> Params {
        let params = match self {
            Self::NotPaired { no_address } => {
                json!({ "reason": if *no_address { "no_address" } else { "none" } })
            }
            Self::Running { rehearsal_id } => json!({ "rehearsal_id": rehearsal_id }),
            Self::TooManyZones { zones } => json!({ "zones": zones, "max": MAX_ZONES }),
            Self::TooManyBytes { bytes } => json!({ "bytes": bytes, "max": MAX_REQUEST_BYTES }),
            Self::WindInvalid { field } => json!({ "field": field }),
            _ => json!({}),
        };
        match params {
            Value::Object(map) => map,
            _ => Params::new(),
        }
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

/// `wind` within appendix A1's bounds.
pub(crate) fn check_wind(wind: Option<&WindA1>) -> Result<(), RequestError> {
    let Some(wind) = wind else {
        return Ok(());
    };
    let fields = [
        (
            "wind.mean_speed_mps",
            (0.0..=30.0).contains(&wind.mean_speed_mps),
        ),
        ("wind.from_deg", (0.0..360.0).contains(&wind.from_deg)),
        (
            "wind.ref_height_m",
            (1.0..=100.0).contains(&wind.ref_height_m),
        ),
    ];
    match fields.iter().find(|(_, inside)| !inside) {
        Some((field, _)) => Err(RequestError::WindInvalid { field }),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------------------------------------
// One rehearsal at a time per key.

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RehearsalKey {
    library_key: MissionKey,
    revision: u32,
    lane_id: Option<String>,
    sysid: Sysid,
}

/// The keys being rehearsed and each one's rehearsal. Cheap to clone; clones share the slots.
#[derive(Clone, Default)]
struct RehearsalSlots(Arc<Mutex<HashMap<RehearsalKey, RehearsalId>>>);

/// A key's slot, held until dropped.
struct RehearsalSlot {
    slots: RehearsalSlots,
    key: RehearsalKey,
}

impl RehearsalSlots {
    /// The key's slot for `id`, or the rehearsal that holds it.
    fn take(&self, key: RehearsalKey, id: RehearsalId) -> Result<RehearsalSlot, RequestError> {
        let mut taken = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(running) = taken.get(&key) {
            return Err(RequestError::Running {
                rehearsal_id: running.clone(),
            });
        }
        taken.insert(key.clone(), id);
        Ok(RehearsalSlot {
            slots: self.clone(),
            key,
        })
    }
}

impl Drop for RehearsalSlot {
    fn drop(&mut self) {
        let mut taken = self.slots.0.lock().unwrap_or_else(PoisonError::into_inner);
        taken.remove(&self.key);
    }
}

fn fresh_id() -> RehearsalId {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the OS random source is available");
    RehearsalId::parse(&hex::encode(bytes)).expect("32 lowercase hex digits")
}

// ---------------------------------------------------------------------------------------------
// The service.

/// The rehearsal routes and the book the stream reads. Cheap to clone.
#[derive(Clone)]
pub struct Rehearsals {
    api: RehearsalApi,
    book: Arc<watch::Sender<RehearsalBook>>,
    slots: RehearsalSlots,
}

/// One rehearsal as the route parsed it.
pub(crate) struct RehearsalOrder {
    pub actor: Actor,
    pub key: MissionKey,
    pub revision: u32,
    pub lane_id: Option<String>,
    pub sysid: Sysid,
    pub wind: Option<WindA1>,
}

/// What the synchronous steps made: the request Studio gets, and what the row keeps of it.
struct Prepared {
    request: RehearsalRequest,
    coverage: AirspaceCoverage,
    kept: String,
}

impl Rehearsals {
    pub fn new(api: RehearsalApi) -> Rehearsals {
        Rehearsals {
            api,
            book: Arc::new(watch::Sender::new(RehearsalBook::default())),
            slots: RehearsalSlots::default(),
        }
    }

    /// `POST` and `GET /missions/{key}/rehearsals`, nested under `/api/ops/v1`.
    pub fn routes(&self) -> Routes {
        http::routes(self.clone())
    }

    pub fn subscribe(&self) -> watch::Receiver<RehearsalBook> {
        self.book.subscribe()
    }

    fn publish(&self, view: RehearsalView) {
        self.book.send_modify(|book| book.put(view));
    }

    /// Every step before Studio is called, in the order of the design (§3), then the flight on
    /// its own task. A refusal leaves no row and frees the key.
    pub(crate) async fn request(&self, order: RehearsalOrder) -> Result<RehearsalView, ApiError> {
        let requested = Instant::now();
        let studio = match self
            .api
            .pairing
            .paired()
            .await
            .map_err(|_| RequestError::Storage)?
        {
            Pairing::None => return Err(RequestError::NotPaired { no_address: false }.into()),
            Pairing::NoAddress => return Err(RequestError::NotPaired { no_address: true }.into()),
            Pairing::Paired(studio) => studio,
        };
        let id = fresh_id();
        let key = RehearsalKey {
            library_key: order.key.clone(),
            revision: order.revision,
            lane_id: order.lane_id.clone(),
            sysid: order.sysid,
        };
        let slot = self.slots.take(key, id.clone())?;
        let prepared = self.prepare(&order, id.clone()).await?;
        let view = RehearsalView {
            id,
            library_key: order.key.as_str().to_owned(),
            revision: order.revision,
            lane_id: order.lane_id.clone(),
            sysid: order.sysid.get(),
            studio: studio.name.clone(),
            requested_by: actor_name(&order.actor),
            requested_at_ms: now_ms().unwrap_or_default(),
            finished_at_ms: None,
            airspace_coverage: prepared.coverage,
            status: RehearsalStatus::Running {
                phase: RunningPhase::Sending,
                elapsed_s: None,
            },
        };
        insert_row(&self.api.upload.store, &order.actor, &view, prepared.kept)
            .await
            .map_err(|error| {
                tracing::error!(%error, "rehearsal not recorded before Studio was called");
                RequestError::Storage
            })?;
        self.publish(view.clone());
        tokio::spawn(
            self.clone()
                .fly(studio, prepared.request, view.clone(), slot, requested),
        );
        Ok(view)
    }

    /// The request as the upload would make it: the vehicle's state and design, the revision,
    /// the upload's own expansion and encoding, the values its push would leave, every fence the
    /// plan check applies, the airspace zones in the path's box, and the world.
    async fn prepare(&self, order: &RehearsalOrder, id: RehearsalId) -> Result<Prepared, ApiError> {
        let up = &self.api.upload;
        let sysid = order.sysid;
        let state = up
            .vehicle
            .state(sysid, std::time::Instant::now())
            .map_err(UploadError::from)?;
        let firmware = resolved_firmware(&state)?;
        let design_ref = match self.api.designs.linked(sysid).await {
            Ok(Some(design)) => design,
            Ok(None) => return Err(RequestError::DesignUnlinked.into()),
            Err(DesignUnavailable) => return Err(RequestError::DesignUnavailable.into()),
        };
        let plan = up
            .library
            .revision(order.key.clone(), order.revision)
            .await?
            .plan;
        let lane = order.lane_id.as_deref();
        let ordered = ordered_for_vehicle(up, sysid, &state, &plan, lane).await?;
        let encoded = encode_for_vehicle(up, &state, &ordered).await?;
        let left = left_by_push(
            up.safety.as_ref(),
            &up.turns,
            sysid,
            &plan.safety,
            &flown_items(&plan, lane),
            &plan_fences(&plan),
        )
        .await?;
        let version = state
            .firmware_version
            .ok_or(SafetyError::FirmwareVersionUnknown { firmware })?;

        let fences = applicable_fences(&plan, Some(&ordered.registered))
            .into_iter()
            .map(|fence| RehearsalFence {
                name: fence.name.as_str().to_owned(),
                kind: match fence.kind {
                    ops_api::FenceKind::KeepIn => FenceKind::KeepIn,
                    ops_api::FenceKind::KeepOut => FenceKind::KeepOut,
                },
                onboard: left.onboard_fences.contains(&fence.name),
                polygon: fence.polygon.ring().iter().map(|at| geo(*at)).collect(),
            })
            .collect();

        let path = ExpandedPath {
            start: Some(ordered.home.position),
            items: &encoded.followed.items,
            default_loiter_radius_m: None,
        };
        let max_age_days = up.spatial_host.max_age_days().await;
        let verdict = airspace::judge(&path, &up.spatial, max_age_days, now_ms())
            .await
            .map_err(|_| RequestError::Storage)?;
        let coverage = match verdict.coverage {
            Coverage::Verified { .. } => AirspaceCoverage::Verified,
            Coverage::Unverified { .. } => AirspaceCoverage::Unverified,
        };
        let zones = match zones_near(&path, &up.spatial, MAX_ZONES)
            .await
            .map_err(|_| RequestError::Storage)?
        {
            ZonesNear::Found(zones) => zones,
            ZonesNear::TooMany { zones } => return Err(RequestError::TooManyZones { zones }.into()),
        };
        let airspace_zones = zones
            .into_iter()
            .flat_map(|zone| {
                zone.outlines.into_iter().map(move |outline| RehearsalZone {
                    id: zone.feature_id.clone(),
                    layer: zone.layer.to_owned(),
                    name: zone.name.clone(),
                    blocking: zone.blocking,
                    polygon: outline.into_iter().map(geo).collect(),
                    lower: bound(&zone.limits.lower),
                    upper: bound(&zone.limits.upper),
                })
            })
            .collect();

        let packages = self
            .api
            .worlds
            .packages()
            .await
            .map_err(|_| RequestError::Storage)?;
        let mut reach = airspace::path_bbox(&path).unwrap_or(Bbox {
            west: ordered.home.position.lon_deg,
            south: ordered.home.position.lat_deg,
            east: ordered.home.position.lon_deg,
            north: ordered.home.position.lat_deg,
        });
        for rally in &left.rally {
            reach = reach.union(point_box(rally.at));
        }
        let world = world_for(&packages, padded(reach, WORLD_MARGIN_M));

        let request = RehearsalRequest {
            id,
            wire_items: uploaded_items(&encoded.wire)
                .into_iter()
                .map(|item| RehearsalItem {
                    seq: item.seq,
                    frame: item.frame,
                    command: item.command,
                    current: item.current,
                    autocontinue: item.autocontinue,
                    param1: item.param1,
                    param2: item.param2,
                    param3: item.param3,
                    param4: item.param4,
                    x: item.x,
                    y: item.y,
                    z: item.z,
                })
                .collect(),
            safety: studio::SafetyProfile {
                params: left
                    .params
                    .iter()
                    .map(|(name, value)| RehearsalParam {
                        name: name.as_str().to_owned(),
                        value: ExactValue::of(*value).value,
                    })
                    .collect(),
                rally: left
                    .rally
                    .iter()
                    .map(|rally| RehearsalRally {
                        at: plan_geo(rally.at),
                        alt_m: rally.alt_m,
                    })
                    .collect(),
            },
            firmware: RehearsalFirmware {
                family: match FirmwareName::of(firmware) {
                    FirmwareName::ArduPilot => FirmwareFamily::Ardupilot,
                    FirmwareName::Px4 => FirmwareFamily::Px4,
                },
                version: version_text(version),
            },
            design_ref,
            world,
            home: RehearsalHome {
                position: plan_geo(ordered.home.position),
                ground_amsl_m: ordered.ground.ground_amsl_m,
                reported_amsl_m: ordered.home.reported_amsl_m,
            },
            fences,
            airspace_zones,
            wind: order.wind,
        };
        let bytes = serde_json::to_vec(&request)
            .expect("a rehearsal request serializes")
            .len();
        if bytes > MAX_REQUEST_BYTES {
            return Err(RequestError::TooManyBytes { bytes }.into());
        }
        Ok(Prepared {
            kept: kept_request(&request, coverage),
            request,
            coverage,
        })
    }

    /// Calls Studio until the rehearsal ends, records the end, and frees the key.
    async fn fly(
        self,
        studio: PairedStudio,
        request: RehearsalRequest,
        mut view: RehearsalView,
        slot: RehearsalSlot,
        requested: Instant,
    ) {
        let port = self.api.pairing.port(&studio);
        let status = self
            .exchange(port.as_ref(), &studio, &request, &mut view, requested)
            .await;
        view.status = status;
        view.finished_at_ms = now_ms();
        let store = &self.api.upload.store;
        let mut written = finish_row(store, &view).await;
        if let Err(error) = &written {
            tracing::warn!(%error, id = view.id.as_str(), "rehearsal result not recorded, again");
            written = finish_row(store, &view).await;
        }
        drop(slot);
        if let Err(error) = written {
            tracing::error!(%error, id = view.id.as_str(), "rehearsal result not recorded");
            view.status = RehearsalStatus::error("storage_unavailable");
            view.finished_at_ms = None;
        }
        self.publish(view);
    }

    /// Starts the rehearsal and polls it to its end. Each poll first checks the Studio is still
    /// the one paired.
    async fn exchange(
        &self,
        port: &dyn RehearsalPort,
        studio: &PairedStudio,
        request: &RehearsalRequest,
        view: &mut RehearsalView,
        requested: Instant,
    ) -> RehearsalStatus {
        let mut started = false;
        let mut silent = 0;
        loop {
            if requested.elapsed() >= DEADLINE {
                return RehearsalStatus::error("rehearsal_timeout");
            }
            let answer = if started {
                port.progress(&request.id).await.map(Some)
            } else {
                port.start(request).await.map(|()| None)
            };
            let running = match answer {
                Ok(None) => {
                    started = true;
                    Some((RunningPhase::Queued, None))
                }
                Ok(Some(RehearsalProgress::Queued)) => Some((RunningPhase::Queued, None)),
                Ok(Some(RehearsalProgress::Running { elapsed_s })) => {
                    Some((RunningPhase::Flying, Some(elapsed_s)))
                }
                Ok(Some(RehearsalProgress::Finished { result })) => {
                    return judged(result, request);
                }
                Err(RehearsalError::Unreachable) => None,
                Err(RehearsalError::PeerMismatch) => {
                    return RehearsalStatus::error("studio_pin_mismatch");
                }
                Err(RehearsalError::Refused { status, code }) => {
                    return RehearsalStatus::Error {
                        code: "studio_refused".to_owned(),
                        studio_code: Some(code),
                        status: Some(status),
                        detail: None,
                    };
                }
                Err(RehearsalError::BadResponse) => {
                    return RehearsalStatus::error("studio_bad_response");
                }
            };
            match running {
                Some((phase, elapsed_s)) => {
                    silent = 0;
                    let status = RehearsalStatus::Running { phase, elapsed_s };
                    if view.status != status {
                        view.status = status;
                        self.publish(view.clone());
                    }
                }
                None => {
                    silent += 1;
                    if silent >= UNREACHABLE_GRACE {
                        return RehearsalStatus::error("studio_unreachable");
                    }
                }
            }
            tokio::time::sleep(POLL_EVERY).await;
            match self.api.pairing.paired().await {
                Ok(Pairing::Paired(now)) if now.fingerprint == studio.fingerprint => {}
                Ok(_) => return RehearsalStatus::error("studio_not_paired"),
                Err(PairingUnavailable) => {
                    silent += 1;
                    if silent >= UNREACHABLE_GRACE {
                        return RehearsalStatus::error("studio_unreachable");
                    }
                }
            }
        }
    }

    /// The mission's rehearsals, newest first. A running one shows its phase on this process.
    pub(crate) async fn list(
        &self,
        key: &MissionKey,
        filter: ListFilter,
    ) -> Result<Vec<RehearsalView>, StoreError> {
        let rows = list_rows(&self.api.upload.store, key, filter).await?;
        let book = self.book.borrow();
        Ok(rows
            .into_iter()
            .map(|mut view| {
                if let Some(running) = book.running(&view.id)
                    && matches!(view.status, RehearsalStatus::Running { .. })
                {
                    view.status = running;
                }
                view
            })
            .collect())
    }
}

fn geo(at: LonLat) -> GeoPoint {
    GeoPoint {
        lat: at.lat,
        lon: at.lon,
    }
}

fn plan_geo(at: PlanPoint) -> GeoPoint {
    GeoPoint {
        lat: at.lat_deg,
        lon: at.lon_deg,
    }
}

fn point_box(at: PlanPoint) -> Bbox {
    Bbox {
        west: at.lon_deg,
        south: at.lat_deg,
        east: at.lon_deg,
        north: at.lat_deg,
    }
}

/// `bbox` with `m` metres more on every side.
fn padded(bbox: Bbox, m: f64) -> Bbox {
    let dlat = m / 110_574.0;
    let widest = bbox.south.abs().max(bbox.north.abs()) + dlat;
    let dlon = m / (111_320.0 * widest.to_radians().cos());
    Bbox {
        west: bbox.west - dlon,
        south: bbox.south - dlat,
        east: bbox.east + dlon,
        north: bbox.north + dlat,
    }
}

/// The newest imported package whose extent holds the whole box, or the public base over it.
fn world_for(packages: &[WorldPackage], reach: Bbox) -> studio::WorldRef {
    let corners = [
        LonLat {
            lon: reach.west,
            lat: reach.south,
        },
        LonLat {
            lon: reach.east,
            lat: reach.south,
        },
        LonLat {
            lon: reach.east,
            lat: reach.north,
        },
        LonLat {
            lon: reach.west,
            lat: reach.north,
        },
    ];
    let holds = |package: &WorldPackage| {
        let ring = package
            .extent
            .iter()
            .map(|at| LonLat {
                lon: at.lon,
                lat: at.lat,
            })
            .collect();
        ValidPolygon::from_ring(ring)
            .is_ok_and(|extent| corners.iter().all(|corner| extent.covers(to_utmk(*corner))))
    };
    match packages
        .iter()
        .filter(|package| holds(package))
        .max_by_key(|package| package.imported_at_ms)
    {
        Some(package) => studio::WorldRef::Package {
            id: package.id.clone(),
        },
        None => studio::WorldRef::PublicBase {
            extent: corners.into_iter().map(geo).collect(),
        },
    }
}

fn bound(bound: &VerticalBound) -> ZoneBound {
    match bound {
        VerticalBound::Ground => ZoneBound::Ground,
        VerticalBound::Unlimited => ZoneBound::Unlimited,
        VerticalBound::Amsl { m } => ZoneBound::Amsl { m: *m },
        VerticalBound::Agl { m } => ZoneBound::Agl { m: *m },
        VerticalBound::FlightLevel { level } => ZoneBound::FlightLevel { level: *level },
        VerticalBound::Unknown { label } => ZoneBound::Unknown {
            label: label.clone(),
        },
    }
}

/// The request as its row keeps it: fences and zones by name and id, without their shapes, and
/// the airspace coverage.
fn kept_request(request: &RehearsalRequest, coverage: AirspaceCoverage) -> String {
    let mut kept = serde_json::to_value(request).expect("a rehearsal request serializes");
    for list in ["fences", "airspace_zones"] {
        if let Some(Value::Array(items)) = kept.get_mut(list) {
            for item in items {
                if let Value::Object(item) = item {
                    item.remove("polygon");
                }
            }
        }
    }
    kept["airspace_coverage"] = json!(coverage);
    kept.to_string()
}

// ---------------------------------------------------------------------------------------------
// The rows.

/// The `running` row and its audit, in one durable transaction before Studio is called.
async fn insert_row(
    store: &Store,
    actor: &Actor,
    view: &RehearsalView,
    kept: String,
) -> Result<(), StoreError> {
    let actor = actor.clone();
    let view = view.clone();
    store
        .write(Durability::Critical, move |tx| {
            tx.execute(
                "INSERT INTO rehearsals (id, library_key, revision, lane_id, sysid, studio, \
                 requested_by, requested_at, status, airspace_coverage, request_json) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'running', ?9, ?10)",
                params![
                    view.id.as_str(),
                    view.library_key,
                    view.revision,
                    view.lane_id,
                    view.sysid,
                    view.studio,
                    view.requested_by,
                    view.requested_at_ms,
                    view.airspace_coverage.column(),
                    kept,
                ],
            )?;
            record_audit(
                tx,
                &actor,
                REHEARSAL,
                &format!("/api/ops/v1/missions/{}/rehearsals", view.library_key),
                &json!({
                    "sysid": view.sysid,
                    "rehearsal_id": view.id,
                    "library_key": view.library_key,
                    "revision": view.revision,
                    "lane_id": view.lane_id,
                }),
            )?;
            Ok::<_, StoreError>(())
        })
        .await
}

/// The row's end, from `running`.
async fn finish_row(store: &Store, view: &RehearsalView) -> Result<(), StoreError> {
    let id = view.id.as_str().to_owned();
    let status = view.status.column();
    let finished = view.finished_at_ms;
    let result = serde_json::to_string(&view.status).expect("a rehearsal status serializes");
    store
        .write(Durability::Critical, move |tx| {
            tx.execute(
                "UPDATE rehearsals SET status = ?2, finished_at = ?3, result_json = ?4 \
                 WHERE id = ?1 AND status = 'running'",
                params![id, status, finished, result],
            )?;
            Ok::<_, StoreError>(())
        })
        .await
}

/// At start, before the routes serve: every row a previous run left `running` becomes
/// `interrupted`.
pub async fn mark_interrupted(store: &Store) -> Result<(), StoreError> {
    store
        .write(Durability::Critical, |tx| {
            tx.execute(
                "UPDATE rehearsals SET status = 'interrupted' WHERE status = 'running'",
                [],
            )?;
            Ok(())
        })
        .await
}

/// `GET /missions/{key}/rehearsals`'s filters.
#[derive(Debug, Clone, Default)]
pub(crate) struct ListFilter {
    pub revision: Option<u32>,
    pub lane_id: Option<String>,
    pub sysid: Option<u8>,
    pub limit: u32,
}

const VIEW_COLUMNS: &str = "id, library_key, revision, lane_id, sysid, studio, requested_by, \
     requested_at, finished_at, status, airspace_coverage, result_json";

async fn list_rows(
    store: &Store,
    key: &MissionKey,
    filter: ListFilter,
) -> Result<Vec<RehearsalView>, StoreError> {
    let key = key.as_str().to_owned();
    store
        .read(move |conn| {
            let mut statement = conn.prepare_cached(&format!(
                "SELECT {VIEW_COLUMNS} FROM rehearsals WHERE library_key = ?1 \
                 AND (?2 IS NULL OR revision = ?2) AND (?3 IS NULL OR lane_id = ?3) \
                 AND (?4 IS NULL OR sysid = ?4) \
                 ORDER BY requested_at DESC, rowid DESC LIMIT ?5"
            ))?;
            let rows = statement
                .query_map(
                    params![
                        key,
                        filter.revision,
                        filter.lane_id,
                        filter.sysid,
                        filter.limit
                    ],
                    view_row,
                )?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
}

fn view_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RehearsalView> {
    let corrupt = |column: usize, what: String| {
        rusqlite::Error::FromSqlConversionFailure(column, rusqlite::types::Type::Text, what.into())
    };
    let id: String = row.get(0)?;
    let id = RehearsalId::parse(&id).ok_or_else(|| corrupt(0, format!("id {id:?}")))?;
    let state: String = row.get(9)?;
    let coverage: String = row.get(10)?;
    let result: Option<String> = row.get(11)?;
    let status = match state.as_str() {
        "running" => RehearsalStatus::Running {
            phase: RunningPhase::Sending,
            elapsed_s: None,
        },
        "interrupted" => RehearsalStatus::Interrupted,
        _ => {
            let status: RehearsalStatus = result
                .as_deref()
                .and_then(|result| serde_json::from_str(result).ok())
                .ok_or_else(|| corrupt(11, format!("result of a {state} rehearsal")))?;
            if status.column() != state {
                return Err(corrupt(11, format!("result of a {state} rehearsal")));
            }
            status
        }
    };
    Ok(RehearsalView {
        id,
        library_key: row.get(1)?,
        revision: row.get(2)?,
        lane_id: row.get(3)?,
        sysid: row.get(4)?,
        studio: row.get(5)?,
        requested_by: row.get(6)?,
        requested_at_ms: row.get(7)?,
        finished_at_ms: row.get(8)?,
        airspace_coverage: match coverage.as_str() {
            "verified" => AirspaceCoverage::Verified,
            "unverified" => AirspaceCoverage::Unverified,
            other => return Err(corrupt(10, format!("coverage {other:?}"))),
        },
        status,
    })
}

/// The newest rehearsal with a result of a revision, lane and vehicle.
pub(crate) struct RehearsedResult {
    pub id: RehearsalId,
    pub passed: bool,
}

/// What the upload of `key` at `revision`, `lane` to `sysid` carries: the newest `passed` or
/// `failed` row, whatever came after it.
pub(crate) async fn newest_result(
    store: &Store,
    key: &MissionKey,
    revision: u32,
    lane: Option<&str>,
    sysid: Sysid,
) -> Result<Option<RehearsedResult>, StoreError> {
    let key = key.as_str().to_owned();
    let lane = lane.map(str::to_owned);
    let sysid = sysid.get();
    store
        .read(move |conn| {
            let row: Option<(String, String)> = conn
                .query_row(
                    "SELECT id, status FROM rehearsals WHERE library_key = ?1 AND revision = ?2 \
                     AND lane_id IS ?3 AND sysid = ?4 AND status IN ('passed', 'failed') \
                     ORDER BY requested_at DESC, rowid DESC LIMIT 1",
                    params![key, revision, lane, sysid],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((id, status)) = row else {
                return Ok(None);
            };
            let id = RehearsalId::parse(&id).ok_or_else(|| {
                StoreError::Sqlite(rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    format!("rehearsal id {id:?}").into(),
                ))
            })?;
            Ok(Some(RehearsedResult {
                id,
                passed: status == "passed",
            }))
        })
        .await
}

#[cfg(test)]
mod tests {
    use sim_api::rehearsal::{FenceBreach, RehearsalOutcome, SimEvent, ZoneHit};

    use super::*;

    fn landed() -> RehearsalResult {
        RehearsalResult {
            outcome: RehearsalOutcome::Completed,
            min_terrain_clearance_m: 20.0,
            min_structure_clearance_m: Some(5.0),
            fence_breaches: Vec::new(),
            airspace_hits: Vec::new(),
            landing_battery_pct: Some(40.0),
            duration_s: 100.0,
            run_id: "run".to_owned(),
        }
    }

    const AT: GeoPoint = GeoPoint {
        lat: 37.5,
        lon: 127.4,
    };

    #[test]
    fn only_a_clean_landing_passes() {
        let advisory = |_: &str| false;
        assert_eq!(verdict(&landed(), advisory), Vec::new());

        let mut crashed = landed();
        crashed.outcome = RehearsalOutcome::Failed {
            event: SimEvent {
                code: "crash".to_owned(),
                message: String::new(),
            },
        };
        crashed.min_terrain_clearance_m = -1.0;
        assert_eq!(
            verdict(&crashed, advisory),
            [FailReason::Incomplete, FailReason::TerrainClearance]
        );

        let mut everything = landed();
        everything.landing_battery_pct = None;
        everything.fence_breaches.push(FenceBreach {
            fence: "f".to_owned(),
            at: AT,
        });
        everything.airspace_hits.push(ZoneHit {
            zone: "z".to_owned(),
            at: AT,
        });
        everything.min_structure_clearance_m = Some(0.0);
        assert_eq!(
            verdict(&everything, |zone| zone == "z"),
            [
                FailReason::Incomplete,
                FailReason::FenceBreach,
                FailReason::AirspaceHit,
                FailReason::StructureClearance,
            ]
        );
        assert_eq!(
            verdict(&everything, advisory),
            [
                FailReason::Incomplete,
                FailReason::FenceBreach,
                FailReason::StructureClearance,
            ],
            "an advisory hit stays in the result only"
        );
    }

    #[test]
    fn wind_outside_a1_is_refused() {
        let wind = |mean_speed_mps, from_deg, ref_height_m| WindA1 {
            mean_speed_mps,
            from_deg,
            ref_height_m,
        };
        assert_eq!(check_wind(None), Ok(()));
        assert_eq!(check_wind(Some(&wind(30.0, 359.9, 100.0))), Ok(()));
        assert_eq!(check_wind(Some(&wind(0.0, 0.0, 1.0))), Ok(()));
        for (bad, field) in [
            (wind(30.1, 0.0, 10.0), "wind.mean_speed_mps"),
            (wind(f64::NAN, 0.0, 10.0), "wind.mean_speed_mps"),
            (wind(5.0, 360.0, 10.0), "wind.from_deg"),
            (wind(5.0, -1.0, 10.0), "wind.from_deg"),
            (wind(5.0, 0.0, 0.5), "wind.ref_height_m"),
        ] {
            assert_eq!(
                check_wind(Some(&bad)),
                Err(RequestError::WindInvalid { field })
            );
        }
    }

    fn view(n: u8, status: RehearsalStatus) -> RehearsalView {
        RehearsalView {
            id: RehearsalId::parse(&format!("{n:032x}")).unwrap(),
            library_key: "k".to_owned(),
            revision: 1,
            lane_id: None,
            sysid: 1,
            studio: "studio".to_owned(),
            requested_by: "op".to_owned(),
            requested_at_ms: 0,
            finished_at_ms: None,
            airspace_coverage: AirspaceCoverage::Verified,
            status,
        }
    }

    #[test]
    fn the_book_keeps_every_running_one_and_the_newest_finished() {
        let running = || RehearsalStatus::Running {
            phase: RunningPhase::Sending,
            elapsed_s: None,
        };
        let mut book = RehearsalBook::default();
        book.put(view(0, running()));
        for n in 1..=60 {
            book.put(view(n, RehearsalStatus::Interrupted));
        }
        book.put(view(0, running()));
        let ids: Vec<&RehearsalId> = book.views().iter().map(|view| &view.id).collect();
        assert_eq!(ids.len(), 1 + BOOK_FINISHED);
        assert_eq!(ids[0], &view(0, running()).id, "the running one stays");
        assert_eq!(ids[1], &view(11, running()).id, "the oldest finished went");
    }

    #[test]
    fn the_newest_package_holding_the_box_is_the_world() {
        let square = |west: f64, south: f64, side: f64| {
            vec![
                GeoPoint {
                    lat: south,
                    lon: west,
                },
                GeoPoint {
                    lat: south,
                    lon: west + side,
                },
                GeoPoint {
                    lat: south + side,
                    lon: west + side,
                },
                GeoPoint {
                    lat: south + side,
                    lon: west,
                },
            ]
        };
        let package = |id: &str, extent, imported_at_ms| WorldPackage {
            id: id.to_owned(),
            extent,
            imported_at_ms,
        };
        let reach = Bbox {
            west: 127.40,
            south: 37.50,
            east: 127.41,
            north: 37.51,
        };
        let packages = [
            package("old", square(127.3, 37.4, 0.3), 1),
            package("new", square(127.3, 37.4, 0.3), 2),
            package("beside", square(127.405, 37.4, 0.3), 3),
        ];
        assert_eq!(
            world_for(&packages, reach),
            studio::WorldRef::Package {
                id: "new".to_owned()
            }
        );
        assert!(matches!(
            world_for(&packages[2..], reach),
            studio::WorldRef::PublicBase { extent } if extent.len() == 4
        ));
    }

    #[test]
    fn padding_reaches_the_metres_asked() {
        let bbox = padded(
            Bbox {
                west: 127.0,
                south: 37.0,
                east: 127.0,
                north: 37.0,
            },
            500.0,
        );
        let north_m = (bbox.north - 37.0) * 110_574.0;
        let east_m = (bbox.east - 127.0) * 111_320.0 * 37.0_f64.to_radians().cos();
        assert!(north_m >= 500.0 && east_m >= 500.0, "{north_m} {east_m}");
    }
}
