//! `/api/ops/v1/vehicles/{sysid}/onboard-fence` (spec OPS-17): upload, verify and clear a
//! vehicle's onboard fence. Administrators upload and clear; operators verify.
//!
//! Each change is audited in the transaction that changes the vehicle's record. An answer after
//! the vehicle may have been touched carries `onboard`: `unknown` means read it back before
//! relying on it.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ops_api::{FenceName, LinkUnavailable, MissionError, ParamError, Sysid};
use serde::{Deserialize, Serialize};
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, DomainError, Params, Role, RouteSpec, Routes,
};
use simi_mavlink::CodecError;
use utoipa::ToSchema;

use super::http::fence_name;
use super::onboard::{
    BreachAction, BreachRisk, OnboardError, OnboardFences, OnboardRecord, ParamStep, Readback,
    Uploaded, Verification, onboard_name,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BreachActionName {
    Report,
    Rtl,
    Land,
    Brake,
}

impl From<BreachAction> for BreachActionName {
    fn from(action: BreachAction) -> Self {
        match action {
            BreachAction::Report => Self::Report,
            BreachAction::Rtl => Self::Rtl,
            BreachAction::Land => Self::Land,
            BreachAction::Brake => Self::Brake,
        }
    }
}

impl From<BreachActionName> for BreachAction {
    fn from(action: BreachActionName) -> Self {
        match action {
            BreachActionName::Report => Self::Report,
            BreachActionName::Rtl => Self::Rtl,
            BreachActionName::Land => Self::Land,
            BreachActionName::Brake => Self::Brake,
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct UploadBody {
    /// Registered fence names, each applying to this vehicle. Order does not matter.
    fences: Vec<String>,
    /// What the flight controller does on a breach. There is no default.
    action: BreachActionName,
}

/// What the GCS last verified the vehicle holds.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct OnboardRecordView {
    pub fences: Vec<String>,
    /// SHA-256 of the fence items as the flight controller stores them, hex.
    pub set_hash: String,
    pub action: BreachActionName,
    /// Unix milliseconds.
    pub verified_at_ms: i64,
    pub verified_by: String,
}

impl From<&OnboardRecord> for OnboardRecordView {
    fn from(record: &OnboardRecord) -> Self {
        Self {
            fences: record
                .fences
                .iter()
                .map(|name| name.as_str().to_owned())
                .collect(),
            set_hash: record.set_hash.hex(),
            action: record.action.into(),
            verified_at_ms: record.verified_at_ms,
            verified_by: record.verified_by.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct OnboardFenceUploaded {
    pub record: OnboardRecordView,
    pub vertex_count: usize,
}

/// The fence and its parameters as read from the vehicle.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ReadbackView {
    pub set_hash: String,
    pub vertex_count: usize,
    pub enabled: bool,
    /// `null` when the parameter holds a value no action here sets.
    pub action: Option<BreachActionName>,
}

impl From<&Readback> for ReadbackView {
    fn from(readback: &Readback) -> Self {
        Self {
            set_hash: readback.set_hash.hex(),
            vertex_count: readback.vertices,
            enabled: readback.enabled,
            action: readback.action.map(Into::into),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct OnboardFenceVerification {
    pub readback: ReadbackView,
    /// The record compared with, as it was before this check. `null` when there was none.
    pub record: Option<OnboardRecordView>,
    /// The vehicle holds what the record says, and the record was refreshed. When false, any
    /// record is gone.
    pub verified: bool,
    /// The record's fences in the registry now differ from what was uploaded, or some are gone.
    /// `null` without a record or while the registry is unread.
    pub registry_changed: Option<bool>,
}

impl From<Verification> for OnboardFenceVerification {
    fn from(verification: Verification) -> Self {
        Self {
            readback: ReadbackView::from(&verification.readback),
            record: verification.record.as_ref().map(OnboardRecordView::from),
            verified: verification.verified,
            registry_changed: verification.registry_changed,
        }
    }
}

#[derive(Debug, Deserialize, ToSchema, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct ConfirmQuery {
    /// The `vehicle_name` a `confirm_required` answer named, to upload to or clear the fence of a
    /// vehicle that is armed or whose armed state is unknown.
    confirm: Option<String>,
}

/// The upload, verify and clear routes, for `/api/ops/v1`.
pub fn routes(onboard: OnboardFences) -> Routes {
    let audited_inside = Audit::NotAudited(
        "audited in the transaction that changes the vehicle's onboard fence record",
    );
    Routes::new()
        .route(
            simi_http::handler!(upload_onboard_fence),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: audited_inside,
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(verify_onboard_fence),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: audited_inside,
                assistant: AssistantClass::Forbidden,
            },
        )
        .route(
            simi_http::handler!(clear_onboard_fence),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: audited_inside,
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(onboard)
}

/// Uploads the named fences to the vehicle with the breach action, turns the onboard fence on,
/// reads everything back, and records it only when the read-back hash and parameters match.
/// Multicopters on ArduPilot or PX4 only. While the vehicle is armed or its armed state is
/// unknown, the first call answers 409 `confirm_required` with `vehicle_name`, and a second call
/// with `?confirm=<vehicle_name>` uploads. A vehicle whose fresh position would breach one of the
/// fences, or whose position is not known then, gets 409 `vehicle_would_breach` either way.
#[utoipa::path(
    post,
    path = "/vehicles/{sysid}/onboard-fence",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250), ConfirmQuery),
    request_body = UploadBody,
    responses((status = 200, body = OnboardFenceUploaded))
)]
async fn upload_onboard_fence(
    actor: Actor,
    State(onboard): State<OnboardFences>,
    Path(sysid): Path<u8>,
    Query(query): Query<ConfirmQuery>,
    Json(body): Json<UploadBody>,
) -> Result<Json<OnboardFenceUploaded>, OnboardError> {
    let sysid = Sysid::new(sysid).ok_or(OnboardError::UnknownVehicle)?;
    let names = body
        .fences
        .iter()
        .map(|name| fence_name(name).ok_or(OnboardError::UnknownFenceName(name.clone())))
        .collect::<Result<Vec<_>, _>>()?;
    let Uploaded { record, vertices } = onboard
        .upload(sysid, names, body.action.into(), query.confirm, actor)
        .await?;
    Ok(Json(OnboardFenceUploaded {
        record: OnboardRecordView::from(&record),
        vertex_count: vertices,
    }))
}

/// Reads the fence and its parameters back from the vehicle and compares them with the record.
/// A match refreshes the record; a mismatch removes it.
#[utoipa::path(
    post,
    path = "/vehicles/{sysid}/onboard-fence/verify",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    responses((status = 200, body = OnboardFenceVerification))
)]
async fn verify_onboard_fence(
    actor: Actor,
    State(onboard): State<OnboardFences>,
    Path(sysid): Path<u8>,
) -> Result<Json<OnboardFenceVerification>, OnboardError> {
    let sysid = Sysid::new(sysid).ok_or(OnboardError::UnknownVehicle)?;
    Ok(Json(onboard.verify(sysid, actor).await?.into()))
}

/// Turns the onboard fence off and clears its items. While the vehicle is armed or its armed
/// state is unknown, the first call answers 409 `confirm_required` with `vehicle_name`, and a
/// second call with `?confirm=<vehicle_name>` clears it.
#[utoipa::path(
    delete,
    path = "/vehicles/{sysid}/onboard-fence",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250), ConfirmQuery),
    responses((status = 204))
)]
async fn clear_onboard_fence(
    actor: Actor,
    State(onboard): State<OnboardFences>,
    Path(sysid): Path<u8>,
    Query(query): Query<ConfirmQuery>,
) -> Result<StatusCode, OnboardError> {
    let sysid = Sysid::new(sysid).ok_or(OnboardError::UnknownVehicle)?;
    onboard.clear(sysid, query.confirm, actor).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn link_code(reason: LinkUnavailable) -> &'static str {
    match reason {
        LinkUnavailable::NoRoute => "link_down",
        LinkUnavailable::IdentityConflict => "vehicle_identity_conflict",
        LinkUnavailable::IdentityRestricted => "vehicle_identity_restricted",
        LinkUnavailable::SigningPending => "link_signing_pending",
        LinkUnavailable::Congested => "link_congested",
    }
}

