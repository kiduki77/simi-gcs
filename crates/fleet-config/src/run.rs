//! The run model every change to many vehicles shares (spec FLT-20, FLT-24). A preview lists
//! the vehicles the run would touch and why each other one is left out, and keeps what it saw
//! under a `plan_id` for [`PLAN_TTL`]. Starting the plan reruns the preview and refuses with
//! `plan_stale` unless the same vehicles are included. The run then goes through them one at a
//! time and stops at the first step that does not succeed. A stop ends it before the next
//! vehicle; the step under way finishes.
//!
//! Every run and step is in `gcs.db` before it acts, and moves stream as `Fleet(Run)`. A run a
//! GCS restart cut short is `interrupted`: the step under way becomes `unknown` and nothing is
//! sent again. Its config job, if it had one, is asked about by the config push itself.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ops_api::Sysid;
use serde::{Deserialize, Serialize};
use serde_json::json;
use simi_http::{Actor, EventKind, record_audit};
use simi_store::rusqlite::{self, params};
use simi_store::{Durability, Store};
use tokio::sync::watch;
use utoipa::ToSchema;

use crate::approval::actor_name;
use crate::error::RunError;
use crate::fan_out::{FanOut, PushTarget};
use crate::provisioning::{Provisioners, Provisioning, ProvisioningOrder, ProvisioningTiming};
use crate::push::{now_ms, random_hex};
use crate::signing::{Delivery, SigningAction, SigningTarget};
use crate::{Profiles, RtkProfileId, SiteProfileId, VehicleConfigs, VehicleSignings};

/// How long a preview's `plan_id` can be started.
pub const PLAN_TTL: Duration = Duration::from_secs(10 * 60);
/// Previews kept at once. The oldest goes first.
pub const MAX_PLANS: usize = 16;
/// Steps in one run at most: one per sysid.
pub const MAX_STEPS: usize = 250;
/// Finished runs kept in `gcs.db`. Older ones are deleted when a run starts.
pub const KEPT_RUNS: usize = 200;
/// Runs `GET /runs` lists at most.
pub const LISTED_RUNS: usize = 50;

const START: EventKind = EventKind::setting("fleet.run.start");
const STOP: EventKind = EventKind::setting("fleet.run.stop");

/// What a run changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RunKind {
    /// Pushes each vehicle at the site its config as the site profile wants it.
    SiteProfilePush { site_profile: SiteProfileId },
    /// Pushes each vehicle at a site using the RTK profile.
    RtkProfilePush { rtk_profile: RtkProfileId },
    /// Changes the MAVLink signing of every vehicle at the site (FLT-24).
    SiteSigning {
        action: SigningAction,
        site_profile: SiteProfileId,
    },
    /// Changes one vehicle's MAVLink signing (FLT-23).
    VehicleSigning { action: SigningAction, sysid: u8 },
    /// Brings up companion profiles and restarts services on one vehicle (FLT-26).
    CompanionProvisioning { sysid: u8, order: ProvisioningOrder },
}

/// What a run does to each vehicle.
enum Work<'a> {
    Push(PushTarget<'a>),
    Signing(SigningAction, SigningTarget<'a>),
    Provisioning(u8, &'a ProvisioningOrder),
}

impl RunKind {
    fn work(&self) -> Work<'_> {
        match self {
            RunKind::SiteProfilePush { site_profile } => Work::Push(PushTarget::Site(site_profile)),
            RunKind::RtkProfilePush { rtk_profile } => Work::Push(PushTarget::Rtk(rtk_profile)),
            RunKind::SiteSigning {
                action,
                site_profile,
            } => Work::Signing(*action, SigningTarget::Site(site_profile)),
            RunKind::VehicleSigning { action, sysid } => {
                Work::Signing(*action, SigningTarget::Vehicle(*sysid))
            }
            RunKind::CompanionProvisioning { sysid, order } => Work::Provisioning(*sysid, order),
        }
    }
}

/// One vehicle a preview considered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct Target {
    pub sysid: u8,
    /// The registered name, `None` when no device is paired as the sysid.
    pub name: Option<String>,
    #[serde(flatten)]
    pub verdict: Verdict,
    /// The config paths a push would change.
    pub changed: Vec<String>,
    /// How a signing run gives the vehicle its key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery: Option<Delivery>,
    /// The key would cross a network link in the clear: starting the run needs this sysid in
    /// `acknowledge_plaintext_key` (spec A-16).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub needs_plaintext_ack: bool,
    /// The step may cut the link the GCS reaches the vehicle over, and only an on-site fix
    /// would bring it back: starting the run needs `confirm_link_change`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub link_change_may_disconnect: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Verdict {
    Included,
    Excluded { reason: Exclusion },
}

