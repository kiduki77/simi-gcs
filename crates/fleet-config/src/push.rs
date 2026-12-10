//! Config push to one vehicle (spec FLT-21, appendix B `ConfigPush`). A preview reads the agent's
//! report, composes the desired document, and shows what would change. A push sends exactly the
//! previewed document over the paired agent's signed channel and follows the agent's job.
//!
//! A job ends in one of three states the operator can act on. `Applied` only once the agent
//! reports the pushed digest as its own; `NotApplied` when the agent refused, failed, or never
//! received it; `Unknown` when the GCS cannot tell. Every job is in `gcs.db` before the request
//! leaves, so a GCS restart in the middle finds it and asks the agent again.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ops_api::{
    ArmedGuard, BlockReason, ConfigPath, GuardDecision, GuardScope, GuardSite, Sysid, SysidSet,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use simi_http::{Actor, BoxFuture, EventKind, record_audit};
use simi_secrets::Secret;
use simi_store::rusqlite::params;
use simi_store::{Durability, Store};
use simi_wire::config_digest::{ConfigDigest, DesiredConfig};
use tokio::sync::watch;
use utoipa::ToSchema;

use crate::Profiles;
use crate::approval::{self, ApprovalView, Binding};
use crate::desired::{
    self, AgentReport, CONTAINER_RESTART_UNITS, Change, ConfigWarning, LinkSettings, NoDesired,
    Owned, VEHICLE_RESTART_UNITS,
};
use crate::error::ConfigPushError;
use crate::job::{
    AgentJob, AgentStatus, ConfigJob, ConfigJobs, JobState, NotApplied, UnknownReason, agent_job,
    load_latest_jobs, state_json,
};
use crate::work_profile::TargetRevision;

const PUSH: EventKind = EventKind::setting("fleet.config.push");
const CONFIG_PATH: &str = "/api/v1/config";
const REQUESTS_PATH: &str = "/api/v1/config/requests";

/// The paired companion of a vehicle, as the registry and the agent client reach it. The
/// assembly answers from `fleet-registry` and `fleet-agent`.
pub trait Companions: Send + Sync + 'static {
    /// The device paired as `sysid` and the vehicle's registered name.
    fn companion(&self, sysid: Sysid) -> BoxFuture<'_, Option<Companion>>;
    /// Whether a vehicle is registered as `sysid`, paired or not.
    fn registered(&self, sysid: Sysid) -> bool;
    /// A signed `GET`, its response verified.
    fn get(&self, sysid: Sysid, path: String) -> BoxFuture<'_, Result<AgentAnswer, Unreachable>>;
    /// `POST /api/v1/config/jobs` with `job`, its secrets sealed to the device for this request.
    fn create_job(
        &self,
        sysid: Sysid,
        job: OutgoingJob,
    ) -> BoxFuture<'_, Result<AgentAnswer, SendFailure>>;
    /// The drone's digest of a stored secret, to compare with what it reports installed.
    fn secret_digest(&self, reference: &str, value: &Secret) -> String;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Companion {
    pub device_id: String,
    /// The device's signing and encryption keys and key epoch. An approval binds to them.
    pub keys: String,
    pub name: String,
}

impl Companion {
    /// Whether `other` is this device with the same keys.
    pub fn same_device(&self, other: &Companion) -> bool {
        self.device_id == other.device_id && self.keys == other.keys
    }
}

/// A verified agent response.
#[derive(Debug, Clone)]
pub struct AgentAnswer {
    pub status: u16,
    pub body: Vec<u8>,
}

/// The agent did not answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unreachable;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendFailure {
    /// The request never left: the connection or its pin failed, or the secrets could not be sealed.
    NotSent,
    /// The request may have reached the agent and no verified answer came back.
    Lost,
}

/// One push as the agent receives it.
pub struct OutgoingJob {
    /// The device the push was previewed for. `create_job` answers `NotSent` when the paired
    /// device is no longer this one, rather than seal the secrets to another.
    pub companion: Companion,
    pub request_id: String,
    pub document: Value,
    pub digest: ConfigDigest,
    /// Each secret the vehicle does not have yet: `(reference, value, version)`.
    pub secrets: Vec<(String, Secret, u64)>,
    pub dry_run: bool,
    pub restart: bool,
}

/// How long a push waits for the agent, and how often it asks.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub follow_for: Duration,
    pub poll_every: Duration,
    /// A request the agent has no record of this long after it was sent never arrived. Longer
    /// than the agent client's own timeout, so the request cannot still be on its way.
    pub received_within: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            follow_for: Duration::from_secs(180),
            poll_every: Duration::from_secs(1),
            received_within: Duration::from_secs(15),
        }
    }
}

