//! Vehicle state over HTTP (spec OPS-02) and the JSON form every reader of a snapshot gets,
//! the app stream included.
//!
//! A snapshot is read at one moment. Each observed field leaves as fresh, stale or unknown as
//! [`ops_api::Fresh::as_of`] judges it at that moment, with the time it was observed, so JSON
//! never carries a freshness label older than the read. Times carry the wall clock for people
//! and the server's monotonic clock for ages: subtract `mono_ms` values, never `wall_ms` ones.

use std::sync::Arc;
use std::time::{Instant, UNIX_EPOCH};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ops_api::{
    self as api, Clock, FleetSnapshot, Freshness, Stamp, VehicleSnapshot, VehicleStates,
};
use serde::Serialize;
use simi_http::{
    ApiError, AssistantClass, Audit, Auth, DomainError, Params, Role, RouteSpec, Routes,
};
use simi_mavlink as mav;
use utoipa::ToSchema;

use crate::fence::http::FenceKindName;

/// One instant on both server clocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct Moment {
    /// Unix time in milliseconds.
    pub wall_ms: i64,
    /// Milliseconds on the server's monotonic clock. Only differences mean anything, and only
    /// within one server run.
    pub mono_ms: i64,
}

/// Reads snapshots into JSON. Clones share one monotonic zero, so every `mono_ms` one server
/// sends is on the same scale.
#[derive(Clone)]
pub struct Reader {
    clock: Arc<dyn Clock>,
    epoch: Instant,
}

