//! Detection work profiles (spec DEP-07) and the profile each vehicle runs (DEP-09).
//!
//! A profile's body is typed here and checked against the agent's own rules (`simi_wire::ai`), so
//! a stored body is one the vehicle accepts. Editing the body adds an immutable revision; a vehicle
//! is assigned a profile, never a revision, and always gets the latest one. The assignment is the
//! vehicle's desired `ai.task_profile`, which every config push composes (`desired.rs`).
//!
//! Applying a profile pushes the vehicle's config only when every changed path is under `ai.`,
//! through appendix B `AiProfileApply`, so it works while the vehicle is armed. The vehicle
//! confirms it by reporting the revision it runs, within [`PROFILE_APPLY_WINDOW`] of the push
//! (plan appendix C-3).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use ops_api::{ConfigPath, GuardDecision, GuardScope, GuardSite, Sysid, SysidSet};
use serde::{Deserialize, Serialize};
use serde_json::json;
use simi_http::{Actor, BoxFuture};
use simi_store::rusqlite::{self, Connection, OptionalExtension, params};
use simi_store::{Durability, Store, StoreError};
use simi_wire::ai::{
    ARMED_APPLY_EXCEPTION_PREFIX, AiCapability, CapabilityReport, REVISION_MIN, TaskProfileBody,
    TaskProfileError,
};
use simi_wire::config_digest;
use utoipa::ToSchema;

use crate::approval::actor_name;
use crate::error::{ConfigPushError, WorkProfileError};
use crate::profiles::WorkProfileId;
use crate::push::{AiSource, ConfigState, VehicleConfigs, now_ms, refusal};

/// The only workload a profile drives.
pub const DEFAULT_WORKLOAD: &str = "camera.detection";
/// How long a vehicle has to report the revision it was sent (plan appendix C-3).
pub const PROFILE_APPLY_WINDOW: Duration = Duration::from_secs(60);
const CAPABILITIES_PATH: &str = "/api/v1/capabilities";
const MAX_NAME_CHARS: usize = 100;
const MAX_TEXT_CHARS: usize = 2000;