/// Where a vehicle's config stands against what the GCS wants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ConfigState {
    InSync,
    /// Differs, and nothing was pushed to this vehicle since the GCS started keeping jobs.
    NeverPushed,
    /// This document is being pushed.
    Pending,
    /// Differs from what the GCS wants.
    Drifted,
    /// The vehicle refuses pushes until `sudo dxsky setup --enable-push` runs on it.
    PushDisabled,
    /// The vehicle has no document the GCS can read. It is set up on the vehicle first.
    LocalSetupRequired {
        document_error: Option<String>,
    },
    /// The GCS hashes the vehicle's document to another digest than the vehicle does. The wire
    /// contract is broken; nothing is pushed.
    DigestMismatch {
        reported: String,
        computed: String,
    },
    NoDesired(NoDesired),
    /// The document names secrets this GCS does not hold.
    SecretMissing {
        references: Vec<String>,
    },
}

/// One secret the desired document names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct SecretSync {
    pub reference: String,
    /// The version this GCS holds, `None` when it holds none.
    pub desired_version: Option<u32>,
    pub installed_version: Option<u64>,
    pub in_sync: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct DocumentView {
    pub digest: String,
    #[schema(value_type = Object)]
    pub document: Value,
}

/// Whether appendix B lets this push run now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct GuardView {
    pub allowed: bool,
    /// Why not, when not.
    pub reason: Option<GuardReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum GuardReason {
    Armed,
    ArmedUnknown,
    Stale,
    LinkLost,
}

impl From<BlockReason> for GuardReason {
    fn from(reason: BlockReason) -> Self {
        match reason {
            BlockReason::Armed => GuardReason::Armed,
            BlockReason::ArmedUnknown => GuardReason::ArmedUnknown,
            BlockReason::Stale => GuardReason::Stale,
            BlockReason::LinkLost => GuardReason::LinkLost,
        }
    }
}

/// What a push would do, read from the agent now.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ConfigPreview {
    pub sysid: u8,
    #[serde(flatten)]
    pub state: ConfigState,
    pub actual: Option<DocumentView>,
    pub desired: Option<DocumentView>,
    pub changes: Vec<Change>,
    pub secrets: Vec<SecretSync>,
    pub warnings: Vec<ConfigWarning>,
    /// Only paths the vehicle applies at once, armed or not, change.
    pub live_only: bool,
    /// The companion services the push restarts.
    pub restart_units: Vec<String>,
    pub guard: GuardView,
    pub approval: ApprovalView,
    /// Send it back with the push or the approval. It changes when the document, the device, or a
    /// secret version does.
    pub token: Option<String>,
    pub last_job: Option<ConfigJob>,
}

/// What the GCS last knew of a vehicle's config, without asking the agent.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ConfigStatus {
    pub sysid: u8,
    pub last_job: Option<ConfigJob>,
    /// The last approval, whatever document it was for.
    pub approved_by: Option<String>,
    pub approved_at: Option<i64>,
}

/// What a preview composes beyond what the GCS owns. Absent is the same as empty.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigPreviewRequest {
    /// Link fields to change, as the connection wizard proposed them.
    #[serde(default)]
    pub link: Option<LinkSettings>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PushRequest {
    /// The token of the preview being confirmed.
    pub token: String,
    #[serde(default)]
    pub dry_run: bool,
    /// The `link` of the preview being confirmed.
    #[serde(default)]
    pub link: Option<LinkSettings>,
    /// Required `true` when the preview warns `link_change_may_disconnect`: the caller has seen
    /// that a wrong link cuts the GCS off and only an on-site fix undoes it.
    #[serde(default)]
    pub confirm_link_change: bool,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ApproveRequest {
    pub token: String,
    /// The `link` of the preview being approved.
    #[serde(default)]
    pub link: Option<LinkSettings>,
}

/// Vehicle config previews, approvals, and pushes. Cheap to clone.
#[derive(Clone)]
pub struct VehicleConfigs {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    profiles: Profiles,
    companions: Arc<dyn Companions>,
    guard: ArmedGuard,
    timing: Timing,
    jobs: watch::Sender<ConfigJobs>,
    /// Vehicles with a push in flight. One at a time per vehicle.
    busy: Mutex<Claims>,
}

/// Each vehicle with a push in flight, and the claim that holds it.
#[derive(Default)]
struct Claims {
    held: HashMap<u8, u64>,
    next: u64,
}

/// Where a document takes the vehicle's `ai.task_profile` from.
#[derive(Debug, Clone, Copy)]
pub(crate) enum AiSource<'a> {
    /// The vehicle's assignment as it reads now.
    Assigned,
    /// One apply job's revision, `None` to clear.
    Revision(Option<&'a TargetRevision>),
}

/// Who a push is for. An apply job's push composes its own revision and changes exactly the
/// paths the apply checked against appendix B `AiProfileApply`; anything else is refused.
#[derive(Debug, Clone, Copy)]
enum Plan<'a> {
    Operator,
    Profile {
        target: Option<&'a TargetRevision>,
        changed: &'a [String],
    },
}

