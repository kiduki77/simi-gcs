//! Imports and versions: the rows, the files under `var/model-artifacts/`,
//! and the background check of each import.
//!
//! Layout: `imports/<id>/upload` holds the uploaded bytes until the import
//! ends, `imports/<id>/staging/` is scratch for one check, `blobs/<sha256>.onnx`
//! holds models, `releases/<digest>/` the files a release bundle carries.
//!
//! A registered release never changes. Its files are written in the import's
//! own directory and renamed into `releases/` only when no version holds the
//! name or digest, under one lock, just before the row commits. A blob is
//! written under a temporary name and renamed. Whatever a crash leaves behind
//! without a row is swept at the next [`FleetModels::open`].

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use model_api::package::SignatureState;
use model_api::{Rejected, Stage};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use simi_http::{Actor, EventKind};
use simi_store::rusqlite::{self, Connection, OptionalExtension, Row, Transaction, params};
use simi_store::{Durability, Store, StoreError};
use simi_wire::release::{FileDigest, TrustedKeys};
use tokio::sync::{Mutex, Semaphore};
use utoipa::ToSchema;

use crate::checks::{self, Board, Check, Confirmation, Draft, Registration, SourceFormat};
use crate::error::ModelsError;
use crate::inspect::SandboxInspector;

/// Imports checked at once. More are refused with 429, before the upload.
pub const CONCURRENT_IMPORTS: usize = 2;

/// The largest upload: protobuf's own 2 GiB ceiling for a model, plus room
/// for the package's other entries.
pub const MAX_UPLOAD_BYTES: u64 = 2 * 1024 * 1024 * 1024 + 64 * 1024 * 1024;

const GIB: u64 = 1024 * 1024 * 1024;

/// The second audit row of an upload: what was stored, once it is known.
const STORED: EventKind = EventKind::setting("fleet.models.import.stored");

/// What uploads may cost the GCS PC. The drone flight software shares the
/// models volume's disk, so an upload never runs it low.
#[derive(Debug, Clone)]
pub struct UploadLimits {
    pub max_upload_bytes: u64,
    /// A stalled upload gives its slot back after this long without a byte.
    pub idle_timeout: Duration,
    /// Free space an upload must leave: it needs three times its size (the
    /// upload, the unpacked model, the blob) plus this reserve.
    pub disk_reserve_bytes: u64,
    /// Bare `.onnx` uploads kept while they wait for settings.
    pub max_drafts: usize,
    pub max_draft_bytes: u64,
    /// An import left waiting this long is dropped with its files.
    pub draft_ttl: Duration,
}

