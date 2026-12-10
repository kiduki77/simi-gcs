//! The GCS event recorder, the vehicle message log (spec OPS-04, REC-25), and the sortie index with
//! its derived cache (REC-16, REC-24), and sortie retrieval from the vehicles (REC-17, REC-18).
//!
//! A [`Recorder`] takes events and STATUSTEXT chunks without ever blocking the sender, joins the
//! chunks into lines, and writes both to the store in batches. Whatever it could not keep, because
//! a sender fell behind or its queue was full, becomes an event of its own.

pub mod cache;
mod events;
pub mod index;
pub mod listing;
mod message_log;
pub mod retrieval;

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use simi_http::{ApiError, AssistantClass, Audit, Auth, DomainError, Role, RouteSpec, Routes};
use simi_store::{Store, StoreError};

pub use events::{
    EventKind, EventKindName, EventPage, GcsEvent, RecordOrigin, RecordedEvent, Recorder,
};
pub use listing::Sorties;
pub use message_log::{MessagePage, Severity, StatusText, VehicleMessage};
pub use retrieval::Retrievals;

pub const MIGRATIONS: simi_store::MigrationSet = simi_store::migrations!(
    "ops_records",
    [
        "0001_gcs_events",
        "0002_message_log",
        "0003_event_origin",
        "0004_sortie_index",
        "0005_retrieval_jobs"
    ]
);

/// `GET /vehicles/{sysid}/messages` and `GET /events`, to nest under `/api/ops/v1`.
pub fn routes(store: Store) -> Routes {
    let read = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    Routes::new()
        .route(simi_http::handler!(message_log::list_messages), read)
        .route(simi_http::handler!(events::list_events), read)
        .with_state(store)
}

/// `GET /vehicles/{sysid}/sorties`, to nest under `/api/ops/v1`.
pub fn sortie_routes(sorties: Sorties) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(listing::vehicle_sorties),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .with_state(sorties)
}

/// The retrieval routes: start, list, cancel, and the archive's usage, to nest under
/// `/api/ops/v1`. Operators may retrieve; it only copies to the GCS (spec REC-17).
pub fn retrieval_routes(retrievals: Retrievals) -> Routes {
    let write = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("audited in the transaction that writes the job, with the sysid"),
        assistant: AssistantClass::Forbidden,
    };
    let read = RouteSpec {
        auth: Auth::Session(Role::Operator),
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Read,
    };
    Routes::new()
        .route(simi_http::handler!(retrieval::start_retrieval), write)
        .route(simi_http::handler!(retrieval::list_retrievals), read)
        .route(simi_http::handler!(retrieval::cancel_retrieval), write)
        .route(simi_http::handler!(retrieval::archive_usage), read)
        .with_state(retrievals)
}

#[derive(Debug)]
pub enum RecordsError {
    /// The sysid is outside 1..=250.
    UnknownVehicle,
    /// No companion is paired for the sysid, so it holds no sorties this GCS can list.
    DeviceNotPaired,
    /// Appendix B `FlightLogRetrieval`: the vehicle is armed, or its armed state is not known.
    VehicleArmed {
        reason: ops_api::BlockReason,
    },
    CompanionUnreachable,
    /// The companion answered, but not with a listing this GCS can use.
    CompanionListingFailed,
    SortieNotOnVehicle,
    UnknownSortieFile,
    NoFilesChosen,
    RetrievalInProgress,
    /// The vehicle lists an older generation than the archive holds. Retrieving it would replace
    /// the newer files with older ones, which may be their only copy.
    GenerationRegressed {
        held: u64,
        offered: u64,
    },
    StorageInsufficient {
        needed: u64,
        free: u64,
    },
    UnknownRetrieval,
    RetrievalFinished,
    InvalidQuery,
    Storage,
}

impl DomainError for RecordsError {
    fn code(&self) -> &'static str {
        match self {
            RecordsError::UnknownVehicle => "unknown_vehicle",
            RecordsError::DeviceNotPaired => "device_not_paired",
            RecordsError::VehicleArmed { .. } => "vehicle_armed",
            RecordsError::CompanionUnreachable => "companion_unreachable",
            RecordsError::CompanionListingFailed => "companion_listing_failed",
            RecordsError::SortieNotOnVehicle => "sortie_not_on_vehicle",
            RecordsError::UnknownSortieFile => "unknown_sortie_file",
            RecordsError::NoFilesChosen => "no_files_chosen",
            RecordsError::RetrievalInProgress => "retrieval_in_progress",
            RecordsError::GenerationRegressed { .. } => "sortie_generation_regressed",
            RecordsError::StorageInsufficient { .. } => "gcs_storage_insufficient",
            RecordsError::UnknownRetrieval => "unknown_retrieval",
            RecordsError::RetrievalFinished => "retrieval_finished",
            RecordsError::InvalidQuery => "invalid_query",
            RecordsError::Storage => "internal_error",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            RecordsError::UnknownVehicle
            | RecordsError::DeviceNotPaired
            | RecordsError::SortieNotOnVehicle
            | RecordsError::UnknownRetrieval => StatusCode::NOT_FOUND,
            RecordsError::UnknownSortieFile
            | RecordsError::NoFilesChosen
            | RecordsError::InvalidQuery => StatusCode::BAD_REQUEST,
            RecordsError::VehicleArmed { .. }
            | RecordsError::RetrievalInProgress
            | RecordsError::GenerationRegressed { .. }
            | RecordsError::StorageInsufficient { .. }
            | RecordsError::RetrievalFinished => StatusCode::CONFLICT,
            RecordsError::CompanionListingFailed => StatusCode::BAD_GATEWAY,
            RecordsError::CompanionUnreachable => StatusCode::SERVICE_UNAVAILABLE,
            RecordsError::Storage => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn params(&self) -> simi_http::Params {
        let params = match self {
            RecordsError::VehicleArmed { reason } => {
                serde_json::json!({ "reason": reason.as_str() })
            }
            RecordsError::StorageInsufficient { needed, free } => {
                serde_json::json!({ "needed_bytes": needed, "free_bytes": free })
            }
            RecordsError::GenerationRegressed { held, offered } => {
                serde_json::json!({ "held_generation": held, "offered_generation": offered })
            }
            _ => return simi_http::Params::new(),
        };
        match params {
            serde_json::Value::Object(params) => params,
            _ => simi_http::Params::new(),
        }
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

impl From<StoreError> for RecordsError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "ops records store failed");
        RecordsError::Storage
    }
}

impl std::fmt::Display for RecordsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl IntoResponse for RecordsError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}

/// Rows per page when the request names no limit, and the most it may name.
const DEFAULT_LIMIT: u32 = 50;
const MAX_LIMIT: u32 = 500;

fn page_limit(requested: Option<u32>) -> u32 {
    requested.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT)
}

fn unix_ms(at: SystemTime) -> i64 {
    match at.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_millis()).unwrap_or(i64::MAX),
        Err(before) => -i64::try_from(before.duration().as_millis()).unwrap_or(i64::MAX),
    }
}

/// Microseconds from `epoch` to `at`, negative for a stamp taken before the recorder started.
fn mono_us(epoch: Instant, at: Instant) -> i64 {
    let micros = |d: std::time::Duration| i64::try_from(d.as_micros()).unwrap_or(i64::MAX);
    match at.checked_duration_since(epoch) {
        Some(after) => micros(after),
        None => -micros(epoch.duration_since(at)),
    }
}
