//! Model registry: uploads and the model list.
//!
//! Models come only from the company, tested in house, so an upload is
//! checked for its format and size and nothing more. The file streams to
//! `tmp/` under `var/model-artifacts/`, then is renamed to
//! `blobs/<sha256>`. A file uploaded twice is one model.

mod approval;
mod archive;
mod backup;
mod compat;
mod download;
mod dxmodel;
mod error;
mod evidence;
mod format;
mod gate;
mod onnx;
mod ports;
mod routes;
pub mod seams;
mod settings;
mod trust;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Extension;
use serde::{Deserialize, Serialize};
use simi_http::{Actor, AuditOutcome};
use simi_store::rusqlite::{self, OptionalExtension, Row, params};
use simi_store::{Durability, Store, StoreError};
use tokio::sync::{OwnedRwLockReadGuard, Semaphore, watch};
use utoipa::ToSchema;

use approval::{Approval, Lifecycle};
pub use approval::{
    ModelApproval, ModelApprovalBasis, ModelApprovalOptions, ModelApprovalRecord,
    ModelApprovalStage, ModelApprovalView, ModelApproveRequest, ModelArchival,
    ModelCountedEvidence, ModelLifecycle, ModelOpenJob, ModelRevocation, ModelRevokePreview,
    ModelRevokeRequest, ModelRevokeResult, ModelUsage, RevokeVehicles,
};
pub use archive::{ModelArchiveResult, ModelDeleted};
pub use backup::{
    MODELS_MANIFEST, ModelFilesExport, ModelFilesRestore, ModelFilesRestored, ModelTarError,
    StageError,
};
pub use compat::{
    CompatibilityAsked, CompatibilityCounts, CompatibilityReport, CompatibilityRow,
    CompatibilitySetupReason, CompatibilitySlot, CompatibilityUnavailableReason,
    CompatibilityUnknownReason, CompatibilityVehicleKind, CompatibilityVerdict, Judged, judge,
};
use download::{FileStamp, blob_is_bad};
pub use dxmodel::DxmodelContents;
use error::MAX_DOWNLOADS;
pub use error::{MAX_EVIDENCE_PER_MODEL, MAX_SIGNED_BYTES_PER_MODEL, ModelsError};
pub use evidence::{
    ModelCriteriaRef, ModelEvidence, ModelEvidenceDetail, ModelEvidenceSigner, ModelFidelityAxis,
    ModelFileVerdict, ModelMetric, ModelPersonRecordKind, ModelPersonRecordRequest,
    ModelRecordCounts, ModelStudioRun, ModelValidationCondition, ModelValidationEntry,
    ModelValidationStatus,
};
pub use format::ModelFormat;
pub use gate::{DeployableModel, GateError, Target};
pub use onnx::{OnnxMetadata, TensorInfo};
pub use ports::{
    Asked, ModelDeployments, Observed, OpenJob, PortUnavailable, Ports, RecordSigners, Refreshed,
    SignerTrust, VehicleAi, VehicleFacts, VehicleKind,
};
pub use record_api::model_validation::CertificateFingerprint;
use seams::Point;
pub use seams::Seams;
use settings::{
    BlockingSlot, CHECK_BOUND, Inspection, Located, MarkerCheck, MarkerOutcome, MarkerTask,
    MoveStatus, Published, StoreLocation, StoreState, Sweep, check_marker, fs_event, read_known,
    read_settings, reset_tmp,
};
pub use settings::{
    ModelAiSettings, ModelAiThresholds, ModelStoreMove, ModelStoreMoveFailure,
    ModelStoreMoveRequest, ModelStoreMoveState, ModelStoreState, ModelStoreUnavailableReason,
    ModelStoreView,
};
pub use trust::{
    ModelRecordSigner, ModelRecordSignerAdded, ModelRecordSignerList, ModelRecordSignerRequest,
    RecordSignerFingerprint,
};

pub const MIGRATIONS: simi_store::MigrationSet = simi_store::migrations!(
    "fleet_models",
    ["0001_models", "0002_lifecycle", "0003_settings_trust"]
);

pub const DEFAULT_MAX_UPLOAD_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// The artifact directory under `var/`. Storage usage measures it; only the gate reads it.
pub const ARTIFACT_DIR: &str = "model-artifacts";

#[derive(Debug, Clone)]
pub struct Config {
    /// `var/model-artifacts/`.
    pub artifacts: PathBuf,
    pub max_upload_bytes: u64,
}

