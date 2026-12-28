//! The deploy engine AI models and drone software share (DEP-23), and the
//! transfer listener vehicles download from (DEP-15).
//!
//! A rollout sends one job per vehicle in waves its [`Strategy`] sets, at
//! most `max_concurrent` at a time, and halts once more vehicles fail than
//! it allows. What differs between kinds lives behind [`JobKindSpec`]. Every
//! send passes the [`ops_api::ArmedGuard`] the engine is built with.

mod ai_routes;
pub mod ai_status;
pub mod ai_vehicles;
mod book;
mod drafts;
mod engine;
mod kind;
pub mod kinds;
mod model;
mod routes;
mod software_library;
mod state;
mod store;
mod ticket;
mod transfer;
mod trust;
mod views;
mod waves;

pub use ai_routes::AiSwitchRequest;
pub use book::DeployBook;
pub use engine::{ControlError, Engine, EngineError, EngineParts, StartError};
pub use kind::{
    BoxFuture, CancelAnswer, DeferReason, Dispatch, DispatchError, Gate, JobKindSpec, ObserveError,
    Progress,
};
pub use model::{
    ActivationHold, CancelResult, DEFAULT_MAX_CONCURRENT, HaltReason, HoldReason, Job, JobId,
    JobState, NewRollout, Rollout, RolloutId, RolloutPolicy, RolloutStatus, RolloutView, Strategy,
    Target, TransferTarget,
};
pub use state::{Event, Finish};
pub use ticket::{TICKET_TTL, stored_form as ticket_stored_form};
pub use transfer::{
    Artifact, ArtifactError, RETRY_AFTER_S, SimHostStatus, TRANSFER_CONCURRENCY, Transfer,
    TransferBindFailure, TransferConfig, TransferListenerState, TransferRoute, TransferStatus,
};
pub use views::{
    JobCounts, JobDetail, JobEvent, JobView, ListQuery, RolloutDetail, RolloutPage, RolloutSummary,
};

pub const MIGRATIONS: simi_store::MigrationSet = simi_store::migrations!(
    "fleet_deploy",
    [
        "0001_deploy",
        "0002_ai_deploy",
        "0003_control",
        "0004_software",
        "0005_ai_control",
        "0006_retry_activate"
    ]
);

/// Jobs not yet finished whose artifacts include one with this sha256, read without an
/// [`Engine`].
pub async fn open_jobs_with_artifact(
    store: &simi_store::Store,
    sha256: &str,
) -> Result<Vec<(JobId, RolloutId, ops_api::Sysid)>, simi_store::StoreError> {
    let sha256 = sha256.to_owned();
    store
        .read(move |conn| store::open_jobs_with_artifact(conn, &sha256))
        .await
}

impl Transfer {
    pub fn routes(&self) -> simi_http::Routes {
        routes::routes(self.clone())
    }
}

/// Every error type of this crate with its `parity/error_semantics/table.tsv` claims.
pub fn error_situations() -> Vec<simi_http::ErrorSituations> {
    vec![
        simi_http::situations_of::<crate::ai_vehicles::AiVehicleError>(),
        simi_http::situations_of::<crate::kinds::ai_model::preview::RolloutError>(),
        simi_http::situations_of::<crate::kinds::software::start::StartRefusal>(),
        simi_http::situations_of::<crate::routes::ControlFailure>(),
        simi_http::situations_of::<crate::software_library::DeleteRefusal>(),
        simi_http::situations_of::<crate::software_library::UploadError>(),
        simi_http::situations_of::<crate::transfer::Refusal>(),
        simi_http::situations_of::<crate::trust::TrustError>(),
    ]
}
