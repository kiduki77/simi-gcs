//! A vehicle's work profile assignment (spec DEP-09). Assigning starts one `ai_profile` job for
//! that vehicle on the deploy engine; the job pushes the profile through fleet-config and passes
//! only once the vehicle reports the revision, within 60 s (spec C-3).

use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use fleet_config::{
    Applied, ApplyRefusal, ApplyVerdict, AssignRequest, Assignment, ModelLabels, ModelsUnavailable,
    PROFILE_APPLY_WINDOW, RunningProfile, TASK_PROFILE_PATH, TargetRevision, VehicleConfigs,
    WorkProfileError, WorkProfiles, judge,
};
use fleet_deploy::{
    BoxFuture, Dispatch, DispatchError, Engine, EngineError, EngineParts, Finish, Gate, Job,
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

/// Opens the work profiles and the deploy engine that applies them.
pub async fn open(
    store: Store,
    configs: VehicleConfigs,
    models: FleetModels,
    guard: ArmedGuard,
    transfer: Transfer,
) -> Result<(WorkProfiles, Engine), EngineError> {
    let profiles = WorkProfiles::new(store.clone(), configs, Arc::new(RegisteredModels(models)));
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let engine = Engine::open(EngineParts {
        store,
        guard,
        clock: Arc::clone(&clock),
        transfer,
        kinds: vec![Arc::new(AiProfileKind {
            vehicles: Arc::new(profiles.clone()),
            clock,
            poll_every: POLL_EVERY,
        })],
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
}

pub struct AiProfileKind {
    pub vehicles: Arc<dyn ProfileVehicles>,
    pub clock: Arc<dyn Clock>,
    pub poll_every: Duration,
}

impl AiProfileKind {
    fn since_created(&self, job: &Job) -> Duration {
        let now = self
            .clock
            .now()
            .wall
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let created = Duration::from_millis(u64::try_from(job.created_at).unwrap_or(0));
        now.saturating_sub(created)
    }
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
                Ok(_) => Ok(Progress::Working {
                    word: "applying".to_owned(),
                    holds_slot: false,
                }),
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
            Ok(
                match judge(target.as_ref(), &running, self.since_created(job)) {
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
                },
            )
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
        .with_state(Assigner { profiles, engine })
}

#[derive(Clone)]
struct Assigner {
    profiles: WorkProfiles,
    engine: Engine,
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
/// applies it. Sending the same assignment again applies it again. The job's progress shows in
/// `GET` of this path.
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
    let (assigned, previous) = assigner.profiles.assign(&actor, sysid, request).await?;
    let payload = Payload {
        target: assigned.target(),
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
            assigner.profiles.restore(sysid, previous).await?;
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
        .set_rollout(sysid, rollout.as_str().to_owned())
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
    use std::sync::Mutex;
    use std::time::SystemTime;

    use fleet_deploy::{JobState, TransferConfig};
    use ops_api::{FleetSnapshot, Stamp, VehicleSnapshot, VehicleStates};
    use tokio::sync::watch;

    use super::*;

    const PROFILE: &str = "6f1c2d3e-4b5a-4c6d-8e7f-0a1b2c3d4e5f";

    /// A wall clock the test moves by hand.
    struct TestClock(Mutex<SystemTime>);

    impl Clock for TestClock {
        fn now(&self) -> Stamp {
            Stamp {
                wall: *self.0.lock().unwrap(),
                mono: std::time::Instant::now(),
            }
        }
    }

    /// A vehicle that takes every apply and reports `reports`.
    struct Vehicle {
        reports: Mutex<RunningProfile>,
        applied: Mutex<Vec<Option<TargetRevision>>>,
    }

    impl ProfileVehicles for Vehicle {
        fn apply(
            &self,
            _: Actor,
            _: Sysid,
            target: Option<TargetRevision>,
        ) -> BoxFuture<'_, Result<Applied, ApplyRefusal>> {
            self.applied.lock().unwrap().push(target);
            Box::pin(async {
                Ok(Applied::Pushed {
                    config_job: "config-job".to_owned(),
                })
            })
        }

        fn running(&self, _: Sysid) -> BoxFuture<'_, RunningProfile> {
            let reports = self.reports.lock().unwrap().clone();
            Box::pin(async move { reports })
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

    async fn engine(
        dir: &tempfile::TempDir,
        vehicle: Arc<Vehicle>,
        clock: Arc<TestClock>,
    ) -> Engine {
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store.migrate(&[fleet_deploy::MIGRATIONS]).await.unwrap();
        let clock: Arc<dyn Clock> = clock;
        let guard = ArmedGuard::new(
            Arc::new(NoVehicles(watch::channel(FleetSnapshot::default()).0)),
            Arc::clone(&clock),
        );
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
            guard,
            clock: Arc::clone(&clock),
            transfer,
            kinds: vec![Arc::new(AiProfileKind {
                vehicles: vehicle,
                clock,
                poll_every: Duration::from_millis(20),
            })],
        })
        .await
        .unwrap()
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

    #[tokio::test]
    async fn profile_not_applied_after_60s() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(TestClock(Mutex::new(SystemTime::now())));
        let vehicle = Arc::new(Vehicle {
            reports: Mutex::new(RunningProfile::Running {
                profile_id: Some(PROFILE.to_owned()),
                revision: 2,
            }),
            applied: Mutex::new(Vec::new()),
        });
        let engine = engine(&dir, Arc::clone(&vehicle), Arc::clone(&clock)).await;
        let rollout = start(&engine).await;
        let running = job_once(&engine, &rollout, |job| job.state == JobState::Running).await;
        assert_eq!(running.word.as_deref(), Some("applying"));
        assert_eq!(*vehicle.applied.lock().unwrap(), [Some(target(3))]);

        *clock.0.lock().unwrap() += Duration::from_secs(59);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let view = engine.rollout(&rollout).await.unwrap().unwrap();
        assert_eq!(
            view.jobs[0].state,
            JobState::Running,
            "59 s is still in time"
        );

        *clock.0.lock().unwrap() += Duration::from_secs(1);
        let failed = job_once(&engine, &rollout, |job| job.state.is_terminal()).await;
        assert_eq!(failed.state, JobState::Failed);
        assert_eq!(failed.reason.as_deref(), Some("profile_not_applied"));
        assert!(failed.detail.contains("revision 2"), "{}", failed.detail);
    }

    #[tokio::test]
    async fn a_reported_revision_ends_the_job() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(TestClock(Mutex::new(SystemTime::now())));
        let vehicle = Arc::new(Vehicle {
            reports: Mutex::new(RunningProfile::Unknown),
            applied: Mutex::new(Vec::new()),
        });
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
}
