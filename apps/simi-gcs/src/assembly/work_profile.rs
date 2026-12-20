//! A vehicle's work profile assignment (spec DEP-09). Assigning starts one `ai_profile` job for
//! that vehicle on the deploy engine; the job pushes the profile through fleet-config and passes
//! only once the vehicle reports the revision, within 60 s of the push (plan appendix C-3).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use fleet_config::{
    Applied, ApplyRefusal, ApplyVerdict, AssignRequest, Assignment, ModelLabels, ModelsUnavailable,
    PROFILE_APPLY_WINDOW, RunningProfile, TASK_PROFILE_PATH, TargetRevision, VehicleConfigs,
    WorkProfileError, WorkProfiles, judge,
};
use fleet_deploy::{
    BoxFuture, Dispatch, DispatchError, Engine, EngineError, EngineParts, Finish, Gate, Job, JobId,
    JobKindSpec, NewRollout, ObserveError, Progress, RolloutId, RolloutPolicy, StartError,
    Strategy, Target, Transfer, TransferTarget,
};
use fleet_models::FleetModels;
use ops_api::{ArmedGuard, Clock, ConfigPath, GuardSite, Sysid, SystemClock};
use serde::{Deserialize, Serialize};
use simi_http::{Actor, AssistantClass, Audit, Auth, EventKind, Role, RouteSpec, Routes};
use simi_store::Store;
use utoipa::ToSchema;

/// The job kind rollouts of one vehicle's profile are stored with.
pub const KIND: &str = "ai_profile";
const POLL_EVERY: Duration = Duration::from_secs(3);

/// Opens the work profiles and the deploy engine that applies them, which runs `kinds` too.
pub async fn open(
    store: Store,
    configs: VehicleConfigs,
    models: FleetModels,
    guard: ArmedGuard,
    transfer: Transfer,
    kinds: Vec<Arc<dyn JobKindSpec>>,
) -> Result<(WorkProfiles, Engine), EngineError> {
    let profiles = WorkProfiles::new(store.clone(), configs, Arc::new(RegisteredModels(models)));
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let mut all: Vec<Arc<dyn JobKindSpec>> = vec![Arc::new(AiProfileKind::new(
        Arc::new(profiles.clone()),
        Arc::clone(&clock),
        POLL_EVERY,
    ))];
    all.extend(kinds);
    let engine = Engine::open(EngineParts {
        store,
        guard,
        clock,
        transfer,
        kinds: all,
    })
    .await?;
    Ok((profiles, engine))
}

struct RegisteredModels(FleetModels);

impl ModelLabels for RegisteredModels {
    fn labels(
        &self,
        sha256: String,
    ) -> simi_http::BoxFuture<'_, Result<Option<Vec<String>>, ModelsUnavailable>> {
        Box::pin(async move {
            match self.0.get(&sha256).await {
                Ok(model) => Ok(model.map(|model| model.labels)),
                Err(error) => {
                    tracing::error!(?error, "model registry unreadable");
                    Err(ModelsUnavailable)
                }
            }
        })
    }
}

/// What the job sends: the revision, and the admin it acts for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Payload {
    target: Option<TargetRevision>,
    by_id: i64,
    by_username: String,
}

/// How the kind reaches a vehicle's profile. [`WorkProfiles`] in the GCS.
pub trait ProfileVehicles: Send + Sync + 'static {
    fn apply(
        &self,
        actor: Actor,
        sysid: Sysid,
        target: Option<TargetRevision>,
    ) -> BoxFuture<'_, Result<Applied, ApplyRefusal>>;

    fn running(&self, sysid: Sysid) -> BoxFuture<'_, RunningProfile>;

    /// Keeps when the job `job` pushed, in Unix milliseconds, for after a restart.
    fn record_push(&self, job: String, at_ms: i64) -> BoxFuture<'_, ()>;

    /// When the job `job` pushed, as [`Self::record_push`] kept it.
    fn pushed_at(&self, job: String) -> BoxFuture<'_, Option<i64>>;
}

impl ProfileVehicles for WorkProfiles {
    fn apply(
        &self,
        actor: Actor,
        sysid: Sysid,
        target: Option<TargetRevision>,
    ) -> BoxFuture<'_, Result<Applied, ApplyRefusal>> {
        Box::pin(async move { WorkProfiles::apply(self, &actor, sysid, target.as_ref()).await })
    }

    fn running(&self, sysid: Sysid) -> BoxFuture<'_, RunningProfile> {
        Box::pin(WorkProfiles::running(self, sysid))
    }

    fn record_push(&self, job: String, at_ms: i64) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Err(error) = WorkProfiles::record_push(self, job, at_ms).await {
                tracing::error!(?error, "profile push time not kept");
            }
        })
    }

    fn pushed_at(&self, job: String) -> BoxFuture<'_, Option<i64>> {
        Box::pin(async move { WorkProfiles::pushed_at(self, job).await.ok().flatten() })
    }
}

