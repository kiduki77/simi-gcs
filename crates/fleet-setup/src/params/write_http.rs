//! `PUT /api/fleet/v1/vehicles/{sysid}/params`, `POST .../params/batch`,
//! `POST .../params/batch/{id}/revert` and `POST .../esc-calibration` (spec FLT-30, FLT-33).
//! Administrators only. Each is audited by its handler once the vehicle was read back, with the
//! sysid, the old and new values and how the write ended.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ops_api::{LinkUnavailable, ParamName, Sysid};
use serde::{Deserialize, Serialize};
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, DomainError, Params as ErrorParams, Role,
    RouteSpec, Routes,
};
use simi_mavlink::ParamValue;
use utoipa::ToSchema;

use super::http::{ParamTypeName, number};
use super::metadata::MetadataSupport;
use super::write::{
    Batch, Change, Landed, ParamWrites, Plan, RangeCheck, Reverted, RowOutcome, WriteError, Written,
};
use crate::esc::{EscArmedForBoot, EscError};

const WRITE: RouteSpec = RouteSpec {
    auth: Auth::Session(Role::Admin),
    audit: Audit::NotAudited("audited by the handler with the values read back"),
    assistant: AssistantClass::Forbidden,
};

/// One parameter write may be an assistant's approval card (G7-03). The card carries no
/// `confirm_out_of_range`, so an out-of-range value still needs the screen.
const WRITE_ONE: RouteSpec = RouteSpec {
    assistant: AssistantClass::Proposal,
    ..WRITE
};

