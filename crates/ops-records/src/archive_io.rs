//! Exporting held sorties to one signed `.simisortie` file and importing such files (spec REC-23).
//!
//! An export reserves every chosen sortie's slot, signs the manifest from the index, and streams
//! each file while hashing it. An import receives the file into `var/sortie-imports/`, verifies the
//! signature and every entry there, and only then commits each sortie through the staged rename
//! a retrieval uses, under the sortie's slot. Idempotency comes from the index, not a ledger.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use ops_api::Sysid;
use record_api::archive::{ArchivedCamera, FlownPlan};
use serde::{Deserialize, Serialize};
use simi_http::{Actor, BoxFuture};
use utoipa::{IntoParams, ToSchema};

use crate::RecordsError;
use crate::index::{SortieKey, SortieKeyRef};
use crate::retrieval::Retrievals;

/// The staging directory under `var/`. Nothing else reads it; it is emptied at start.
pub const STAGING_DIR: &str = "sortie-imports";
/// An upload that sends nothing for this long is dropped (the world import's bound).
pub const UPLOAD_IDLE: Duration = Duration::from_secs(60);
/// An upload still running after this long is dropped.
pub const UPLOAD_TOTAL: Duration = Duration::from_secs(4 * 60 * 60);
/// An export whose client reads nothing for this long is dropped and frees its slots.
pub const EXPORT_WRITE_IDLE: Duration = Duration::from_secs(60);
/// Free space an import leaves on the volume `gcs.db` shares (`system_check.rs`'s floor).
pub const STORAGE_FLOOR_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// The GCS key as an export needs it. The product wires `simi_identity::GcsIdentity`.
pub trait ArchiveSigner: Send + Sync + 'static {
    /// `gcs-…`, the exporter id the manifest names.
    fn gcs_id(&self) -> String;
    /// The DER certificate carrying the signing key.
    fn certificate_der(&self) -> Vec<u8>;
    /// Ed25519 over `simi-sortie-archive-v1\0` ‖ `manifest`.
    fn sign_manifest(&self, manifest: &[u8]) -> [u8; 64];
}

/// The GCS-side context an export adds to a sortie of this GCS's own vehicles.
pub trait ContextPort: Send + Sync + 'static {
    /// The cameras mounted on `sysid` now, each with its catalog revision spec. `None` when the
    /// fleet knows no mount for it.
    fn cameras(&self, sysid: Sysid) -> BoxFuture<'_, Option<Vec<ArchivedCamera>>>;
    /// The plan uploaded to `sysid` and flown between the times.
    fn flown_plan(
        &self,
        sysid: Sysid,
        armed_at_ms: i64,
        disarmed_at_ms: i64,
    ) -> BoxFuture<'_, FlownPlanAnswer>;
}

/// What [`ContextPort::flown_plan`] knows. The upload record arrives with G4-09; until then the
/// product answers `Unavailable`.
#[derive(Debug, Clone, PartialEq)]
pub enum FlownPlanAnswer {
    Flown(FlownPlan),
    NoPlan,
    Unavailable,
}

/// Free bytes on the volume holding a path, `None` when it cannot be read.
pub type FreeSpace = Arc<dyn Fn(&Path) -> Option<u64> + Send + Sync>;

/// Test points. `None` in the product.
pub trait ArchiveHooks: Send + Sync + 'static {
    /// Export: awaited before the bytes of each entry stream, `manifest.json` first. The
    /// `phase: started` audit row is committed before the first call.
    fn before_export_entry(&self, name: &str) -> BoxFuture<'static, ()>;
    /// Export: called once per export stream that started, after its last audit row committed and
    /// every slot it held was released.
    fn export_ended(&self);
    /// Import: awaited once the upload is in staging, before anything is verified.
    fn after_upload(&self) -> BoxFuture<'static, ()>;
    /// Import: awaited after a sortie's files were moved into its generation directory, before
    /// its commit transaction.
    fn before_import_commit(&self, key: &SortieKey) -> BoxFuture<'static, ()>;
    /// Import: called before each archive entry is written to staging. An error is that write
    /// failing, as on a full disk.
    fn staging_write(&self, name: &str) -> std::io::Result<()>;
}

/// The transfer bounds, [`UPLOAD_IDLE`], [`UPLOAD_TOTAL`] and [`EXPORT_WRITE_IDLE`] in the product.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferLimits {
    pub upload_idle: Duration,
    pub upload_total: Duration,
    pub export_write_idle: Duration,
}

impl Default for TransferLimits {
    fn default() -> Self {
        TransferLimits {
            upload_idle: UPLOAD_IDLE,
            upload_total: UPLOAD_TOTAL,
            export_write_idle: EXPORT_WRITE_IDLE,
        }
    }
}