/// What a detection profile tells the vehicle's AI runtime.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkProfileBody {
    /// 1 to 1000 class names, each 1 to 128 characters. `null` detects every class the model knows.
    pub classes: Option<Vec<String>>,
    #[schema(minimum = 0.0, maximum = 1.0)]
    pub score_threshold: f64,
    #[schema(minimum = 1, maximum = 300)]
    pub top_k: u32,
    #[schema(minimum = 0.0, maximum = 1.0)]
    pub nms_iou: f64,
    #[schema(minimum = 0.2, maximum = 30.0)]
    pub max_hz: f64,
    /// One box in frame coordinates (0 to 1). Not together with `regions`.
    pub roi: Option<RoiBox>,
    /// Up to 8 polygons in frame coordinates. A detection counts when its centre is inside some
    /// include (the whole frame when there is none) and outside every exclude.
    #[serde(default)]
    pub regions: Vec<RoiRegion>,
    pub outputs: WorkProfileOutputs,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RoiBox {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RoiRegion {
    pub mode: RegionMode,
    /// 3 to 32 `[x, y]` points.
    #[schema(value_type = Vec<Vec<f64>>)]
    pub points: Vec<[f64; 2]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RegionMode {
    Include,
    Exclude,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkProfileOutputs {
    /// Draw boxes on the vehicle's video.
    pub overlay: bool,
    /// Record detections onboard.
    pub record: bool,
    /// Must be false: the vehicle has no tracker yet.
    pub tracking: bool,
}

impl WorkProfileBody {
    /// The body as the agent reads it, or the first rule it breaks.
    fn wire(&self) -> Result<TaskProfileBody, WorkProfileError> {
        let value = serde_json::to_value(self).expect("a body serializes");
        TaskProfileBody::parse(value).map_err(|error| WorkProfileError::InvalidWorkProfile {
            field: body_field(&error),
        })
    }
}

fn body_field(error: &TaskProfileError) -> &'static str {
    match error {
        TaskProfileError::Classes => "body.classes",
        TaskProfileError::ScoreThreshold => "body.score_threshold",
        TaskProfileError::TopK => "body.top_k",
        TaskProfileError::NmsIou => "body.nms_iou",
        TaskProfileError::MaxHz => "body.max_hz",
        TaskProfileError::Roi => "body.roi",
        TaskProfileError::Tracking => "body.outputs.tracking",
        TaskProfileError::RoiAndRegions
        | TaskProfileError::TooManyRegions
        | TaskProfileError::RegionPoints
        | TaskProfileError::RegionCoordinate => "body.regions",
        TaskProfileError::Shape(_) | TaskProfileError::ProfileId | TaskProfileError::Revision => {
            "body"
        }
    }
}

/// A new profile, or the fields of an edit.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkProfileDraft {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// The model whose labels `classes` must come from. `null` checks no labels.
    #[serde(default)]
    pub model_sha256: Option<String>,
    pub body: WorkProfileBody,
    /// Why this revision. Kept with it.
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkProfileUpdate {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub model_sha256: Option<String>,
    pub body: WorkProfileBody,
    #[serde(default)]
    pub note: String,
    /// The revision the editor opened. Another latest one is 409 `revision_conflict`.
    pub expected_revision: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct WorkProfile {
    pub id: WorkProfileId,
    pub name: String,
    pub description: String,
    pub model_sha256: Option<String>,
    /// The latest revision, the one assigned vehicles get.
    pub revision: u32,
    pub body: WorkProfileBody,
    pub created_at: i64,
    pub updated_at: i64,
    /// The vehicles assigned this profile.
    pub assigned: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct WorkProfileRevision {
    pub revision: u32,
    pub body: WorkProfileBody,
    pub note: String,
    pub created_by: String,
    pub created_at: i64,
}

/// The profile revision one apply job sends, or `None` to clear the vehicle's profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetRevision {
    pub id: WorkProfileId,
    pub revision: u32,
}

/// What `PUT /vehicles/{sysid}/work-profile` asks for.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AssignRequest {
    /// `null` clears the vehicle's profile.
    pub profile_id: Option<WorkProfileId>,
    /// The latest revision of `profile_id`, as the caller saw it. Required with `profile_id`.
    #[serde(default)]
    pub revision: Option<u32>,
}

/// The profile a vehicle is assigned.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct Assignment {
    pub sysid: u8,
    /// `None` once the profile was cleared.
    pub profile: Option<AssignedProfile>,
    pub assigned_by: String,
    pub assigned_at: i64,
    /// The rollout of the last job that applied this assignment.
    #[serde(skip)]
    pub rollout_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct AssignedProfile {
    pub id: WorkProfileId,
    pub name: String,
    /// The latest revision.
    pub revision: u32,
}

impl Assignment {
    /// What an apply job of this assignment sends.
    pub fn target(&self) -> Option<TargetRevision> {
        self.profile.as_ref().map(|profile| TargetRevision {
            id: profile.id.clone(),
            revision: profile.revision,
        })
    }
}

/// What the vehicle's capability report says its detection workload runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RunningProfile {
    Running {
        /// Older agents leave it out.
        profile_id: Option<String>,
        revision: u32,
    },
    /// The workload runs no profile, or does not run.
    NoProfile,
    /// The agent did not answer, or its report says nothing readable about the workload.
    Unknown,
}

impl RunningProfile {
    fn of(report: &CapabilityReport) -> RunningProfile {
        let Some(ai) = report.ai.as_ref().filter(|ai| ai.understood()) else {
            return RunningProfile::Unknown;
        };
        let Some(workload) = ai.workloads.get(DEFAULT_WORKLOAD) else {
            return RunningProfile::Unknown;
        };
        match workload
            .runtime
            .as_ref()
            .and_then(|runtime| Some((runtime.profile_revision?, &runtime.profile_id)))
        {
            // The drone's word for no profile (dxsky_ai/runtime.py): revision 0 and no id.
            Some((revision, None)) if revision < REVISION_MIN => RunningProfile::NoProfile,
            Some((revision, profile_id)) => RunningProfile::Running {
                profile_id: profile_id.clone(),
                revision,
            },
            None => RunningProfile::NoProfile,
        }
    }
}

/// Where an apply job stands after `elapsed` since it started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyVerdict {
    Applied,
    Waiting,
    /// [`PROFILE_APPLY_WINDOW`] passed without the vehicle reporting the target.
    NotApplied,
}

/// Judges an apply job by what the vehicle reports. Only a report of the target revision counts,
/// and of the target profile when the agent names one; an unknown report never does.
pub fn judge(
    target: Option<&TargetRevision>,
    running: &RunningProfile,
    elapsed: Duration,
) -> ApplyVerdict {
    let applied = match (target, running) {
        (
            Some(target),
            RunningProfile::Running {
                profile_id,
                revision,
            },
        ) => {
            *revision == target.revision
                && profile_id
                    .as_deref()
                    .is_none_or(|id| id == target.id.as_str())
        }
        (None, RunningProfile::NoProfile) => true,
        _ => false,
    };
    if applied {
        ApplyVerdict::Applied
    } else if elapsed >= PROFILE_APPLY_WINDOW {
        ApplyVerdict::NotApplied
    } else {
        ApplyVerdict::Waiting
    }
}