impl ParamWrites {
    pub fn routes(&self) -> Routes {
        Routes::new()
            .route(simi_http::handler!(write_param), WRITE_ONE)
            .route(simi_http::handler!(param_batch), WRITE)
            .route(simi_http::handler!(revert_batch), WRITE)
            .route(simi_http::handler!(esc_calibration), WRITE)
            .with_state(self.clone())
    }
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ParamWriteBody {
    pub name: String,
    pub value: f64,
    /// The `revision` of the list the value was chosen from. A write against another list is
    /// refused with `param_list_changed`.
    pub list_revision: u64,
    /// Writes a value outside the descriptions' recommended range, or a range the descriptions
    /// give inverted. Audited.
    #[serde(default)]
    pub confirm_out_of_range: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ParamWritten {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: ParamTypeName,
    #[schema(value_type = Option<f64>)]
    pub previous: Option<serde_json::Number>,
    /// As read back from the vehicle.
    #[schema(value_type = Option<f64>)]
    pub value: Option<serde_json::Number>,
}

impl From<Written> for ParamWritten {
    fn from(written: Written) -> Self {
        ParamWritten {
            name: written.name.as_str().to_owned(),
            ty: written.ty.into(),
            previous: number(written.previous),
            value: number(written.value),
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ParamChange {
    pub name: String,
    pub value: f64,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ParamBatchBody {
    pub changes: Vec<ParamChange>,
    /// The digest of the plan being confirmed. Without it, the batch is planned and nothing is
    /// written.
    #[serde(default)]
    pub plan_digest: Option<String>,
    #[serde(default)]
    pub confirm_out_of_range: bool,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ParamRange {
    Within,
    Outside {
        min: Option<f64>,
        max: Option<f64>,
    },
    /// The descriptions give a minimum above the maximum.
    Unjudgeable {
        min: f64,
        max: f64,
    },
}

impl From<RangeCheck> for ParamRange {
    fn from(range: RangeCheck) -> Self {
        match range {
            RangeCheck::Within => ParamRange::Within,
            RangeCheck::Outside { min, max } => ParamRange::Outside { min, max },
            RangeCheck::Unjudgeable { min, max } => ParamRange::Unjudgeable { min, max },
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ParamPlanRow {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: ParamTypeName,
    #[schema(value_type = Option<f64>)]
    pub previous: Option<serde_json::Number>,
    #[schema(value_type = Option<f64>)]
    pub value: Option<serde_json::Number>,
    /// Applying a row outside its range needs `confirm_out_of_range`.
    pub range: ParamRange,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ParamRowOutcome {
    /// Read back as written.
    Written {
        #[schema(value_type = Option<f64>)]
        read: Option<serde_json::Number>,
    },
    /// The vehicle holds another value.
    Rejected {
        #[schema(value_type = Option<f64>)]
        read: Option<serde_json::Number>,
    },
    /// Sent, and the vehicle could not be read back.
    Unknown,
    /// Refused before anything was sent, with the error code.
    Failed {
        code: String,
    },
    NotAttempted,
}

impl From<&RowOutcome> for ParamRowOutcome {
    fn from(outcome: &RowOutcome) -> Self {
        match outcome {
            RowOutcome::Landed(Landed::Written(read)) => ParamRowOutcome::Written {
                read: number(*read),
            },
            RowOutcome::Landed(Landed::Rejected(read)) => ParamRowOutcome::Rejected {
                read: number(*read),
            },
            RowOutcome::Landed(Landed::Unknown) => ParamRowOutcome::Unknown,
            RowOutcome::Failed(error) => ParamRowOutcome::Failed {
                code: error.code().to_owned(),
            },
            RowOutcome::NotAttempted => ParamRowOutcome::NotAttempted,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ParamBatchRow {
    pub name: String,
    #[schema(value_type = Option<f64>)]
    pub previous: Option<serde_json::Number>,
    #[schema(value_type = Option<f64>)]
    pub value: Option<serde_json::Number>,
    pub outcome: ParamRowOutcome,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ParamBatchView {
    /// Nothing written. Send the same changes with `plan_digest` to apply.
    Planned {
        plan_digest: String,
        /// By name.
        rows: Vec<ParamPlanRow>,
        /// Asked-for parameters that already hold the value.
        unchanged: Vec<String>,
    },
    /// Every row was written and read back.
    Applied { id: u64, rows: Vec<ParamBatchRow> },
    /// A row did not land as asked; the rows after it were not attempted. Revert with
    /// `POST .../params/batch/{id}/revert`.
    Stopped { id: u64, rows: Vec<ParamBatchRow> },
}

impl From<Plan> for ParamBatchView {
    fn from(plan: Plan) -> Self {
        ParamBatchView::Planned {
            plan_digest: plan.digest,
            rows: plan
                .rows
                .into_iter()
                .map(|row| ParamPlanRow {
                    name: row.name.as_str().to_owned(),
                    ty: row.ty.into(),
                    previous: number(row.previous),
                    value: number(row.value),
                    range: row.range.into(),
                })
                .collect(),
            unchanged: plan
                .unchanged
                .iter()
                .map(|name| name.as_str().to_owned())
                .collect(),
        }
    }
}

impl From<Batch> for ParamBatchView {
    fn from(batch: Batch) -> Self {
        let applied = batch.applied();
        let rows = batch
            .rows
            .iter()
            .map(|row| ParamBatchRow {
                name: row.name.as_str().to_owned(),
                previous: number(row.previous),
                value: number(row.value),
                outcome: (&row.outcome).into(),
            })
            .collect();
        if applied {
            ParamBatchView::Applied { id: batch.id, rows }
        } else {
            ParamBatchView::Stopped { id: batch.id, rows }
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ParamRevertRow {
    pub name: String,
    /// The value from before the batch.
    #[schema(value_type = Option<f64>)]
    pub value: Option<serde_json::Number>,
    pub outcome: ParamRowOutcome,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ParamBatchReverted {
    pub id: u64,
    /// Every row the batch touched holds its old value again, as read back.
    pub complete: bool,
    /// Newest first.
    pub rows: Vec<ParamRevertRow>,
}

impl From<Reverted> for ParamBatchReverted {
    fn from(reverted: Reverted) -> Self {
        ParamBatchReverted {
            id: reverted.id,
            complete: reverted.complete(),
            rows: reverted
                .rows
                .iter()
                .map(|row| ParamRevertRow {
                    name: row.name.as_str().to_owned(),
                    value: number(row.value),
                    outcome: (&row.outcome).into(),
                })
                .collect(),
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct EscCalibrationBody {
    /// The operator states that no propeller is mounted: the motors spin to full throttle.
    pub props_removed: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct EscCalibrationSet {
    #[schema(value_type = Option<f64>)]
    pub previous: Option<serde_json::Number>,
    /// `ESC_CALIBRATION` as read back. The vehicle calibrates at its next power-up and then sets
    /// it to 0.
    #[schema(value_type = Option<f64>)]
    pub value: Option<serde_json::Number>,
}

impl From<EscArmedForBoot> for EscCalibrationSet {
    fn from(set: EscArmedForBoot) -> Self {
        EscCalibrationSet {
            previous: number(set.previous),
            value: number(set.value),
        }
    }
}

fn sysid(value: u8) -> Result<Sysid, WriteError> {
    Sysid::new(value).ok_or(WriteError::UnknownVehicle)
}

fn param_name(name: &str) -> Result<ParamName, WriteError> {
    ParamName::new(name).ok_or_else(|| WriteError::UnknownParam(name.to_owned()))
}

/// Writes one parameter of the vehicle's current list and reads it back. Only that item of the
/// list changes. Refused while the vehicle is armed or its armed state is unknown.
#[utoipa::path(put, path = "/vehicles/{sysid}/params",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = ParamWriteBody,
    responses((status = 200, body = ParamWritten)))]
async fn write_param(
    actor: Actor,
    State(writes): State<ParamWrites>,
    Path(sysid_value): Path<u8>,
    Json(body): Json<ParamWriteBody>,
) -> Result<Json<ParamWritten>, WriteError> {
    let sysid = sysid(sysid_value)?;
    let name = param_name(&body.name)?;
    let written = writes
        .write(
            sysid,
            name,
            body.value,
            body.list_revision,
            body.confirm_out_of_range,
            actor,
        )
        .await?;
    Ok(Json(written.into()))
}

/// Plans a batch of writes, or with `plan_digest` applies the plan. A batch writes only on a
/// firmware series whose descriptions are verified.
#[utoipa::path(post, path = "/vehicles/{sysid}/params/batch",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = ParamBatchBody,
    responses((status = 200, body = ParamBatchView)))]
async fn param_batch(
    actor: Actor,
    State(writes): State<ParamWrites>,
    Path(sysid_value): Path<u8>,
    Json(body): Json<ParamBatchBody>,
) -> Result<Json<ParamBatchView>, WriteError> {
    let sysid = sysid(sysid_value)?;
    let changes = body
        .changes
        .iter()
        .map(|change| {
            Ok(Change {
                name: param_name(&change.name)?,
                value: change.value,
            })
        })
        .collect::<Result<Vec<_>, WriteError>>()?;
    let Some(digest) = body.plan_digest else {
        return Ok(Json(writes.plan(sysid, &changes)?.into()));
    };
    let batch = writes
        .apply(sysid, changes, digest, body.confirm_out_of_range, actor)
        .await?;
    Ok(Json(batch.into()))
}

/// Writes back the old values of every row the batch touched, in the connection it was written
/// in. Rows already holding their old value are not written again.
#[utoipa::path(post, path = "/vehicles/{sysid}/params/batch/{id}/revert",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250), ("id" = u64, Path)),
    responses((status = 200, body = ParamBatchReverted)))]
async fn revert_batch(
    actor: Actor,
    State(writes): State<ParamWrites>,
    Path((sysid_value, id)): Path<(u8, u64)>,
) -> Result<Json<ParamBatchReverted>, WriteError> {
    let sysid = sysid(sysid_value)?;
    Ok(Json(writes.revert(sysid, id, actor).await?.into()))
}

/// Sets an ArduPilot vehicle to calibrate its ESCs at its next power-up. Needs
/// `props_removed: true`, and is refused while the vehicle is armed or its armed state is unknown.
#[utoipa::path(post, path = "/vehicles/{sysid}/esc-calibration",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = EscCalibrationBody,
    responses((status = 200, body = EscCalibrationSet)))]
async fn esc_calibration(
    actor: Actor,
    State(writes): State<ParamWrites>,
    Path(sysid_value): Path<u8>,
    Json(body): Json<EscCalibrationBody>,
) -> Result<Json<EscCalibrationSet>, EscError> {
    let sysid = sysid(sysid_value)?;
    let set = writes
        .calibrate_escs(sysid, body.props_removed, actor)
        .await?;
    Ok(Json(set.into()))
}

fn link_code(unavailable: LinkUnavailable) -> &'static str {
    match unavailable {
        LinkUnavailable::NoRoute => "link_down",
        LinkUnavailable::IdentityConflict => "vehicle_identity_conflict",
        LinkUnavailable::IdentityRestricted => "vehicle_identity_restricted",
        LinkUnavailable::SigningPending => "link_signing_pending",
        LinkUnavailable::Congested => "link_congested",
    }
}

fn range_params(params: &mut ErrorParams, range: RangeCheck) {
    let (min, max) = match range {
        RangeCheck::Within => (None, None),
        RangeCheck::Outside { min, max } => (min, max),
        RangeCheck::Unjudgeable { min, max } => (Some(min), Some(max)),
    };
    params.insert("min".to_owned(), min.into());
    params.insert("max".to_owned(), max.into());
}

fn support_name(support: MetadataSupport) -> &'static str {
    match support {
        MetadataSupport::Supported => "supported",
        MetadataSupport::Unverified => "unverified",
        MetadataSupport::UnknownVersion => "unknown_version",
    }
}

fn value_param(value: ParamValue) -> serde_json::Value {
    number(value).map_or(serde_json::Value::Null, serde_json::Value::Number)
}

impl DomainError for WriteError {
    fn code(&self) -> &'static str {
        match self {
            WriteError::UnknownVehicle => "unknown_vehicle",
            WriteError::NotLoaded => "params_not_loaded",
            WriteError::ListBusy => "param_list_busy",
            WriteError::ListChanged => "param_list_changed",
            WriteError::EpochChanged => "link_epoch_changed",
            WriteError::UnknownParam(_) => "param_unknown",
            WriteError::InvalidValue { .. } => "param_value_invalid",
            WriteError::OutOfRange {
                range: RangeCheck::Unjudgeable { .. },
                ..
            } => "param_range_unjudgeable",
            WriteError::OutOfRange { .. } => "param_out_of_range",
            WriteError::Blocked(_) => "vehicle_armed",
            WriteError::Busy => "param_write_busy",
            WriteError::Link(unavailable) => link_code(*unavailable),
            WriteError::Rejected { .. } => "param_rejected",
            WriteError::Unconfirmed(_) => "param_write_unconfirmed",
            WriteError::NoChanges => "no_changes",
            WriteError::TooManyChanges => "too_many_changes",
            WriteError::DuplicateParam(_) => "duplicate_param",
            WriteError::MetadataUnverified(_) => "metadata_unverified",
            WriteError::PlanDigestMismatch => "plan_digest_mismatch",
            WriteError::BatchNotFound => "batch_not_found",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            WriteError::UnknownVehicle
            | WriteError::UnknownParam(_)
            | WriteError::BatchNotFound => StatusCode::NOT_FOUND,
            WriteError::InvalidValue { .. }
            | WriteError::NoChanges
            | WriteError::TooManyChanges
            | WriteError::DuplicateParam(_) => StatusCode::UNPROCESSABLE_ENTITY,
            WriteError::NotLoaded
            | WriteError::ListBusy
            | WriteError::ListChanged
            | WriteError::EpochChanged
            | WriteError::OutOfRange { .. }
            | WriteError::Blocked(_)
            | WriteError::Busy
            | WriteError::Rejected { .. }
            | WriteError::MetadataUnverified(_)
            | WriteError::PlanDigestMismatch => StatusCode::CONFLICT,
            WriteError::Link(LinkUnavailable::NoRoute | LinkUnavailable::Congested) => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            WriteError::Link(_) => StatusCode::CONFLICT,
            WriteError::Unconfirmed(_) => StatusCode::GATEWAY_TIMEOUT,
        }
    }

    fn params(&self) -> ErrorParams {
        let mut params = ErrorParams::new();
        let name = match self {
            WriteError::UnknownParam(name) => Some(name.clone()),
            WriteError::DuplicateParam(name)
            | WriteError::Unconfirmed(name)
            | WriteError::InvalidValue { name, .. }
            | WriteError::OutOfRange { name, .. }
            | WriteError::Rejected { name, .. } => Some(name.as_str().to_owned()),
            _ => None,
        };
        if let Some(name) = name {
            params.insert("name".to_owned(), name.into());
        }
        match self {
            WriteError::InvalidValue { reason, .. } => {
                params.insert("reason".to_owned(), reason.as_str().into());
            }
            WriteError::OutOfRange { range, .. } => range_params(&mut params, *range),
            WriteError::Rejected { value, .. } => {
                params.insert("value".to_owned(), value_param(*value));
            }
            WriteError::Blocked(reason) => {
                params.insert("reason".to_owned(), reason.as_str().into());
            }
            WriteError::MetadataUnverified(support) => {
                params.insert("support".to_owned(), support_name(*support).into());
            }
            _ => {}
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[
            "vehicle_parameters_param_rejected",
            "vehicle_parameters_param_timeout",
            "vehicle_parameters_parameter_out_of_range",
            "vehicle_parameters_parameter_unknown",
            "vehicle_parameters_parameters_not_loaded",
            "pymavlink_parameter_transport_set_param_param_rejected",
            "pymavlink_parameter_transport_set_param_param_timeout",
            "pymavlink_parameter_transport_read_param_param_timeout",
        ]
    }
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for WriteError {}

impl IntoResponse for WriteError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}

impl DomainError for EscError {
    fn code(&self) -> &'static str {
        match self {
            EscError::PropsNotRemoved => "props_not_removed",
            EscError::Unsupported(_) => "esc_calibration_unsupported",
            EscError::Write(error) => error.code(),
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            EscError::PropsNotRemoved => StatusCode::UNPROCESSABLE_ENTITY,
            EscError::Unsupported(_) => StatusCode::CONFLICT,
            EscError::Write(error) => error.status(),
        }
    }

    fn params(&self) -> ErrorParams {
        match self {
            EscError::PropsNotRemoved => ErrorParams::new(),
            EscError::Unsupported(reason) => {
                let mut params = ErrorParams::new();
                params.insert("reason".to_owned(), reason.as_str().into());
                params
            }
            EscError::Write(error) => error.params(),
        }
    }

    /// The old GCS had no ESC calibration API.
    fn situations() -> &'static [&'static str] {
        &[]
    }
}

impl std::fmt::Display for EscError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for EscError {}

impl IntoResponse for EscError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}