/// What the list shows from inside the file. Formats the GCS does not read
/// have none.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Metadata {
    Onnx(OnnxMetadata),
    Dxmodel(DxmodelContents),
    /// The file could not be read. The model is kept all the same.
    Unavailable {
        reason: String,
    },
}

/// What the uploader typed in the form. Every field may be empty.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelInfo {
    pub name: Option<String>,
    pub version: Option<String>,
    pub labels: Vec<String>,
    pub notes: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Model {
    pub sha256: String,
    pub format: ModelFormat,
    /// The drone's runtime can run this format today.
    pub drone_runtime_supported: bool,
    pub size: u64,
    /// The uploaded name, last path component, control characters dropped.
    pub filename: String,
    pub name: Option<String>,
    pub version: Option<String>,
    pub labels: Vec<String>,
    pub notes: Option<String>,
    pub metadata: Option<Metadata>,
    pub uploaded_by: String,
    /// Unix milliseconds.
    pub uploaded_at: i64,
    pub lifecycle: ModelLifecycle,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ModelList {
    /// Newest first.
    pub models: Vec<Model>,
}

/// An upload written to `tmp/` in full.
struct Stored {
    temp: PathBuf,
    sha256: String,
    size: u64,
    format: ModelFormat,
    filename: String,
}

#[derive(Clone)]
pub struct FleetModels {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    config: Config,
    ports: Ports,
    seams: Seams,
    /// `model_settings.store_id`, written into the store's marker.
    store_id: String,
    /// Serializes the writers of `blobs/<sha256>`: an upload from its row check through its
    /// insert, a delete from its row delete through its file remove.
    blobs: tokio::sync::Mutex<()>,
    /// The last compatibility fan-out, held while one runs so concurrent refreshes share it.
    refreshed: tokio::sync::Mutex<Option<(tokio::time::Instant, Refreshed)>>,
    /// Where the store is and whether it can be used. Every blob and temp path is built from it.
    location: std::sync::RwLock<StoreLocation>,
    /// Uploads and deletes hold it for reading; a move, an adoption and a run-time sweep take it
    /// for writing without waiting.
    store_use: Arc<tokio::sync::RwLock<()>>,
    /// Download slots.
    downloads: Arc<Semaphore>,
    /// Bumped after every revoke commits, so a download in flight re-reads its revocation.
    revocations: watch::Sender<u64>,
    /// Blobs a download or a move found corrupt, with the stamp of the handle that read them.
    corrupt: std::sync::Mutex<HashMap<String, FileStamp>>,
    thresholds: watch::Sender<Published>,
    moving: std::sync::Mutex<Option<MoveStatus>>,
    marker_slot: BlockingSlot<MarkerTask>,
    space_slot: BlockingSlot<Result<u64, String>>,
    target_slot: BlockingSlot<Inspection>,
    space_cache: std::sync::Mutex<Option<(PathBuf, u64, tokio::time::Instant)>>,
    /// Set by `shutdown`: downloads select on the watch, the move's copy reads the flag.
    stop: watch::Sender<bool>,
    stop_flag: Arc<AtomicBool>,
    /// Set while a model file restore holds the one restore slot.
    restoring: Arc<AtomicBool>,
}

const COLUMNS: &str = "sha256, format, size, filename, name, version, labels, notes, metadata, \
                       uploaded_by, uploaded_at";

const SELECT_MODEL: &str = "SELECT m.sha256, m.format, m.size, m.filename, m.name, m.version, \
     m.labels, m.notes, m.metadata, m.uploaded_by, m.uploaded_at, m.approval, m.approved_by, \
     m.approved_at, m.approval_basis, m.approval_reason, m.evidence_digest, m.counted_studio, \
     m.counted_person, m.archived_by, m.archived_at, r.revoked_by, r.revoked_at, r.reason \
     FROM models m LEFT JOIN model_revocations r ON r.sha256 = m.sha256";

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn json_column<T: serde::de::DeserializeOwned>(at: usize, text: &str) -> rusqlite::Result<T> {
    serde_json::from_str(text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(at, rusqlite::types::Type::Text, Box::new(error))
    })
}

