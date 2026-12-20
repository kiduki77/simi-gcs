//! The pre-upload gate of spec appendix C-1 to C-5 (G5-30): the planned survey camera against
//! the camera on the `primary` station, the companion's capture capabilities asked during this
//! upload, and PX4's trigger parameters read live. A refusal is 409 before anything is sent.
//!
//! The file names no `crate::` or `super::` path, so `tests/appendix_c.rs` includes it as is.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use catalog_api::CameraSpec;
use fleet_models::{Asked, Observed};
use ops_api::Sysid;
use ops_api::link::BoxFuture;
use ops_mission::OrderedMission;
use ops_mission::safety::SafetyReader;
use ops_mission::upload::{GateRefusal, UploadGate};

/// How long the companion has to answer, per vehicle and overall (spec C-2).
pub const CAPABILITY_ASK: Duration = Duration::from_secs(5);

pub struct CaptureGate {
    pub mounts: Arc<dyn Mounts>,
    pub companions: Arc<dyn Companions>,
    pub reader: Arc<dyn SafetyReader>,
}

/// What is mounted on a vehicle now, by station.
pub trait Mounts: Send + Sync {
    fn mounted(&self, sysid: Sysid) -> BoxFuture<'_, Result<Vec<Mounted>, MountsUnreadable>>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct Mounted {
    pub station: String,
    /// `None` when the mounted part's revision does not resolve to a camera.
    pub camera: Option<MountedCamera>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MountedCamera {
    /// "Vendor Model", as the refusal shows it.
    pub name: String,
    pub spec: CameraSpec,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MountsUnreadable;

/// The companion asked for its capabilities now.
pub trait Companions: Send + Sync {
    fn ask(&self, sysid: Sysid, within: Duration) -> BoxFuture<'_, CapabilityAsk>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapabilityAsk {
    NoCompanion,
    /// The words of a report received during this ask; `None` when it carried no list.
    Report(Option<BTreeSet<String>>),
    Unknown(UnknownReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownReason {
    TimedOut,
    Unreachable,
    Unreadable,
    AgentTooOld,
}

/// One `RegistryFacts::refresh_where` row read as an ask that began `asked_for` ago.
pub fn capability_ask(
    _observed: &Observed,
    _asked: Option<Asked>,
    _asked_for: Duration,
) -> CapabilityAsk {
    todo!("G5-30: capability_ask")
}

impl UploadGate for CaptureGate {
    fn check<'a>(
        &'a self,
        _sysid: Sysid,
        _mission: &'a OrderedMission,
    ) -> BoxFuture<'a, Result<(), GateRefusal>> {
        todo!("G5-30: CaptureGate::check")
    }
}