pub struct AiProfileKind {
    vehicles: Arc<dyn ProfileVehicles>,
    clock: Arc<dyn Clock>,
    poll_every: Duration,
    /// When each job this process watches pushed, on the monotonic clock.
    pushed: Mutex<HashMap<JobId, Instant>>,
}

impl AiProfileKind {
    pub fn new(
        vehicles: Arc<dyn ProfileVehicles>,
        clock: Arc<dyn Clock>,
        poll_every: Duration,
    ) -> AiProfileKind {
        AiProfileKind {
            vehicles,
            clock,
            poll_every,
            pushed: Mutex::new(HashMap::new()),
        }
    }

    fn pushed(&self) -> std::sync::MutexGuard<'_, HashMap<JobId, Instant>> {
        self.pushed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn record_push(&self, job: &Job) {
        let now = self.clock.now();
        self.pushed().insert(job.id.clone(), now.mono);
        self.vehicles
            .record_push(job.id.to_string(), unix_ms(now.wall))
            .await;
    }

    /// How long since the job pushed. A job pushed before a restart counts from the push time
    /// it kept, then on the monotonic clock again.
    async fn since_push(&self, job: &Job) -> Duration {
        let now = self.clock.now();
        if let Some(at) = self.pushed().get(&job.id) {
            return now.mono.saturating_duration_since(*at);
        }
        let at = match self.vehicles.pushed_at(job.id.to_string()).await {
            Some(at) => at,
            None => {
                tracing::warn!(job = %job.id, "no push time kept, counting from the job");
                job.created_at
            }
        };
        let since =
            Duration::from_millis(u64::try_from(unix_ms(now.wall).saturating_sub(at)).unwrap_or(0));
        if let Some(at) = now.mono.checked_sub(since) {
            self.pushed().insert(job.id.clone(), at);
        }
        since
    }
}

fn unix_ms(at: SystemTime) -> i64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn payload(job: &Job) -> Option<Payload> {
    serde_json::from_value(job.payload.clone()).ok()
}

impl JobKindSpec for AiProfileKind {
    fn name(&self) -> &'static str {
        KIND
    }

    /// The job changes only `ai.task_profile`. The apply checks the paths the push really
    /// changes against the same site before it sends.
    fn gate(&self, _: &Job) -> Gate {
        let path = ConfigPath::new(TASK_PROFILE_PATH).expect("a valid config path");
        Gate::ChangedKeys(GuardSite::AiProfileApply, vec![path])
    }

    fn dispatch<'a>(
        &'a self,
        send: Dispatch<'a>,
    ) -> BoxFuture<'a, Result<Progress, DispatchError>> {
        Box::pin(async move {
            let Some(payload) = payload(send.job) else {
                return Err(DispatchError::Rejected {
                    reason: "invalid_job".to_owned(),
                    detail: "the job payload does not read".to_owned(),
                });
            };
            let actor = Actor::User {
                id: payload.by_id,
                username: payload.by_username,
                role: Role::Admin,
            };
            match self
                .vehicles
                .apply(actor, send.job.sysid, payload.target)
                .await
            {
                Ok(_) => {
                    self.record_push(send.job).await;
                    Ok(Progress::Working {
                        word: "applying".to_owned(),
                        holds_slot: false,
                    })
                }
                Err(refusal) => Err(DispatchError::Rejected {
                    reason: refusal.code().to_owned(),
                    detail: refusal.detail(),
                }),
            }
        })
    }

    fn observe<'a>(&'a self, job: &'a Job) -> BoxFuture<'a, Result<Progress, ObserveError>> {
        Box::pin(async move {
            let target = payload(job).and_then(|payload| payload.target);
            let running = self.vehicles.running(job.sysid).await;
            let verdict = judge(target.as_ref(), &running, self.since_push(job).await);
            if verdict != ApplyVerdict::Waiting {
                self.pushed().remove(&job.id);
            }
            Ok(match verdict {
                ApplyVerdict::Applied => Progress::Done {
                    finish: Finish::Succeeded,
                    word: "applied".to_owned(),
                    reason: None,
                    detail: String::new(),
                },
                ApplyVerdict::Waiting => Progress::Working {
                    word: "applying".to_owned(),
                    holds_slot: false,
                },
                ApplyVerdict::NotApplied => Progress::Done {
                    finish: Finish::Failed,
                    word: "not_applied".to_owned(),
                    reason: Some("profile_not_applied".to_owned()),
                    detail: format!(
                        "wanted {}, the vehicle reports {} after {} s",
                        wanted(target.as_ref()),
                        reported(&running),
                        PROFILE_APPLY_WINDOW.as_secs()
                    ),
                },
            })
        })
    }

    fn poll_interval(&self) -> Duration {
        self.poll_every
    }
}