/// What an apply did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    /// A config push started.
    Pushed { config_job: String },
    /// The vehicle's document already holds the profile.
    AlreadyApplied,
    /// A push of this document is under way.
    InFlight,
}

/// Why an apply sent nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyRefusal {
    /// The vehicle's assignment is no longer the one the job was made for.
    AssignmentChanged,
    DeviceNotPaired,
    AgentUnreachable,
    /// The agent does not take this capability, or has not said it does.
    AgentTooOld {
        capability: AiCapability,
    },
    /// Paths outside `ai.` are waiting to be pushed. They go through a config push first.
    ConfigPending {
        paths: Vec<String>,
    },
    PushInFlight,
    /// The vehicle's config cannot be pushed now; `code` is the config push's reason.
    ConfigRejected {
        code: String,
    },
    VehicleArmed {
        reason: &'static str,
    },
}

impl ApplyRefusal {
    pub fn code(&self) -> &'static str {
        match self {
            ApplyRefusal::AssignmentChanged => "assignment_changed",
            ApplyRefusal::DeviceNotPaired => "device_not_paired",
            ApplyRefusal::AgentUnreachable => "agent_unreachable",
            ApplyRefusal::AgentTooOld { .. } => "agent_too_old",
            ApplyRefusal::ConfigPending { .. } => "config_pending",
            ApplyRefusal::PushInFlight => "push_in_flight",
            ApplyRefusal::ConfigRejected { .. } => "config_rejected",
            ApplyRefusal::VehicleArmed { .. } => "vehicle_armed",
        }
    }

    pub fn detail(&self) -> String {
        match self {
            ApplyRefusal::AgentTooOld { capability } => format!("missing {capability}"),
            ApplyRefusal::ConfigPending { paths } => paths.join(", "),
            ApplyRefusal::ConfigRejected { code } => code.clone(),
            ApplyRefusal::VehicleArmed { reason } => (*reason).to_owned(),
            _ => String::new(),
        }
    }
}

/// Whether the vehicle's agent takes task profiles, and regions in them. `None` is unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct AiSupport {
    pub profiles: Option<bool>,
    pub regions: Option<bool>,
}

/// Labels of registered models, by sha256. The assembly answers from `fleet-models`.
pub trait ModelLabels: Send + Sync + 'static {
    /// `Ok(None)` when no model has this sha256.
    fn labels(
        &self,
        sha256: String,
    ) -> BoxFuture<'_, Result<Option<Vec<String>>, ModelsUnavailable>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelsUnavailable;

/// Work profiles and their assignments. Cheap to clone.
#[derive(Clone)]
pub struct WorkProfiles {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    configs: VehicleConfigs,
    labels: Arc<dyn ModelLabels>,
}

impl WorkProfiles {
    /// `store` must have `MIGRATIONS` applied.
    pub fn new(
        store: Store,
        configs: VehicleConfigs,
        labels: Arc<dyn ModelLabels>,
    ) -> WorkProfiles {
        WorkProfiles {
            inner: Arc::new(Inner {
                store,
                configs,
                labels,
            }),
        }
    }

    pub fn routes(&self) -> simi_http::Routes {
        crate::routes::work_profile_routes(self.clone())
    }

    /// Every profile not deleted, by name.
    pub async fn list(&self) -> Result<Vec<WorkProfile>, WorkProfileError> {
        Ok(self.inner.store.read(read_profiles).await?)
    }

    pub async fn get(&self, id: &WorkProfileId) -> Result<WorkProfile, WorkProfileError> {
        self.list()
            .await?
            .into_iter()
            .find(|profile| profile.id == *id)
            .ok_or(WorkProfileError::WorkProfileNotFound)
    }

    pub async fn revisions(
        &self,
        id: &WorkProfileId,
    ) -> Result<Vec<WorkProfileRevision>, WorkProfileError> {
        self.get(id).await?;
        let id = id.clone();
        Ok(self
            .inner
            .store
            .read(move |conn| read_revisions(conn, &id))
            .await?)
    }

