//! Model registry: uploads and the model list.
//!
//! Models come only from the company, tested in house, so an upload is
//! checked for its format and size and nothing more. The file streams to
//! `tmp/` under `var/model-artifacts/`, then is renamed to
//! `blobs/<sha256>`. A file uploaded twice is one model.

mod approval;
mod archive;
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

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use simi_http::Actor;
use simi_store::rusqlite::{self, OptionalExtension, Row, params};
use simi_store::{Durability, Store, StoreError};
use utoipa::ToSchema;

use approval::{Approval, Lifecycle};
pub use approval::{
    ModelApproval, ModelApprovalBasis, ModelApprovalOptions, ModelApprovalRecord,
    ModelApprovalStage, ModelApprovalView, ModelApproveRequest, ModelArchival,
    ModelCountedEvidence, ModelLifecycle, ModelOpenJob, ModelRevocation, ModelRevokeRequest,
    ModelRevokeResult, ModelUsage,
};
pub use archive::{ModelArchiveResult, ModelDeleted};
pub use compat::{
    CompatibilityAsked, CompatibilityCounts, CompatibilityReport, CompatibilityRow,
    CompatibilitySetupReason, CompatibilitySlot, CompatibilityUnavailableReason,
    CompatibilityUnknownReason, CompatibilityVehicleKind, CompatibilityVerdict, Judged, judge,
};
pub use dxmodel::DxmodelContents;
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
pub use seams::Seams;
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
    /// Serializes the writers of `blobs/<sha256>`: an upload from its row check through its
    /// insert, a delete from its row delete through its file remove.
    blobs: tokio::sync::Mutex<()>,
    /// The last compatibility fan-out, held while one runs so concurrent refreshes share it.
    refreshed: tokio::sync::Mutex<Option<(tokio::time::Instant, Refreshed)>>,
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
    /// Creates the artifact directories, drops whatever a stopped upload left in `tmp/`, and
    /// removes every blob that has no model row.
    pub async fn open(store: Store, config: Config, ports: Ports) -> std::io::Result<FleetModels> {
        let tmp = config.artifacts.join("tmp");
        match tokio::fs::remove_dir_all(&tmp).await {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        tokio::fs::create_dir_all(&tmp).await?;
        let blobs = config.artifacts.join("blobs");
        tokio::fs::create_dir_all(&blobs).await?;
        let models = FleetModels {
            inner: Arc::new(Inner {
                store,
                config,
                ports,
                blobs: tokio::sync::Mutex::new(()),
                refreshed: tokio::sync::Mutex::new(None),
            }),
        };
        models.sweep_orphan_blobs(&blobs).await?;
        Ok(models)
    }

    /// `open` with test seams (`seams.rs`).
    pub async fn open_with_seams(
        store: Store,
        config: Config,
        ports: Ports,
        seams: Seams,
    ) -> std::io::Result<FleetModels> {
        let _ = (store, config, ports, seams);
        todo!("G5-23: open reads model_settings and checks the store marker")
    }

    /// The thresholds in force. Changes apply to the next call (G5-28).
    pub fn thresholds(&self) -> ModelAiThresholds {
        todo!("G5-23 C1, C2")
    }

    /// Called once when the server stops: ends downloads in flight and stops a move.
    pub fn shutdown(&self) {
        todo!("G5-23 A34, E20")
    }

    /// Finishes a delete that stopped between its row delete and its file remove, and drops a
    /// blob an upload placed before it stopped short of its row.
    async fn sweep_orphan_blobs(&self, blobs: &Path) -> std::io::Result<()> {
        let rows: std::collections::HashSet<String> = self
            .inner
            .store
            .read(|conn| {
                let mut statement = conn.prepare("SELECT sha256 FROM models")?;
                let rows = statement
                    .query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .map_err(std::io::Error::other)?;
        let mut entries = tokio::fs::read_dir(blobs).await?;
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name().to_string_lossy().into_owned();
            if rows.contains(&name) {
                continue;
            }
            if let Err(error) = tokio::fs::remove_file(entry.path()).await {
                tracing::warn!(%error, blob = name, "an orphan model blob could not be removed");
            }
        }
        Ok(())
    }

    /// The only way to a model's bytes. Every send of a model to a vehicle asks it first.
    pub async fn gate(&self, sha256: &str, target: Target) -> Result<DeployableModel, GateError> {
        let (presence, size) = self.presence(sha256, target).await?;
        let approval_state = gate::deploy_gate(&presence, target)?;
        Ok(DeployableModel {
            sha256: sha256.to_owned(),
            size,
            path: self.blob_path(sha256),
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

    fn temp_path(&self, id: &str) -> PathBuf {
        self.inner.config.artifacts.join("tmp").join(id)
    }

    fn blob_path(&self, sha256: &str) -> PathBuf {
        self.inner.config.artifacts.join("blobs").join(sha256)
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
    /// answers its model and `false`. A sha256 revoked before is refused, even when its row is
    /// gone.
    async fn add(
        &self,
        stored: Stored,
        info: ModelInfo,
        actor: &Actor,
    ) -> Result<(Model, bool), ModelsError> {
        if let Some(model) = self.get(&stored.sha256).await? {
            let _ = tokio::fs::remove_file(&stored.temp).await;
            return Ok((model, false));
        }
        let metadata = {
            let temp = stored.temp.clone();
            let format = stored.format;
            tokio::task::spawn_blocking(move || read_metadata(format, &temp))
                .await
                .map_err(|_| ModelsError::Storage)?
        };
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

        let _blobs = self.inner.blobs.lock().await;
        if let Some(existing) = self.get(&stored.sha256).await? {
            let _ = tokio::fs::remove_file(&stored.temp).await;
            return Ok((existing, false));
        }
        let blob = self.blob_path(&stored.sha256);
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
        let row = model.clone();
        let inserted = self
            .inner
            .store
            .write(Durability::Normal, move |tx| {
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
            Inserted::Created => Ok((model, true)),
            Inserted::Revoked { revoked_at_ms } => {
                if placed && let Err(error) = tokio::fs::remove_file(&blob).await {
                    tracing::warn!(%error, "a refused model blob stays until the next start");
                }
                Err(ModelsError::ModelRevoked { revoked_at_ms })
            }
            Inserted::Existing => {
                let existing = self.get(&model.sha256).await?.ok_or(ModelsError::Storage)?;
                Ok((existing, false))
            }
        }
    }
}

enum Inserted {
    Created,
    Revoked { revoked_at_ms: i64 },
    Existing,
}

#[cfg(test)]
mod tests;
