//! `/api/ops/v1/missions/firmware-support` and `/api/ops/v1/missions/validate`.
//!
//! The screen draws the check's result and blocks its buttons on it; it keeps no check of its own.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use serde::{Deserialize, Serialize};
use simi_http::{AssistantClass, Audit, Auth, Role, RouteSpec, Routes};
use simi_mavlink::Firmware;
use utoipa::ToSchema;

use crate::plan::{MissionPlan, PlanPoint};
use crate::support;
use crate::validate::{Checks, PlanFences, PlanIssue, validate};

/// The registered fences, as the check reads them. The assembly reads the fence registry.
pub trait FenceSource: Send + Sync {
    fn plan_fences(&self) -> PlanFences;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MissionFirmware {
    Ardupilot,
    Px4,
}

impl From<MissionFirmware> for Firmware {
    fn from(firmware: MissionFirmware) -> Self {
        match firmware {
            MissionFirmware::Ardupilot => Self::ArduPilot,
            MissionFirmware::Px4 => Self::Px4,
        }
    }
}

impl From<Firmware> for MissionFirmware {
    fn from(firmware: Firmware) -> Self {
        match firmware {
            Firmware::ArduPilot => Self::Ardupilot,
            Firmware::Px4 => Self::Px4,
        }
    }
}

/// The MAV_CMD numbers one firmware accepts in a mission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct FirmwareSupport {
    pub firmware: MissionFirmware,
    pub commands: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct FirmwareSupportTable {
    pub firmwares: Vec<FirmwareSupport>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ValidatePlan {
    pub plan: MissionPlan,
    /// Checks every lane against this firmware's table. Left out, the table is not checked.
    pub firmware: Option<MissionFirmware>,
    /// Where the vehicle takes off. Left out, fences judge the path from the first positioned step.
    pub launch: Option<PlanPoint>,
}

/// A check that ran. One that did not run cannot be reported as passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlanCheck {
    /// Order, values, positions, jumps, surveys and altitude frames.
    Plan,
    FirmwareSupport,
    Fences,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PlanValidation {
    pub issues: Vec<PlanIssue>,
    pub checked: Vec<PlanCheck>,
}

#[derive(Clone)]
struct MissionApi {
    fences: Arc<dyn FenceSource>,
}

/// `GET /missions/firmware-support` and `POST /missions/validate`, for `/api/ops/v1`.
pub fn routes(fences: Arc<dyn FenceSource>) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(firmware_support),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .route(
            simi_http::handler!(validate_plan),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only: a POST only to carry the plan"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(MissionApi { fences })
}

/// Which mission commands each firmware accepts. Fixed for this GCS build.
#[utoipa::path(
    get,
    path = "/missions/firmware-support",
    responses((status = 200, body = FirmwareSupportTable))
)]
async fn firmware_support() -> Json<FirmwareSupportTable> {
    Json(FirmwareSupportTable {
        firmwares: support::FIRMWARES
            .into_iter()
            .map(|firmware| FirmwareSupport {
                firmware: firmware.into(),
                commands: support::supported_commands(firmware)
                    .iter()
                    .map(|command| *command as u32)
                    .collect(),
            })
            .collect(),
    })
}

/// Checks a plan, each lane as its vehicle flies it, against the registered fences that apply to
/// it: those the plan names and those for every vehicle. Issues come back as data; a plan with
/// issues is still a 200.
#[utoipa::path(
    post,
    path = "/missions/validate",
    request_body = ValidatePlan,
    responses((status = 200, body = PlanValidation))
)]
async fn validate_plan(
    State(api): State<MissionApi>,
    Json(body): Json<ValidatePlan>,
) -> Json<PlanValidation> {
    let fences = api.fences.plan_fences();
    // Fence spans are exact geometry over every stretch, so a long plan runs off the async threads.
    let result = tokio::task::spawn_blocking(move || {
        let checks = Checks {
            firmware: body.firmware.map(Firmware::from),
            launch: body.launch,
            fences: Some(&fences),
        };
        let mut checked = vec![PlanCheck::Plan];
        if checks.firmware.is_some() {
            checked.push(PlanCheck::FirmwareSupport);
        }
        if matches!(fences, PlanFences::Loaded(_)) {
            checked.push(PlanCheck::Fences);
        }
        PlanValidation {
            issues: validate(&body.plan, &checks),
            checked,
        }
    })
    .await
    .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()));
    Json(result)
}