fn wanted(target: Option<&TargetRevision>) -> String {
    match target {
        Some(target) => format!("revision {} of {}", target.revision, target.id.as_str()),
        None => "no profile".to_owned(),
    }
}

fn reported(running: &RunningProfile) -> String {
    match running {
        RunningProfile::Running { revision, .. } => format!("revision {revision}"),
        RunningProfile::NoProfile => "no profile".to_owned(),
        RunningProfile::Unknown => "nothing readable".to_owned(),
    }
}

/// `/vehicles/{sysid}/work-profile`.
pub fn routes(profiles: WorkProfiles, engine: Engine) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(vehicle_work_profile),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Read,
            },
        )
        .route(
            simi_http::handler!(assign_work_profile),
            RouteSpec {
                auth: Auth::Session(Role::Admin),
                audit: Audit::Audited(EventKind::setting("fleet.work_profile.assign")),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(Assigner::new(profiles, engine))
}

#[derive(Clone)]
struct Assigner {
    profiles: WorkProfiles,
    engine: Engine,
    /// One per sysid. A PUT writes the assignment, starts its job, and records the rollout or
    /// restores the old assignment under it, so two PUTs to one vehicle never interleave.
    locks: Arc<[tokio::sync::Mutex<()>]>,
    #[cfg(test)]
    pause: Option<tests::Pause>,
}

/// A vehicle's profile: what it is assigned, what it runs, and the job applying it.
#[derive(Debug, Serialize, ToSchema)]
pub struct VehicleWorkProfile {
    #[schema(minimum = 1, maximum = 250)]
    pub sysid: u8,
    /// `None` when the vehicle was never assigned a profile.
    pub assignment: Option<Assignment>,
    /// What the vehicle reports it runs, asked for this answer. `None` in the answer to an
    /// assignment, which does not wait for the vehicle.
    pub running: Option<RunningProfile>,
    /// The last job that applied the assignment.
    pub job: Option<ProfileJob>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ProfileJob {
    pub rollout_id: String,
    pub job_id: String,
    /// `queued`, `dispatching`, `running`, `succeeded`, `failed`, `canceled`, `abandoned`, or
    /// `lost`.
    pub state: String,
    /// The step: `applying`, `applied`, or `not_applied`.
    pub word: Option<String>,
    /// Why it failed: `profile_not_applied` when the vehicle did not report the revision within
    /// 60 s, or why the push was refused (`config_pending`, `agent_too_old`, `agent_unreachable`,
    /// `device_not_paired`, `push_in_flight`, `config_rejected`, `assignment_changed`).
    pub reason: Option<String>,
    pub detail: String,
    pub created_at: i64,
    pub finished_at: Option<i64>,
}

impl Assigner {
    fn new(profiles: WorkProfiles, engine: Engine) -> Assigner {
        Assigner {
            profiles,
            engine,
            locks: (0..=u8::MAX).map(|_| tokio::sync::Mutex::new(())).collect(),
            #[cfg(test)]
            pause: None,
        }
    }

    async fn lock(&self, sysid: Sysid) -> tokio::sync::MutexGuard<'_, ()> {
        let lock = &self.locks[usize::from(sysid.get())];
        #[cfg(test)]
        if lock.try_lock().is_err() {
            self.paused(tests::Step::Waiting).await;
        }
        lock.lock().await
    }

    #[cfg(test)]
    async fn paused(&self, step: tests::Step) {
        if let Some(pause) = &self.pause {
            pause(step).await;
        }
    }

    async fn job(&self, assignment: Option<&Assignment>) -> Option<ProfileJob> {
        let rollout = assignment?.rollout_id.as_ref()?;
        let rollout: RolloutId = serde_json::from_value(rollout.as_str().into()).ok()?;
        let view = match self.engine.rollout(&rollout).await {
            Ok(view) => view?,
            Err(error) => {
                tracing::warn!(?error, "profile job unreadable");
                return None;
            }
        };
        let job = view.jobs.into_iter().next()?;
        Some(ProfileJob {
            rollout_id: job.rollout.to_string(),
            job_id: job.id.to_string(),
            state: job.state.as_str().to_owned(),
            word: job.word,
            reason: job.reason,
            detail: job.detail,
            created_at: job.created_at,
            finished_at: job.finished_at,
        })
    }
}

fn sysid(value: u8) -> Result<Sysid, WorkProfileError> {
    Sysid::new(value).ok_or(WorkProfileError::InvalidSysid)
}

#[utoipa::path(get, path = "/vehicles/{sysid}/work-profile",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    responses((status = 200, body = VehicleWorkProfile)))]
async fn vehicle_work_profile(
    State(assigner): State<Assigner>,
    Path(id): Path<u8>,
) -> Result<Json<VehicleWorkProfile>, WorkProfileError> {
    let sysid = sysid(id)?;
    let assignment = assigner.profiles.assignment(sysid).await?;
    let (running, job) = tokio::join!(
        assigner.profiles.running(sysid),
        assigner.job(assignment.as_ref())
    );
    Ok(Json(VehicleWorkProfile {
        sysid: id,
        assignment,
        running: Some(running),
        job,
    }))
}

/// Assigns the vehicle a profile, or clears it with `profile_id: null`, and starts the job that
/// applies it. Sending the same assignment again applies it again once the last job ended; while
/// the vehicle runs an unfinished job the assignment stays as it is (409 `vehicle_job_in_flight`).
/// The job's progress shows in `GET` of this path.
#[utoipa::path(put, path = "/vehicles/{sysid}/work-profile",
    params(("sysid" = u8, Path, minimum = 1, maximum = 250)),
    request_body = AssignRequest, responses((status = 202, body = VehicleWorkProfile)))]
