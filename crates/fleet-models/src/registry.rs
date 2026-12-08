//! Imports and versions: the rows, the files under `var/model-artifacts/`,
//! and the background check of each import.
//!
//! Layout: `imports/<id>/upload` holds the uploaded bytes until the import
//! ends, `imports/<id>/staging/` is scratch for one check, `blobs/<sha256>.onnx`
//! holds models, `releases/<digest>/` the files a release bundle carries.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use model_api::package::SignatureState;
use model_api::{Rejected, Stage};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use simi_store::rusqlite::{self, Connection, OptionalExtension, Row, Transaction, params};
use simi_store::{Durability, Store, StoreError};
use simi_wire::release::{FileDigest, TrustedKeys};
use tokio::sync::Semaphore;
use utoipa::ToSchema;

use crate::checks::{self, Board, Check, Confirmation, Draft, Registration, SourceFormat};
use crate::error::ModelsError;
use crate::inspect::SandboxInspector;

/// Imports checked at once. More are refused with 429, before the upload.
pub const CONCURRENT_IMPORTS: usize = 2;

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
    slots: Arc<Semaphore>,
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
    pub filename: String,
    pub blob_sha256: FileDigest,
    pub blob_size: u64,
    pub actor: String,
}

/// How a check job ended.
enum Outcome {
    Registered(Box<Registration>),
    Draft(Box<Draft>),
    Rejected(Rejected),
}

impl FleetModels {
    /// Marks imports a previous run left checking as interrupted.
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
        Ok(FleetModels {
            inner: Arc::new(Inner {
                store,
                artifacts: config.artifacts,
                inspector: config.inspector,
                trusted: config.trusted,
                slots: Arc::new(Semaphore::new(CONCURRENT_IMPORTS)),
            }),
        })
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

    pub async fn import(&self, id: &str) -> Result<Import, ModelsError> {
        let id = id.to_owned();
        self.inner
            .store
            .read(move |conn| load_import(conn, &id))
            .await?
            .ok_or(ModelsError::UnknownImport)
    }

    /// Records an upload already written to `imports/<id>/upload` and starts
    /// its check.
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
                tx.execute(
                    "INSERT INTO model_imports (id, source_format, filename, state, blob_sha256, \
                     blob_size, checks, created_by, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, 'checking', ?4, ?5, ?6, ?7, ?8, ?8)",
                    params![
                        upload.id,
                        upload.format.as_str(),
                        upload.filename,
                        upload.blob_sha256.to_string(),
                        i64::try_from(upload.blob_size).unwrap_or(i64::MAX),
                        to_json(&board.0),
                        upload.actor,
                        now
                    ],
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
            }
        });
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
                if state == ImportState::Rejected {
                    let _ = tokio::fs::remove_dir_all(&dir).await;
                }
            }
            Outcome::Registered(registration) => {
                self.store_files(&dir, job.format, &registration).await?;
                let lifecycle = if board.has_failure() {
                    Lifecycle::ValidationFailed
                } else {
                    Lifecycle::AwaitingApproval
                };
                let mut refused = board.clone();
                let (row_id, format) = (id.clone(), job.format);
                let committed = self
                    .inner
                    .store
                    .write(Durability::Critical, move |tx| {
                        commit_version(tx, &row_id, format, &registration, &board, lifecycle)
                    })
                    .await;
                match committed {
                    Ok(()) => {}
                    Err(ModelsError::VersionExists) => {
                        let rejected = Rejected {
                            stage: Stage::Manifest,
                            reason: "version_exists".to_owned(),
                        };
                        refused.fail(format, &rejected);
                        return Box::pin(self.settle(
                            &id,
                            job,
                            refused,
                            Outcome::Rejected(rejected),
                        ))
                        .await;
                    }
                    Err(error) => return Err(error),
                }
                let _ = tokio::fs::remove_dir_all(&dir).await;
            }
        }
        Ok(())
    }

    async fn store_files(
        &self,
        dir: &Path,
        format: SourceFormat,
        registration: &Registration,
    ) -> Result<(), ModelsError> {
        let blobs = self.inner.artifacts.join("blobs");
        let release = self
            .inner
            .artifacts
            .join("releases")
            .join(registration.release_digest.to_string());
        let model = match format {
            SourceFormat::Dxmodel => dir.join("staging").join(model_api::package::MODEL_FILE),
            SourceFormat::Onnx => dir.join("upload"),
        };
        let blob = blobs.join(format!("{}.onnx", registration.blob_sha256));
        let files = registration.release_files.clone();
        blocking(move || -> std::io::Result<()> {
            std::fs::create_dir_all(&blobs)?;
            if !blob.is_file() {
                std::fs::copy(&model, &blob)?;
            }
            for (name, data) in &files {
                let path = release.join(name);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(path, data)?;
            }
            Ok(())
        })
        .await?
        .map_err(|_| ModelsError::Storage)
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
    let exists: bool = tx
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM model_versions WHERE (model_id = ?1 AND version = ?2) \
             OR release_digest = ?3)",
            params![
                manifest.model_id,
                manifest.version,
                registration.release_digest.to_string()
            ],
            |row| row.get(0),
        )
        .map_err(StoreError::from)?;
    if exists {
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