/// Everything a preview found, before it is shown to a caller.
struct Inspection {
    report: AgentReport,
    actual: Option<(DesiredConfig, ConfigDigest)>,
    composed: Option<desired::Composed>,
    state: ConfigState,
    changes: Vec<Change>,
    secrets: Vec<SecretSync>,
    /// Secrets the GCS composed into the document that the vehicle lacks, with the path of the
    /// field naming each.
    deliver: Vec<(&'static str, String, Secret, u32)>,
    companion: Companion,
    token: Option<String>,
}

impl Inspection {
    fn changed_paths(&self) -> Vec<String> {
        let mut paths: Vec<String> = self.changes.iter().map(|c| c.path.clone()).collect();
        for (path, ..) in &self.deliver {
            if !paths.iter().any(|known| known == path) {
                paths.push((*path).to_owned());
            }
        }
        paths.sort();
        paths
    }
}

impl VehicleConfigs {
    /// `store` must have `MIGRATIONS` applied. Jobs a previous run left unfinished are asked
    /// about again in the background.
    pub async fn open(
        store: Store,
        profiles: Profiles,
        companions: Arc<dyn Companions>,
        guard: ArmedGuard,
        timing: Timing,
    ) -> Result<VehicleConfigs, ConfigPushError> {
        let latest = load_latest_jobs(&store).await?;
        let unfinished: Vec<ConfigJob> = latest
            .values()
            .filter(|job| !job.state.finished())
            .cloned()
            .collect();
        let configs = VehicleConfigs {
            inner: Arc::new(Inner {
                store,
                profiles,
                companions,
                guard,
                timing,
                jobs: watch::Sender::new(latest),
                busy: Mutex::new(Claims::default()),
            }),
        };
        for job in unfinished {
            let Some(sysid) = Sysid::new(job.sysid) else {
                continue;
            };
            if let Ok(busy) = configs.claim(sysid) {
                let follower = configs.clone();
                tokio::spawn(async move {
                    let _busy = busy;
                    follower.reconcile(job, sysid).await;
                });
            }
        }
        Ok(configs)
    }

    pub fn routes(&self) -> simi_http::Routes {
        crate::routes::config_routes(self.clone())
    }

    /// The latest job of each vehicle, now and after each change.
    pub fn subscribe_jobs(&self) -> watch::Receiver<ConfigJobs> {
        self.inner.jobs.subscribe()
    }

    /// Refused with `unknown_vehicle` for a sysid no vehicle is registered as, so the answer
    /// never makes up a vehicle the caller named.
    pub async fn status(&self, sysid: Sysid) -> Result<ConfigStatus, ConfigPushError> {
        if !self.registered(sysid) {
            return Err(ConfigPushError::UnknownVehicle);
        }
        let approval = approval::load(&self.inner.store, sysid.get()).await?;
        Ok(ConfigStatus {
            sysid: sysid.get(),
            last_job: self.last_job(sysid),
            approved_by: approval.as_ref().map(|a| a.by.clone()),
            approved_at: approval.map(|a| a.at),
        })
    }

    pub(crate) fn registered(&self, sysid: Sysid) -> bool {
        self.inner.companions.registered(sysid)
    }

    fn last_job(&self, sysid: Sysid) -> Option<ConfigJob> {
        self.inner.jobs.borrow().get(&sysid.get()).cloned()
    }

    pub async fn preview(
        &self,
        actor: &Actor,
        sysid: Sysid,
        request: ConfigPreviewRequest,
    ) -> Result<ConfigPreview, ConfigPushError> {
        let inspection = self
            .inspect(sysid, request.link, AiSource::Assigned)
            .await?;
        let saved = approval::load(&self.inner.store, sysid.get()).await?;
        let changed = inspection.changed_paths();
        let live_only = desired::live_only(&changed);
        let guard = match self.check_guard(sysid, &changed) {
            GuardDecision::Clear => GuardView {
                allowed: true,
                reason: None,
            },
            GuardDecision::Blocked(blockers) => GuardView {
                allowed: false,
                reason: blockers.first().map(|b| b.reason.into()),
            },
        };
        let restart_units = if changed.is_empty() || live_only {
            Vec::new()
        } else if inspection
            .report
            .runtime
            .as_ref()
            .is_some_and(|runtime| runtime.kind == "container")
        {
            CONTAINER_RESTART_UNITS.map(str::to_owned).to_vec()
        } else {
            VEHICLE_RESTART_UNITS.map(str::to_owned).to_vec()
        };
        Ok(ConfigPreview {
            sysid: sysid.get(),
            actual: inspection
                .actual
                .as_ref()
                .map(|(document, digest)| view(document, *digest)),
            desired: inspection
                .composed
                .as_ref()
                .map(|composed| view(&composed.document, composed.digest)),
            warnings: inspection
                .composed
                .as_ref()
                .map(|composed| composed.warnings.clone())
                .unwrap_or_default(),
            approval: ApprovalView::new(actor, inspection.token.as_deref(), saved.as_ref()),
            state: inspection.state,
            changes: inspection.changes,
            secrets: inspection.secrets,
            live_only,
            restart_units,
            guard,
            token: inspection.token,
            last_job: self.last_job(sysid),
        })
    }

