//! Model registry: uploads, registration checks, the version list.
//!
//! An upload is stored under `var/model-artifacts/imports/<id>/` and checked
//! in the background. The checks are the old GCS's, cell for cell
//! ([`checks`]); the model itself is inspected in a sandboxed child
//! ([`inspect`]). Imports are rows, so a restart in the middle of a check
//! leaves an `interrupted` import that `recheck` resumes.

pub mod checks;
mod error;
pub mod inspect;
mod registry;
mod routes;

pub use error::ModelsError;
pub use inspect::{INSPECT_SUBCOMMAND, SandboxInspector, child_main};
pub use registry::{
    CONCURRENT_IMPORTS, Config, FleetModels, Import, ImportState, Lifecycle, ModelList,
    ModelSummary, Rejection, VersionDetail, VersionSummary,
};
pub use routes::MAX_UPLOAD_BYTES;

pub const MIGRATIONS: simi_store::MigrationSet =
    simi_store::migrations!("fleet_models", ["0001_models"]);

impl FleetModels {
    pub fn routes(&self) -> simi_http::Routes {
        routes::routes(self.clone())
    }
}