impl Default for UploadLimits {
    fn default() -> UploadLimits {
        UploadLimits {
            max_upload_bytes: MAX_UPLOAD_BYTES,
            idle_timeout: Duration::from_secs(30),
            disk_reserve_bytes: 2 * GIB,
            max_drafts: 8,
            max_draft_bytes: 8 * GIB,
            draft_ttl: Duration::from_secs(7 * 24 * 3600),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ImportState {
    Checking,
    /// The GCS stopped while it was checking. `recheck` resumes it.
    Interrupted,
    /// A bare `.onnx` waits for its output format and labels.
    NeedsSettings,
    Registered,
    Rejected,
}

impl ImportState {
    fn as_str(self) -> &'static str {
        match self {
            ImportState::Checking => "checking",
            ImportState::Interrupted => "interrupted",
            ImportState::NeedsSettings => "needs_settings",
            ImportState::Registered => "registered",
            ImportState::Rejected => "rejected",
        }
    }

    fn parse(text: &str) -> Option<ImportState> {
        [
            ImportState::Checking,
            ImportState::Interrupted,
            ImportState::NeedsSettings,
            ImportState::Registered,
            ImportState::Rejected,
        ]
        .into_iter()
        .find(|state| state.as_str() == text)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Rejection {
    pub stage: String,
    pub reason: String,
}

impl From<&Rejected> for Rejection {
    fn from(rejected: &Rejected) -> Rejection {
        Rejection {
            stage: rejected.stage.as_str().to_owned(),
            reason: rejected.reason.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Import {
    pub id: String,
    pub source_format: SourceFormat,
    pub filename: String,
    pub state: ImportState,
    pub checks: Vec<Check>,
    /// Why the last check refused the upload. A draft keeps its upload, so
    /// a refused confirm leaves it in `needs_settings` with this set.
    pub rejection: Option<Rejection>,
    pub draft: Option<Draft>,
    pub model_id: Option<String>,
    pub version: Option<String>,
    pub created_at: i64,
}

/// Where a version stands. A failed check holds it; warnings alone leave it
/// waiting for approval (G5-22).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Lifecycle {
    ValidationFailed,
    AwaitingApproval,
}

impl Lifecycle {
    fn as_str(self) -> &'static str {
        match self {
            Lifecycle::ValidationFailed => "validation_failed",
            Lifecycle::AwaitingApproval => "awaiting_approval",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct VersionSummary {
    pub version: String,
    pub lifecycle: Lifecycle,
    pub release_digest: String,
    pub warnings: Vec<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ModelSummary {
    pub model_id: String,
    pub versions: Vec<VersionSummary>,
}

/// The model list and the imports still under way.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ModelList {
    pub models: Vec<ModelSummary>,
    pub imports: Vec<Import>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct VersionDetail {
    pub model_id: String,
    pub version: String,
    pub lifecycle: Lifecycle,
    pub release_digest: String,
    pub blob_sha256: String,
    pub blob_size: u64,
    pub source_format: SourceFormat,
    pub output_adapter: String,
    /// `unsigned`, `unknown_key`, or `verified`.
    pub signature_state: String,
    pub signature_key_id: Option<String>,
    pub labels: Vec<String>,
    #[schema(value_type = Object)]
    pub manifest: Value,
    #[schema(value_type = Object)]
    pub inspection: Value,
    pub checks: Vec<Check>,
    pub created_by: String,
    pub created_at: i64,
}

pub struct Config {
    /// `var/model-artifacts`.
    pub artifacts: PathBuf,
    pub inspector: SandboxInspector,
    pub trusted: TrustedKeys,
    pub limits: UploadLimits,
}

/// The registry. Cheap to clone.
#[derive(Clone)]
pub struct FleetModels {
    pub(crate) inner: Arc<Inner>,
}

pub(crate) struct Inner {
    store: Store,
    artifacts: PathBuf,
    inspector: SandboxInspector,
    trusted: TrustedKeys,
    limits: UploadLimits,
    slots: Arc<Semaphore>,
    /// Held from the check that a version is free to its row's commit.
    commit: Mutex<()>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn to_json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("API shapes serialize")
}

fn from_json<T: serde::de::DeserializeOwned>(at: usize, text: &str) -> rusqlite::Result<T> {
    serde_json::from_str(text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(at, rusqlite::types::Type::Text, Box::new(error))
    })
}

const IMPORT_COLUMNS: &str = "id, source_format, filename, state, checks, rejection, draft, \
                              model_id, version, created_at";

fn import_row(row: &Row<'_>) -> rusqlite::Result<Import> {
    let format: String = row.get(1)?;
    let state: String = row.get(3)?;
    let optional = |at: usize| -> rusqlite::Result<Option<String>> { row.get(at) };
    Ok(Import {
        id: row.get(0)?,
        source_format: if format == "dxmodel" {
            SourceFormat::Dxmodel
        } else {
            SourceFormat::Onnx
        },
        filename: row.get(2)?,
        state: ImportState::parse(&state).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, state.into())
        })?,
        checks: from_json(4, &row.get::<_, String>(4)?)?,
        rejection: optional(5)?.map(|text| from_json(5, &text)).transpose()?,
        draft: optional(6)?.map(|text| from_json(6, &text)).transpose()?,
        model_id: row.get(7)?,
        version: row.get(8)?,
        created_at: row.get(9)?,
    })
}

fn load_import(conn: &Connection, id: &str) -> Result<Option<Import>, StoreError> {
    Ok(conn
        .query_row(
            &format!("SELECT {IMPORT_COLUMNS} FROM model_imports WHERE id = ?1"),
            [id],
            import_row,
        )
        .optional()?)
}

/// What a check job needs from the row besides the files.
struct JobRow {
    format: SourceFormat,
    blob_sha256: FileDigest,
    blob_size: u64,
    draft: Option<Draft>,
    confirmation: Option<Confirmation>,
}

fn load_job(conn: &Connection, id: &str) -> Result<Option<JobRow>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT source_format, blob_sha256, blob_size, draft, confirmation \
             FROM model_imports WHERE id = ?1",
            [id],
            |row| {
                let format: String = row.get(0)?;
                let sha: String = row.get(1)?;
                let draft: Option<String> = row.get(3)?;
                let confirmation: Option<String> = row.get(4)?;
                Ok(JobRow {
                    format: if format == "dxmodel" {
                        SourceFormat::Dxmodel
                    } else {
                        SourceFormat::Onnx
                    },
                    blob_sha256: sha.parse().map_err(|_| {
                        rusqlite::Error::FromSqlConversionFailure(
                            1,
                            rusqlite::types::Type::Text,
                            "bad sha256".into(),
                        )
                    })?,
                    blob_size: row.get::<_, i64>(2)?.try_into().unwrap_or(0),
                    draft: draft.map(|text| from_json(3, &text)).transpose()?,
                    confirmation: confirmation.map(|text| from_json(4, &text)).transpose()?,
                })
            },
        )
        .optional()?)
}

/// An upload stored under `imports/<id>/upload`.
pub(crate) struct Upload {
    pub id: String,
    pub format: SourceFormat,
    /// Sanitized for display.
    pub filename: String,
    pub blob_sha256: FileDigest,
    pub blob_size: u64,
    pub actor: Actor,
}

/// How a check job ended.
enum Outcome {
    Registered(Box<Registration>),
    Draft(Box<Draft>),
    Rejected(Rejected),
}

/// Imports in these states still hold files under `imports/<id>/`.
const HOLDS_FILES: &str = "state IN ('checking', 'interrupted', 'needs_settings')";

/// A refusal for the GCS's own reasons, not the model's.
fn gcs_rejection(reason: &str) -> String {
    to_json(&Rejection {
        stage: "storage".to_owned(),
        reason: reason.to_owned(),
    })
}

fn actor_name(actor: &Actor) -> String {
    match actor {
        Actor::User { username, .. } => format!("user:{username}"),
        Actor::Service { name, .. } => format!("service:{name}"),
    }
}

impl FleetModels {
    /// Marks imports a previous run left checking as interrupted, drops
    /// imports left waiting past the TTL, and sweeps files no row claims.
    pub async fn open(store: Store, config: Config) -> Result<FleetModels, StoreError> {
        let marked = store
            .write(Durability::Normal, |tx| {
                Ok::<_, StoreError>(tx.execute(
                    "UPDATE model_imports SET state = 'interrupted', updated_at = ?1 \
                     WHERE state = 'checking'",
                    [now_ms()],
                )?)
            })
            .await?;
        if marked > 0 {
            tracing::warn!(marked, "model imports interrupted by a restart");
        }
        let models = FleetModels {
            inner: Arc::new(Inner {
                store,
                artifacts: config.artifacts,
                inspector: config.inspector,
                trusted: config.trusted,
                limits: config.limits,
                slots: Arc::new(Semaphore::new(CONCURRENT_IMPORTS)),
                commit: Mutex::new(()),
            }),
        };
        models.expire().await?;
        models.sweep_orphans().await?;
        Ok(models)
    }

    pub(crate) fn limits(&self) -> &UploadLimits {
        &self.inner.limits
    }

    pub(crate) fn import_dir(&self, id: &str) -> PathBuf {
        self.inner.artifacts.join("imports").join(id)
    }

    /// A slot for one import's check, or 429.
    pub(crate) fn slot(&self) -> Result<tokio::sync::OwnedSemaphorePermit, ModelsError> {
        Arc::clone(&self.inner.slots)
            .try_acquire_owned()
            .map_err(|_| ModelsError::ImportBusy)
    }

    /// Refuses an upload of `declared` bytes the models volume cannot take
    /// with the reserve left over.
    pub(crate) async fn check_space(&self, declared: u64) -> Result<(), ModelsError> {
        let artifacts = self.inner.artifacts.clone();
        let available = blocking(move || {
            std::fs::create_dir_all(&artifacts)?;
            fs4::available_space(&artifacts)
        })
        .await?
        .map_err(|error| {
            tracing::error!(%error, "free space of the models volume unknown");
            ModelsError::Storage
        })?;
        let needed = declared
            .saturating_mul(3)
            .saturating_add(self.inner.limits.disk_reserve_bytes);
        if available < needed {
            tracing::warn!(available, needed, "model upload refused for disk space");
            return Err(ModelsError::InsufficientStorage);
        }
        Ok(())
    }

    /// Refuses a bare `.onnx` once the uploads waiting for settings are at
    /// their count or byte cap.
    pub(crate) async fn check_draft_room(&self, declared: u64) -> Result<(), ModelsError> {
        self.expire().await?;
        let (count, bytes) = self
            .inner
            .store
            .read(|conn| {
                Ok::<_, StoreError>(conn.query_row(
                    &format!(
                        "SELECT COUNT(*), COALESCE(SUM(blob_size), 0) FROM model_imports \
                         WHERE source_format = 'onnx' AND {HOLDS_FILES}"
                    ),
                    [],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
                )?)
            })
            .await?;
        let limits = &self.inner.limits;
        let count = usize::try_from(count).unwrap_or(usize::MAX);
        let bytes = u64::try_from(bytes).unwrap_or(u64::MAX);
        if count >= limits.max_drafts || bytes.saturating_add(declared) > limits.max_draft_bytes {
            return Err(ModelsError::DraftsFull);
        }
        Ok(())
    }

    /// Drops imports left interrupted or waiting for settings past the TTL,
    /// with their files.
    async fn expire(&self) -> Result<(), StoreError> {
        let ttl = i64::try_from(self.inner.limits.draft_ttl.as_millis()).unwrap_or(i64::MAX);
        let cutoff = now_ms().saturating_sub(ttl);
        let expired = self
            .inner
            .store
            .write(Durability::Normal, move |tx| {
                let ids = tx
                    .prepare(
                        "SELECT id FROM model_imports \
                         WHERE state IN ('interrupted', 'needs_settings') AND updated_at < ?1",
                    )?
                    .query_map([cutoff], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                for id in &ids {
                    tx.execute(
                        "UPDATE model_imports SET state = 'rejected', rejection = ?2, \
                         updated_at = ?3 WHERE id = ?1",
                        params![id, gcs_rejection("import_expired"), now_ms()],
                    )?;
                }
                Ok::<_, StoreError>(ids)
            })
            .await?;
        for id in expired {
            tracing::info!(import = %id, "model import expired");
            let _ = tokio::fs::remove_dir_all(self.import_dir(&id)).await;
        }
        Ok(())
    }

    /// Removes what a crash or a failed write left with no row: directories
    /// of finished imports, releases and blobs no version names, temporary
    /// files. Runs before any import can start.
    async fn sweep_orphans(&self) -> Result<(), StoreError> {
        let (imports, releases, blobs) = self
            .inner
            .store
            .read(|conn| {
                let column = |sql: &str| -> rusqlite::Result<HashSet<String>> {
                    conn.prepare(sql)?
                        .query_map([], |row| row.get::<_, String>(0))?
                        .collect()
                };
                Ok::<_, StoreError>((
                    column(&format!("SELECT id FROM model_imports WHERE {HOLDS_FILES}"))?,
                    column("SELECT release_digest FROM model_versions")?,
                    column("SELECT blob_sha256 || '.onnx' FROM model_versions")?,
                ))
            })
            .await?;
        let artifacts = self.inner.artifacts.clone();
        let _ = blocking(move || {
            sweep_dir(&artifacts.join("imports"), &imports);
            sweep_dir(&artifacts.join("releases"), &releases);
            sweep_dir(&artifacts.join("blobs"), &blobs);
        })
        .await;
        Ok(())
    }

    pub async fn import(&self, id: &str) -> Result<Import, ModelsError> {
        let id = id.to_owned();
        self.inner
            .store
            .read(move |conn| load_import(conn, &id))
            .await?
            .ok_or(ModelsError::UnknownImport)
    }

    /// Records an upload already written to `imports/<id>/upload`, with an
    /// audit row naming what was stored, and starts its check.
    pub(crate) async fn start_import(
        &self,
        permit: tokio::sync::OwnedSemaphorePermit,
        upload: Upload,
    ) -> Result<Import, ModelsError> {
        let mut board = Board::new(upload.format);
        if upload.format == SourceFormat::Onnx {
            checks::start_onnx(&mut board);
        }
        let id = upload.id.clone();
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                let now = now_ms();
                let sha256 = upload.blob_sha256.to_string();
                tx.execute(
                    "INSERT INTO model_imports (id, source_format, filename, state, blob_sha256, \
                     blob_size, checks, created_by, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, 'checking', ?4, ?5, ?6, ?7, ?8, ?8)",
                    params![
                        upload.id,
                        upload.format.as_str(),
                        upload.filename,
                        sha256,
                        i64::try_from(upload.blob_size).unwrap_or(i64::MAX),
                        to_json(&board.0),
                        actor_name(&upload.actor),
                        now
                    ],
                )?;
                simi_http::record_audit(
                    tx,
                    &upload.actor,
                    STORED,
                    &format!("/models/imports/{}", upload.id),
                    &serde_json::json!({
                        "import_id": upload.id,
                        "sha256": sha256,
                        "filename": upload.filename,
                        "size": upload.blob_size,
                    }),
                )?;
                Ok::<_, StoreError>(())
            })
            .await?;
        self.spawn_check(permit, id.clone());
        self.import(&id).await
    }

    /// Checks an interrupted import again from its stored upload.
    pub async fn recheck(&self, id: &str) -> Result<Import, ModelsError> {
        let permit = self.slot()?;
        self.transition(id, &[ImportState::Interrupted], None)
            .await?;
        self.spawn_check(permit, id.to_owned());
        self.import(id).await
    }

    /// Settles a bare `.onnx` draft and checks it as a version.
    pub async fn confirm(
        &self,
        id: &str,
        confirmation: Confirmation,
    ) -> Result<Import, ModelsError> {
        let permit = self.slot()?;
        self.transition(id, &[ImportState::NeedsSettings], Some(&confirmation))
            .await?;
        self.spawn_check(permit, id.to_owned());
        self.import(id).await
    }

    /// Moves `id` from one of `from` to checking, storing `confirmation`.
    async fn transition(
        &self,
        id: &str,
        from: &'static [ImportState],
        confirmation: Option<&Confirmation>,
    ) -> Result<(), ModelsError> {
        let id = id.to_owned();
        let confirmation = confirmation.map(to_json);
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                let state: Option<String> = tx
                    .query_row(
                        "SELECT state FROM model_imports WHERE id = ?1",
                        [&id],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                let state = state.ok_or(ModelsError::UnknownImport)?;
                if !from.iter().any(|allowed| allowed.as_str() == state) {
                    return Err(ModelsError::ImportStateConflict);
                }
                tx.execute(
                    "UPDATE model_imports SET state = 'checking', updated_at = ?2, \
                     confirmation = COALESCE(?3, confirmation) WHERE id = ?1",
                    params![id, now_ms(), confirmation],
                )
                .map_err(StoreError::from)?;
                Ok(())
            })
            .await
    }