    pub async fn create(
        &self,
        actor: &Actor,
        draft: WorkProfileDraft,
    ) -> Result<WorkProfile, WorkProfileError> {
        self.check(
            &draft.name,
            &draft.description,
            &draft.note,
            draft.model_sha256.as_deref(),
            &draft.body,
        )
        .await?;
        let id = WorkProfileId::generate();
        let by = actor_name(actor);
        let created = id.clone();
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                let now = now_ms();
                tx.execute(
                    "INSERT INTO work_profiles (id, name, description, model_sha256, revision, \
                     created_at, updated_at) VALUES (?1, ?2, ?3, ?4, 1, ?5, ?5)",
                    params![
                        created.as_str(),
                        draft.name.trim(),
                        draft.description,
                        draft.model_sha256,
                        now
                    ],
                )?;
                insert_revision(tx, &created, 1, &draft.body, &draft.note, &by, now)?;
                Ok::<_, WorkProfileError>(())
            })
            .await?;
        self.get(&id).await
    }

    /// Saves the edit. A new revision only when the body changed.
    pub async fn update(
        &self,
        actor: &Actor,
        id: &WorkProfileId,
        update: WorkProfileUpdate,
    ) -> Result<WorkProfile, WorkProfileError> {
        let current = self.get(id).await?;
        if current.revision != update.expected_revision {
            return Err(WorkProfileError::RevisionConflict {
                expected: update.expected_revision,
                latest: current.revision,
            });
        }
        self.check(
            &update.name,
            &update.description,
            &update.note,
            update.model_sha256.as_deref(),
            &update.body,
        )
        .await?;
        let by = actor_name(actor);
        let edited = id.clone();
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                let latest =
                    latest_revision(tx, &edited)?.ok_or(WorkProfileError::WorkProfileNotFound)?;
                if latest.0 != update.expected_revision {
                    return Err(WorkProfileError::RevisionConflict {
                        expected: update.expected_revision,
                        latest: latest.0,
                    });
                }
                let now = now_ms();
                let revision = if latest.1 == update.body {
                    latest.0
                } else {
                    let next = latest.0 + 1;
                    insert_revision(tx, &edited, next, &update.body, &update.note, &by, now)?;
                    next
                };
                tx.execute(
                    "UPDATE work_profiles SET name = ?2, description = ?3, model_sha256 = ?4, \
                     revision = ?5, updated_at = ?6 WHERE id = ?1",
                    params![
                        edited.as_str(),
                        update.name.trim(),
                        update.description,
                        update.model_sha256,
                        revision,
                        now
                    ],
                )?;
                Ok(())
            })
            .await?;
        self.get(id).await
    }

    /// Deletes a profile no vehicle is assigned. Its revisions stay for the record.
    pub async fn delete(&self, id: &WorkProfileId) -> Result<(), WorkProfileError> {
        let id = id.clone();
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                let assigned = assigned_to(tx, &id)?;
                if !assigned.is_empty() {
                    return Err(WorkProfileError::WorkProfileAssigned { vehicles: assigned });
                }
                let deleted = tx.execute(
                    "UPDATE work_profiles SET deleted_at = ?2 WHERE id = ?1 AND deleted_at IS NULL",
                    params![id.as_str(), now_ms()],
                )?;
                if deleted == 0 {
                    return Err(WorkProfileError::WorkProfileNotFound);
                }
                Ok(())
            })
            .await
    }

    pub async fn assignment(&self, sysid: Sysid) -> Result<Option<Assignment>, WorkProfileError> {
        Ok(self
            .inner
            .store
            .read(move |conn| Ok::<_, StoreError>(read_assignment(conn, sysid)?))
            .await?)
    }

    /// Records the vehicle's new assignment. Returns the row as written, for [`Self::set_rollout`]
    /// and [`Self::restore`], and the assignment it replaces.
    pub async fn assign(
        &self,
        actor: &Actor,
        sysid: Sysid,
        request: AssignRequest,
    ) -> Result<(Assignment, Option<Assignment>), WorkProfileError> {
        if self.inner.configs.vehicle_name(sysid).await.is_none() {
            return Err(WorkProfileError::DeviceNotPaired);
        }
        let by = actor_name(actor);
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                if let Some(id) = &request.profile_id {
                    let (latest, _) =
                        latest_revision(tx, id)?.ok_or(WorkProfileError::WorkProfileNotFound)?;
                    if request.revision != Some(latest) {
                        return Err(WorkProfileError::ProfileRevisionStale { latest });
                    }
                }
                let previous = read_assignment(tx, sysid)?;
                tx.execute(
                    "INSERT INTO vehicle_work_profiles (sysid, profile_id, assigned_by, assigned_at) \
                     VALUES (?1, ?2, ?3, ?4) ON CONFLICT (sysid) DO UPDATE SET \
                     profile_id = excluded.profile_id, assigned_by = excluded.assigned_by, \
                     assigned_at = excluded.assigned_at, rollout_id = NULL",
                    params![
                        sysid.get(),
                        request.profile_id.as_ref().map(WorkProfileId::as_str),
                        by,
                        now_ms()
                    ],
                )?;
                let written = read_assignment(tx, sysid)?.ok_or(WorkProfileError::Internal)?;
                Ok((written, previous))
            })
            .await
    }

    /// Puts back the assignment [`Self::assign`] replaced, when its apply job could not start.
    /// Only while the row is still the one `written` names; a later assignment stays. A previous
    /// profile deleted since comes back as a cleared assignment.
    pub async fn restore(
        &self,
        sysid: Sysid,
        written: &Assignment,
        previous: Option<Assignment>,
    ) -> Result<(), WorkProfileError> {
        let written = written.clone();
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                if !still_written(tx, sysid, &written)? {
                    return Ok(());
                }
                let Some(previous) = previous else {
                    tx.execute(
                        "DELETE FROM vehicle_work_profiles WHERE sysid = ?1",
                        [sysid.get()],
                    )?;
                    return Ok(());
                };
                let mut profile = previous.profile.as_ref().map(|p| p.id.clone());
                if let Some(id) = &profile
                    && latest_revision(tx, id)?.is_none()
                {
                    profile = None;
                }
                tx.execute(
                    "UPDATE vehicle_work_profiles SET profile_id = ?2, assigned_by = ?3, \
                     assigned_at = ?4, rollout_id = ?5 WHERE sysid = ?1",
                    params![
                        sysid.get(),
                        profile.as_ref().map(WorkProfileId::as_str),
                        previous.assigned_by,
                        previous.assigned_at,
                        previous.rollout_id
                    ],
                )?;
                Ok::<_, WorkProfileError>(())
            })
            .await
    }

    /// Records the rollout applying the assignment `written`, while the row is still that one.
    pub async fn set_rollout(
        &self,
        sysid: Sysid,
        written: &Assignment,
        rollout_id: String,
    ) -> Result<(), WorkProfileError> {
        let written = written.clone();
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                if still_written(tx, sysid, &written)? {
                    tx.execute(
                        "UPDATE vehicle_work_profiles SET rollout_id = ?2 WHERE sysid = ?1",
                        params![sysid.get(), rollout_id],
                    )?;
                }
                Ok::<_, WorkProfileError>(())
            })
            .await
    }

    /// Records when an apply job's push started, so its window survives a GCS restart.
    pub async fn record_push(&self, job: String, at_ms: i64) -> Result<(), WorkProfileError> {
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "INSERT INTO work_profile_pushes (job_id, pushed_at) VALUES (?1, ?2) \
                     ON CONFLICT (job_id) DO UPDATE SET pushed_at = excluded.pushed_at",
                    params![job, at_ms],
                )?;
                Ok::<_, WorkProfileError>(())
            })
            .await
    }

    /// When the apply job `job` last started a push, in Unix milliseconds.
    pub async fn pushed_at(&self, job: String) -> Result<Option<i64>, WorkProfileError> {
        Ok(self
            .inner
            .store
            .read(move |conn| {
                Ok::<_, StoreError>(
                    conn.query_row(
                        "SELECT pushed_at FROM work_profile_pushes WHERE job_id = ?1",
                        [job],
                        |row| row.get(0),
                    )
                    .optional()?,
                )
            })
            .await?)
    }

    /// Pushes `target` to the vehicle as an `ai.`-only change, if it is still the vehicle's
    /// assignment. The document composes `target` itself, never a newer read of the assignment.
    pub async fn apply(
        &self,
        actor: &Actor,
        sysid: Sysid,
        target: Option<&TargetRevision>,
    ) -> Result<Applied, ApplyRefusal> {
        let assigned = self
            .assignment(sysid)
            .await
            .map_err(|_| ApplyRefusal::ConfigRejected {
                code: "internal_error".to_owned(),
            })?;
        if assigned.as_ref().and_then(Assignment::target).as_ref() != target {
            return Err(ApplyRefusal::AssignmentChanged);
        }
        if let Some(target) = target {
            let support = self.ai_support(sysid).await;
            if support.profiles != Some(true) {
                return Err(match support.profiles {
                    Some(_) => ApplyRefusal::AgentTooOld {
                        capability: AiCapability::AiTaskProfile,
                    },
                    None => ApplyRefusal::AgentUnreachable,
                });
            }
            let has_regions = self
                .revision_body(&target.id, target.revision)
                .await
                .is_some_and(|body| !body.regions.is_empty());
            if has_regions && support.regions != Some(true) {
                return Err(ApplyRefusal::AgentTooOld {
                    capability: AiCapability::AiTaskRegions,
                });
            }
        }
        let configs = &self.inner.configs;
        let candidate = configs
            .candidate(sysid, AiSource::Revision(target))
            .await
            .map_err(|error| match error {
                ConfigPushError::DeviceNotPaired => ApplyRefusal::DeviceNotPaired,
                ConfigPushError::AgentUnreachable | ConfigPushError::AgentInvalidResponse => {
                    ApplyRefusal::AgentUnreachable
                }
                other => ApplyRefusal::ConfigRejected {
                    code: simi_http::DomainError::code(&other).to_owned(),
                },
            })?;
        match &candidate.state {
            ConfigState::InSync => return Ok(Applied::AlreadyApplied),
            ConfigState::Pending => return Ok(Applied::InFlight),
            ConfigState::NeverPushed | ConfigState::Drifted => {}
            other => {
                return Err(ApplyRefusal::ConfigRejected {
                    code: simi_http::DomainError::code(&refusal(other)).to_owned(),
                });
            }
        }
        if configs.pushing(sysid) {
            return Err(ApplyRefusal::PushInFlight);
        }
        let outside: Vec<String> = candidate
            .changed
            .iter()
            .filter(|path| !path.starts_with(ARMED_APPLY_EXCEPTION_PREFIX))
            .cloned()
            .collect();
        if !outside.is_empty() {
            return Err(ApplyRefusal::ConfigPending { paths: outside });
        }
        let paths: Vec<ConfigPath> = candidate
            .changed
            .iter()
            .filter_map(|path| ConfigPath::new(path))
            .collect();
        let scope = GuardScope::Vehicles(SysidSet::one(sysid));
        if let GuardDecision::Blocked(blockers) =
            configs
                .guard()
                .check_changed_keys(GuardSite::AiProfileApply, &scope, &paths)
        {
            return Err(ApplyRefusal::VehicleArmed {
                reason: blockers
                    .first()
                    .map_or("armed_unknown", |b| b.reason.as_str()),
            });
        }
        let Some(token) = candidate.token else {
            return Err(ApplyRefusal::ConfigRejected {
                code: "internal_error".to_owned(),
            });
        };
        match configs
            .push_profile(actor, sysid, token, target, &candidate.changed)
            .await
        {
            Ok(job) => Ok(Applied::Pushed {
                config_job: job.job_id,
            }),
            Err(ConfigPushError::PushInFlight) => Err(ApplyRefusal::PushInFlight),
            Err(ConfigPushError::DeviceNotPaired) => Err(ApplyRefusal::DeviceNotPaired),
            Err(ConfigPushError::AgentUnreachable) => Err(ApplyRefusal::AgentUnreachable),
            Err(other) => Err(ApplyRefusal::ConfigRejected {
                code: simi_http::DomainError::code(&other).to_owned(),
            }),
        }
    }

    /// What the vehicle reports its detection workload runs, asked now.
    pub async fn running(&self, sysid: Sysid) -> RunningProfile {
        match self.capabilities(sysid).await {
            Some(report) => RunningProfile::of(&report),
            None => RunningProfile::Unknown,
        }
    }

    pub(crate) async fn ai_support(&self, sysid: Sysid) -> AiSupport {
        ai_support(&self.inner.configs, sysid).await
    }

    async fn capabilities(&self, sysid: Sysid) -> Option<CapabilityReport> {
        capabilities(&self.inner.configs, sysid).await
    }

    async fn revision_body(&self, id: &WorkProfileId, revision: u32) -> Option<WorkProfileBody> {
        let id = id.clone();
        self.inner
            .store
            .read(move |conn| Ok::<_, StoreError>(revision_body(conn, &id, revision)?))
            .await
            .ok()
            .flatten()
    }

    async fn check(
        &self,
        name: &str,
        description: &str,
        note: &str,
        model: Option<&str>,
        body: &WorkProfileBody,
    ) -> Result<(), WorkProfileError> {
        let invalid = |field| Err(WorkProfileError::InvalidWorkProfile { field });
        if !(1..=MAX_NAME_CHARS).contains(&name.trim().chars().count()) {
            return invalid("name");
        }
        if description.chars().count() > MAX_TEXT_CHARS {
            return invalid("description");
        }
        if note.chars().count() > MAX_TEXT_CHARS {
            return invalid("note");
        }
        body.wire()?;
        let Some(model) = model else {
            return Ok(());
        };
        let labels = self
            .inner
            .labels
            .labels(model.to_owned())
            .await
            .map_err(|ModelsUnavailable| WorkProfileError::Internal)?
            .ok_or_else(|| WorkProfileError::UnknownModel {
                model: model.to_owned(),
            })?;
        let unknown: Vec<String> = body
            .classes
            .iter()
            .flatten()
            .filter(|class| !labels.contains(class))
            .cloned()
            .collect();
        if unknown.is_empty() {
            Ok(())
        } else {
            Err(WorkProfileError::UnknownClasses {
                model: model.to_owned(),
                classes: unknown,
            })
        }
    }
}