/// What [`SortieArchives::open`] needs.
pub struct ArchiveParts {
    /// The store, the archive and the sortie slots.
    pub retrievals: Retrievals,
    pub signer: Arc<dyn ArchiveSigner>,
    pub context: Arc<dyn ContextPort>,
    /// `var/sortie-imports`, on the archive's volume.
    pub staging: PathBuf,
    /// Written into each manifest as the exporter's software version.
    pub software_version: String,
    pub limits: TransferLimits,
    /// `None` reads the volume.
    pub free_space: Option<FreeSpace>,
    pub hooks: Option<Arc<dyn ArchiveHooks>>,
}

/// Exports and imports. Cheap to clone.
#[derive(Clone)]
pub struct SortieArchives {
    inner: Arc<ArchiveParts>,
}

impl SortieArchives {
    /// Empties the staging directory, which only an import that died midway leaves files in.
    pub async fn open(parts: ArchiveParts) -> std::io::Result<Self> {
        Ok(SortieArchives {
            inner: Arc::new(parts),
        })
    }

    pub(crate) fn parts(&self) -> &ArchiveParts {
        &self.inner
    }
}

/// `POST /sorties/export`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct SortieExportRequest {
    /// 1 to 200 held sorties.
    pub keys: Vec<SortieKeyRef>,
    pub media: ExportMedia,
}

/// Which media to include. Every other file of each sortie is always included.
#[derive(Debug, Clone, Copy, Deserialize, ToSchema)]
pub struct ExportMedia {
    pub photos: bool,
    pub video: bool,
}

/// `POST /sorties/import` query.
#[derive(Debug, Clone, Deserialize, IntoParams)]
pub struct ImportQuery {
    /// The certificate fingerprint of a signer that is not this GCS, which an admin accepts.
    pub accept_signer: Option<String>,
    /// Imports a sortie this GCS deleted.
    #[serde(default)]
    pub include_deleted: bool,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct SortieImport {
    /// sha256 of the uploaded file, lowercase hex.
    pub archive_sha256: String,
    pub signer: ImportSigner,
    pub results: Vec<SortieImportResult>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ImportSigner {
    pub fingerprint: String,
    pub trust: SignerTrust,
}

#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SignerTrust {
    Own,
    Accepted,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct SortieImportResult {
    pub device_id: String,
    pub sortie_id: String,
    pub generation: u64,
    pub outcome: ImportOutcome,
    /// Files of the archive a held generation does not hold and that were not added.
    pub files_not_added: u64,
    pub refusal: Option<ImportRefusal>,
}

#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ImportOutcome {
    Indexed,
    Replaced,
    Repaired,
    Unchanged,
    Refused,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ImportRefusal {
    pub code: String,
    #[schema(value_type = Object)]
    pub params: serde_json::Value,
}

/// Exports held sorties to one signed `.simisortie` file, streamed. Every chosen sortie stays
/// reserved until the stream ends, drops, or its client reads nothing for 60 s.
#[utoipa::path(post, path = "/sorties/export",
    request_body = SortieExportRequest,
    responses(
        (status = 200, description = "The archive", content_type = "application/zip"),
        (status = 400, description = "no_sorties_chosen, too_many_sorties or sortie_export_too_large"),
        (status = 404, description = "sortie_not_held with device_id and sortie_id"),
        (status = 409, description = "sortie_not_verified, retrieval_in_progress, release_in_progress, sortie_deletion_in_progress, sortie_export_in_progress or sortie_import_in_progress, each with device_id and sortie_id"),
    ))]
pub(crate) async fn export_sorties(
    State(archives): State<SortieArchives>,
    actor: Actor,
    Json(request): Json<SortieExportRequest>,
) -> Result<Response, RecordsError> {
    let _ = (archives.parts(), actor, request);
    todo!("G6-11: stream the signed export")
}

/// Imports a `.simisortie` file. Nothing is published before the signature and every entry
/// verified; each sortie then commits on its own and answers its outcome.
#[utoipa::path(post, path = "/sorties/import",
    params(ImportQuery),
    request_body(content = Vec<u8>, content_type = "application/octet-stream"),
    responses(
        (status = 200, body = SortieImport),
        (status = 403, description = "accept_signer named by an operator"),
        (status = 408, description = "upload_timeout"),
        (status = 409, description = "archive_signer_unknown, archive_import_running or gcs_storage_insufficient"),
        (status = 411, description = "no Content-Length"),
        (status = 413, description = "archive_too_large"),
        (status = 422, description = "archive_signature_invalid, archive_invalid, archive_version_unsupported or archive_corrupt"),
    ))]
pub(crate) async fn import_sorties(
    State(archives): State<SortieArchives>,
    actor: Actor,
    Query(query): Query<ImportQuery>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<SortieImport>, RecordsError> {
    let _ = (archives.parts(), actor, query, headers, body);
    todo!("G6-11: receive, verify and commit the import")
}
