//! Archive and delete.

use std::collections::BTreeSet;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use simi_http::Actor;
use simi_store::Durability;
use simi_store::rusqlite::params;
use utoipa::ToSchema;

use crate::approval::{Action, Approval, ModelOpenJob, Step, transition};
use crate::compat::{STALE_AFTER, holding_slot};
use crate::error::ModelsError;
use crate::ports::Observed;
use crate::{FleetModels, Model, actor_name, now_ms, read_model};

/// Per vehicle and overall budget of the fan-out a delete makes.
pub(crate) const ASK_EACH: Duration = Duration::from_secs(2);
pub(crate) const ASK_ALL: Duration = Duration::from_secs(5);
const MAX_SYSID: u8 = 250;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ModelArchiveResult {
    pub model: Model,
    pub changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelDeleted {
    pub sha256: String,
    /// The blob could not be removed now. The next start removes it.
    pub files_deferred: bool,
    /// Vehicles whose last report, older than 60 s, shows no slot with the model.
    pub stale_sysids: Vec<u8>,
    /// Registered vehicles with no paired companion.
    pub unpaired_sysids: Vec<u8>,
    /// Paired vehicles never observed that the admin named.
    pub acknowledged_sysids: Vec<u8>,
}

/// Sysids an admin named as unobserved, parsed from `acknowledge_unobserved`.
pub(crate) fn parse_acknowledgement(text: Option<&str>) -> Result<BTreeSet<u8>, ModelsError> {
    let mut sysids = BTreeSet::new();
    let Some(text) = text.filter(|text| !text.is_empty()) else {
        return Ok(sysids);
    };
    for part in text.split(',') {
        let sysid: u8 = part
            .trim()
            .parse()
            .map_err(|_| ModelsError::InvalidAcknowledgement)?;
        if !(1..=MAX_SYSID).contains(&sysid) || !sysids.insert(sysid) {
            return Err(ModelsError::InvalidAcknowledgement);
        }
    }
    Ok(sysids)
}

/// What a delete tells the audit row beyond its response.
pub(crate) struct DeleteAudit {
    pub approval_state: &'static str,
    pub evidence_count: i64,
}

impl FleetModels {
    pub(crate) async fn archive(
        &self,
        sha256: &str,
        actor: &Actor,
    ) -> Result<ModelArchiveResult, ModelsError> {
        let by = actor_name(actor);
        let at_ms = now_ms();
        let sha = sha256.to_owned();
        self.inner
            .store
            .write(Durability::Critical, move |tx| {
                let (_, lifecycle) = read_model(tx, &sha)?.ok_or(ModelsError::UnknownModel)?;
                let changed = match transition(&lifecycle, Action::Archive) {
                    Step::Refuse(error) => return Err(error),
                    Step::Unchanged => false,
                    Step::Proceed => {
                        tx.execute(
                            "UPDATE models SET archived_by = ?2, archived_at = ?3 \
                             WHERE sha256 = ?1 AND archived_at IS NULL",
                            params![sha, by, at_ms],
                        )?;
                        true
                    }
                };
                let (model, _) = read_model(tx, &sha)?.ok_or(ModelsError::Storage)?;
                Ok::<_, ModelsError>(ModelArchiveResult { model, changed })
            })
            .await
    }

    /// The delete steps of the design, in order: the row, the open jobs, a fresh fan-out, the
    /// vehicle classification, the row delete under the blob lock, the file remove.
    pub(crate) async fn delete(
        &self,
        sha256: &str,
        acknowledged: BTreeSet<u8>,
    ) -> Result<(ModelDeleted, DeleteAudit), ModelsError> {
        let (_, lifecycle) = self
            .model_lifecycle(sha256)
            .await?
            .ok_or(ModelsError::UnknownModel)?;
        if let Step::Refuse(error) = transition(&lifecycle, Action::Delete) {
            return Err(error);
        }

        let jobs = self
            .inner
            .ports
            .deployments
            .open_jobs(sha256.to_owned())
            .await
            .map_err(|_| ModelsError::ModelUseUnavailable)?;
        if !jobs.is_empty() {
            return Err(ModelsError::ModelInDeployment {
                jobs: jobs
                    .into_iter()
                    .map(|job| ModelOpenJob {
                        job_id: job.job_id,
                        rollout_id: job.rollout_id,
                        sysid: job.sysid,
                    })
                    .collect(),
            });
        }

        let vehicles = self
            .inner
            .ports
            .facts
            .refresh(ASK_EACH, ASK_ALL)
            .await
            .map_err(|_| ModelsError::ModelUseUnavailable)?;
        let mut in_use = BTreeSet::new();
        let mut unobserved = BTreeSet::new();
        let mut stale = BTreeSet::new();
        let mut unpaired = BTreeSet::new();
        for (vehicle, _) in &vehicles {
            match &vehicle.observed {
                Observed::NoCompanion => {
                    unpaired.insert(vehicle.sysid);
                }
                Observed::Never | Observed::AgentTooOld { .. } | Observed::Unreadable { .. } => {
                    unobserved.insert(vehicle.sysid);
                }
                Observed::Seen { report, age, .. } => {
                    if holding_slot(report, sha256).is_some() {
                        in_use.insert(vehicle.sysid);
                    } else if *age > STALE_AFTER {
                        stale.insert(vehicle.sysid);
                    }
                }
            }
        }
        if !in_use.is_empty() {
            return Err(ModelsError::ModelInUse {
                sysids: in_use.into_iter().collect(),
            });
        }
        if unobserved != acknowledged {
            return Err(ModelsError::ModelUseUnknown {
                sysids: unobserved.into_iter().collect(),
            });
        }

        let _blobs = self.inner.blobs.lock().await;
        let sha = sha256.to_owned();
        let audit = self
            .inner
            .store
            .write(Durability::Critical, move |tx| {
                let (_, lifecycle) = read_model(tx, &sha)?.ok_or(ModelsError::UnknownModel)?;
                if let Step::Refuse(error) = transition(&lifecycle, Action::Delete) {
                    return Err(error);
                }
                let evidence_count: i64 = tx.query_row(
                    "SELECT count(*) FROM model_evidence WHERE model_sha256 = ?1",
                    [&sha],
                    |row| row.get(0),
                )?;
                tx.execute(
                    "DELETE FROM models WHERE sha256 = ?1 AND archived_at IS NOT NULL",
                    [&sha],
                )?;
                Ok::<_, ModelsError>(DeleteAudit {
                    approval_state: match lifecycle.approval {
                        Approval::Pending => "pending",
                        Approval::Approved(_) => "approved",
                        Approval::Revoked { .. } => "revoked",
                    },
                    evidence_count,
                })
            })
            .await?;
        let files_deferred = match tokio::fs::remove_file(self.blob_path(sha256)).await {
            Ok(()) => false,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => {
                tracing::warn!(%error, "a deleted model's blob stays until the next start");
                true
            }
        };
        Ok((
            ModelDeleted {
                sha256: sha256.to_owned(),
                files_deferred,
                stale_sysids: stale.into_iter().collect(),
                unpaired_sysids: unpaired.into_iter().collect(),
                acknowledged_sysids: acknowledged.into_iter().collect(),
            },
            audit,
        ))
    }
}