    fn spawn_check(&self, permit: tokio::sync::OwnedSemaphorePermit, id: String) {
        let registry = self.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) = registry.run_check(&id).await {
                tracing::error!(%error, import = %id, "model import check failed");
                registry.abandon(&id, "storage_failed").await;
            }
        });
    }

    /// Removes the files of an import whose check could not finish for the
    /// GCS's own reasons, then settles it as rejected. Files go first: a
    /// rejected import never has files to read.
    async fn abandon(&self, id: &str, reason: &'static str) {
        let _ = tokio::fs::remove_dir_all(self.import_dir(id)).await;
        let row_id = id.to_owned();
        let written = self
            .inner
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "UPDATE model_imports SET state = 'rejected', rejection = ?2, updated_at = ?3 \
                     WHERE id = ?1 AND state = 'checking'",
                    params![row_id, gcs_rejection(reason), now_ms()],
                )?;
                Ok::<_, StoreError>(())
            })
            .await;
        if let Err(error) = written {
            tracing::error!(%error, import = %id, "abandoned model import not recorded");
        }
    }

    async fn run_check(&self, id: &str) -> Result<(), ModelsError> {
        let job_id = id.to_owned();
        let job = self
            .inner
            .store
            .read(move |conn| load_job(conn, &job_id))
            .await?
            .ok_or(ModelsError::UnknownImport)?;
        let dir = self.import_dir(id);
        let upload = dir.join("upload");
        let staging = dir.join("staging");
        let _ = tokio::fs::remove_dir_all(&staging).await;
        let mut board = Board::new(job.format);
        let outcome = match (job.format, &job.confirmation, &job.draft) {
            (SourceFormat::Dxmodel, _, _) => {
                let trusted = self.inner.trusted.clone();
                let (prepared, returned) = blocking(move || {
                    let prepared = checks::prepare_dxmodel(&mut board, &upload, &staging, &trusted);
                    (prepared, board)
                })
                .await?;
                board = returned;
                match prepared {
                    Err(rejected) => Outcome::Rejected(rejected),
                    Ok(prepared) => {
                        let inspection = self
                            .inner
                            .inspector
                            .inspect(&prepared.extracted.onnx_path)
                            .await;
                        match checks::finish_dxmodel(&mut board, prepared, inspection) {
                            Ok(registration) => Outcome::Registered(Box::new(registration)),
                            Err(rejected) => Outcome::Rejected(rejected),
                        }
                    }
                }
            }
            (SourceFormat::Onnx, Some(confirmation), Some(draft)) => {
                match checks::prepare_onnx_confirm(&mut board, draft, confirmation, job.blob_sha256)
                {
                    Err(rejected) => Outcome::Rejected(rejected),
                    Ok(prepared) => {
                        let inspection = self.inner.inspector.inspect(&upload).await;
                        match checks::finish_onnx_confirm(
                            &mut board,
                            prepared,
                            inspection,
                            job.blob_sha256,
                            job.blob_size,
                        ) {
                            Ok(registration) => Outcome::Registered(Box::new(registration)),
                            Err(rejected) => Outcome::Rejected(rejected),
                        }
                    }
                }
            }
            (SourceFormat::Onnx, _, _) => {
                checks::start_onnx(&mut board);
                let inspection = self.inner.inspector.inspect(&upload).await;
                match checks::finish_onnx_draft(&mut board, inspection) {
                    Ok(draft) => Outcome::Draft(Box::new(draft)),
                    Err(rejected) => Outcome::Rejected(rejected),
                }
            }
        };
        self.settle(id, job, board, outcome).await
    }

    /// Writes how a check ended: files first, then the rows in one
    /// transaction, so a crash between leaves at worst an unreferenced file.
    async fn settle(
        &self,
        id: &str,
        job: JobRow,
        board: Board,
        outcome: Outcome,
    ) -> Result<(), ModelsError> {
        let dir = self.import_dir(id);
        let id = id.to_owned();
        let confirming = job.confirmation.is_some();
        match outcome {
            Outcome::Draft(draft) => {
                let checks = to_json(&board.0);
                let draft = to_json(&draft);
                self.inner
                    .store
                    .write(Durability::Normal, move |tx| {
                        tx.execute(
                            "UPDATE model_imports SET state = 'needs_settings', checks = ?2, \
                             draft = ?3, rejection = NULL, updated_at = ?4 WHERE id = ?1",
                            params![id, checks, draft, now_ms()],
                        )?;
                        Ok::<_, StoreError>(())
                    })
                    .await?;
            }
            Outcome::Rejected(rejected) => {
                // A draft keeps its upload: the person fixes the settings and
                // confirms again.
                let state = if confirming {
                    ImportState::NeedsSettings
                } else {
                    ImportState::Rejected
                };
                let checks = to_json(&board.0);
                let rejection = to_json(&Rejection::from(&rejected));
                if state == ImportState::Rejected {
                    let _ = tokio::fs::remove_dir_all(&dir).await;
                }
                self.inner
                    .store
                    .write(Durability::Normal, move |tx| {
                        tx.execute(
                            "UPDATE model_imports SET state = ?2, checks = ?3, rejection = ?4, \
                             updated_at = ?5 WHERE id = ?1",
                            params![id, state.as_str(), checks, rejection, now_ms()],
                        )?;
                        Ok::<_, StoreError>(())
                    })
                    .await?;
            }
            Outcome::Registered(registration) => {
                // Held to the commit: no other import can take the name or
                // the digest between the check and the row.
                let _commit = self.inner.commit.lock().await;
                let manifest = &registration.manifest;
                let key = (
                    manifest.model_id.clone(),
                    manifest.version.clone(),
                    registration.release_digest.to_string(),
                );
                let taken = self
                    .inner
                    .store
                    .read(move |conn| {
                        Ok::<_, StoreError>(version_taken(conn, &key.0, &key.1, &key.2)?)
                    })
                    .await?;
                if taken {
                    let (refused, rejected) = version_exists(board, job.format);
                    return Box::pin(self.settle(&id, job, refused, Outcome::Rejected(rejected)))
                        .await;
                }
                let release = self.place_files(&dir, job.format, &registration).await?;
                let lifecycle = if board.has_failure() {
                    Lifecycle::ValidationFailed
                } else {
                    Lifecycle::AwaitingApproval
                };
                let (row_id, format) = (id.clone(), job.format);
                let committed = self
                    .inner
                    .store
                    .write(Durability::Critical, move |tx| {
                        commit_version(tx, &row_id, format, &registration, &board, lifecycle)
                    })
                    .await;
                if let Err(error) = committed {
                    // No row names the release just placed.
                    let _ = tokio::fs::remove_dir_all(&release).await;
                    return Err(error);
                }
                let _ = tokio::fs::remove_dir_all(&dir).await;
            }
        }
        Ok(())
    }

    /// Writes the release files under the import's directory, then renames
    /// the directory into `releases/`, and writes the blob under a temporary
    /// name and renames it unless the same blob is there. The caller holds
    /// the commit lock and has checked that no version names the digest.
    async fn place_files(
        &self,
        dir: &Path,
        format: SourceFormat,
        registration: &Registration,
    ) -> Result<PathBuf, ModelsError> {
        let staged = dir.join("release");
        let release = self
            .inner
            .artifacts
            .join("releases")
            .join(registration.release_digest.to_string());
        let model = match format {
            SourceFormat::Dxmodel => dir.join("staging").join(model_api::package::MODEL_FILE),
            SourceFormat::Onnx => dir.join("upload"),
        };
        let blobs = self.inner.artifacts.join("blobs");
        let blob = blobs.join(format!("{}.onnx", registration.blob_sha256));
        let blob_temp = dir.join("blob.tmp");
        let files = registration.release_files.clone();
        let placed = release.clone();
        blocking(move || -> std::io::Result<()> {
            if staged.exists() {
                std::fs::remove_dir_all(&staged)?;
            }
            for (name, data) in &files {
                write_synced(&staged.join(name), data)?;
            }
            std::fs::create_dir_all(&blobs)?;
            if !blob.is_file() {
                std::fs::copy(&model, &blob_temp)?;
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&blob_temp)?
                    .sync_all()?;
                std::fs::rename(&blob_temp, &blob)?;
            }
            let releases = placed.parent().expect("releases/<digest>");
            std::fs::create_dir_all(releases)?;
            if placed.exists() {
                // No version names this digest, so this is what a crash
                // between rename and commit left.
                std::fs::remove_dir_all(&placed)?;
            }
            std::fs::rename(&staged, &placed)?;
            sync_dir(releases)?;
            sync_dir(&blobs)
        })
        .await?
        .map_err(|error| {
            tracing::error!(%error, "model files not stored");
            ModelsError::Storage
        })?;
        Ok(release)
    }

    pub async fn list(&self) -> Result<ModelList, ModelsError> {
        Ok(self.inner.store.read(list_models).await?)
    }

    pub async fn version(
        &self,
        model_id: &str,
        version: &str,
    ) -> Result<VersionDetail, ModelsError> {
        let (model_id, version) = (model_id.to_owned(), version.to_owned());
        self.inner
            .store
            .read(move |conn| version_detail(conn, &model_id, &version))
            .await?
            .ok_or(ModelsError::UnknownVersion)
    }
}

