//! Sensor and RC calibration sessions (spec FLT-31). One session per vehicle runs as a task that
//! holds the vehicle's setup turn for its life, sends every command only after `ArmedGuard`
//! passes at that moment, and takes its outcome only from what the vehicle said. Progress goes
//! out on the app stream as `ops` `calibration`.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::response::Response;
use ops_api::{ArmedGuard, Clock, MavlinkFrame, Sysid};
use serde::{Deserialize, Serialize};
use simi_http::{Actor, AssistantClass, Audit, Auth, Role, RouteSpec, Routes};
use tokio::sync::{broadcast, watch};
use utoipa::ToSchema;

use crate::params::{ParamFirmware, ParamWrites};

const SETUP: RouteSpec = RouteSpec {
    auth: Auth::Session(Role::Admin),
    audit: Audit::NotAudited("audited by the handler with the outcome"),
    assistant: AssistantClass::Forbidden,
};

/// Calibration sessions and autopilot reboots. Clones share them.
#[derive(Clone)]
pub struct Calibrations {
    views: watch::Sender<CalibrationViews>,
}

/// The newest session of each vehicle that had one since the server started.
pub type CalibrationViews = BTreeMap<Sysid, CalibrationView>;

impl Calibrations {
    /// `guard` is checked right before every command and RC row write. `clock` dates the frames
    /// of `frames`, the link manager's frame feed.
    pub fn new(
        _writes: ParamWrites,
        _guard: ArmedGuard,
        _clock: Arc<dyn Clock>,
        _frames: broadcast::Receiver<MavlinkFrame>,
    ) -> Calibrations {
        Calibrations {
            views: watch::Sender::new(CalibrationViews::new()),
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<CalibrationViews> {
        self.views.subscribe()
    }

    pub fn routes(&self) -> Routes {
        Routes::new()
            .route(simi_http::handler!(start_calibration), SETUP)
            .route(simi_http::handler!(cancel_calibration), SETUP)
            .route(simi_http::handler!(apply_rc_calibration), SETUP)
            .route(simi_http::handler!(crate::reboot::reboot), SETUP)
            .with_state(self.clone())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CalibrationKind {
    Gyro,
    Level,
    Accel,
    Compass,
    Rc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CalibrationState {
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Unanswered,
    Rejected,
    LinkLost,
    Interrupted,
    EndedByReboot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CalibrationNote {
    /// The vehicle may still be calibrating: the GCS could not stop it.
    MayStillCalibrate,
    /// The vehicle may have saved the result of the step anyway.
    ResultMayBeApplied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RebootAdvice {
    None,
    Advised,
    Required,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct CompassView {
    pub id: u8,
    pub progress_pct: Option<u8>,
    pub status: Option<String>,
    pub fitness: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RcChannelView {
    pub channel: u8,
    pub min: u16,
    pub max: u16,
    pub current: u16,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct CalibrationView {
    pub id: u64,
    pub sysid: u8,
    pub kind: CalibrationKind,
    pub firmware: ParamFirmware,
    pub state: CalibrationState,
    /// The guard's reason when `state` is `interrupted`.
    pub interrupted_reason: Option<String>,
    pub note: Option<CalibrationNote>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub deadline_at: i64,
    pub progress_pct: Option<u8>,
    pub compasses: Vec<CompassView>,
    pub rc_channels: Vec<RcChannelView>,
    pub messages: Vec<String>,
    pub vehicle_said: Option<String>,
    pub reboot: RebootAdvice,
    /// `None` when the vehicle cannot confirm it.
    pub rc_input_restored: Option<bool>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CalibrationStartBody {
    pub kind: CalibrationKind,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RcApplyBody {
    pub session_id: u64,
}

/// Starts a calibration of a disarmed vehicle.
#[utoipa::path(post, path = "/vehicles/{sysid}/calibrations",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = CalibrationStartBody,
    responses((status = 201, body = CalibrationView)))]
async fn start_calibration(
    _actor: Actor,
    State(_calibrations): State<Calibrations>,
    Path(_sysid): Path<u8>,
    axum::Json(_body): axum::Json<CalibrationStartBody>,
) -> Response {
    todo!("G5-17")
}

/// Ends a running session.
#[utoipa::path(post, path = "/vehicles/{sysid}/calibrations/{id}/cancel",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250), ("id" = u64, Path)),
    responses((status = 200, body = CalibrationView)))]
async fn cancel_calibration(
    _actor: Actor,
    State(_calibrations): State<Calibrations>,
    Path((_sysid, _id)): Path<(u8, u64)>,
) -> Response {
    todo!("G5-17")
}

/// Writes the RC ranges a running RC session measured.
#[utoipa::path(post, path = "/vehicles/{sysid}/rc-calibration/apply",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = RcApplyBody,
    responses((status = 200)))]
async fn apply_rc_calibration(
    _actor: Actor,
    State(_calibrations): State<Calibrations>,
    Path(_sysid): Path<u8>,
    axum::Json(_body): axum::Json<RcApplyBody>,
) -> Response {
    todo!("G5-17")
}