impl Reader {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        let epoch = clock.now().mono;
        Self { clock, epoch }
    }

    pub fn now(&self) -> Stamp {
        self.clock.now()
    }

    pub fn moment(&self, at: Stamp) -> Moment {
        let wall_ms = match at.wall.duration_since(UNIX_EPOCH) {
            Ok(after) => millis(after.as_millis()),
            Err(before) => -millis(before.duration().as_millis()),
        };
        let mono_ms = match at.mono.checked_duration_since(self.epoch) {
            Some(after) => millis(after.as_millis()),
            None => -millis(self.epoch.duration_since(at.mono).as_millis()),
        };
        Moment { wall_ms, mono_ms }
    }

    /// Every vehicle of `fleet`, by sysid, read at `now`.
    pub fn vehicles(&self, fleet: &FleetSnapshot, now: Instant) -> Vec<Vehicle> {
        fleet
            .values()
            .map(|snapshot| self.vehicle(snapshot, now))
            .collect()
    }

    pub fn vehicle(&self, snapshot: &VehicleSnapshot, now: Instant) -> Vehicle {
        Vehicle {
            sysid: snapshot.sysid.get(),
            origin: VehicleOrigin::from(&snapshot.origin),
            profile: VehicleProfile::from(snapshot.profile),
            link: self.link(snapshot.link),
            identity: VehicleIdentity::from(&snapshot.identity),
            source: TelemetrySource {
                current: SourceKind::from(snapshot.source.current),
                switched: snapshot.source.switched.map(|switch| SourceSwitch {
                    reason: SwitchReason::from(switch.reason),
                    at: self.moment(switch.at),
                }),
            },
            armed: self
                .observed(snapshot.armed.as_of(now))
                .map(|(armed, basis)| ArmedState {
                    armed: armed == api::Armed::Armed,
                    basis: ArmedBasis::from(basis),
                }),
            mode: self
                .observed(snapshot.mode.as_of(now))
                .map(FlightMode::from),
            position: self
                .observed(snapshot.position.as_of(now))
                .map(Position::from),
            altitude: self
                .observed(snapshot.altitude.as_of(now))
                .map(|altitude| Altitude {
                    above_home_m: altitude.above_home_m,
                }),
            heading: self
                .observed(snapshot.heading.as_of(now))
                .map(|heading| Heading { deg: heading.deg }),
            velocity: self
                .observed(snapshot.velocity.as_of(now))
                .map(|velocity| Velocity {
                    ground_mps: velocity.ground_mps,
                    climb_mps: velocity.climb_mps,
                }),
            battery: self
                .observed(snapshot.battery.as_of(now))
                .map(|battery| Battery {
                    voltage_v: battery.voltage_v,
                    remaining_pct: battery.remaining_pct,
                    current_a: battery.current_a,
                }),
            gps: self.observed(snapshot.gps.as_of(now)).map(GpsFix::from),
            home: snapshot.home.map(|home| Home {
                position: Position::from(home.position),
                amsl_m: home.amsl_m,
            }),
            mission: self
                .observed(snapshot.mission.as_of(now))
                .map(|mission| MissionCurrent {
                    seq: mission.seq,
                    total: mission.total,
                }),
            mission_progress: self
                .observed(snapshot.mission_progress.as_of(now))
                .map(MissionProgress::from),
            status: VehicleStatus::from(snapshot.status),
            pending: self.pending(&snapshot.pending),
            breaches: snapshot
                .breaches
                .iter()
                .map(|breach| self.breach(breach))
                .collect(),
            availability: snapshot
                .availability
                .iter()
                .map(|(verb, availability)| VerbAvailability::of(verb, availability))
                .collect(),
            gimbal_pointing: self.pointing(snapshot.pointing),
            updated: self.moment(snapshot.updated),
        }
    }

    fn breach(&self, breach: &api::Breach) -> FenceBreach {
        let basis = breach.basis;
        FenceBreach {
            fence: breach.fence.as_str().to_owned(),
            kind: FenceKindName::from(breach.kind),
            basis: PositionBasis {
                position: Position::from(basis.position),
                at: self.moment(basis.at),
                source: SourceKind::from(basis.source),
                gps: basis.gps.map(GpsFix::from),
            },
            distance_m: breach.distance_m,
        }
    }

    fn pending(&self, pending: &api::Pending) -> Pending {
        Pending {
            land_here: pending.land_here.map(|wait| LandHereWait {
                target: Position::from(wait.target),
                deadline: self.moment(wait.deadline),
            }),
            pad_order: pending.pad_order.map(|wait| PadOrderWait {
                order: wait.order.0,
                layer_m: wait.layer_m,
                phase: match wait.phase {
                    api::PadPhase::Climb => PadPhase::Climb,
                    api::PadPhase::Landing => PadPhase::Landing,
                },
                hold: wait.hold.map(|hold| match hold {
                    api::PadHold::Pausing => PadHold::Pausing,
                    api::PadHold::Held => PadHold::Held,
                }),
                waiting_for: wait.waiting_for.map(|blocker| PadBlocker {
                    sysid: blocker.sysid.get(),
                    reason: match blocker.reason {
                        api::WaitReason::PeerInTheWay => WaitReason::PeerInTheWay,
                        api::WaitReason::PeerUnknown => WaitReason::PeerUnknown,
                    },
                }),
                resume_refused: wait.resume_refused.map(UnverifiedKind::from),
            }),
        }
    }

    fn pointing(&self, pointing: api::GimbalPointing) -> GimbalPointing {
        match pointing {
            api::GimbalPointing::Unknown => GimbalPointing::Unknown,
            api::GimbalPointing::Active { at, since } => GimbalPointing::Active {
                at: Position::from(at),
                since: self.moment(since),
            },
            api::GimbalPointing::Cleared => GimbalPointing::Cleared,
            api::GimbalPointing::Overridden => GimbalPointing::Overridden,
        }
    }

    fn observed<T: Copy>(&self, field: Freshness<&T>) -> Observed<T> {
        match field {
            Freshness::Unknown => Observed::Unknown,
            Freshness::Fresh { value, at } => Observed::Fresh {
                value: *value,
                at: self.moment(at),
            },
            Freshness::Stale { value, at } => Observed::Stale {
                value: *value,
                at: self.moment(at),
            },
        }
    }

    fn link(&self, link: api::LinkState) -> VehicleLink {
        match link {
            api::LinkState::NeverSeen => VehicleLink::NeverSeen,
            api::LinkState::Alive {
                route,
                last_heartbeat,
            } => VehicleLink::Alive {
                route: LinkRoute::from(route),
                last_heartbeat: self.moment(last_heartbeat),
            },
            api::LinkState::Lost { since, last_route } => VehicleLink::Lost {
                since: self.moment(since),
                last_route: LinkRoute::from(last_route),
            },
        }
    }
}