    /// Approves the previewed document for operators' pushes.
    pub async fn approve(
        &self,
        actor: &Actor,
        sysid: Sysid,
        request: ApproveRequest,
    ) -> Result<ApprovalView, ConfigPushError> {
        let inspection = self
            .inspect(sysid, request.link, AiSource::Assigned)
            .await?;
        let (Some(token), Some(composed)) = (inspection.token, inspection.composed) else {
            return Err(refusal(&inspection.state));
        };
        if token != request.token {
            return Err(ConfigPushError::ApprovalStale);
        }
        let saved = approval::save(
            &self.inner.store,
            actor,
            sysid.get(),
            token.clone(),
            composed.digest,
            now_ms(),
        )
        .await?;
        Ok(ApprovalView::new(actor, Some(&token), Some(&saved)))
    }

    /// Starts pushing the previewed document. The answer is the saved job; its progress streams
    /// as `Fleet(ConfigJob)`.
    pub async fn push(
        &self,
        actor: &Actor,
        sysid: Sysid,
        request: PushRequest,
    ) -> Result<ConfigJob, ConfigPushError> {
        self.push_as(actor, sysid, request, Plan::Operator).await
    }

    /// Pushes an apply job's `target`. `token` and `changed` are what the apply's
    /// [`Self::candidate`] read; a push that would change other paths is `preview_stale`.
    pub(crate) async fn push_profile(
        &self,
        actor: &Actor,
        sysid: Sysid,
        token: String,
        target: Option<&TargetRevision>,
        changed: &[String],
    ) -> Result<ConfigJob, ConfigPushError> {
        let request = PushRequest {
            token,
            dry_run: false,
            link: None,
            confirm_link_change: false,
        };
        self.push_as(actor, sysid, request, Plan::Profile { target, changed })
            .await
    }

    async fn push_as(
        &self,
        actor: &Actor,
        sysid: Sysid,
        request: PushRequest,
        plan: Plan<'_>,
    ) -> Result<ConfigJob, ConfigPushError> {
        let busy = self.claim(sysid)?;
        let (job, outgoing) = self.start(actor, sysid, request, plan).await?;
        let pusher = self.clone();
        let started = job.clone();
        tokio::spawn(async move {
            let _busy = busy;
            pusher.run(started, sysid, outgoing).await;
        });
        Ok(job)
    }

    async fn start(
        &self,
        actor: &Actor,
        sysid: Sysid,
        request: PushRequest,
        plan: Plan<'_>,
    ) -> Result<(ConfigJob, OutgoingJob), ConfigPushError> {
        let ai = match plan {
            Plan::Operator => AiSource::Assigned,
            Plan::Profile { target, .. } => AiSource::Revision(target),
        };
        let inspection = self.inspect(sysid, request.link, ai).await?;
        if !matches!(
            inspection.state,
            ConfigState::NeverPushed | ConfigState::Pending | ConfigState::Drifted
        ) {
            return Err(refusal(&inspection.state));
        }
        let (Some(token), Some(composed)) = (&inspection.token, &inspection.composed) else {
            return Err(refusal(&inspection.state));
        };
        if *token != request.token {
            return Err(ConfigPushError::PreviewStale);
        }
        let changed = inspection.changed_paths();
        if let Plan::Profile {
            changed: checked, ..
        } = plan
            && changed != checked
        {
            return Err(ConfigPushError::PreviewStale);
        }
        if !request.confirm_link_change && !desired::link_paths(&changed).is_empty() {
            return Err(ConfigPushError::LinkChangeUnconfirmed);
        }
        if !approval::is_admin(actor) {
            let saved = approval::load(&self.inner.store, sysid.get()).await?;
            if saved.is_none_or(|saved| saved.token != *token) {
                return Err(ConfigPushError::ConfigApprovalRequired);
            }
        }
        // A dry run too: the flag can be lost on the way to the vehicle's root.
        if let GuardDecision::Blocked(blockers) = self.check_guard(sysid, &changed) {
            return Err(ConfigPushError::VehicleArmed {
                reason: blockers[0].reason.into(),
            });
        }
        let now = now_ms();
        let job = ConfigJob {
            job_id: random_hex(),
            sysid: sysid.get(),
            request_id: format!("simi-{}", random_hex()),
            digest: composed.digest.to_string(),
            from_digest: inspection.report.digest.clone(),
            dry_run: request.dry_run,
            restart: !desired::live_only(&changed),
            changed,
            by: approval::actor_name(actor),
            started_at: now,
            updated_at: now,
            state: JobState::Sending,
        };
        let outgoing = OutgoingJob {
            companion: inspection.companion.clone(),
            request_id: job.request_id.clone(),
            document: serde_json::to_value(&composed.document).expect("a config serializes"),
            digest: composed.digest,
            secrets: inspection
                .deliver
                .iter()
                .map(|(_, reference, value, version)| {
                    (reference.clone(), value.clone(), u64::from(*version))
                })
                .collect(),
            dry_run: job.dry_run,
            restart: job.restart,
        };
        self.insert_job(actor, &job).await?;
        Ok((job, outgoing))
    }