/// Whether a version already holds this name or this release digest.
fn version_taken(
    conn: &Connection,
    model_id: &str,
    version: &str,
    digest: &str,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM model_versions WHERE (model_id = ?1 AND version = ?2) \
         OR release_digest = ?3)",
        params![model_id, version, digest],
        |row| row.get(0),
    )
}

/// The board and refusal of an upload whose version is already registered.
fn version_exists(board: Board, format: SourceFormat) -> (Board, Rejected) {
    let rejected = Rejected {
        stage: Stage::Manifest,
        reason: "version_exists".to_owned(),
    };
    let mut refused = board;
    refused.fail(format, &rejected);
    (refused, rejected)
}

fn write_synced(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::File::create(path)?;
    std::io::Write::write_all(&mut file, data)?;
    file.sync_all()
}

/// Makes a rename in `dir` durable. Windows offers no directory handle to
/// flush; NTFS journals the rename.
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Removes every entry of `dir` whose name is not in `keep`.
fn sweep_dir(dir: &Path, keep: &HashSet<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if keep.contains(entry.file_name().to_string_lossy().as_ref()) {
            continue;
        }
        let path = entry.path();
        let removed = if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        match removed {
            Ok(()) => tracing::info!(path = %path.display(), "orphan model file removed"),
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "orphan model file not removed");
            }
        }
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ModelsError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| ModelsError::Storage)
}