/// The agent's capability report, `None` when it does not answer or the answer does not read.
pub(crate) async fn capabilities(
    configs: &VehicleConfigs,
    sysid: Sysid,
) -> Option<CapabilityReport> {
    let answer = configs
        .agent_get(sysid, CAPABILITIES_PATH.to_owned())
        .await
        .ok()?;
    if answer.status != 200 {
        return None;
    }
    serde_json::from_slice(&answer.body).ok()
}

pub(crate) async fn ai_support(configs: &VehicleConfigs, sysid: Sysid) -> AiSupport {
    match capabilities(configs, sysid).await {
        Some(report) => AiSupport {
            profiles: report.supports(AiCapability::AiTaskProfile),
            regions: report.supports(AiCapability::AiTaskRegions),
        },
        None => AiSupport::default(),
    }
}

/// The task profile the vehicle's config should carry: the latest revision of its assigned
/// profile, as the agent reads it.
pub(crate) async fn desired_task_profile(
    store: &Store,
    sysid: Sysid,
) -> Result<Option<config_digest::TaskProfile>, StoreError> {
    store
        .read(move |conn| {
            let Some(target) = read_assignment(conn, sysid)?.and_then(|a| a.target()) else {
                return Ok(None);
            };
            Ok(Some(task_profile_in(conn, &target)?))
        })
        .await
}