fn model_row(row: &Row<'_>) -> rusqlite::Result<(Model, Lifecycle)> {
    let format: String = row.get(1)?;
    let format = ModelFormat::parse(&format).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            1,
            rusqlite::types::Type::Text,
            format!("unknown model format {format}").into(),
        )
    })?;
    let metadata: Option<String> = row.get(8)?;
    let lifecycle = approval::lifecycle_row(row, 11)?;
    let model = Model {
        sha256: row.get(0)?,
        format,
        drone_runtime_supported: format.drone_runtime_supported(),
        size: row.get::<_, i64>(2)?.cast_unsigned(),
        filename: row.get(3)?,
        name: row.get(4)?,
        version: row.get(5)?,
        labels: json_column(6, &row.get::<_, String>(6)?)?,
        notes: row.get(7)?,
        metadata: metadata.map(|text| json_column(8, &text)).transpose()?,
        uploaded_by: row.get(9)?,
        uploaded_at: row.get(10)?,
        lifecycle: ModelLifecycle::from(&lifecycle),
    };
    Ok((model, lifecycle))
}

/// A model and its lifecycle, read on `conn`.
pub(crate) fn read_model(
    conn: &rusqlite::Connection,
    sha256: &str,
) -> rusqlite::Result<Option<(Model, Lifecycle)>> {
    conn.query_row(
        &format!("{SELECT_MODEL} WHERE m.sha256 = ?1"),
        [sha256],
        model_row,
    )
    .optional()
}

/// When the sha256 was revoked, if it ever was.
pub(crate) fn revoked_at(
    conn: &rusqlite::Connection,
    sha256: &str,
) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT revoked_at FROM model_revocations WHERE sha256 = ?1",
        [sha256],
        |row| row.get(0),
    )
    .optional()
}

fn pending_lifecycle() -> ModelLifecycle {
    ModelLifecycle {
        approval: ModelApproval::Pending,
        archived: None,
    }
}

pub(crate) fn audit_outcome(value: serde_json::Value) -> Extension<AuditOutcome> {
    match value {
        serde_json::Value::Object(map) => Extension(AuditOutcome(map)),
        _ => unreachable!("audit outcomes are objects"),
    }
}

fn actor_name(actor: &Actor) -> String {
    match actor {
        Actor::User { username, .. } => format!("user:{username}"),
        Actor::Service { name, .. } => format!("service:{name}"),
    }
}

fn read_metadata(format: ModelFormat, path: &Path) -> Option<Metadata> {
    let read = match format {
        ModelFormat::Onnx => onnx::read(path).map(Metadata::Onnx),
        ModelFormat::Dxmodel => dxmodel::read(path).map(Metadata::Dxmodel),
        _ => return None,
    };
    Some(read.unwrap_or_else(|error| Metadata::Unavailable {
        reason: error.to_string(),
    }))
}

impl FleetModels {
    /// Reads the settings, checks the store's marker within 2 s, and on an available store drops
    /// whatever a stopped upload left in `tmp/` and sweeps blobs nothing records. A store
    /// problem never fails the open: the store opens unavailable.
    pub async fn open(store: Store, config: Config, ports: Ports) -> std::io::Result<FleetModels> {
        FleetModels::open_with_seams(store, config, ports, Seams::default()).await
    }

