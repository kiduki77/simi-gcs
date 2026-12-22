//! Reshoot requests (spec MIS-48): a request from the field analyser (G6-20), a file, or a paired
//! Studio (G5-19) becomes a plan of the targets that pass every vehicle-free check, and a mission
//! in the library only when an operator approves it. Nothing here uploads.
//!
//! [`reshoots`] gives two handles. [`ReshootIntake`] only takes requests in, so the in-process
//! callers that receive it cannot decide anything. [`ReshootDecisions`] plans, approves and
//! rejects, and only the operator routes ([`http`]) hold it.

pub mod http;

use std::sync::Arc;

use ops_api::AltitudeLimit;
use serde::Serialize;
use serde_json::{Map, Value};
use simi_http::Actor;
use simi_store::Store;
use world_api::ReshootRequestId;
use world_api::reshoot::{ReshootRequest, TargetId};

use crate::buildings::BuildingData;
use crate::http::FenceSource;
use crate::library::Library;
use crate::plan::MissionPlan;
use crate::terrain::Terrain;
use crate::validate::PlanIssue;
use crate::vworld::SpatialHost;
use crate::vworld::store::SpatialStore;

/// The EGM2008 geoid: how far sea level lies above the WGS84 ellipsoid at a place.
pub trait Geoid: Send + Sync + 'static {
    /// `None` outside the model's coverage.
    fn undulation_m(&self, lat_deg: f64, lon_deg: f64) -> Option<f64>;
}

/// What intake judges targets against.
pub struct ReshootInputs {
    pub terrain: Terrain,
    pub buildings: Arc<dyn BuildingData>,
    pub spatial: SpatialStore,
    /// `map.airspace.max_age_days`.
    pub spatial_host: Arc<dyn SpatialHost>,
    pub fences: Arc<dyn FenceSource>,
    pub limit: Arc<dyn AltitudeLimit>,
    pub geoid: Arc<dyn Geoid>,
}

/// Takes requests in. Holds no library writer and no upload.
#[derive(Clone)]
pub struct ReshootIntake {
    _todo: (),
}

/// Plans, approves and rejects. Only the operator routes hold it.
#[derive(Clone)]
pub struct ReshootDecisions {
    _todo: (),
}

pub fn reshoots(
    _store: Store,
    _inputs: ReshootInputs,
    _library: Library,
) -> (ReshootIntake, ReshootDecisions) {
    todo!("G4-34: reshoot intake and decisions")
}

/// How a request came in.
#[derive(Debug, Clone)]
pub enum Arrival {
    /// `POST /reshoot-requests` by an operator.
    File { actor: Actor },
    /// The paired Studio, by its service name.
    Studio { service: String },
    /// The field analyser in this process.
    Field,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReshootStatus {
    Received,
    Planned,
    Approved,
    Rejected,
}

/// A request as intake left it: `plan` when it could be planned.
#[derive(Debug, Clone, Serialize)]
pub struct Intake {
    pub id: ReshootRequestId,
    pub status: ReshootStatus,
    pub plan: Option<ReshootPlan>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReshootPlan {
    pub request: ReshootRequestId,
    pub mission: MissionPlan,
    pub kept: Vec<TargetId>,
    pub needs_altitude_approval: Vec<AltitudeFlag>,
    pub limit_m: u32,
    pub dropped: Vec<Dropped>,
    pub issues: Vec<PlanIssue>,
}

/// A kept target above the altitude limit.
#[derive(Debug, Clone, Serialize)]
pub struct AltitudeFlag {
    pub target: TargetId,
    pub max_agl_m: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Dropped {
    pub target: TargetId,
    pub reason: DropReason,
    pub params: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DropReason {
    TerrainUnknown,
    Airspace,
    Fence,
    Clearance,
    OverBudget,
    AltitudeOutOfRange,
}

#[derive(Debug, Clone)]
pub enum IntakeError {}

impl ReshootIntake {
    pub async fn intake(
        &self,
        _request: ReshootRequest,
        _arrival: Arrival,
    ) -> Result<Intake, IntakeError> {
        todo!("G4-34: intake a reshoot request")
    }
}