    /// Sends a saved job and follows it to an end state.
    async fn run(&self, job: ConfigJob, sysid: Sysid, outgoing: OutgoingJob) -> ConfigJob {
        if let GuardDecision::Blocked(blockers) = self.check_guard(sysid, &job.changed) {
            let guard = blockers[0].reason.into();
            return self
                .settle(
                    job,
                    JobState::NotApplied {
                        reason: NotApplied::VehicleArmed { guard },
                    },
                )
                .await;
        }
        let paired = self.inner.companions.companion(sysid).await;
        if paired.is_none_or(|paired| !paired.same_device(&outgoing.companion)) {
            return self
                .settle(
                    job,
                    JobState::NotApplied {
                        reason: NotApplied::NotSent,
                    },
                )
                .await;
        }
        let sent = tokio::time::Instant::now();
        let answer = self.inner.companions.create_job(sysid, outgoing).await;
        let deadline = sent + self.inner.timing.follow_for;
        let received_by = sent + self.inner.timing.received_within;
        match answer {
            Err(SendFailure::NotSent) => {
                self.settle(
                    job,
                    JobState::NotApplied {
                        reason: NotApplied::NotSent,
                    },
                )
                .await
            }
            Err(SendFailure::Lost) => self.follow(job, sysid, deadline, received_by).await,
            Ok(answer) => match agent_job(&answer) {
                AgentJob::Refused(code) => {
                    self.settle(
                        job,
                        JobState::NotApplied {
                            reason: NotApplied::Refused { code },
                        },
                    )
                    .await
                }
                AgentJob::Unreadable => self.follow(job, sysid, deadline, received_by).await,
                AgentJob::Status(status) => {
                    let job = self.step(job, &status).await;
                    if status.finished() {
                        return self.finish(job, sysid, &status, deadline).await;
                    }
                    self.follow(job, sysid, deadline, received_by).await
                }
            },
        }
    }

    /// Asks the agent about a job a previous run left unfinished. Its request went out before
    /// this run started, so it has arrived by now if it ever will.
    async fn reconcile(&self, job: ConfigJob, sysid: Sysid) -> ConfigJob {
        let now = tokio::time::Instant::now();
        self.follow(job, sysid, now + self.inner.timing.follow_for, now)
            .await
    }

    /// Polls the agent's record of the request until it ends or `deadline` passes. The agent
    /// records a request before it applies anything, so no record once `received_by` has passed
    /// means it never arrived, unless the agent has already said it took it. Either way the
    /// vehicle's digest is read first: the record can be gone and the document in place.
    async fn follow(
        &self,
        mut job: ConfigJob,
        sysid: Sysid,
        deadline: tokio::time::Instant,
        received_by: tokio::time::Instant,
    ) -> ConfigJob {
        let path = format!("{REQUESTS_PATH}/{}", job.request_id);
        let mut heard = job.state == JobState::Applying;
        loop {
            let reached = match self.inner.companions.get(sysid, path.clone()).await {
                Ok(answer) if answer.status == 404 => {
                    if (heard || tokio::time::Instant::now() >= received_by)
                        && let Ok(report) = self.report(sysid).await
                    {
                        let state = if report.digest == job.digest {
                            landed(&job, false)
                        } else if heard {
                            JobState::Unknown {
                                reason: UnknownReason::RecordLost,
                            }
                        } else {
                            JobState::NotApplied {
                                reason: NotApplied::NotReceived,
                            }
                        };
                        return self.settle(job, state).await;
                    }
                    true
                }
                Ok(answer) => {
                    if let AgentJob::Status(status) = agent_job(&answer) {
                        heard = true;
                        job = self.step(job, &status).await;
                        if status.finished() {
                            return self.finish(job, sysid, &status, deadline).await;
                        }
                    }
                    true
                }
                Err(Unreachable) => false,
            };
            if tokio::time::Instant::now() >= deadline {
                let reason = if reached {
                    UnknownReason::Timeout
                } else {
                    UnknownReason::AgentUnreachable
                };
                return self.settle(job, JobState::Unknown { reason }).await;
            }
            tokio::time::sleep(self.inner.timing.poll_every).await;
        }
    }

    /// Records the agent's word on a running job: `Applying` while it works.
    async fn step(&self, job: ConfigJob, status: &AgentStatus) -> ConfigJob {
        if status.finished() || job.state == JobState::Applying {
            return job;
        }
        self.settle(job, JobState::Applying).await
    }