/// Why a preview leaves a vehicle out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Exclusion {
    /// Appendix B: armed now.
    Armed,
    /// Appendix B: the GCS cannot tell whether it is armed.
    ArmedUnknown,
    /// Appendix B: last seen disarmed too long ago.
    Stale,
    /// Appendix B: no live route.
    LinkLost,
    DeviceNotPaired,
    AgentUnreachable,
    /// Its config is already what the profile wants.
    InSync,
    /// A push to it is under way.
    PushInFlight,
    PushDisabled,
    LocalSetupRequired,
    DigestMismatch,
    DesiredInvalid,
    ContainerUnsupported,
    SecretMissing,
    /// Its autopilot already signs with its newest key.
    AlreadySigning,
    AlreadyEnforced,
    /// Its autopilot does not sign with its newest key yet.
    StageNotReady,
    /// Its autopilot has not moved to the key a rotation gave it yet.
    RotationInProgress,
    NotEnforced,
    /// The agent's answer did not prove the paired key.
    AgentUnverified,
    /// The agent refused the order.
    AgentRefused,
    /// The agent does not offer a profile or service the order names.
    CapabilityMissing,
}

/// What a preview found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct RunPreview {
    /// Start the run with this within [`PLAN_TTL`].
    pub plan_id: String,
    #[serde(flatten)]
    pub kind: RunKind,
    /// By sysid.
    pub targets: Vec<Target>,
    /// Unix milliseconds.
    pub expires_at: i64,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StartRun {
    pub plan_id: String,
    /// Sysids whose key an admin lets cross a network link in the clear, for this run only.
    /// Each vehicle the preview marks `needs_plaintext_ack` must be listed. Audited.
    #[serde(default)]
    pub acknowledge_plaintext_key: Vec<u8>,
    /// Required `true` when the preview marks a vehicle `link_change_may_disconnect`.
    #[serde(default)]
    pub confirm_link_change: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Running,
    /// Every step succeeded.
    Succeeded,
    /// A step did not succeed; the steps after it did not start.
    Failed,
    /// Stopped by an admin before every step ran.
    Stopped,
    /// A GCS restart cut it short.
    Interrupted,
}

