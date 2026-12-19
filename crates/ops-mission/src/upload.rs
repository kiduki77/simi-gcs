//! One lane of a saved plan revision uploaded to one vehicle (MIS-22, MIS-23, spec appendix C):
//! expanded against the vehicle's own home, passed through every gate, the safety values pushed
//! and read back, then the mission transaction. Every upload that reaches the send leaves a row in
//! `mission_uploads` before anything is sent.
//!
//! The vehicle and the pre-upload gate are ports the assembly plugs in.

pub mod http;

use std::time::{Duration, Instant};

use ops_api::link::BoxFuture;
use ops_api::{Airborne, LinkEpoch, LinkUnavailable, MissionError, Stamp, Sysid};
use simi_http::Params;
use simi_mavlink::{FirmwareVersion, Profile, WireItem};
use simi_store::{Store, StoreError};

use crate::expand::OrderedMission;
use crate::plan::PlanPoint;
use crate::safety::HeldPush;

/// How long an upload waits for the vehicle's next HOME_POSITION: three periods of the 1 Hz
/// stream the link asks for.
pub const HOME_WAIT: Duration = Duration::from_secs(3);

/// The vehicle as one upload step reads it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UploadState {
    pub profile: Profile,
    pub firmware_version: Option<FirmwareVersion>,
    pub epoch: LinkEpoch,
    /// `ops_vehicle::status::airborne` at the caller's `now`; `Unknown` while the identity is not
    /// trusted.
    pub airborne: Airborne,
}

/// Why the vehicle cannot be read, in the spec A-15 order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateRefusal {
    UnknownVehicle,
    Link(LinkUnavailable),
}

/// A HOME_POSITION from the vehicle's own board.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HomeReading {
    pub position: PlanPoint,
    pub reported_amsl_m: f64,
    pub at: Stamp,
    pub epoch: LinkEpoch,
}

/// Why the wait for a home ended without one. The wait itself never times out; the upload bounds
/// it with [`HOME_WAIT`] (`no_home`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeFault {
    EpochChanged,
    IdentityUntrusted,
}

/// The vehicle side of an upload. The assembly implements it over the fleet and the link.
pub trait UploadVehicle: Send + Sync {
    fn state(&self, sysid: Sysid, now: Instant) -> Result<UploadState, StateRefusal>;

    /// The next HOME_POSITION the vehicle sends from now on.
    fn next_home(&self, sysid: Sysid) -> BoxFuture<'_, Result<HomeReading, HomeFault>>;

    /// The mission transaction with the logical `items`. Only a push made for this upload opens
    /// it.
    fn send_mission<'a>(
        &'a self,
        sysid: Sysid,
        items: &'a [WireItem],
        pushed: &'a HeldPush,
    ) -> BoxFuture<'a, Result<(), MissionError>>;
}

/// The pre-upload checks of spec appendix C-1 to C-4 (G5-30). A refusal is 409 with its code and
/// params.
pub trait UploadGate: Send + Sync {
    fn check<'a>(
        &'a self,
        sysid: Sysid,
        mission: &'a OrderedMission,
    ) -> BoxFuture<'a, Result<(), GateRefusal>>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct GateRefusal {
    pub code: &'static str,
    pub params: Params,
}

/// At start, before the routes serve: every row a previous run left `sending` becomes
/// `interrupted`.
pub async fn mark_interrupted(store: &Store) -> Result<(), StoreError> {
    let _ = store;
    todo!("G4-09")
}