    /// Turns the agent's final word into the job's end state. A success counts only once the
    /// agent's document digest is the pushed one. A failure counts only when the drone gives it
    /// before writing anything, or the vehicle still has the document it had.
    async fn finish(
        &self,
        job: ConfigJob,
        sysid: Sysid,
        status: &AgentStatus,
        deadline: tokio::time::Instant,
    ) -> ConfigJob {
        let failed = JobState::NotApplied {
            reason: NotApplied::Failed {
                code: status.error.clone().unwrap_or_else(|| "failed".to_owned()),
            },
        };
        let state = match (status.status.as_str(), status.error.as_deref()) {
            ("succeeded", _) if job.dry_run => JobState::Rehearsed,
            ("succeeded", _) => match self.digest_by(sysid, deadline).await {
                Some(digest) if digest == job.digest => landed(&job, status.restart_deferred()),
                Some(_) => JobState::Unknown {
                    reason: UnknownReason::DigestDisagrees,
                },
                None => JobState::Unknown {
                    reason: UnknownReason::AgentUnreachable,
                },
            },
            (_, Some("dry_run_mismatch")) => JobState::Unknown {
                reason: UnknownReason::DryRunMismatch,
            },
            _ if status.failed_before_write() => failed,
            _ => match self.digest_by(sysid, deadline).await {
                Some(digest) if digest == job.from_digest => failed,
                Some(_) => JobState::Unknown {
                    reason: UnknownReason::ChangedAfterFailure,
                },
                None => JobState::Unknown {
                    reason: UnknownReason::AgentUnreachable,
                },
            },
        };
        self.settle(job, state).await
    }

    /// The vehicle's document digest, asked until it answers or `deadline` passes.
    async fn digest_by(&self, sysid: Sysid, deadline: tokio::time::Instant) -> Option<String> {
        loop {
            if let Ok(report) = self.report(sysid).await {
                return Some(report.digest);
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(self.inner.timing.poll_every).await;
        }
    }

    async fn settle(&self, mut job: ConfigJob, state: JobState) -> ConfigJob {
        job.state = state;
        job.updated_at = now_ms();
        let saved = job.clone();
        let written = self
            .inner
            .store
            .write(Durability::Critical, move |tx| {
                tx.execute(
                    "UPDATE config_jobs SET state_json = ?1, updated_at = ?2 WHERE job_id = ?3",
                    params![state_json(&saved.state), saved.updated_at, saved.job_id],
                )?;
                Ok::<_, ConfigPushError>(())
            })
            .await;
        if let Err(error) = written {
            tracing::error!(%error, job_id = job.job_id, "config job state not saved");
        }
        // The vehicle is freed in the same step that shows its job ended, so a push that sees
        // the end is never refused `push_in_flight`, and none starts before the end shows.
        let mut busy = self.busy();
        if job.state.finished() {
            busy.held.remove(&job.sysid);
        }
        self.publish(&job);
        drop(busy);
        job
    }

    async fn insert_job(&self, actor: &Actor, job: &ConfigJob) -> Result<(), ConfigPushError> {
        let saved = job.clone();
        let actor = actor.clone();
        self.inner
            .store
            .write(Durability::Critical, move |tx| {
                tx.execute(
                    "INSERT INTO config_jobs (job_id, sysid, request_id, digest, from_digest, \
                     dry_run, restart, changed_json, by_user, started_at, updated_at, \
                     state_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                    params![
                        saved.job_id,
                        saved.sysid,
                        saved.request_id,
                        saved.digest,
                        saved.from_digest,
                        saved.dry_run,
                        saved.restart,
                        serde_json::to_string(&saved.changed).expect("paths serialize"),
                        saved.by,
                        saved.started_at,
                        saved.updated_at,
                        state_json(&saved.state),
                    ],
                )?;
                record_audit(
                    tx,
                    &actor,
                    PUSH,
                    &format!("/api/fleet/v1/vehicles/{}/config/push", saved.sysid),
                    &json!({
                        "sysid": saved.sysid,
                        "job_id": saved.job_id,
                        "digest": saved.digest,
                        "dry_run": saved.dry_run,
                        "changed": saved.changed,
                    }),
                )?;
                Ok::<_, ConfigPushError>(())
            })
            .await?;
        self.publish(job);
        Ok(())
    }

    fn publish(&self, job: &ConfigJob) {
        self.inner.jobs.send_modify(|jobs| {
            jobs.insert(job.sysid, job.clone());
        });
    }

    fn busy(&self) -> std::sync::MutexGuard<'_, Claims> {
        self.inner
            .busy
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Marks `sysid` busy until its job settles in an end state or the returned guard drops,
    /// however the push ends.
    fn claim(&self, sysid: Sysid) -> Result<Busy, ConfigPushError> {
        let mut busy = self.busy();
        if busy.held.contains_key(&sysid.get()) {
            return Err(ConfigPushError::PushInFlight);
        }
        busy.next += 1;
        let claim = busy.next;
        busy.held.insert(sysid.get(), claim);
        Ok(Busy {
            inner: Arc::clone(&self.inner),
            sysid: sysid.get(),
            claim,
        })
    }

    fn check_guard(&self, sysid: Sysid, changed: &[String]) -> GuardDecision {
        config_push_guard(&self.inner.guard, sysid, changed)
    }

    /// What a push to `sysid` would start from now: its state, the token a push of it takes,
    /// and the paths it changes.
    pub(crate) async fn candidate(
        &self,
        sysid: Sysid,
        ai: AiSource<'_>,
    ) -> Result<Candidate, ConfigPushError> {
        let inspection = self.inspect(sysid, None, ai).await?;
        Ok(Candidate {
            changed: inspection.changed_paths(),
            state: inspection.state,
            token: inspection.token,
        })
    }

