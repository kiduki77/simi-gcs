//! Asking a vehicle's companion to pause its FC log pull (spec REC-21), as the yield route and the
//! A-23 arm wait both do.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use ops_api::Sysid;
use serde::Serialize;
use simi_http::BoxFuture;
use utoipa::ToSchema;

use crate::{RecordsError, YieldFailure};

/// The companion's log pull yield, as the assembly reaches it.
pub trait FlightLogYieldPort: Send + Sync + 'static {
    fn yield_log_pull(&self, sysid: Sysid) -> BoxFuture<'_, Result<YieldAnswer, YieldError>>;
}

/// What the companion answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YieldAnswer {
    /// Whether its recorder answered within its own wait.
    pub answered: bool,
    pub was_pulling: bool,
    pub sortie_id: Option<String>,
    pub attempts: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YieldError {
    NotPaired,
    /// No connection, or no answer within the bound.
    Unreachable,
    /// The companion answered 404 or 405: it has no yield route.
    Unsupported,
    /// Signed 200 without the two booleans.
    Invalid,
    /// Signed, with another status.
    Status(u16),
    ResponseForged,
}

/// `POST /vehicles/{sysid}/flight-log/yield` answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct FlightLogYield {
    pub answered: bool,
    pub was_pulling: bool,
    pub sortie_id: Option<String>,
    pub attempts: Option<u32>,
}

/// Asks the vehicle's companion to pause its FC log pull for a while. Operators may.
#[utoipa::path(post, path = "/vehicles/{sysid}/flight-log/yield",
    params(("sysid" = u8, Path)),
    responses(
        (status = 200, body = FlightLogYield),
        (status = 404, description = "unknown_vehicle or device_not_paired"),
        (status = 502, description = "companion_yield_unsupported or companion_yield_failed"),
        (status = 503, description = "companion_unreachable"),
    ))]
pub(crate) async fn flight_log_yield(
    State(port): State<Arc<dyn FlightLogYieldPort>>,
    Path(sysid): Path<u8>,
) -> Result<Json<FlightLogYield>, RecordsError> {
    let sysid = Sysid::new(sysid).ok_or(RecordsError::UnknownVehicle)?;
    let answer = port
        .yield_log_pull(sysid)
        .await
        .map_err(|error| match error {
            YieldError::NotPaired => RecordsError::DeviceNotPaired,
            YieldError::Unreachable => RecordsError::CompanionUnreachable,
            YieldError::Unsupported => RecordsError::CompanionYieldUnsupported,
            YieldError::Invalid => RecordsError::CompanionYieldFailed {
                reason: YieldFailure::Invalid,
            },
            YieldError::Status(_) => RecordsError::CompanionYieldFailed {
                reason: YieldFailure::Status,
            },
            YieldError::ResponseForged => RecordsError::CompanionYieldFailed {
                reason: YieldFailure::ResponseForged,
            },
        })?;
    Ok(Json(FlightLogYield {
        answered: answer.answered,
        was_pulling: answer.was_pulling,
        sortie_id: answer.sortie_id,
        attempts: answer.attempts,
    }))
}