fn millis(value: u128) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// One vehicle as the server read it at one moment.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct Vehicle {
    pub sysid: u8,
    pub origin: VehicleOrigin,
    pub profile: VehicleProfile,
    pub link: VehicleLink,
    pub identity: VehicleIdentity,
    pub source: TelemetrySource,
    pub armed: Observed<ArmedState>,
    pub mode: Observed<FlightMode>,
    pub position: Observed<Position>,
    pub altitude: Observed<Altitude>,
    pub heading: Observed<Heading>,
    pub velocity: Observed<Velocity>,
    pub battery: Observed<Battery>,
    pub gps: Observed<GpsFix>,
    pub home: Option<Home>,
    /// The mission item flown now. Always sent; optional in the schema only until the web
    /// fixtures carry it.
    #[schema(required = false)]
    pub mission: Observed<MissionCurrent>,
    /// The mission in the item numbers of the upload record it rests on (spec OPS-27), observed
    /// with the MISSION_CURRENT it reads. Always sent; optional in the schema only until the web
    /// fixtures carry it.
    #[schema(required = false)]
    pub mission_progress: Observed<MissionProgress>,
    pub status: VehicleStatus,
    /// What the server's land_here and pad order sequencers wait to do for this vehicle. Always
    /// sent; optional in the schema only until the web fixtures carry it.
    #[schema(required = false)]
    pub pending: Pending,
    /// Open geofence breaches, by fence name. A breach stays open while the position is unknown
    /// or stale. Always sent; optional in the schema only until the web fixtures carry it.
    #[schema(required = false)]
    pub breaches: Vec<FenceBreach>,
    /// For every verb, whether issuing it now would pass validation and why not. The same
    /// function decides at issue time (spec OPS-07). Link-stage refusals are not shown here.
    pub availability: Vec<VerbAvailability>,
    /// This server's last map pointing request (spec OPS-10).
    pub gimbal_pointing: GimbalPointing,
    /// When the vehicle actor last published this vehicle.
    pub updated: Moment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct MissionCurrent {
    pub seq: u16,
    /// Items on the vehicle; `null` when it did not say.
    pub total: Option<u16>,
}

/// Item numbers are 1-based in the upload record's item order, the same on every firmware. They
/// are `null` unless `basis` is `upload`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct MissionProgress {
    pub state: MissionProgressState,
    /// `null` also while the vehicle is at home, before the first item.
    pub current_item: Option<u16>,
    pub total_items: Option<u16>,
    /// The item the vehicle last reached in this mission, never one ahead of `current_item`.
    pub reached_item: Option<u16>,
    pub basis: MissionProgressBasis,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MissionProgressState {
    Unknown,
    NoMission,
    NotStarted,
    Active,
    Paused,
    Complete,
}