    /// `open` with test seams (`seams.rs`).
    pub async fn open_with_seams(
        store: Store,
        config: Config,
        ports: Ports,
        seams: Seams,
    ) -> std::io::Result<FleetModels> {
        let (settings, known) = store
            .read(|conn| Ok::<_, ModelsError>((read_settings(conn)?, read_known(conn)?)))
            .await
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        let (path, default) = match &settings.store_path {
            Some(path) => (PathBuf::from(path), false),
            None => (config.artifacts.clone(), true),
        };
        let (stop, _) = watch::channel(false);
        let models = FleetModels {
            inner: Arc::new(Inner {
                store,
                config,
                ports,
                seams: seams.clone(),
                store_id: settings.store_id.clone(),
                blobs: tokio::sync::Mutex::new(()),
                refreshed: tokio::sync::Mutex::new(None),
                location: std::sync::RwLock::new(StoreLocation {
                    path: path.clone(),
                    default,
                    state: StoreState::Unavailable(ModelStoreUnavailableReason::Unreachable),
                    checked_at: tokio::time::Instant::now(),
                    generation: 0,
                }),
                store_use: Arc::new(tokio::sync::RwLock::new(())),
                downloads: Arc::new(Semaphore::new(MAX_DOWNLOADS)),
                revocations: watch::channel(0).0,
                corrupt: std::sync::Mutex::new(HashMap::new()),
                thresholds: watch::channel(settings.published).0,
                moving: std::sync::Mutex::new(None),
                marker_slot: BlockingSlot::new(),
                space_slot: BlockingSlot::new(),
                target_slot: BlockingSlot::new(),
                space_cache: std::sync::Mutex::new(None),
                stop,
                stop_flag: Arc::new(AtomicBool::new(false)),
                restoring: Arc::new(AtomicBool::new(false)),
            }),
        };
        let check = MarkerCheck {
            root: path.clone(),
            store_id: settings.store_id,
            first_open: default.then_some(known),
            seams,
        };
        let outcome = models
            .inner
            .marker_slot
            .run(CHECK_BOUND, move || MarkerTask::Check(check_marker(check)))
            .await;
        let (state, sweep) = match outcome {
            Some(MarkerTask::Check(MarkerOutcome::Available)) => {
                (StoreState::Available, Some(Sweep::Orphans))
            }
            Some(MarkerTask::Check(MarkerOutcome::Marked { listing })) => {
                (StoreState::Available, Some(Sweep::Recorded(listing)))
            }
            Some(MarkerTask::Check(MarkerOutcome::Unavailable(reason))) => {
                (StoreState::Unavailable(reason), None)
            }
            _ => (
                StoreState::Unavailable(ModelStoreUnavailableReason::Unreachable),
                None,
            ),
        };
        if let StoreState::Unavailable(reason) = state {
            tracing::error!(?reason, root = %path.display(), "the model store is unavailable");
        }
        models.update_location(|location| {
            location.state = state;
            location.checked_at = tokio::time::Instant::now();
        });
        if let Some(kind) = sweep {
            let root = path.clone();
            if tokio::task::spawn_blocking(move || reset_tmp(&root))
                .await
                .is_err()
            {
                tracing::warn!("the model store's tmp/ could not be cleared");
            }
            let located = Located {
                root: path,
                generation: 0,
            };
            models.sweep(&located, kind).await;
        }
        Ok(models)
    }

    /// The thresholds in force. Changes apply to the next call (G5-28).
    pub fn thresholds(&self) -> ModelAiThresholds {
        self.inner.thresholds.borrow().thresholds
    }

    /// Called once when the server stops: ends downloads in flight and stops a move.
    pub fn shutdown(&self) {
        self.inner.stop_flag.store(true, Ordering::SeqCst);
        self.inner.stop.send_replace(true);
    }

    pub(crate) async fn point(&self, point: Point) {
        if let Some(seam) = &self.inner.seams.point {
            seam(point).await;
        }
    }

    /// A read hold on the store for an upload or a delete, refused while a move runs.
    pub(crate) async fn store_user(&self) -> Result<OwnedRwLockReadGuard<()>, ModelsError> {
        match Arc::clone(&self.inner.store_use).try_read_owned() {
            Ok(guard) => Ok(guard),
            Err(_) if self.moving() => Err(ModelsError::ModelStoreMoving),
            Err(_) => Ok(Arc::clone(&self.inner.store_use).read_owned().await),
        }
    }

    /// The only way to a model's bytes. Every send of a model to a vehicle asks it first.
    pub async fn gate(&self, sha256: &str, target: Target) -> Result<DeployableModel, GateError> {
        let located = self
            .usable_store()
            .await
            .map_err(|_| GateError::StoreUnavailable)?;
        let (presence, size) = self.presence(sha256, target).await?;
        let approval_state = gate::deploy_gate(&presence, target)?;
        Ok(DeployableModel {
            sha256: sha256.to_owned(),
            size,
            path: self.blob_path_in(&located.root, sha256),
            approval_state,
        })
    }

    /// The row, the tombstone, and for a pending model sent to a sim vehicle the evidence
    /// verdict, which needs one trust lookup. Also the model size, 0 when there is no row.
    async fn presence(
        &self,
        sha256: &str,
        target: Target,
    ) -> Result<(gate::Presence, u64), GateError> {
        let sha = sha256.to_owned();
        let read = self
            .inner
            .store
            .read(move |conn| {
                let Some((model, lifecycle)) = read_model(conn, &sha)? else {
                    return Ok::<_, StoreError>(match revoked_at(conn, &sha)? {
                        Some(revoked_at_ms) => {
                            (gate::Presence::Tombstoned { revoked_at_ms }, 0, None)
                        }
                        None => (gate::Presence::Absent, 0, None),
                    });
                };
                let needs_evidence =
                    lifecycle.approval == Approval::Pending && target == Target::Sim;
                let rows = needs_evidence
                    .then(|| evidence::read_rows(conn, &sha))
                    .transpose()?;
                Ok((
                    gate::Presence::Live {
                        lifecycle,
                        evidence: None,
                    },
                    model.size,
                    rows,
                ))
            })
            .await
            .map_err(|error| {
                tracing::error!(%error, "reading a model for the deploy gate failed");
                GateError::Storage
            })?;
        let (mut presence, size, rows) = read;
        if let (gate::Presence::Live { evidence, .. }, Some(rows)) = (&mut presence, rows) {
            let trust = self
                .gather_trust(&rows)
                .await
                .map_err(|error| match error {
                    ModelsError::SignerTrustUnavailable => GateError::SignerTrustUnavailable,
                    _ => GateError::Storage,
                })?;
            *evidence = Some(evidence::evidence_verdict(&rows, &trust));
        }
        Ok((presence, size))
    }