fn commit_version(
    tx: &Transaction<'_>,
    import_id: &str,
    format: SourceFormat,
    registration: &Registration,
    board: &Board,
    lifecycle: Lifecycle,
) -> Result<(), ModelsError> {
    let manifest = &registration.manifest;
    let digest = registration.release_digest.to_string();
    if version_taken(tx, &manifest.model_id, &manifest.version, &digest)
        .map_err(StoreError::from)?
    {
        return Err(ModelsError::VersionExists);
    }
    let created_by: String = tx
        .query_row(
            "SELECT created_by FROM model_imports WHERE id = ?1",
            [import_id],
            |row| row.get(0),
        )
        .map_err(StoreError::from)?;
    let now = now_ms();
    let (signature_state, key_id) = match &registration.signature {
        SignatureState::Unsigned => ("unsigned", None),
        SignatureState::UnknownKey(key) => ("unknown_key", Some(key.clone())),
        SignatureState::Verified(key) => ("verified", Some(key.clone())),
    };
    tx.execute(
        "INSERT OR IGNORE INTO models (model_id, created_at) VALUES (?1, ?2)",
        params![manifest.model_id, now],
    )
    .map_err(StoreError::from)?;
    tx.execute(
        "INSERT INTO model_versions (model_id, version, release_digest, blob_sha256, blob_size, \
         source_format, output_adapter, lifecycle, signature_state, signature_key_id, labels, \
         manifest, inspection, checks, created_by, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        params![
            manifest.model_id,
            manifest.version,
            registration.release_digest.to_string(),
            registration.blob_sha256.to_string(),
            i64::try_from(registration.blob_size).unwrap_or(i64::MAX),
            format.as_str(),
            manifest.output_adapter.as_str(),
            lifecycle.as_str(),
            signature_state,
            key_id,
            to_json(&registration.labels),
            to_json(&manifest.raw),
            to_json(&registration.inspection),
            to_json(&board.0),
            created_by,
            now
        ],
    )
    .map_err(StoreError::from)?;
    tx.execute(
        "UPDATE model_imports SET state = 'registered', checks = ?2, rejection = NULL, \
         model_id = ?3, version = ?4, updated_at = ?5 WHERE id = ?1",
        params![
            import_id,
            to_json(&board.0),
            manifest.model_id,
            manifest.version,
            now
        ],
    )
    .map_err(StoreError::from)?;
    Ok(())
}

