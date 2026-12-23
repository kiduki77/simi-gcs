//! `/api/ops/v1/missions/firmware-support`, `/missions/validate`, `/missions/survey/area`,
//! `/missions/survey/split`, `/missions/survey/corridor`, `/missions/separation`,
//! `/missions/separation-4d` and `/shapes/import`.
//!
//! The screen draws the check's result and blocks its buttons on it; it keeps no check of its own.
//! A planner refusal is data too: the response says `rejected` with its issues.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use serde::{Deserialize, Serialize};
use simi_http::{AssistantClass, Audit, Auth, Role, RouteSpec, Routes};
use simi_mavlink::Firmware;
use utoipa::ToSchema;

use crate::plan::{MissionPlan, PlanPoint};
use crate::separation::{SeparationMinimum, SeparationReport, separation};
use crate::support;
use crate::survey::{
    AreaSurvey, CorridorSurvey, PlannedCorridor, PlannedSurvey, SplitShape, SurveyShare,
    plan_area_survey, plan_corridor_survey, split_survey,
};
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
        .route(
            simi_http::handler!(survey_area),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only: a POST only to carry the area"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(survey_split),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only: a POST only to carry the area"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(survey_corridor),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only: a POST only to carry the centreline"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(leg_separation),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only: a POST only to carry the plans"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(crate::separation_4d::check_separation_4d),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only: a POST only to carry the plans"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(crate::shapes::http::import_shapes),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("stores nothing: a POST only to carry the file"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(MissionApi { fences })
}

/// Runs geometry off the async threads.
pub(crate) async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum AreaSurveyResult {
    Planned(Box<PlannedSurvey>),
    Rejected { issues: Vec<PlanIssue> },
}

/// Plans an area survey: its lines, photo points, and the plan step that flies them.
#[utoipa::path(
    post,
    path = "/missions/survey/area",
    request_body = AreaSurvey,
    responses((status = 200, body = AreaSurveyResult))
)]
async fn survey_area(Json(body): Json<AreaSurvey>) -> Json<AreaSurveyResult> {
    Json(
        blocking(move || match plan_area_survey(&body) {
            Ok(planned) => AreaSurveyResult::Planned(Box::new(planned)),
            Err(issue) => AreaSurveyResult::Rejected {
                issues: vec![issue],
            },
        })
        .await,
    )
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SplitSurvey {
    pub survey: AreaSurvey,
    /// Vehicles to split between, 1 to 16.
    pub count: u32,
    pub shape: SplitShape,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SplitSurveyResult {
    Planned { shares: Vec<SurveyShare> },
    Rejected { issues: Vec<PlanIssue> },
}

/// Splits an area survey into pieces of equal area and plans each. All pieces or none.
#[utoipa::path(
    post,
    path = "/missions/survey/split",
    request_body = SplitSurvey,
    responses((status = 200, body = SplitSurveyResult))
)]
async fn survey_split(Json(body): Json<SplitSurvey>) -> Json<SplitSurveyResult> {
    Json(
        blocking(
            move || match split_survey(&body.survey, body.count, body.shape) {
                Ok(shares) => SplitSurveyResult::Planned { shares },
                Err(issue) => SplitSurveyResult::Rejected {
                    issues: vec![issue],
                },
            },
        )
        .await,
    )
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum CorridorSurveyResult {
    Planned(Box<PlannedCorridor>),
    Rejected { issues: Vec<PlanIssue> },
}

/// Plans a corridor survey: its passes, photo points, and the plan step that flies them.
#[utoipa::path(
    post,
    path = "/missions/survey/corridor",
    request_body = CorridorSurvey,
    responses((status = 200, body = CorridorSurveyResult))
)]
async fn survey_corridor(Json(body): Json<CorridorSurvey>) -> Json<CorridorSurveyResult> {
    Json(
        blocking(move || match plan_corridor_survey(&body) {
            Ok(planned) => CorridorSurveyResult::Planned(Box::new(planned)),
            Err(issue) => CorridorSurveyResult::Rejected {
                issues: vec![issue],
            },
        })
        .await,
    )
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SeparationRequest {
    /// Every lane of every plan is a leg; a plan without lanes is one.
    pub plans: Vec<MissionPlan>,
    /// Left out, 30 m horizontal and 15 m vertical.
    pub minimum: Option<SeparationMinimum>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SeparationResult {
    Measured(SeparationReport),
    Rejected { issues: Vec<PlanIssue> },
}

/// How close every pair of legs of the plans comes, and which pairs are in conflict.
#[utoipa::path(
    post,
    path = "/missions/separation",
    request_body = SeparationRequest,
    responses((status = 200, body = SeparationResult))
)]
async fn leg_separation(Json(body): Json<SeparationRequest>) -> Json<SeparationResult> {
    Json(
        blocking(
            move || match separation(&body.plans, body.minimum.unwrap_or_default()) {
                Ok(report) => SeparationResult::Measured(report),
                Err(issues) => SeparationResult::Rejected { issues },
            },
        )
        .await,
    )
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
    let result = blocking(move || {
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
    .await;
    Json(result)
}