    /// Whether a push to `sysid` is under way.
    pub(crate) fn pushing(&self, sysid: Sysid) -> bool {
        self.busy().held.contains_key(&sysid.get())
    }

    pub(crate) fn guard(&self) -> &ArmedGuard {
        &self.inner.guard
    }

    /// The registered name of the vehicle paired as `sysid`.
    pub(crate) async fn vehicle_name(&self, sysid: Sysid) -> Option<String> {
        self.inner
            .companions
            .companion(sysid)
            .await
            .map(|companion| companion.name)
    }

    /// The longest a job can take from its push to its end state.
    pub(crate) fn job_limit(&self) -> Duration {
        self.inner.timing.follow_for + self.inner.timing.poll_every
    }

    /// A signed `GET` to the vehicle's agent.
    pub(crate) async fn agent_get(
        &self,
        sysid: Sysid,
        path: String,
    ) -> Result<AgentAnswer, Unreachable> {
        self.inner.companions.get(sysid, path).await
    }

    /// The vehicle's work profile, when there is one to set or one on the vehicle to clear. Only
    /// then is the agent asked whether it takes profiles.
    async fn owned_ai(
        &self,
        sysid: Sysid,
        actual: &DesiredConfig,
        ai: AiSource<'_>,
    ) -> Result<Option<desired::OwnedAi>, ConfigPushError> {
        let store = &self.inner.store;
        let profile = match ai {
            AiSource::Assigned => crate::work_profile::desired_task_profile(store, sysid).await?,
            AiSource::Revision(None) => None,
            AiSource::Revision(Some(target)) => {
                Some(crate::work_profile::task_profile(store, target).await?)
            }
        };
        let on_vehicle = actual
            .ai
            .as_ref()
            .is_some_and(|ai| ai.task_profile.is_some());
        if profile.is_none() && !on_vehicle {
            return Ok(None);
        }
        let support = crate::work_profile::ai_support(self, sysid).await;
        Ok(Some(desired::OwnedAi {
            profile,
            profiles_supported: support.profiles,
            regions_supported: support.regions,
        }))
    }

    async fn report(&self, sysid: Sysid) -> Result<AgentReport, ConfigPushError> {
        let answer = self
            .inner
            .companions
            .get(sysid, CONFIG_PATH.to_owned())
            .await
            .map_err(|Unreachable| ConfigPushError::AgentUnreachable)?;
        if answer.status != 200 {
            return Err(ConfigPushError::AgentInvalidResponse);
        }
        serde_json::from_slice(&answer.body).map_err(|_| ConfigPushError::AgentInvalidResponse)
    }