fn list_models(conn: &Connection) -> Result<ModelList, StoreError> {
    let mut statement = conn.prepare(
        "SELECT model_id, version, lifecycle, release_digest, checks, created_at \
         FROM model_versions ORDER BY model_id, created_at",
    )?;
    let rows = statement.query_map([], |row| {
        let lifecycle: String = row.get(2)?;
        let checks: Vec<Check> = from_json(4, &row.get::<_, String>(4)?)?;
        Ok((
            row.get::<_, String>(0)?,
            VersionSummary {
                version: row.get(1)?,
                lifecycle: if lifecycle == "validation_failed" {
                    Lifecycle::ValidationFailed
                } else {
                    Lifecycle::AwaitingApproval
                },
                release_digest: row.get(3)?,
                warnings: Board(checks).warnings(),
                created_at: row.get(5)?,
            },
        ))
    })?;
    let mut models: Vec<ModelSummary> = Vec::new();
    for row in rows {
        let (model_id, version) = row?;
        match models.last_mut() {
            Some(last) if last.model_id == model_id => last.versions.push(version),
            _ => models.push(ModelSummary {
                model_id,
                versions: vec![version],
            }),
        }
    }
    let mut statement = conn.prepare(&format!(
        "SELECT {IMPORT_COLUMNS} FROM model_imports \
         WHERE state IN ('checking', 'interrupted', 'needs_settings') ORDER BY created_at"
    ))?;
    let imports = statement
        .query_map([], import_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ModelList { models, imports })
}