/// `target` as the agent reads it in `ai.task_profile`.
pub(crate) async fn task_profile(
    store: &Store,
    target: &TargetRevision,
) -> Result<config_digest::TaskProfile, StoreError> {
    let target = target.clone();
    store
        .read(move |conn| Ok(task_profile_in(conn, &target)?))
        .await
}

fn task_profile_in(
    conn: &Connection,
    target: &TargetRevision,
) -> rusqlite::Result<config_digest::TaskProfile> {
    let body =
        revision_body(conn, &target.id, target.revision)?.ok_or_else(|| bad_body(&target.id))?;
    let wire = body.wire().map_err(|_| bad_body(&target.id))?;
    let section = json!({
        "profile_id": target.id.as_str(),
        "revision": target.revision,
        "body": wire,
    });
    serde_json::from_value(section).map_err(|_| bad_body(&target.id))
}

fn bad_body(id: &WorkProfileId) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Text,
        format!("work profile {} has no body the agent takes", id.as_str()).into(),
    )
}

fn insert_revision(
    tx: &rusqlite::Transaction<'_>,
    id: &WorkProfileId,
    revision: u32,
    body: &WorkProfileBody,
    note: &str,
    by: &str,
    now: i64,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO work_profile_revisions (profile_id, revision, body_json, note, created_by, \
         created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            id.as_str(),
            revision,
            serde_json::to_string(body).expect("a body serializes"),
            note,
            by,
            now
        ],
    )?;
    Ok(())
}