    async fn inspect(
        &self,
        sysid: Sysid,
        link: Option<LinkSettings>,
        ai: AiSource<'_>,
    ) -> Result<Inspection, ConfigPushError> {
        let companion = self
            .inner
            .companions
            .companion(sysid)
            .await
            .ok_or(ConfigPushError::DeviceNotPaired)?;
        let report = self.report(sysid).await?;
        let mut inspection = Inspection {
            actual: None,
            composed: None,
            state: ConfigState::LocalSetupRequired {
                document_error: report.document_error.clone(),
            },
            changes: Vec::new(),
            secrets: Vec::new(),
            deliver: Vec::new(),
            companion,
            token: None,
            report,
        };
        let Some(document) = &inspection.report.document else {
            return Ok(inspection);
        };
        let actual = match DesiredConfig::from_json(document) {
            Ok(actual) => actual,
            Err(error) => {
                inspection.state = ConfigState::LocalSetupRequired {
                    document_error: Some(error.to_string()),
                };
                return Ok(inspection);
            }
        };
        let computed =
            ConfigDigest::of(&actual).map_err(|_| ConfigPushError::AgentInvalidResponse)?;
        inspection.actual = Some((actual.clone(), computed));
        if computed.to_string() != inspection.report.digest {
            inspection.state = ConfigState::DigestMismatch {
                reported: inspection.report.digest.clone(),
                computed: computed.to_string(),
            };
            return Ok(inspection);
        }
        let owned = Owned {
            sysid,
            name: inspection.companion.name.clone(),
            site: self.inner.profiles.site_of(sysid).await?,
            signing: crate::signing::owned_signing(&self.inner.store, sysid).await?,
            link,
            ai: self.owned_ai(sysid, &actual, ai).await?,
        };
        let mut composed =
            match desired::compose(&actual, inspection.report.runtime.as_ref(), &owned) {
                Ok(composed) => composed,
                Err(no) => {
                    inspection.state = ConfigState::NoDesired(no);
                    return Ok(inspection);
                }
            };
        inspection.changes = desired::changes(&actual, &composed.document);
        let changed: Vec<String> = inspection.changes.iter().map(|c| c.path.clone()).collect();
        let link_paths = desired::link_paths(&changed);
        if !link_paths.is_empty() {
            composed
                .warnings
                .push(ConfigWarning::LinkChangeMayDisconnect);
        }
        let mut versions = Vec::new();
        let mut missing = Vec::new();
        for desired::ComposedSecret { path, reference } in composed.secrets.clone() {
            let ours = self.inner.profiles.secret(&reference).await;
            let installed = inspection.report.secrets.get(&reference);
            let in_sync = match (&ours, installed) {
                (Some((value, _)), Some(installed)) => {
                    self.inner.companions.secret_digest(&reference, value)
                        == installed.installed_digest
                }
                _ => false,
            };
            inspection.secrets.push(SecretSync {
                reference: reference.clone(),
                desired_version: ours.as_ref().map(|(_, info)| info.version),
                installed_version: installed.map(|installed| installed.version),
                in_sync,
            });
            match ours {
                None => missing.push(reference),
                Some((value, info)) => {
                    versions.push((reference.clone(), info.version));
                    if !in_sync {
                        inspection
                            .deliver
                            .push((path, reference, value, info.version));
                    }
                }
            }
        }
        let differs = !inspection.changes.is_empty() || !inspection.deliver.is_empty();
        inspection.state = if !missing.is_empty() {
            ConfigState::SecretMissing {
                references: missing,
            }
        } else if !differs {
            ConfigState::InSync
        } else if !inspection.report.push_enabled {
            ConfigState::PushDisabled
        } else {
            match self.last_job(sysid) {
                None => ConfigState::NeverPushed,
                Some(job) if job.digest == composed.digest.to_string() && !job.state.finished() => {
                    ConfigState::Pending
                }
                Some(_) => ConfigState::Drifted,
            }
        };
        if !matches!(inspection.state, ConfigState::SecretMissing { .. }) {
            inspection.token = Some(approval::token(&Binding {
                sysid: sysid.get(),
                companion: &inspection.companion,
                digest: composed.digest,
                secrets: &versions,
                link_paths: &link_paths,
            }));
        }
        inspection.composed = Some(composed);
        Ok(inspection)
    }
}

/// What a fan-out reads of one vehicle's config.
pub(crate) struct Candidate {
    pub state: ConfigState,
    pub token: Option<String>,
    pub changed: Vec<String>,
}

/// A vehicle with a push in flight. Dropping it frees the vehicle, also when the push is
/// cancelled or panics, unless its job already ended and a newer push holds the vehicle.
struct Busy {
    inner: Arc<Inner>,
    sysid: u8,
    claim: u64,
}

impl Drop for Busy {
    fn drop(&mut self) {
        let mut busy = self
            .inner
            .busy
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if busy.held.get(&self.sysid) == Some(&self.claim) {
            busy.held.remove(&self.sysid);
        }
    }
}

/// `Applied`, or for a dry run whose document landed, `Unknown`: the vehicle took a rehearsal as
/// real.
fn landed(job: &ConfigJob, restart_deferred: bool) -> JobState {
    if job.dry_run {
        JobState::Unknown {
            reason: UnknownReason::DryRunMismatch,
        }
    } else {
        JobState::Applied { restart_deferred }
    }
}

/// Appendix B `ConfigPush` for a push to `sysid` that changes `changed`: a change confined to
/// `ai.` and `payload.camera.` passes whatever the vehicle's state, anything else needs a fresh
/// disarm. A path that is not a valid config path never counts as live.
pub fn config_push_guard(guard: &ArmedGuard, sysid: Sysid, changed: &[String]) -> GuardDecision {
    let scope = GuardScope::Vehicles(SysidSet::one(sysid));
    let paths: Option<Vec<ConfigPath>> = changed.iter().map(|p| ConfigPath::new(p)).collect();
    match paths {
        Some(paths) => guard.check_changed_keys(GuardSite::ConfigPush, &scope, &paths),
        None => guard.check(GuardSite::ConfigPush, &scope),
    }
}

/// Why a preview in `state` cannot be pushed or approved.
pub(crate) fn refusal(state: &ConfigState) -> ConfigPushError {
    match state {
        ConfigState::InSync => ConfigPushError::ConfigInSync,
        ConfigState::PushDisabled => ConfigPushError::PushDisabled,
        ConfigState::LocalSetupRequired { .. } => ConfigPushError::LocalSetupRequired,
        ConfigState::DigestMismatch { .. } => ConfigPushError::ConfigDigestMismatch,
        ConfigState::NoDesired(NoDesired::DesiredInvalid { field, .. }) => {
            ConfigPushError::DesiredInvalid {
                field: field.clone(),
            }
        }
        ConfigState::NoDesired(NoDesired::ContainerUnsupported { paths }) => {
            ConfigPushError::ContainerUnsupported {
                paths: paths.clone(),
            }
        }
        ConfigState::SecretMissing { references } => ConfigPushError::SecretMissing {
            references: references.clone(),
        },
        ConfigState::NeverPushed | ConfigState::Pending | ConfigState::Drifted => {
            ConfigPushError::Internal
        }
    }
}

fn view(document: &DesiredConfig, digest: ConfigDigest) -> DocumentView {
    DocumentView {
        digest: digest.to_string(),
        document: serde_json::to_value(document).expect("a config serializes"),
    }
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

pub(crate) fn random_hex() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the OS random source works");
    hex::encode(bytes)
}