fn version_detail(
    conn: &Connection,
    model_id: &str,
    version: &str,
) -> Result<Option<VersionDetail>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT release_digest, blob_sha256, blob_size, source_format, output_adapter, lifecycle, \
             signature_state, signature_key_id, labels, manifest, inspection, checks, created_by, \
             created_at FROM model_versions WHERE model_id = ?1 AND version = ?2",
            [model_id, version],
            |row| {
                let format: String = row.get(3)?;
                let lifecycle: String = row.get(5)?;
                Ok(VersionDetail {
                    model_id: model_id.to_owned(),
                    version: version.to_owned(),
                    release_digest: row.get(0)?,
                    blob_sha256: row.get(1)?,
                    blob_size: row.get::<_, i64>(2)?.try_into().unwrap_or(0),
                    source_format: if format == "dxmodel" {
                        SourceFormat::Dxmodel
                    } else {
                        SourceFormat::Onnx
                    },
                    output_adapter: row.get(4)?,
                    lifecycle: if lifecycle == "validation_failed" {
                        Lifecycle::ValidationFailed
                    } else {
                        Lifecycle::AwaitingApproval
                    },
                    signature_state: row.get(6)?,
                    signature_key_id: row.get(7)?,
                    labels: from_json(8, &row.get::<_, String>(8)?)?,
                    manifest: from_json(9, &row.get::<_, String>(9)?)?,
                    inspection: from_json(10, &row.get::<_, String>(10)?)?,
                    checks: from_json(11, &row.get::<_, String>(11)?)?,
                    created_by: row.get(12)?,
                    created_at: row.get(13)?,
                })
            },
        )
        .optional()?)
}
