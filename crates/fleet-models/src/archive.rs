//! Archive and delete.

use std::collections::BTreeSet;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use simi_http::Actor;
use simi_store::Durability;
use simi_store::rusqlite::params;
use utoipa::ToSchema;

use crate::approval::{Action, Approval, ModelOpenJob, Step, transition};
use crate::compat::{Holding, STALE_AFTER, holding, observed_age};
use crate::error::ModelsError;
use crate::seams::Point;
use crate::settings::{Located, StoreState};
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
    /// Removes a deleted model's blob and its pending name. The pending name stays, and the
    /// answer is `true`, when the store is unavailable or the remove did not happen: the blob
    /// is swept when the store is used again.
    async fn remove_deleted_blob(
        &self,
        sha256: &str,
        located: &Located,
        state: StoreState,
    ) -> bool {
        if state != StoreState::Available {
            return true;
        }
        let removed = match tokio::fs::remove_file(self.blob_path_in(&located.root, sha256)).await {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.still_available(located).await
            }
            Err(error) => {
                tracing::warn!(%error, "a deleted model's blob stays until the store is swept");
                false
            }
        };
        if !removed {
            return true;
        }
        let sha = sha256.to_owned();
        let cleaned = self
            .inner
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute("DELETE FROM model_blob_pending WHERE sha256 = ?1", [&sha])?;
                Ok::<_, ModelsError>(())
            })
            .await;
        if cleaned.is_err() {
            tracing::warn!(
                sha256,
                "a removed blob's pending name stays until the next sweep"
            );
        }
        false
    }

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
            let set = match holding(&vehicle.observed, sha256) {
                Holding::NoCompanion => &mut unpaired,
                Holding::Unknown => &mut unobserved,
                Holding::Held(_) => &mut in_use,
                Holding::NotHeld if observed_age(&vehicle.observed) > Some(STALE_AFTER) => {
                    &mut stale
                }
                Holding::NotHeld => continue,
            };
            set.insert(vehicle.sysid);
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

        let _store_use = self.store_user().await?;
        let location = self.location();
        let located = Located {
            root: location.path,
            generation: location.generation,
        };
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
                tx.execute(
                    "INSERT INTO model_blob_pending (sha256, reason, recorded_at) \
                     VALUES (?1, 'delete', ?2) \
                     ON CONFLICT (sha256) DO UPDATE SET reason = 'delete'",
                    params![sha, now_ms()],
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
        self.point(Point::DeleteCommitted {
            sha256: sha256.to_owned(),
        })
        .await;
        let files_deferred = self
            .remove_deleted_blob(sha256, &located, location.state)
            .await;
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