async fn assign_work_profile(
    actor: Actor,
    State(assigner): State<Assigner>,
    Path(id): Path<u8>,
    Json(request): Json<AssignRequest>,
) -> Result<(StatusCode, Json<VehicleWorkProfile>), WorkProfileError> {
    let sysid = sysid(id)?;
    let Actor::User {
        id: by_id,
        username,
        ..
    } = &actor
    else {
        return Err(WorkProfileError::Internal);
    };
    let _held = assigner.lock(sysid).await;
    let busy = assigner.engine.busy(sysid).await.map_err(|error| {
        tracing::error!(?error, "deploy jobs unreadable");
        WorkProfileError::Internal
    })?;
    if busy {
        return Err(WorkProfileError::VehicleJobInFlight);
    }
    let (written, previous) = assigner.profiles.assign(&actor, sysid, request).await?;
    #[cfg(test)]
    assigner.paused(tests::Step::Assigned).await;
    let payload = Payload {
        target: written.target(),
        by_id: *by_id,
        by_username: username.clone(),
    };
    let started = assigner
        .engine
        .start(NewRollout {
            kind: KIND.to_owned(),
            policy: RolloutPolicy {
                strategy: Strategy::AllAtOnce,
                max_concurrent: fleet_deploy::DEFAULT_MAX_CONCURRENT,
                max_failures: 0,
                scheduled_at: None,
            },
            targets: vec![Target {
                sysid,
                transfer: TransferTarget::Real,
                payload: serde_json::to_value(&payload).expect("a payload serializes"),
                artifacts: Vec::new(),
            }],
            created_by: username.clone(),
        })
        .await;
    let rollout = match started {
        Ok(rollout) => rollout,
        Err(error) => {
            if let Err(restore) = assigner.profiles.restore(sysid, &written, previous).await {
                tracing::error!(
                    ?restore,
                    "assignment not restored after its job did not start"
                );
            }
            return Err(match error {
                StartError::VehicleBusy(_) => WorkProfileError::VehicleJobInFlight,
                other => {
                    tracing::error!(?other, "profile job not started");
                    WorkProfileError::Internal
                }
            });
        }
    };
    assigner
        .profiles
        .set_rollout(sysid, &written, rollout.as_str().to_owned())
        .await?;
    let assignment = assigner.profiles.assignment(sysid).await?;
    let job = assigner.job(assignment.as_ref()).await;
    Ok((
        StatusCode::ACCEPTED,
        Json(VehicleWorkProfile {
            sysid: id,
            assignment,
            running: None,
            job,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use fleet_config::{
        AgentAnswer, Companion, Companions, OutgoingJob, Profiles, SendFailure, Timing,
        Unreachable, WorkProfileDraft, WorkProfileId,
    };
    use fleet_deploy::{JobState, TransferConfig};
    use ops_api::{FleetSnapshot, Stamp, VehicleSnapshot, VehicleStates};
    use tokio::sync::{Notify, oneshot, watch};

    use super::*;

    const PROFILE: &str = "6f1c2d3e-4b5a-4c6d-8e7f-0a1b2c3d4e5f";

    /// Where a PUT stops for the test: waiting for another PUT's lock, or with its assignment
    /// written and its job not started.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Step {
        Waiting,
        Assigned,
    }

    pub(super) type Pause = Arc<dyn Fn(Step) -> BoxFuture<'static, ()> + Send + Sync>;

    /// Wall and monotonic time the test moves by hand, apart from each other.
    struct TestClock {
        wall: Mutex<SystemTime>,
        mono: Mutex<Instant>,
    }

    impl TestClock {
        fn new() -> Arc<TestClock> {
            Arc::new(TestClock {
                wall: Mutex::new(SystemTime::now()),
                mono: Mutex::new(Instant::now()),
            })
        }

        fn advance(&self, wall: Duration, mono: Duration) {
            *self.wall.lock().unwrap() += wall;
            *self.mono.lock().unwrap() += mono;
        }
    }

    impl Clock for TestClock {
        fn now(&self) -> Stamp {
            Stamp {
                wall: *self.wall.lock().unwrap(),
                mono: *self.mono.lock().unwrap(),
            }
        }
    }

    /// A vehicle that takes every apply, once `gate` lets it, and reports `reports`.
    struct Vehicle {
        reports: Mutex<RunningProfile>,
        applied: Mutex<Vec<Option<TargetRevision>>>,
        gate: Option<Arc<Notify>>,
        pushes: Mutex<HashMap<String, i64>>,
    }

    impl Vehicle {
        fn reporting(reports: RunningProfile) -> Vehicle {
            Vehicle {
                reports: Mutex::new(reports),
                applied: Mutex::new(Vec::new()),
                gate: None,
                pushes: Mutex::new(HashMap::new()),
            }
        }
    }

    impl ProfileVehicles for Vehicle {
        fn apply(
            &self,
            _: Actor,
            _: Sysid,
            target: Option<TargetRevision>,
        ) -> BoxFuture<'_, Result<Applied, ApplyRefusal>> {
            self.applied.lock().unwrap().push(target);
            let gate = self.gate.clone();
            Box::pin(async move {
                if let Some(gate) = gate {
                    gate.notified().await;
                }
                Ok(Applied::Pushed {
                    config_job: "config-job".to_owned(),
                })
            })
        }

        fn running(&self, _: Sysid) -> BoxFuture<'_, RunningProfile> {
            let reports = self.reports.lock().unwrap().clone();
            Box::pin(async move { reports })
        }

        fn record_push(&self, job: String, at_ms: i64) -> BoxFuture<'_, ()> {
            self.pushes.lock().unwrap().insert(job, at_ms);
            Box::pin(async {})
        }

        fn pushed_at(&self, job: String) -> BoxFuture<'_, Option<i64>> {
            let at = self.pushes.lock().unwrap().get(&job).copied();
            Box::pin(async move { at })
        }
    }

    /// No vehicle is known: a live-only change must pass anyway.
    struct NoVehicles(watch::Sender<FleetSnapshot>);

    impl VehicleStates for NoVehicles {
        fn snapshot(&self, _: Sysid) -> Option<Arc<VehicleSnapshot>> {
            None
        }

        fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
            self.0.subscribe()
        }
    }

    fn guard(clock: &Arc<dyn Clock>) -> ArmedGuard {
        ArmedGuard::new(
            Arc::new(NoVehicles(watch::channel(FleetSnapshot::default()).0)),
            Arc::clone(clock),
        )
    }

    async fn engine_on(store: Store, vehicle: Arc<Vehicle>, clock: Arc<TestClock>) -> Engine {
        let clock: Arc<dyn Clock> = clock;
        let transfer = Transfer::new(
            store.clone(),
            Arc::clone(&clock),
            TransferConfig {
                binds: Vec::new(),
                advertised: None,
            },
        );
        Engine::open(EngineParts {
            store,
            guard: guard(&clock),
            clock: Arc::clone(&clock),
            transfer,
            kinds: vec![Arc::new(AiProfileKind::new(
                vehicle,
                clock,
                Duration::from_millis(20),
            ))],
        })
        .await
        .unwrap()
    }

    async fn engine(
        dir: &tempfile::TempDir,
        vehicle: Arc<Vehicle>,
        clock: Arc<TestClock>,
    ) -> Engine {
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store.migrate(&[fleet_deploy::MIGRATIONS]).await.unwrap();
        engine_on(store, vehicle, clock).await
    }

    fn target(revision: u32) -> TargetRevision {
        serde_json::from_value(serde_json::json!({ "id": PROFILE, "revision": revision })).unwrap()
    }

    async fn start(engine: &Engine) -> RolloutId {
        let payload = Payload {
            target: Some(target(3)),
            by_id: 1,
            by_username: "admin".to_owned(),
        };
        engine
            .start(NewRollout {
                kind: KIND.to_owned(),
                policy: RolloutPolicy {
                    strategy: Strategy::AllAtOnce,
                    max_concurrent: fleet_deploy::DEFAULT_MAX_CONCURRENT,
                    max_failures: 0,
                    scheduled_at: None,
                },
                targets: vec![Target {
                    sysid: Sysid::new(7).unwrap(),
                    transfer: TransferTarget::Real,
                    payload: serde_json::to_value(payload).unwrap(),
                    artifacts: Vec::new(),
                }],
                created_by: "admin".to_owned(),
            })
            .await
            .unwrap()
    }

    async fn job_once(engine: &Engine, rollout: &RolloutId, done: impl Fn(&Job) -> bool) -> Job {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let view = engine.rollout(rollout).await.unwrap().unwrap();
                if let Some(job) = view.jobs.into_iter().find(|job| done(job)) {
                    return job;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the job gets there")
    }

    fn reporting_revision_2() -> RunningProfile {
        RunningProfile::Running {
            profile_id: Some(PROFILE.to_owned()),
            revision: 2,
        }
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[tokio::test]
    async fn profile_not_applied_after_60s() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new();
        let vehicle = Arc::new(Vehicle::reporting(reporting_revision_2()));
        let engine = engine(&dir, Arc::clone(&vehicle), Arc::clone(&clock)).await;
        let rollout = start(&engine).await;
        let running = job_once(&engine, &rollout, |job| job.state == JobState::Running).await;
        assert_eq!(running.word.as_deref(), Some("applying"));
        assert_eq!(*vehicle.applied.lock().unwrap(), [Some(target(3))]);

        clock.advance(secs(59), secs(59));
        tokio::time::sleep(Duration::from_millis(200)).await;
        let view = engine.rollout(&rollout).await.unwrap().unwrap();
        assert_eq!(
            view.jobs[0].state,
            JobState::Running,
            "59 s is still in time"
        );

        clock.advance(secs(1), secs(1));
        let failed = job_once(&engine, &rollout, |job| job.state.is_terminal()).await;
        assert_eq!(failed.state, JobState::Failed);
        assert_eq!(failed.reason.as_deref(), Some("profile_not_applied"));
        assert!(failed.detail.contains("revision 2"), "{}", failed.detail);
    }

    /// The push goes out 50 s after the job was made, and the wall clock then jumps an hour.
    /// The window still counts 60 s from the push, on the monotonic clock.
    #[tokio::test]
    async fn the_window_counts_from_the_push_on_the_monotonic_clock() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new();
        let gate = Arc::new(Notify::new());
        let vehicle = Arc::new(Vehicle {
            gate: Some(Arc::clone(&gate)),
            ..Vehicle::reporting(reporting_revision_2())
        });
        let engine = engine(&dir, Arc::clone(&vehicle), Arc::clone(&clock)).await;
        let rollout = start(&engine).await;
        job_once(&engine, &rollout, |job| job.state == JobState::Dispatching).await;
        clock.advance(secs(50), secs(50));
        gate.notify_one();
        job_once(&engine, &rollout, |job| job.state == JobState::Running).await;

        clock.advance(secs(3600), secs(59));
        tokio::time::sleep(Duration::from_millis(200)).await;
        let view = engine.rollout(&rollout).await.unwrap().unwrap();
        assert_eq!(view.jobs[0].state, JobState::Running, "59 s after the push");

        clock.advance(Duration::ZERO, secs(1));
        let failed = job_once(&engine, &rollout, |job| job.state.is_terminal()).await;
        assert_eq!(failed.reason.as_deref(), Some("profile_not_applied"));
    }

    /// A GCS restarted while the job runs has no monotonic push time; it counts from the push
    /// time the job kept.
    #[tokio::test]
    async fn after_a_restart_the_window_counts_from_the_kept_push_time() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new();
        let gate = Arc::new(Notify::new());
        let vehicle = Arc::new(Vehicle {
            gate: Some(Arc::clone(&gate)),
            ..Vehicle::reporting(reporting_revision_2())
        });
        let engine = engine(&dir, Arc::clone(&vehicle), Arc::clone(&clock)).await;
        let rollout = start(&engine).await;
        job_once(&engine, &rollout, |job| job.state == JobState::Dispatching).await;
        clock.advance(secs(50), secs(50));
        gate.notify_one();
        let job = job_once(&engine, &rollout, |job| job.state == JobState::Running).await;

        let restarted = AiProfileKind::new(
            Arc::clone(&vehicle) as Arc<dyn ProfileVehicles>,
            Arc::clone(&clock) as Arc<dyn Clock>,
            Duration::from_millis(20),
        );
        clock.advance(secs(59), Duration::ZERO);
        assert!(matches!(
            restarted.observe(&job).await,
            Ok(Progress::Working { .. })
        ));
        clock.advance(Duration::ZERO, secs(1));
        assert!(
            matches!(
                restarted.observe(&job).await,
                Ok(Progress::Done {
                    finish: Finish::Failed,
                    ..
                })
            ),
            "once read, the kept time runs on the monotonic clock"
        );
    }

    #[tokio::test]
    async fn a_reported_revision_ends_the_job() {
        let dir = tempfile::tempdir().unwrap();
        let clock = TestClock::new();
        let vehicle = Arc::new(Vehicle::reporting(RunningProfile::Unknown));
        let engine = engine(&dir, Arc::clone(&vehicle), Arc::clone(&clock)).await;
        let rollout = start(&engine).await;
        job_once(&engine, &rollout, |job| job.state == JobState::Running).await;
        *vehicle.reports.lock().unwrap() = RunningProfile::Running {
            profile_id: None,
            revision: 3,
        };
        let done = job_once(&engine, &rollout, |job| job.state.is_terminal()).await;
        assert_eq!(done.state, JobState::Succeeded);
        assert_eq!(done.word.as_deref(), Some("applied"));
    }

    /// Vehicle 7, paired. Its agent never answers; the assignment does not need it.
    struct Paired;

    impl Companions for Paired {
        fn companion(&self, sysid: Sysid) -> BoxFuture<'_, Option<Companion>> {
            let found = (sysid.get() == 7).then(|| Companion {
                device_id: "dev-7".to_owned(),
                keys: "pk/ek/1".to_owned(),
                name: "drone-7".to_owned(),
            });
            Box::pin(async move { found })
        }

        fn registered(&self, sysid: Sysid) -> bool {
            sysid.get() == 7
        }

        fn get(&self, _: Sysid, _: String) -> BoxFuture<'_, Result<AgentAnswer, Unreachable>> {
            Box::pin(async { Err(Unreachable) })
        }

        fn create_job(
            &self,
            _: Sysid,
            _: OutgoingJob,
        ) -> BoxFuture<'_, Result<AgentAnswer, SendFailure>> {
            Box::pin(async { Err(SendFailure::NotSent) })
        }

        fn secret_digest(&self, _: &str, _: &simi_secrets::Secret) -> String {
            String::new()
        }
    }

    struct NoModels;

    impl ModelLabels for NoModels {
        fn labels(
            &self,
            _: String,
        ) -> simi_http::BoxFuture<'_, Result<Option<Vec<String>>, ModelsUnavailable>> {
            Box::pin(async { Ok(None) })
        }
    }

    fn admin() -> Actor {
        Actor::User {
            id: 1,
            username: "admin".to_owned(),
            role: Role::Admin,
        }
    }

    /// Real work profiles and engine on one store, and a vehicle that never reports, so a job
    /// stays unfinished.
    async fn assigner(dir: &tempfile::TempDir) -> (Assigner, [WorkProfileId; 2]) {
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[
                simi_http::MIGRATIONS,
                fleet_config::MIGRATIONS,
                fleet_deploy::MIGRATIONS,
            ])
            .await
            .unwrap();
        let clock = TestClock::new();
        let secrets = simi_secrets::Secrets::open(dir.path().join("gcs-secrets.json")).unwrap();
        let configs = VehicleConfigs::open(
            store.clone(),
            Profiles::open(store.clone(), secrets).await.unwrap(),
            Arc::new(Paired),
            guard(&(Arc::clone(&clock) as Arc<dyn Clock>)),
            Timing::default(),
        )
        .await
        .unwrap();
        let profiles = WorkProfiles::new(store.clone(), configs, Arc::new(NoModels));
        let vehicle = Arc::new(Vehicle::reporting(RunningProfile::Unknown));
        let engine = engine_on(store, vehicle, clock).await;
        let mut ids = Vec::new();
        for name in ["Patrol", "Survey"] {
            let draft: WorkProfileDraft = serde_json::from_value(serde_json::json!({
                "name": name,
                "body": {
                    "classes": ["person"], "score_threshold": 0.4, "top_k": 100,
                    "nms_iou": 0.5, "max_hz": 5.0, "roi": null, "regions": [],
                    "outputs": { "overlay": true, "record": false, "tracking": false }
                }
            }))
            .unwrap();
            ids.push(profiles.create(&admin(), draft).await.unwrap().id);
        }
        let ids = ids.try_into().unwrap();
        (Assigner::new(profiles, engine), ids)
    }

    type Put = Result<(StatusCode, Json<VehicleWorkProfile>), WorkProfileError>;

    async fn put(assigner: Assigner, profile: WorkProfileId) -> Put {
        let request = AssignRequest {
            profile_id: Some(profile),
            revision: Some(1),
        };
        assign_work_profile(admin(), State(assigner), Path(7), Json(request)).await
    }

    /// The first PUT stops with its assignment written and its job not started, and holds there
    /// until the second PUT has run or waits for it.
    fn stop_first_put() -> (
        Pause,
        oneshot::Receiver<()>,
        oneshot::Receiver<()>,
        oneshot::Sender<()>,
    ) {
        let (assigned, first_assigned) = oneshot::channel();
        let (waiting, second_waiting) = oneshot::channel();
        let (go, release) = oneshot::channel::<()>();
        let held = Arc::new(Mutex::new(Some((assigned, release))));
        let waiting = Arc::new(Mutex::new(Some(waiting)));
        let pause: Pause = Arc::new(move |step| {
            let first = match step {
                Step::Assigned => held.lock().unwrap().take(),
                Step::Waiting => {
                    if let Some(waiting) = waiting.lock().unwrap().take() {
                        let _ = waiting.send(());
                    }
                    None
                }
            };
            Box::pin(async move {
                if let Some((assigned, release)) = first {
                    let _ = assigned.send(());
                    let _ = release.await;
                }
            })
        });
        (pause, first_assigned, second_waiting, go)
    }

    /// Two PUTs to one vehicle at once, of the same profile (a double submit) or of another one.
    /// The first keeps its assignment and its job; the second changes nothing.
    #[tokio::test]
    async fn concurrent_puts_keep_the_assignment_and_its_job_together() {
        for same in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let (mut assigner, [first, other]) = assigner(&dir).await;
            let (pause, first_assigned, second_waiting, go) = stop_first_put();
            assigner.pause = Some(pause);
            let second_profile = if same { first.clone() } else { other };

            let first_put = tokio::spawn(put(assigner.clone(), first.clone()));
            first_assigned.await.unwrap();
            let mut second_put = tokio::spawn(put(assigner.clone(), second_profile));
            let mut second = None;
            tokio::select! {
                waiting = second_waiting => waiting.unwrap(),
                done = &mut second_put => second = Some(done.unwrap()),
            }
            go.send(()).unwrap();
            let (status, Json(accepted)) = first_put.await.unwrap().expect("the first PUT goes");
            let second = match second {
                Some(second) => second,
                None => second_put.await.unwrap(),
            };

            assert_eq!(status, StatusCode::ACCEPTED);
            assert_eq!(
                second.err(),
                Some(WorkProfileError::VehicleJobInFlight),
                "same profile: {same}"
            );
            let Json(shown) = vehicle_work_profile(State(assigner.clone()), Path(7))
                .await
                .unwrap();
            let assignment = shown.assignment.expect("an assignment");
            assert_eq!(assignment.profile.map(|p| p.id), Some(first.clone()));
            let job = shown.job.expect("the first PUT's job");
            assert_eq!(job.rollout_id, accepted.job.expect("a job").rollout_id);
            assert_eq!(assignment.rollout_id, Some(job.rollout_id));
        }
    }
}