/// The upload record the numbers rest on, or why there are none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MissionProgressBasis {
    /// The `mission_uploads` record `upload_id`, which the vehicle's own count agrees with.
    Upload {
        upload_id: i64,
    },
    Unknown {
        reason: MissionProgressUnknown,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MissionProgressUnknown {
    /// The vehicle's firmware is not known yet, or not one Simi flies missions on.
    FirmwareUnknown,
    /// This GCS has no upload on the vehicle, or cleared it.
    NoRecord,
    /// An upload is in progress or ended without knowing what the vehicle holds, or the record
    /// changed and no MISSION_CURRENT arrived since.
    RecordUnknown,
    /// The record was uploaded to another firmware.
    FirmwareMismatch,
    /// The vehicle does not report its item count.
    CountUnreported,
    /// The vehicle's count or item is not the record's.
    CountMismatch,
}

impl From<api::MissionProgress> for MissionProgress {
    fn from(progress: api::MissionProgress) -> Self {
        let state = match progress.state {
            api::MissionState::Unknown => MissionProgressState::Unknown,
            api::MissionState::NoMission => MissionProgressState::NoMission,
            api::MissionState::NotStarted => MissionProgressState::NotStarted,
            api::MissionState::Active => MissionProgressState::Active,
            api::MissionState::Paused => MissionProgressState::Paused,
            api::MissionState::Complete => MissionProgressState::Complete,
        };
        match progress.basis {
            api::ProgressBasis::Upload {
                upload,
                total_items,
                current_item,
                reached_item,
            } => Self {
                state,
                current_item: current_item.map(api::ItemNumber::get),
                total_items: Some(total_items),
                reached_item: reached_item.map(api::ItemNumber::get),
                basis: MissionProgressBasis::Upload {
                    upload_id: upload.0,
                },
            },
            api::ProgressBasis::Unknown(reason) => Self {
                state,
                current_item: None,
                total_items: None,
                reached_item: None,
                basis: MissionProgressBasis::Unknown {
                    reason: match reason {
                        api::ProgressUnknown::FirmwareUnknown => {
                            MissionProgressUnknown::FirmwareUnknown
                        }
                        api::ProgressUnknown::NoRecord => MissionProgressUnknown::NoRecord,
                        api::ProgressUnknown::RecordUnknown => {
                            MissionProgressUnknown::RecordUnknown
                        }
                        api::ProgressUnknown::FirmwareMismatch => {
                            MissionProgressUnknown::FirmwareMismatch
                        }
                        api::ProgressUnknown::CountUnreported => {
                            MissionProgressUnknown::CountUnreported
                        }
                        api::ProgressUnknown::CountMismatch => {
                            MissionProgressUnknown::CountMismatch
                        }
                    },
                },
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct Pending {
    pub land_here: Option<LandHereWait>,
    pub pad_order: Option<PadOrderWait>,
}

/// The vehicle flies to `target` and the server lands it on arrival: within 3 m, at 1 m/s or
/// less (spec A-5). At `deadline` the server gives up and the vehicle stays over the point.
/// Any command to the vehicle ends the wait.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct LandHereWait {
    pub target: Position,
    pub deadline: Moment,
}

/// The vehicle's place in a pad order (spec FLT-11).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct PadOrderWait {
    pub order: u64,
    pub layer_m: f64,
    pub phase: PadPhase,
    /// Set while the order holds the vehicle; a mission_start is then refused as
    /// `pad_order_held`.
    pub hold: Option<PadHold>,
    pub waiting_for: Option<PadBlocker>,
    /// Why the safety check refused the order's last resume of this vehicle (spec C-8).
    /// `never_pushed`, `differs` and `board_changed` stop the order's resumes until the operator
    /// commands the vehicle; the others are tried again after 5 s. The vehicle stays held.
    pub resume_refused: Option<UnverifiedKind>,
}

/// Why the safety check refused a mission entry (spec C-8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnverifiedKind {
    /// No verified safety push for this vehicle.
    NeverPushed,
    /// A safety value differs from the verified push.
    Differs,
    /// Another firmware, or another release of it, answers as this vehicle.
    BoardChanged,
    /// A safety value or the firmware version could not be read.
    Unreadable,
    /// The check ran past its deadline.
    Timeout,
    /// A safety push or preview of the vehicle held its turn past the deadline.
    Busy,
    /// The push judged a battery reserve, and the vehicle reports no remaining percentage.
    BatteryMonitorUnsuitable,
}

impl From<api::UnverifiedKind> for UnverifiedKind {
    fn from(kind: api::UnverifiedKind) -> Self {
        match kind {
            api::UnverifiedKind::NeverPushed => Self::NeverPushed,
            api::UnverifiedKind::Differs => Self::Differs,
            api::UnverifiedKind::BoardChanged => Self::BoardChanged,
            api::UnverifiedKind::Unreadable => Self::Unreadable,
            api::UnverifiedKind::Timeout => Self::Timeout,
            api::UnverifiedKind::Busy => Self::Busy,
            api::UnverifiedKind::BatteryMonitorUnsuitable => Self::BatteryMonitorUnsuitable,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PadPhase {
    Climb,
    Landing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PadHold {
    Pausing,
    Held,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct PadBlocker {
    pub sysid: u8,
    pub reason: WaitReason,
}

/// `peer_unknown`: the other vehicle cannot be seen, so it is not taken as out of the way. Any
/// flight command releases this vehicle from the order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WaitReason {
    PeerInTheWay,
    PeerUnknown,
}

/// The vehicle is outside a keep-in fence or inside a keep-out fence. Raised at the boundary,
/// cleared 3 m back inside the legal side (spec A-6).
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct FenceBreach {
    pub fence: String,
    pub kind: FenceKindName,
    /// The position sample that raised it.
    pub basis: PositionBasis,
    /// From the boundary, at `basis`.
    pub distance_m: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct PositionBasis {
    pub position: Position,
    pub at: Moment,
    pub source: SourceKind,
    /// The GPS fix fresh at `at`; `null` when none was.
    pub gps: Option<GpsFix>,
}

/// One observed field. Stale from 3 s after `at` (spec A-2).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Observed<T> {
    Unknown,
    Fresh { value: T, at: Moment },
    Stale { value: T, at: Moment },
}

impl<T> Observed<T> {
    fn map<U>(self, f: impl FnOnce(T) -> U) -> Observed<U> {
        match self {
            Self::Unknown => Observed::Unknown,
            Self::Fresh { value, at } => Observed::Fresh {
                value: f(value),
                at,
            },
            Self::Stale { value, at } => Observed::Stale {
                value: f(value),
                at,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VehicleOrigin {
    Real,
    Sim { studio: String, run_id: String },
}

impl From<&api::VehicleOrigin> for VehicleOrigin {
    fn from(origin: &api::VehicleOrigin) -> Self {
        match origin {
            api::VehicleOrigin::Real => Self::Real,
            api::VehicleOrigin::Sim { studio, run_id } => Self::Sim {
                studio: studio.clone(),
                run_id: run_id.clone(),
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum VehicleProfile {
    /// No HEARTBEAT arrived yet, or its autopilot or vehicle type is not one Simi knows.
    Unresolved,
    /// A fixed-wing, VTOL or helicopter. Shown with its telemetry; every mode verb and upload
    /// is refused with `vehicle_unsupported`.
    Unsupported { mav_type: u8 },
    /// A multirotor.
    Resolved { firmware: Firmware },
}

impl From<mav::Profile> for VehicleProfile {
    fn from(profile: mav::Profile) -> Self {
        match profile {
            mav::Profile::Unresolved => Self::Unresolved,
            mav::Profile::Unsupported { mav_type } => Self::Unsupported { mav_type },
            mav::Profile::Resolved { firmware } => Self::Resolved {
                firmware: match firmware {
                    mav::Firmware::Px4 => Firmware::Px4,
                    mav::Firmware::ArduPilot => Firmware::Ardupilot,
                },
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Firmware {
    Px4,
    Ardupilot,
}

/// Whether the vehicle has a live route. Losing it keeps every observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum VehicleLink {
    NeverSeen,
    Alive {
        route: LinkRoute,
        last_heartbeat: Moment,
    },
    Lost {
        since: Moment,
        last_route: LinkRoute,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct LinkRoute {
    pub link: u32,
    pub autopilot_component: u8,
    /// Lower wins.
    pub priority: u8,
    pub signed: bool,
}

impl From<api::RouteSummary> for LinkRoute {
    fn from(route: api::RouteSummary) -> Self {
        Self {
            link: route.link.get(),
            autopilot_component: route.autopilot_component,
            priority: route.priority.0,
            signed: route.signed,
        }
    }
}

/// Spec A-15.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum VehicleIdentity {
    Ok,
    /// Two boards answer as this sysid. Its telemetry is ignored until resolved.
    Conflict {
        links: Vec<u32>,
    },
    /// One board is kept. Commands go only on `routable`.
    Restricted {
        /// The kept board's UID in lowercase hex.
        kept: String,
        routable: Vec<u32>,
    },
}

impl From<&api::IdentityState> for VehicleIdentity {
    fn from(identity: &api::IdentityState) -> Self {
        let ids = |links: &[api::LinkId]| links.iter().map(|link| link.get()).collect();
        match identity {
            api::IdentityState::Ok => Self::Ok,
            api::IdentityState::Conflict { links } => Self::Conflict { links: ids(links) },
            api::IdentityState::Restricted { kept, routable } => Self::Restricted {
                kept: match kept {
                    api::BoardId::Uid(uid) => format!("{uid:016x}"),
                    api::BoardId::Uid2(bytes) => bytes.iter().map(|b| format!("{b:02x}")).collect(),
                },
                routable: ids(routable),
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct TelemetrySource {
    pub current: SourceKind,
    /// The last change. `null` until the first.
    pub switched: Option<SourceSwitch>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    Companion,
    Mavlink,
}

impl From<api::Source> for SourceKind {
    fn from(source: api::Source) -> Self {
        match source {
            api::Source::Companion => Self::Companion,
            api::Source::Mavlink => Self::Mavlink,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct SourceSwitch {
    pub reason: SwitchReason,
    pub at: Moment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SwitchReason {
    CompanionHeard,
    CompanionSilent,
}

impl From<api::SwitchReason> for SwitchReason {
    fn from(reason: api::SwitchReason) -> Self {
        match reason {
            api::SwitchReason::CompanionHeard => Self::CompanionHeard,
            api::SwitchReason::CompanionSilent => Self::CompanionSilent,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct ArmedState {
    pub armed: bool,
    pub basis: ArmedBasis,
}

/// An arm or disarm ACK shows at once; the next telemetry wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ArmedBasis {
    Telemetry,
    CommandAck,
}

impl From<api::ArmedBasis> for ArmedBasis {
    fn from(basis: api::ArmedBasis) -> Self {
        match basis {
            api::ArmedBasis::Telemetry => Self::Telemetry,
            api::ArmedBasis::CommandAck => Self::CommandAck,
        }
    }
}

/// The mode a HEARTBEAT reported. `name` and `category` are `null` for a mode Simi does not
/// know; `custom_mode` is `null` when the HEARTBEAT set no custom mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct FlightMode {
    pub name: Option<&'static str>,
    pub category: Option<ModeCategory>,
    pub custom_mode: Option<u32>,
}

impl From<mav::Mode> for FlightMode {
    fn from(mode: mav::Mode) -> Self {
        let custom_mode = match mode {
            mav::Mode::Known(known) => Some(known.custom_mode()),
            mav::Mode::Unknown { custom_mode } => custom_mode,
        };
        Self {
            name: mode.name(),
            category: mode.category().map(ModeCategory::from),
            custom_mode,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModeCategory {
    Manual,
    AltitudeHold,
    PositionHold,
    Guided,
    AutoMission,
    Takeoff,
    Return,
    Landing,
    Other,
}

impl From<mav::ModeCategory> for ModeCategory {
    fn from(category: mav::ModeCategory) -> Self {
        match category {
            mav::ModeCategory::Manual => Self::Manual,
            mav::ModeCategory::AltitudeHold => Self::AltitudeHold,
            mav::ModeCategory::PositionHold => Self::PositionHold,
            mav::ModeCategory::Guided => Self::Guided,
            mav::ModeCategory::AutoMission => Self::AutoMission,
            mav::ModeCategory::Takeoff => Self::Takeoff,
            mav::ModeCategory::Return => Self::Return,
            mav::ModeCategory::Landing => Self::Landing,
            mav::ModeCategory::Other => Self::Other,
        }
    }
}

/// One verb's verdict. `reason` and `params` are the error code and params issuing it would get.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct VerbAvailability {
    pub verb: VerbName,
    pub allowed: bool,
    pub reason: Option<&'static str>,
    #[schema(value_type = Object)]
    pub params: Params,
}

impl VerbAvailability {
    fn of(verb: api::Verb, availability: &api::Availability) -> Self {
        let (allowed, reason, params) = match availability {
            api::Availability::Allowed => (true, None, Params::new()),
            api::Availability::Blocked(reason) => {
                let (code, params) = crate::command::http::reject(reason);
                (false, Some(code), params)
            }
        };
        Self {
            verb: VerbName::from(verb),
            allowed,
            reason,
            params,
        }
    }
}

macro_rules! verb_names {
    ($($verb:ident,)+) => {
        /// Every verb, as the command body's `verb` names it.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
        #[serde(rename_all = "snake_case")]
        pub enum VerbName {
            $($verb,)+
        }

        impl From<api::Verb> for VerbName {
            fn from(verb: api::Verb) -> Self {
                match verb {
                    $(api::Verb::$verb => Self::$verb,)+
                }
            }
        }
    };
}

verb_names! {
    Arm,
    Disarm,
    Takeoff,
    Land,
    Rtl,
    SetMode,
    ChangeSpeed,
    Pause,
    Continue,
    MissionStart,
    SetCurrent,
    Goto,
    LandHere,
    ChangeAltitude,
    SetYaw,
    HoldYaw,
    Capture,
    Gimbal,
    PointGimbalAt,
    PointGimbalClear,
    StopTracking,
    MotorTest,
    MotorStop,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum GimbalPointing {
    /// None since the server started. One made before a restart may still hold.
    Unknown,
    Active {
        at: Position,
        since: Moment,
    },
    Cleared,
    Overridden,
}

/// WGS84 degrees.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct Position {
    pub lat_deg: f64,
    pub lon_deg: f64,
}

impl From<api::Position> for Position {
    fn from(position: api::Position) -> Self {
        Self {
            lat_deg: position.lat_deg,
            lon_deg: position.lon_deg,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct Altitude {
    pub above_home_m: f64,
}

/// Degrees clockwise from true north.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct Heading {
    pub deg: f64,
}

/// Climb is positive upward.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct Velocity {
    pub ground_mps: f64,
    pub climb_mps: f64,
}

/// A part the vehicle did not report is `null`, not zero.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct Battery {
    pub voltage_v: Option<f64>,
    pub remaining_pct: Option<f64>,
    pub current_a: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct GpsFix {
    pub fix: FixType,
    pub satellites: Option<u8>,
    /// Horizontal dilution of precision. `null` when the receiver did not report it.
    pub hdop: Option<f64>,
}

impl From<api::GpsFix> for GpsFix {
    fn from(gps: api::GpsFix) -> Self {
        Self {
            fix: FixType::from(gps.fix),
            satellites: gps.satellites,
            hdop: gps.hdop.map(api::Hdop::value),
        }
    }
}

/// MAVLink GPS_FIX_TYPE. `other` carries a value newer than this list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FixType {
    NoGps,
    NoFix,
    Fix2d,
    Fix3d,
    Dgps,
    RtkFloat,
    RtkFixed,
    Static,
    Ppp,
    Other(u8),
}

impl From<api::FixType> for FixType {
    fn from(fix: api::FixType) -> Self {
        match fix {
            api::FixType::NoGps => Self::NoGps,
            api::FixType::NoFix => Self::NoFix,
            api::FixType::Fix2d => Self::Fix2d,
            api::FixType::Fix3d => Self::Fix3d,
            api::FixType::Dgps => Self::Dgps,
            api::FixType::RtkFloat => Self::RtkFloat,
            api::FixType::RtkFixed => Self::RtkFixed,
            api::FixType::Static => Self::Static,
            api::FixType::Ppp => Self::Ppp,
            api::FixType::Other(value) => Self::Other(value),
        }
    }
}

/// The altitude is above mean sea level.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct Home {
    pub position: Position,
    pub amsl_m: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum VehicleStatus {
    Unknown,
    Offline,
    Landed,
    Ready,
    Flying,
    Returning,
}

impl From<api::VehicleStatus> for VehicleStatus {
    fn from(status: api::VehicleStatus) -> Self {
        match status {
            api::VehicleStatus::Unknown => Self::Unknown,
            api::VehicleStatus::Offline => Self::Offline,
            api::VehicleStatus::Landed => Self::Landed,
            api::VehicleStatus::Ready => Self::Ready,
            api::VehicleStatus::Flying => Self::Flying,
            api::VehicleStatus::Returning => Self::Returning,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct VehicleList {
    pub server_time: Moment,
    pub vehicles: Vec<Vehicle>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct VehicleReading {
    pub server_time: Moment,
    pub vehicle: Vehicle,
}

/// The fleet has no vehicle with this sysid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownVehicle(pub u8);

impl DomainError for UnknownVehicle {
    fn code(&self) -> &'static str {
        "unknown_vehicle"
    }

    fn status(&self) -> StatusCode {
        StatusCode::NOT_FOUND
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        params.insert("sysid".to_owned(), self.0.into());
        params
    }

    fn situations() -> &'static [&'static str] {
        &[
            "vehicle_management_get_vehicle_unknown_vehicle",
            "vehicle_missions_vehicle_mission_capability_unknown_vehicle",
        ]
    }
}

impl IntoResponse for UnknownVehicle {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}

#[derive(Clone)]
struct VehicleApi {
    states: Arc<dyn VehicleStates>,
    reader: Reader,
}

/// `GET /vehicles` and `GET /vehicles/{sysid}`, for `/api/ops/v1`.
pub fn routes(states: Arc<dyn VehicleStates>, reader: Reader) -> Routes {
    let read = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    Routes::new()
        .route(simi_http::handler!(list_vehicles), read)
        .route(simi_http::handler!(get_vehicle), read)
        .with_state(VehicleApi { states, reader })
}

/// Every vehicle the server knows, by sysid, including one that sent no telemetry yet.
#[utoipa::path(get, path = "/vehicles", responses((status = 200, body = VehicleList)))]
async fn list_vehicles(State(api): State<VehicleApi>) -> Json<VehicleList> {
    let fleet = api.states.subscribe().borrow().clone();
    let now = api.reader.now();
    Json(VehicleList {
        server_time: api.reader.moment(now),
        vehicles: api.reader.vehicles(&fleet, now.mono),
    })
}

/// One vehicle.
#[utoipa::path(
    get,
    path = "/vehicles/{sysid}",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    responses((status = 200, body = VehicleReading))
)]
async fn get_vehicle(
    State(api): State<VehicleApi>,
    Path(sysid): Path<u8>,
) -> Result<Json<VehicleReading>, UnknownVehicle> {
    let snapshot = api::Sysid::new(sysid)
        .and_then(|id| api.states.snapshot(id))
        .ok_or(UnknownVehicle(sysid))?;
    let now = api.reader.now();
    Ok(Json(VehicleReading {
        server_time: api.reader.moment(now),
        vehicle: api.reader.vehicle(&snapshot, now.mono),
    }))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    struct FixedClock(Stamp);

    impl Clock for FixedClock {
        fn now(&self) -> Stamp {
            self.0
        }
    }

    fn vehicle_with_position(at: Stamp) -> VehicleSnapshot {
        let sysid = api::Sysid::new(7).unwrap();
        let mut snapshot = VehicleSnapshot::unobserved(
            sysid,
            api::VehicleOrigin::Real,
            api::LinkState::NeverSeen,
            api::IdentityState::Ok,
            api::Availabilities::from_fn(|_| api::Availability::Allowed),
            at,
        );
        snapshot.position = api::Fresh::observed(
            api::Position {
                lat_deg: 37.5,
                lon_deg: 127.0,
            },
            at,
        );
        snapshot
    }

    fn json(vehicle: &Vehicle) -> serde_json::Value {
        serde_json::to_value(vehicle).unwrap()
    }

    #[test]
    fn a_field_reads_stale_from_three_seconds_after_it_was_observed() {
        let at = Stamp::now();
        let reader = Reader::new(Arc::new(FixedClock(at)));
        let snapshot = vehicle_with_position(at);

        let fresh = json(&reader.vehicle(&snapshot, at.mono + Duration::from_millis(2_999)));
        assert_eq!(fresh["position"]["state"], "fresh");
        assert_eq!(fresh["position"]["value"]["lat_deg"], 37.5);
        assert_eq!(fresh["position"]["at"]["mono_ms"], 0);

        let stale = json(&reader.vehicle(&snapshot, at.mono + Duration::from_secs(3)));
        assert_eq!(stale["position"]["state"], "stale");
        assert_eq!(stale["position"]["value"]["lon_deg"], 127.0);

        assert_eq!(stale["armed"], serde_json::json!({ "state": "unknown" }));
        assert_eq!(stale["status"], "unknown");
        assert_eq!(stale["link"], serde_json::json!({ "state": "never_seen" }));
    }

    #[test]
    fn mono_ms_counts_from_the_readers_zero_both_ways() {
        let zero = Stamp::now();
        let reader = Reader::new(Arc::new(FixedClock(zero)));
        let later = Stamp {
            wall: zero.wall + Duration::from_millis(1_500),
            mono: zero.mono + Duration::from_millis(1_500),
        };
        assert_eq!(reader.moment(later).mono_ms, 1_500);
        assert_eq!(
            reader.moment(later).wall_ms - reader.moment(zero).wall_ms,
            1_500
        );
        if let Some(earlier) = zero.mono.checked_sub(Duration::from_millis(250)) {
            let earlier = Stamp {
                wall: zero.wall,
                mono: earlier,
            };
            assert_eq!(reader.moment(earlier).mono_ms, -250);
        }
    }
}