fn param_error_name(error: &ParamError) -> &'static str {
    match error {
        ParamError::LinkUnavailable(reason) => link_code(*reason),
        ParamError::RequestInFlight => "request_in_flight",
        ParamError::ProfileUnresolved => "profile_unresolved",
        ParamError::VehicleUnsupported { .. } => "vehicle_unsupported",
        ParamError::NoResponse => "no_response",
        ParamError::Encode(_) => "encode",
        ParamError::Rejected { .. } => "rejected",
        ParamError::Incomplete { .. } => "incomplete",
    }
}

fn risk_name(risk: BreachRisk) -> &'static str {
    match risk {
        BreachRisk::WrongSide => "wrong_side",
        BreachRisk::PositionUnknown => "position_unknown",
    }
}

impl DomainError for OnboardError {
    fn code(&self) -> &'static str {
        match self.cause() {
            Self::UnknownVehicle => "unknown_vehicle",
            Self::ProfileUnresolved => "profile_unresolved",
            Self::VehicleUnsupported { .. } => "vehicle_unsupported",
            Self::NoFences => "no_fences_registered",
            Self::UnknownFence(_) | Self::UnknownFenceName(_) => "unknown_fence",
            Self::NotForVehicle(_) => "fence_not_for_vehicle",
            Self::RegistryUnread => "geofence_unknown",
            Self::Busy | Self::Transfer(MissionError::Busy) => "mission_busy",
            Self::Transfer(MissionError::Codec(error)) => error.code(),
            Self::Transfer(MissionError::LinkUnavailable { reason, .. }) => link_code(*reason),
            Self::Transfer(MissionError::NoResponse { .. }) => "fence_no_response",
            Self::Transfer(MissionError::Rejected { .. }) => "fence_rejected",
            Self::Transfer(MissionError::IncompleteAck { .. }) => "fence_incomplete_ack",
            Self::Param { step, .. } => match step {
                ParamStep::Enable => "fence_enable_failed",
                ParamStep::Disable => "fence_disable_failed",
                ParamStep::Read => "fence_verification_failed",
            },
            Self::NotVerified { .. } => "fence_verification_failed",
            Self::ConfirmRequired { .. } => "confirm_required",
            Self::WouldBreach { .. } => "vehicle_would_breach",
            Self::AfterWrite(_) => unreachable!("cause() unwraps AfterWrite"),
            Self::StorageUnavailable => "storage_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self.cause() {
            Self::UnknownVehicle => StatusCode::NOT_FOUND,
            Self::ProfileUnresolved
            | Self::VehicleUnsupported { .. }
            | Self::NoFences
            | Self::UnknownFence(_)
            | Self::UnknownFenceName(_)
            | Self::NotForVehicle(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Transfer(MissionError::Codec(error)) => match error.code() {
                "codec_unverified" => StatusCode::CONFLICT,
                _ => StatusCode::UNPROCESSABLE_ENTITY,
            },
            Self::Busy
            | Self::Transfer(MissionError::Busy)
            | Self::ConfirmRequired { .. }
            | Self::WouldBreach { .. } => StatusCode::CONFLICT,
            Self::Transfer(MissionError::LinkUnavailable { reason, .. }) => match reason {
                LinkUnavailable::NoRoute | LinkUnavailable::Congested => {
                    StatusCode::SERVICE_UNAVAILABLE
                }
                _ => StatusCode::CONFLICT,
            },
            Self::Transfer(MissionError::NoResponse { .. }) => StatusCode::GATEWAY_TIMEOUT,
            Self::Transfer(MissionError::Rejected { .. } | MissionError::IncompleteAck { .. })
            | Self::Param { .. }
            | Self::NotVerified { .. } => StatusCode::BAD_GATEWAY,
            Self::RegistryUnread | Self::StorageUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::AfterWrite(_) => unreachable!("cause() unwraps AfterWrite"),
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        let mut put = |key: &str, value: serde_json::Value| {
            params.insert(key.to_owned(), value);
        };
        match self.cause() {
            Self::UnknownFence(name) | Self::NotForVehicle(name) => {
                put("fence", name.as_str().into());
            }
            Self::UnknownFenceName(name) => put("fence", name.as_str().into()),
            Self::VehicleUnsupported { mav_type }
            | Self::Transfer(MissionError::Codec(CodecError::VehicleUnsupported { mav_type })) => {
                put("mav_type", (*mav_type).into());
            }
            Self::Transfer(MissionError::Rejected { result, .. }) => {
                put("result", format!("{result:?}").into());
            }
            Self::Param { error, .. } => put("param_error", param_error_name(error).into()),
            Self::NotVerified { expected, readback } => {
                put("expected_hash", expected.hex().into());
                put("onboard_hash", readback.set_hash.hex().into());
                put("vertex_count", readback.vertices.into());
                put("enabled", readback.enabled.into());
                put("action", readback.action.map(BreachAction::as_str).into());
            }
            Self::ConfirmRequired {
                vehicle_name,
                reason,
            } => {
                put("vehicle_name", vehicle_name.as_str().into());
                put("reason", reason.as_str().into());
            }
            Self::WouldBreach { fences, risk } => {
                let names: Vec<&str> = fences.iter().map(FenceName::as_str).collect();
                put("fences", names.into());
                put("reason", risk_name(*risk).into());
            }
            _ => {}
        }
        if matches!(
            self,
            Self::Transfer(_) | Self::Param { .. } | Self::NotVerified { .. } | Self::AfterWrite(_)
        ) {
            put("onboard", onboard_name(self.onboard()).into());
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[
            "vehicle_fences_clear_vehicle_fences_fence_disable_failed",
            "vehicle_fences_onboard_status_fence_verification_failed",
            "vehicle_fences_onboard_status_fence_verification_failed_2",
            "vehicle_fences_require_supported_vehicle_profile_unresolved",
            "vehicle_fences_require_supported_vehicle_unknown_vehicle",
            "vehicle_fences_upload_vehicle_fences_fence_enable_failed",
            "vehicle_fences_upload_vehicle_fences_fence_verification_failed",
            "vehicle_fences_upload_vehicle_fences_no_fences_registered",
            "vehicle_mission_profile_resolve_profile_profile_unsupported_vehicle",
            "errors_mission_fence_disable_failed",
            "errors_mission_fence_enable_failed",
            "errors_mission_fence_unsupported_firmware",
            "errors_mission_no_fences_registered",
        ]
    }
}

impl IntoResponse for OnboardError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_situation_is_an_ops_row_of_the_table() {
        let table = include_str!("../../../../parity/error_semantics/table.tsv");
        // The old mission error table also listed the onboard fence refusals.
        let mission_fence_rows = [
            "errors_mission_fence_disable_failed",
            "errors_mission_fence_enable_failed",
            "errors_mission_fence_unsupported_firmware",
            "errors_mission_no_fences_registered",
        ];
        for situation in OnboardError::situations() {
            let area = if mission_fence_rows.contains(situation) {
                "mission"
            } else {
                "ops"
            };
            assert!(
                table.lines().any(|line| {
                    let mut cells = line.split('\t');
                    cells.next() == Some(situation) && cells.nth(2) == Some(area)
                }),
                "{situation} is not an {area} row of table.tsv"
            );
        }
    }
}