fn parse_body(at: usize, text: &str) -> rusqlite::Result<WorkProfileBody> {
    serde_json::from_str(text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(at, rusqlite::types::Type::Text, error.into())
    })
}

fn parse_id(at: usize, text: &str) -> rusqlite::Result<WorkProfileId> {
    WorkProfileId::parse(text).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            at,
            rusqlite::types::Type::Text,
            "not a profile id".into(),
        )
    })
}

/// The latest revision of a profile not deleted, and its body.
fn latest_revision(
    conn: &Connection,
    id: &WorkProfileId,
) -> rusqlite::Result<Option<(u32, WorkProfileBody)>> {
    conn.query_row(
        "SELECT p.revision, r.body_json FROM work_profiles p JOIN work_profile_revisions r \
         ON r.profile_id = p.id AND r.revision = p.revision \
         WHERE p.id = ?1 AND p.deleted_at IS NULL",
        [id.as_str()],
        |row| Ok((row.get(0)?, parse_body(1, &row.get::<_, String>(1)?)?)),
    )
    .optional()
}

fn revision_body(
    conn: &Connection,
    id: &WorkProfileId,
    revision: u32,
) -> rusqlite::Result<Option<WorkProfileBody>> {
    conn.query_row(
        "SELECT body_json FROM work_profile_revisions WHERE profile_id = ?1 AND revision = ?2",
        params![id.as_str(), revision],
        |row| parse_body(0, &row.get::<_, String>(0)?),
    )
    .optional()
}