impl RunState {
    fn as_str(self) -> &'static str {
        match self {
            RunState::Running => "running",
            RunState::Succeeded => "succeeded",
            RunState::Failed => "failed",
            RunState::Stopped => "stopped",
            RunState::Interrupted => "interrupted",
        }
    }

    fn parse(text: &str) -> Option<RunState> {
        [
            RunState::Running,
            RunState::Succeeded,
            RunState::Failed,
            RunState::Stopped,
            RunState::Interrupted,
        ]
        .into_iter()
        .find(|state| state.as_str() == text)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum StepOutcome {
    Pending,
    Running,
    Succeeded,
    /// Did not change the vehicle, or changed it and failed; `code` says which.
    Failed {
        code: String,
    },
    /// The GCS cannot tell whether the step changed the vehicle.
    Unknown {
        code: String,
    },
    /// The run ended before this step.
    NotStarted,
}

impl StepOutcome {
    fn settled(&self) -> bool {
        !matches!(self, StepOutcome::Pending | StepOutcome::Running)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct RunStep {
    pub sysid: u8,
    #[serde(flatten)]
    pub outcome: StepOutcome,
    /// The config job the step started, streamed as `Fleet(ConfigJob)`, or the agent's
    /// provisioning job.
    pub job_id: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct Run {
    pub run_id: String,
    #[serde(flatten)]
    pub kind: RunKind,
    pub by: String,
    pub started_at: i64,
    pub updated_at: i64,
    pub state: RunState,
    /// In the order they run.
    pub steps: Vec<RunStep>,
}

impl Run {
    fn sysids(&self) -> Vec<u8> {
        self.steps.iter().map(|step| step.sysid).collect()
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RunList {
    /// Newest first, at most [`LISTED_RUNS`].
    pub runs: Vec<Run>,
}

/// One vehicle a plan includes and the kind's word for what the preview saw of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Planned {
    pub sysid: Sysid,
    pub token: String,
}

struct Plan {
    kind: RunKind,
    steps: Vec<Planned>,
    expires: Instant,
}

/// The run under way and its stop flag.
struct Active {
    run_id: String,
    stop: Arc<AtomicBool>,
}

/// Previews, runs and their history. Cheap to clone.
#[derive(Clone)]
pub struct Runs {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    fan_out: FanOut,
    signings: VehicleSignings,
    provisioning: Provisioning,
    plans: Mutex<BTreeMap<String, Plan>>,
    active: Mutex<Option<Active>>,
    latest: watch::Sender<Option<Run>>,
}

impl Runs {
    /// `store` must have `MIGRATIONS` applied. A run a previous process left `running` becomes
    /// `interrupted` here.
    pub async fn open(
        store: Store,
        configs: VehicleConfigs,
        profiles: Profiles,
        signings: VehicleSignings,
        provisioners: Arc<dyn Provisioners>,
        provisioning: ProvisioningTiming,
    ) -> Result<Runs, RunError> {
        interrupt_unfinished(&store).await?;
        let latest = load_runs(&store, 1).await?.into_iter().next();
        let guard = configs.guard().clone();
        Ok(Runs {
            inner: Arc::new(Inner {
                store,
                fan_out: FanOut::new(configs, profiles),
                signings,
                provisioning: Provisioning {
                    agents: provisioners,
                    guard,
                    timing: provisioning,
                },
                plans: Mutex::new(BTreeMap::new()),
                active: Mutex::new(None),
                latest: watch::Sender::new(latest),
            }),
        })
    }

    pub fn routes(&self) -> simi_http::Routes {
        crate::routes::run_routes(self.clone())
    }

    /// The newest run, now and after each change.
    pub fn subscribe(&self) -> watch::Receiver<Option<Run>> {
        self.inner.latest.subscribe()
    }

    pub async fn preview(&self, kind: RunKind) -> Result<RunPreview, RunError> {
        let (targets, steps) = self.survey(&kind).await?;
        let plan_id = random_hex();
        let expires_at = now_ms() + i64::try_from(PLAN_TTL.as_millis()).unwrap_or(i64::MAX);
        let mut plans = self.plans();
        let now = Instant::now();
        plans.retain(|_, plan| plan.expires > now);
        while plans.len() >= MAX_PLANS {
            let oldest = plans
                .iter()
                .min_by_key(|(_, plan)| plan.expires)
                .map(|(id, _)| id.clone());
            if let Some(oldest) = oldest {
                plans.remove(&oldest);
            }
        }
        plans.insert(
            plan_id.clone(),
            Plan {
                kind: kind.clone(),
                steps,
                expires: now + PLAN_TTL,
            },
        );
        Ok(RunPreview {
            plan_id,
            kind,
            targets,
            expires_at,
        })
    }

    /// Starts a previewed plan. The answer is the saved run; its steps stream as `Fleet(Run)`.
    pub async fn start(&self, actor: &Actor, request: StartRun) -> Result<Run, RunError> {
        let (kind, seen) = {
            let plans = self.plans();
            let plan = plans
                .get(&request.plan_id)
                .filter(|plan| plan.expires > Instant::now())
                .ok_or(RunError::PlanExpired)?;
            (plan.kind.clone(), plan.steps.clone())
        };
        let (targets, fresh) = self.survey(&kind).await?;
        let sysids =
            |steps: &[Planned]| -> Vec<u8> { steps.iter().map(|s| s.sysid.get()).collect() };
        // A push step carries its preview token to the push, which fails that vehicle alone when
        // its document moved. A signing or provisioning step has nothing to carry it, so a moved
        // stage, key delivery, or planned agent change stops the whole start here.
        let changed: Vec<u8> = match kind.work() {
            Work::Signing(..) | Work::Provisioning(..) => seen
                .iter()
                .filter(|before| {
                    fresh
                        .iter()
                        .any(|now| now.sysid == before.sysid && now.token != before.token)
                })
                .map(|planned| planned.sysid.get())
                .collect(),
            Work::Push(_) => Vec::new(),
        };
        if sysids(&fresh) != sysids(&seen) || !changed.is_empty() {
            let (want, have) = (sysids(&seen), sysids(&fresh));
            return Err(RunError::PlanStale {
                added: have.iter().copied().filter(|s| !want.contains(s)).collect(),
                removed: want.iter().copied().filter(|s| !have.contains(s)).collect(),
                changed,
            });
        }
        if seen.is_empty() {
            return Err(RunError::NothingToRun);
        }
        let cuts_link = targets
            .iter()
            .any(|target| target.link_change_may_disconnect);
        if cuts_link && !request.confirm_link_change {
            return Err(RunError::LinkChangeUnconfirmed);
        }
        let unacknowledged: Vec<u8> = targets
            .iter()
            .filter(|target| target.needs_plaintext_ack)
            .map(|target| target.sysid)
            .filter(|sysid| !request.acknowledge_plaintext_key.contains(sysid))
            .collect();
        if !unacknowledged.is_empty() {
            return Err(RunError::PlaintextKeyNotAcknowledged {
                sysids: unacknowledged,
            });
        }
        let acknowledged: Vec<u8> = targets
            .iter()
            .filter(|target| target.needs_plaintext_ack)
            .map(|target| target.sysid)
            .collect();
        let stop = Arc::new(AtomicBool::new(false));
        let run_id = random_hex();
        {
            let mut active = self.active();
            if active.is_some() {
                return Err(RunError::RunInProgress);
            }
            *active = Some(Active {
                run_id: run_id.clone(),
                stop: Arc::clone(&stop),
            });
        }
        let release = ActiveRelease(Arc::clone(&self.inner));
        if self.plans().remove(&request.plan_id).is_none() {
            return Err(RunError::PlanExpired);
        }
        let now = now_ms();
        let run = Run {
            run_id,
            kind,
            by: actor_name(actor),
            started_at: now,
            updated_at: now,
            state: RunState::Running,
            steps: seen
                .iter()
                .map(|planned| RunStep {
                    sysid: planned.sysid.get(),
                    outcome: StepOutcome::Pending,
                    job_id: None,
                    updated_at: now,
                })
                .collect(),
        };
        insert_run(
            &self.inner.store,
            actor,
            &run,
            &acknowledged,
            request.confirm_link_change,
        )
        .await?;
        self.inner.latest.send_replace(Some(run.clone()));
        let runner = self.clone();
        let actor = actor.clone();
        let started = run.clone();
        tokio::spawn(async move {
            let _release = release;
            runner
                .execute(started, seen, &acknowledged, &actor, &stop)
                .await;
        });
        Ok(run)
    }

    /// Stops the run before its next step.
    pub async fn stop(&self, actor: &Actor, run_id: &str) -> Result<Run, RunError> {
        let run = self.run(run_id).await?;
        let flagged = self
            .active()
            .as_ref()
            .filter(|active| active.run_id == run_id)
            .map(|active| active.stop.swap(true, Ordering::SeqCst));
        if flagged.is_none() {
            return Err(RunError::RunFinished);
        }
        let actor = actor.clone();
        let (id, sysids) = (run.run_id.clone(), run.sysids());
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                record_audit(
                    tx,
                    &actor,
                    STOP,
                    &format!("/api/fleet/v1/runs/{id}/stop"),
                    &json!({ "run_id": id, "sysids": sysids }),
                )?;
                Ok::<_, RunError>(())
            })
            .await?;
        Ok(run)
    }

    pub async fn run(&self, run_id: &str) -> Result<Run, RunError> {
        if let Some(run) = self
            .inner
            .latest
            .borrow()
            .as_ref()
            .filter(|run| run.run_id == run_id)
        {
            return Ok(run.clone());
        }
        let id = run_id.to_owned();
        self.inner
            .store
            .read(move |conn| load_run(conn, &id))
            .await?
            .ok_or(RunError::RunNotFound)
    }

    pub async fn list(&self) -> Result<RunList, RunError> {
        Ok(RunList {
            runs: load_runs(&self.inner.store, LISTED_RUNS).await?,
        })
    }

    /// Every vehicle the kind names, and the included ones as a plan.
    async fn survey(&self, kind: &RunKind) -> Result<(Vec<Target>, Vec<Planned>), RunError> {
        let surveyed = match kind.work() {
            Work::Push(target) => self.inner.fan_out.survey(target).await?,
            Work::Signing(action, target) => self.inner.signings.survey(action, target).await?,
            Work::Provisioning(sysid, order) => {
                let sysid = Sysid::new(sysid).ok_or(RunError::InvalidSysid)?;
                let name = self.inner.fan_out.vehicle_name(sysid).await;
                self.inner.provisioning.survey(sysid, order, name).await
            }
        };
        if surveyed.len() > MAX_STEPS {
            return Err(RunError::Internal);
        }
        let planned = surveyed
            .iter()
            .filter_map(|(target, token)| {
                Some(Planned {
                    sysid: Sysid::new(target.sysid)?,
                    token: token.clone()?,
                })
            })
            .collect();
        Ok((
            surveyed.into_iter().map(|(target, _)| target).collect(),
            planned,
        ))
    }

    async fn execute(
        &self,
        mut run: Run,
        steps: Vec<Planned>,
        acknowledged: &[u8],
        actor: &Actor,
        stop: &AtomicBool,
    ) {
        for (index, planned) in steps.iter().enumerate() {
            if stop.load(Ordering::SeqCst) {
                run.state = RunState::Stopped;
                break;
            }
            self.settle_step(&mut run, index, StepOutcome::Running, None)
                .await;
            let (outcome, job_id) = match run.kind.work() {
                Work::Push(_) => self.inner.fan_out.step(actor, planned).await,
                Work::Signing(action, _) => {
                    let acknowledged = acknowledged.contains(&planned.sysid.get());
                    let step = self
                        .inner
                        .signings
                        .step(actor, action, planned, acknowledged);
                    (step.await, None)
                }
                Work::Provisioning(_, order) => self.inner.provisioning.step(planned, order).await,
            };
            let succeeded = outcome == StepOutcome::Succeeded;
            self.settle_step(&mut run, index, outcome, job_id).await;
            if !succeeded {
                run.state = RunState::Failed;
                break;
            }
        }
        if run.state == RunState::Running {
            run.state = RunState::Succeeded;
        }
        let now = now_ms();
        for step in &mut run.steps {
            if !step.outcome.settled() {
                step.outcome = StepOutcome::NotStarted;
                step.updated_at = now;
            }
        }
        run.updated_at = now;
        let saved = run.clone();
        let written = self
            .inner
            .store
            .write(Durability::Critical, move |tx| {
                save_steps(tx, &saved)?;
                tx.execute(
                    "UPDATE runs SET state = ?1, updated_at = ?2 WHERE run_id = ?3",
                    params![saved.state.as_str(), saved.updated_at, saved.run_id],
                )?;
                Ok::<_, RunError>(())
            })
            .await;
        if let Err(error) = written {
            tracing::error!(%error, run_id = run.run_id, "run end not saved");
        }
        self.inner.latest.send_replace(Some(run));
    }

    async fn settle_step(
        &self,
        run: &mut Run,
        index: usize,
        outcome: StepOutcome,
        job_id: Option<String>,
    ) {
        let now = now_ms();
        let step = &mut run.steps[index];
        step.outcome = outcome;
        if job_id.is_some() {
            step.job_id = job_id;
        }
        step.updated_at = now;
        run.updated_at = now;
        let (run_id, step) = (run.run_id.clone(), step.clone());
        let written = self
            .inner
            .store
            .write(Durability::Critical, move |tx| {
                save_step(tx, &run_id, index, &step)?;
                tx.execute(
                    "UPDATE runs SET updated_at = ?1 WHERE run_id = ?2",
                    params![now, run_id],
                )?;
                Ok::<_, RunError>(())
            })
            .await;
        if let Err(error) = written {
            tracing::error!(%error, run_id = run.run_id, "run step not saved");
        }
        self.inner.latest.send_replace(Some(run.clone()));
    }

    fn plans(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Plan>> {
        self.inner
            .plans
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn active(&self) -> std::sync::MutexGuard<'_, Option<Active>> {
        self.inner
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Frees the run slot however the run ends.
struct ActiveRelease(Arc<Inner>);

impl Drop for ActiveRelease {
    fn drop(&mut self) {
        *self.0.active.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

async fn insert_run(
    store: &Store,
    actor: &Actor,
    run: &Run,
    acknowledged: &[u8],
    confirm_link_change: bool,
) -> Result<(), RunError> {
    let saved = run.clone();
    let actor = actor.clone();
    let acknowledged = acknowledged.to_vec();
    store
        .write(Durability::Critical, move |tx| {
            tx.execute(
                "DELETE FROM runs WHERE run_id NOT IN \
                 (SELECT run_id FROM runs ORDER BY started_at DESC, run_id LIMIT ?1)",
                [i64::try_from(KEPT_RUNS - 1).unwrap_or(i64::MAX)],
            )?;
            tx.execute(
                "INSERT INTO runs (run_id, kind_json, by_user, started_at, updated_at, state) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    saved.run_id,
                    serde_json::to_string(&saved.kind).expect("a run kind serializes"),
                    saved.by,
                    saved.started_at,
                    saved.updated_at,
                    saved.state.as_str(),
                ],
            )?;
            for (index, step) in saved.steps.iter().enumerate() {
                tx.execute(
                    "INSERT INTO run_steps (run_id, seq, sysid, outcome_json, job_id, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        saved.run_id,
                        seq(index),
                        step.sysid,
                        outcome_json(&step.outcome),
                        step.job_id,
                        step.updated_at,
                    ],
                )?;
            }
            record_audit(
                tx,
                &actor,
                START,
                "/api/fleet/v1/runs",
                &json!({
                    "run_id": saved.run_id,
                    "kind": saved.kind,
                    "sysids": saved.sysids(),
                    "acknowledge_plaintext_key": acknowledged,
                    "confirm_link_change": confirm_link_change,
                }),
            )?;
            Ok::<_, RunError>(())
        })
        .await
}

fn save_step(
    tx: &rusqlite::Transaction<'_>,
    run_id: &str,
    index: usize,
    step: &RunStep,
) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE run_steps SET outcome_json = ?1, job_id = ?2, updated_at = ?3 \
         WHERE run_id = ?4 AND seq = ?5",
        params![
            outcome_json(&step.outcome),
            step.job_id,
            step.updated_at,
            run_id,
            seq(index)
        ],
    )?;
    Ok(())
}

fn save_steps(tx: &rusqlite::Transaction<'_>, run: &Run) -> rusqlite::Result<()> {
    for (index, step) in run.steps.iter().enumerate() {
        save_step(tx, &run.run_id, index, step)?;
    }
    Ok(())
}

fn seq(index: usize) -> i64 {
    i64::try_from(index).expect("a run has at most MAX_STEPS steps")
}

fn outcome_json(outcome: &StepOutcome) -> String {
    serde_json::to_string(outcome).expect("a step outcome serializes")
}

/// Marks every `running` run `interrupted`: its running step `unknown`, its pending steps
/// `not_started`.
async fn interrupt_unfinished(store: &Store) -> Result<(), RunError> {
    store
        .write(Durability::Critical, |tx| {
            let unfinished: Vec<String> = {
                let mut statement =
                    tx.prepare("SELECT run_id FROM runs WHERE state = 'running'")?;
                statement
                    .query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?
            };
            let now = now_ms();
            for run_id in unfinished {
                let Some(mut run) = load_run(tx, &run_id)? else {
                    continue;
                };
                for step in &mut run.steps {
                    let settled = match step.outcome {
                        StepOutcome::Running => StepOutcome::Unknown {
                            code: "interrupted".to_owned(),
                        },
                        StepOutcome::Pending => StepOutcome::NotStarted,
                        _ => continue,
                    };
                    step.outcome = settled;
                    step.updated_at = now;
                }
                save_steps(tx, &run)?;
                tx.execute(
                    "UPDATE runs SET state = 'interrupted', updated_at = ?1 WHERE run_id = ?2",
                    params![now, run_id],
                )?;
                tracing::warn!(run_id, "a run the last process left running is interrupted");
            }
            Ok::<_, RunError>(())
        })
        .await
}

async fn load_runs(store: &Store, limit: usize) -> Result<Vec<Run>, RunError> {
    store
        .read(move |conn| {
            let ids: Vec<String> = {
                let mut statement = conn.prepare(
                    "SELECT run_id FROM runs ORDER BY started_at DESC, run_id DESC LIMIT ?1",
                )?;
                statement
                    .query_map([i64::try_from(limit).unwrap_or(i64::MAX)], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?
            };
            let mut runs = Vec::new();
            for id in ids {
                runs.extend(load_run(conn, &id)?);
            }
            Ok(runs)
        })
        .await
}

fn load_run(conn: &rusqlite::Connection, run_id: &str) -> Result<Option<Run>, RunError> {
    let head = conn.query_row(
        "SELECT kind_json, by_user, started_at, updated_at, state FROM runs WHERE run_id = ?1",
        [run_id],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
            ))
        },
    );
    let (kind, by, started_at, updated_at, state) = match head {
        Ok(head) => head,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut statement = conn.prepare(
        "SELECT sysid, outcome_json, job_id, updated_at FROM run_steps \
         WHERE run_id = ?1 ORDER BY seq",
    )?;
    let steps = statement
        .query_map([run_id], |row| {
            Ok((
                row.get::<_, u8>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?
        .map(|row| {
            let (sysid, outcome, job_id, updated_at) = row?;
            Ok(RunStep {
                sysid,
                outcome: serde_json::from_str(&outcome).map_err(|_| RunError::Internal)?,
                job_id,
                updated_at,
            })
        })
        .collect::<Result<Vec<_>, RunError>>()?;
    Ok(Some(Run {
        run_id: run_id.to_owned(),
        kind: serde_json::from_str(&kind).map_err(|_| RunError::Internal)?,
        by,
        started_at,
        updated_at,
        state: RunState::parse(&state).ok_or(RunError::Internal)?,
        steps,
    }))
}