    pub fn routes(&self) -> simi_http::Routes {
        routes::routes(self.clone())
    }

    fn max_upload_bytes(&self) -> u64 {
        self.inner.config.max_upload_bytes
    }

    pub(crate) fn temp_path_in(&self, root: &Path, id: &str) -> PathBuf {
        root.join(settings::TMP_DIR).join(id)
    }

    pub(crate) fn blob_path_in(&self, root: &Path, sha256: &str) -> PathBuf {
        root.join(settings::BLOBS_DIR).join(sha256)
    }

    pub async fn list(&self) -> Result<ModelList, ModelsError> {
        let models = self
            .inner
            .store
            .read(|conn| {
                let mut statement = conn.prepare(&format!(
                    "{SELECT_MODEL} ORDER BY m.uploaded_at DESC, m.sha256"
                ))?;
                let models = statement
                    .query_map([], |row| model_row(row).map(|(model, _)| model))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok::<_, StoreError>(models)
            })
            .await?;
        Ok(ModelList { models })
    }

    pub async fn get(&self, sha256: &str) -> Result<Option<Model>, ModelsError> {
        Ok(self.model_lifecycle(sha256).await?.map(|(model, _)| model))
    }

    pub(crate) async fn model_lifecycle(
        &self,
        sha256: &str,
    ) -> Result<Option<(Model, Lifecycle)>, ModelsError> {
        let sha256 = sha256.to_owned();
        Ok(self
            .inner
            .store
            .read(move |conn| Ok::<_, StoreError>(read_model(conn, &sha256)?))
            .await?)
    }