fn assigned_to(conn: &Connection, id: &WorkProfileId) -> rusqlite::Result<Vec<u8>> {
    let mut statement = conn
        .prepare("SELECT sysid FROM vehicle_work_profiles WHERE profile_id = ?1 ORDER BY sysid")?;
    let sysids = statement
        .query_map([id.as_str()], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<u8>>>()?;
    Ok(sysids)
}

fn read_profiles(conn: &Connection) -> Result<Vec<WorkProfile>, StoreError> {
    let mut assigned: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut statement = conn.prepare(
        "SELECT profile_id, sysid FROM vehicle_work_profiles WHERE profile_id IS NOT NULL \
         ORDER BY sysid",
    )?;
    for row in statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, u8>(1)?))
    })? {
        let (id, sysid) = row?;
        assigned.entry(id).or_default().push(sysid);
    }
    let mut statement = conn.prepare(
        "SELECT p.id, p.name, p.description, p.model_sha256, p.revision, r.body_json, \
         p.created_at, p.updated_at FROM work_profiles p JOIN work_profile_revisions r \
         ON r.profile_id = p.id AND r.revision = p.revision WHERE p.deleted_at IS NULL \
         ORDER BY p.name COLLATE NOCASE, p.id",
    )?;
    let profiles = statement
        .query_map([], |row| {
            let id: String = row.get(0)?;
            Ok(WorkProfile {
                assigned: assigned.get(&id).cloned().unwrap_or_default(),
                id: parse_id(0, &id)?,
                name: row.get(1)?,
                description: row.get(2)?,
                model_sha256: row.get(3)?,
                revision: row.get(4)?,
                body: parse_body(5, &row.get::<_, String>(5)?)?,
                created_at: row.get(6)?,
                updated_at: row.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(profiles)
}

fn read_revisions(
    conn: &Connection,
    id: &WorkProfileId,
) -> Result<Vec<WorkProfileRevision>, StoreError> {
    let mut statement = conn.prepare(
        "SELECT revision, body_json, note, created_by, created_at FROM work_profile_revisions \
         WHERE profile_id = ?1 ORDER BY revision DESC",
    )?;
    let revisions = statement
        .query_map([id.as_str()], |row| {
            Ok(WorkProfileRevision {
                revision: row.get(0)?,
                body: parse_body(1, &row.get::<_, String>(1)?)?,
                note: row.get(2)?,
                created_by: row.get(3)?,
                created_at: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(revisions)
}

/// Whether the vehicle's row is still the one `written` read: the same profile, the same
/// assignment time and author, and no rollout recorded since.
fn still_written(conn: &Connection, sysid: Sysid, written: &Assignment) -> rusqlite::Result<bool> {
    let profile_of = |a: &Assignment| a.profile.as_ref().map(|p| p.id.clone());
    Ok(read_assignment(conn, sysid)?.is_some_and(|current| {
        profile_of(&current) == profile_of(written)
            && current.assigned_by == written.assigned_by
            && current.assigned_at == written.assigned_at
            && current.rollout_id == written.rollout_id
    }))
}

fn read_assignment(conn: &Connection, sysid: Sysid) -> rusqlite::Result<Option<Assignment>> {
    conn.query_row(
        "SELECT a.profile_id, p.name, p.revision, a.assigned_by, a.assigned_at, a.rollout_id \
         FROM vehicle_work_profiles a LEFT JOIN work_profiles p ON p.id = a.profile_id \
         WHERE a.sysid = ?1",
        [sysid.get()],
        |row| {
            let profile = match row.get::<_, Option<String>>(0)? {
                Some(id) => Some(AssignedProfile {
                    id: parse_id(0, &id)?,
                    name: row.get(1)?,
                    revision: row.get(2)?,
                }),
                None => None,
            };
            Ok(Assignment {
                sysid: sysid.get(),
                profile,
                assigned_by: row.get(3)?,
                assigned_at: row.get(4)?,
                rollout_id: row.get(5)?,
            })
        },
    )
    .optional()
}