    /// Moves a stored upload into the blob store and records it. A file already recorded
    /// answers its model and `created: false`, and replaces a missing, damaged or placeholder
    /// blob (`restored`). A sha256 revoked before is refused, even when its row is gone.
    async fn add(
        &self,
        stored: Stored,
        info: ModelInfo,
        actor: &Actor,
    ) -> Result<Added, ModelsError> {
        let location = self.location();
        let located = &Located {
            root: location.path,
            generation: location.generation,
        };
        let metadata = if self.get(&stored.sha256).await?.is_none() {
            let temp = stored.temp.clone();
            let format = stored.format;
            tokio::task::spawn_blocking(move || read_metadata(format, &temp))
                .await
                .map_err(|_| ModelsError::Storage)?
        } else {
            None
        };
        let _blobs = self.inner.blobs.lock().await;
        if let Some(existing) = self.get(&stored.sha256).await? {
            let restored = self.restore_if_bad(&stored, &existing, located).await?;
            return Ok(Added {
                model: existing,
                created: false,
                restored,
            });
        }
        let model = Model {
            sha256: stored.sha256.clone(),
            format: stored.format,
            drone_runtime_supported: stored.format.drone_runtime_supported(),
            size: stored.size,
            filename: stored.filename.clone(),
            name: info.name,
            version: info.version,
            labels: info.labels,
            notes: info.notes,
            metadata,
            uploaded_by: actor_name(actor),
            uploaded_at: now_ms(),
            lifecycle: pending_lifecycle(),
        };
        let sha = stored.sha256.clone();
        let recorded = self
            .inner
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "INSERT INTO model_blob_pending (sha256, reason, recorded_at) \
                     VALUES (?1, 'upload', ?2) ON CONFLICT (sha256) DO NOTHING",
                    params![sha, now_ms()],
                )?;
                Ok::<_, ModelsError>(())
            })
            .await;
        if let Err(error) = recorded {
            let _ = tokio::fs::remove_file(&stored.temp).await;
            return Err(error);
        }
        let blob = self.blob_path_in(&located.root, &stored.sha256);
        let placed = if tokio::fs::try_exists(&blob).await.unwrap_or(false) {
            // Same name, same bytes: left by an upload that stopped before its row, or by a
            // delete whose file remove was deferred.
            let _ = tokio::fs::remove_file(&stored.temp).await;
            false
        } else {
            tokio::fs::rename(&stored.temp, &blob)
                .await
                .map_err(|error| {
                    tracing::error!(%error, "placing a model blob failed");
                    ModelsError::Storage
                })?;
            true
        };
        self.point(Point::UploadPlaced {
            sha256: stored.sha256.clone(),
        })
        .await;
        let row = model.clone();
        let inserted = self
            .inner
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "DELETE FROM model_blob_pending WHERE sha256 = ?1",
                    [&row.sha256],
                )?;
                let changed = tx.execute(
                    &format!(
                        "INSERT INTO models ({COLUMNS}) \
                         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11 \
                         WHERE NOT EXISTS (SELECT 1 FROM model_revocations WHERE sha256 = ?1) \
                         ON CONFLICT (sha256) DO NOTHING"
                    ),
                    params![
                        row.sha256,
                        row.format.as_str(),
                        row.size.cast_signed(),
                        row.filename,
                        row.name,
                        row.version,
                        serde_json::to_string(&row.labels).expect("labels serialize"),
                        row.notes,
                        row.metadata
                            .as_ref()
                            .map(|m| serde_json::to_string(m).expect("metadata serializes")),
                        row.uploaded_by,
                        row.uploaded_at,
                    ],
                )?;
                if changed == 1 {
                    return Ok::<_, StoreError>(Inserted::Created);
                }
                Ok(match revoked_at(tx, &row.sha256)? {
                    Some(revoked_at_ms) => Inserted::Revoked { revoked_at_ms },
                    None => Inserted::Existing,
                })
            })
            .await?;
        match inserted {
            Inserted::Created => Ok(Added {
                model,
                created: true,
                restored: false,
            }),
            Inserted::Revoked { revoked_at_ms } => {
                if placed && let Err(error) = tokio::fs::remove_file(&blob).await {
                    tracing::warn!(%error, "a refused model blob stays until the next start");
                }
                Err(ModelsError::ModelRevoked { revoked_at_ms })
            }
            Inserted::Existing => {
                let existing = self.get(&model.sha256).await?.ok_or(ModelsError::Storage)?;
                Ok(Added {
                    model: existing,
                    created: false,
                    restored: false,
                })
            }
        }
    }

    /// For a re-upload of a recorded model: replaces its blob with the uploaded bytes when the
    /// blob is missing, not a regular file, a placeholder, of the wrong length or marked
    /// corrupt. Runs under the `blobs` lock after the row was re-read.
    async fn restore_if_bad(
        &self,
        stored: &Stored,
        existing: &Model,
        located: &Located,
    ) -> Result<bool, ModelsError> {
        let blob = self.blob_path_in(&located.root, &stored.sha256);
        let bad = self.is_marked_corrupt(&stored.sha256) || {
            let blob = blob.clone();
            let size = existing.size;
            tokio::task::spawn_blocking(move || blob_is_bad(&blob, size))
                .await
                .map_err(|_| ModelsError::Storage)?
        };
        if !bad {
            let _ = tokio::fs::remove_file(&stored.temp).await;
            return Ok(false);
        }
        let temp = stored.temp.clone();
        let seams = self.inner.seams.clone();
        let renamed = tokio::task::spawn_blocking(move || {
            fs_event(
                &seams,
                seams::FsEvent::RestoreRename {
                    from: &temp,
                    to: &blob,
                },
            )?;
            std::fs::rename(&temp, &blob)
        })
        .await
        .map_err(|_| ModelsError::Storage)?;
        if let Err(error) = renamed {
            tracing::error!(%error, sha256 = stored.sha256, "restoring a model blob failed");
            let _ = tokio::fs::remove_file(&stored.temp).await;
            return Err(ModelsError::Storage);
        }
        self.unmark_corrupt(&stored.sha256);
        tracing::warn!(sha256 = stored.sha256, "a re-upload restored a model blob");
        Ok(true)
    }
}

/// What an upload stored.
#[derive(Debug)]
struct Added {
    model: Model,
    created: bool,
    /// A re-upload replaced the recorded model's bad blob.
    restored: bool,
}

enum Inserted {
    Created,
    Revoked { revoked_at_ms: i64 },
    Existing,
}

/// Every error type of this crate with its `parity/error_semantics/table.tsv` claims.
pub fn error_situations() -> Vec<simi_http::ErrorSituations> {
    vec![simi_http::situations_of::<crate::error::ModelsError>()]
}

#[cfg(test)]
mod tests;
