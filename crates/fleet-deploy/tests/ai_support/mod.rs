//! A GCS with the `ai_model` kind, a fake agent per vehicle and a fake model registry.
//!
//! Tests order steps by what the fake agent was asked, never by elapsed time. The engine sleeps
//! a poll between two `jobs` reads of a vehicle and writes what it learned before that sleep, so
//! once read `n + 1` has started, everything read `n` taught it is in the store.

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Write as _;
use std::net::IpAddr;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once, OnceLock, PoisonError};
use std::thread::ThreadId;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use fleet_deploy::kinds::ai_model::{
    AgentAccepted, AgentError, AgentFacts, AiDeployAgent, AiModelKind, AiModelPayload,
    AiRolloutParts, AiRollouts, Compatibility, FactsUnavailable, KIND, ModelGate, ModelGateError,
    ModelPackage, ModelTarget, RolloutFacts, RolloutVehicle,
};
use fleet_deploy::kinds::ai_rollback::{
    AiRollbackAgent, AiRollbackKind, AiRollbackPayload, AiRollbacks, RollbackVehicle,
    RollbackVehicles,
};
use fleet_deploy::{
    Artifact, BoxFuture, Dispatch, DispatchError, Engine, EngineParts, Gate, Job, JobId,
    JobKindSpec, JobState, NewRollout, ObserveError, Progress, RolloutId, RolloutPolicy,
    RolloutView, Strategy, Target, Transfer, TransferConfig, TransferRoute, TransferTarget,
};
use ops_api::{
    Armed, ArmedBasis, ArmedGuard, Availabilities, Availability, Clock, FleetSnapshot, Fresh,
    GuardSite, IdentityState, LinkId, LinkState, Priority, RouteSummary, Stamp, Sysid, SystemClock,
    VehicleOrigin, VehicleSnapshot, VehicleStates,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, Role};
use simi_identity::GcsIdentity;
use simi_store::{Durability, Store, StoreError};
use simi_wire::ai::{
    AgentState, ApprovalState, DeployJobStatus, DeployRefusal, DeployRequest, RollbackRequest, Word,
};
use tokio::sync::{Notify, oneshot, watch};
use tower::ServiceExt;

pub const PREFIX: &str = "/api/fleet/v1";
pub const ADMIN: &str = "admin";
pub const OTHER_ADMIN: &str = "admin2";
pub const WORKLOAD: &str = "camera.detection";
/// The pause between two reads of a vehicle's job. Short so tests run quickly; nothing below
/// depends on its length.
pub const POLL: Duration = Duration::from_millis(5);

pub fn sysid(id: u8) -> Sysid {
    Sysid::new(id).unwrap()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

// --- Panics on the test's own runtime ---------------------------------------------------------

static PANICKED: Mutex<Vec<ThreadId>> = Mutex::new(Vec::new());

/// Notes panics on this thread from here on. A `#[tokio::test]` runs every task it spawns on
/// its own thread, so a `todo!()` inside an engine task shows here instead of leaving the test
/// waiting for a request that never comes.
pub fn watch_panics() {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            PANICKED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(std::thread::current().id());
            previous(info);
        }));
    });
    let me = std::thread::current().id();
    PANICKED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|id| *id != me);
}

pub fn assert_no_task_panicked() {
    let me = std::thread::current().id();
    let panicked = PANICKED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains(&me);
    assert!(
        !panicked,
        "a task on this test's runtime panicked; its message is printed above"
    );
}

/// Lets the engine's tasks and the store's thread run once more. Waits below loop on a
/// condition with no bound; how long a step takes never decides a result.
pub async fn yield_once() {
    assert_no_task_panicked();
    tokio::time::sleep(Duration::from_millis(1)).await;
}

// --- The fleet as the armed guard sees it -----------------------------------------------------

/// How the GCS last saw a vehicle. A vehicle never set is unknown to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    Disarmed,
    Armed,
    /// Disarmed, observed longer ago than the guard trusts.
    Stale,
    /// Disarmed and fresh, with no live route.
    LinkLost,
    /// Disarmed and fresh, heard from two devices at once.
    Conflict,
}

/// A clock that never moves, so an observation stays as fresh as it was made however slow the
/// machine is.
struct FrozenClock(Stamp);

impl Clock for FrozenClock {
    fn now(&self) -> Stamp {
        self.0
    }
}

/// What a guard check sets before it reads the fleet.
type CheckHook = Arc<dyn Fn() -> Vec<(u8, Seen)> + Send + Sync>;

pub struct Fleet {
    now: Stamp,
    seen: Mutex<BTreeMap<u8, Seen>>,
    snapshot: watch::Sender<FleetSnapshot>,
    before_check: Mutex<Option<CheckHook>>,
}

fn route() -> RouteSummary {
    RouteSummary {
        link: LinkId::new(1),
        autopilot_component: 1,
        priority: Priority(10),
        signed: false,
    }
}

impl Fleet {
    pub fn new() -> Arc<Fleet> {
        let real = Stamp::now();
        let ahead = Duration::from_secs(60);
        Arc::new(Fleet {
            now: Stamp {
                wall: real.wall + ahead,
                mono: real.mono + ahead,
            },
            seen: Mutex::new(BTreeMap::new()),
            snapshot: watch::channel(FleetSnapshot::default()).0,
            before_check: Mutex::new(None),
        })
    }

    /// Runs `hook` at the start of every guard check, before the check reads the fleet. Each
    /// `(id, seen)` it answers is set first, so that very check sees it.
    pub fn before_check(&self, hook: impl Fn() -> Vec<(u8, Seen)> + Send + Sync + 'static) {
        *self.before_check.lock().unwrap() = Some(Arc::new(hook));
    }

    pub fn guard(self: &Arc<Self>) -> ArmedGuard {
        ArmedGuard::new(self.clone(), Arc::new(FrozenClock(self.now)))
    }

    pub fn set(&self, id: u8, seen: Seen) {
        self.seen.lock().unwrap().insert(id, seen);
        self.publish();
    }

    pub fn forget(&self, id: u8) {
        self.seen.lock().unwrap().remove(&id);
        self.publish();
    }

    fn vehicle(&self, id: u8, seen: Seen) -> VehicleSnapshot {
        let now = self.now;
        let ago = Duration::from_secs(10);
        let long_ago = Stamp {
            wall: now.wall - ago,
            mono: now.mono - ago,
        };
        let (armed, at) = match seen {
            Seen::Armed => (Armed::Armed, now),
            Seen::Stale => (Armed::Disarmed, long_ago),
            Seen::Disarmed | Seen::LinkLost | Seen::Conflict => (Armed::Disarmed, now),
        };
        let link = match seen {
            Seen::LinkLost => LinkState::Lost {
                since: now,
                last_route: route(),
            },
            _ => LinkState::Alive {
                route: route(),
                last_heartbeat: now,
            },
        };
        let identity = match seen {
            Seen::Conflict => IdentityState::Conflict {
                links: vec![LinkId::new(1), LinkId::new(2)],
            },
            _ => IdentityState::Ok,
        };
        VehicleSnapshot {
            armed: Fresh::observed((armed, ArmedBasis::Telemetry), at),
            ..VehicleSnapshot::unobserved(
                sysid(id),
                VehicleOrigin::Real,
                link,
                identity,
                Availabilities::from_fn(|_| Availability::Allowed),
                now,
            )
        }
    }

    fn publish(&self) {
        let seen = self.seen.lock().unwrap().clone();
        let fleet: BTreeMap<_, _> = seen
            .into_iter()
            .map(|(id, seen)| (sysid(id), Arc::new(self.vehicle(id, seen))))
            .collect();
        self.snapshot.send_replace(Arc::new(fleet));
    }
}

impl VehicleStates for Fleet {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.snapshot.borrow().get(&sysid).cloned()
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        let hook = self.before_check.lock().unwrap().clone();
        if let Some(hook) = hook {
            for (id, seen) in hook() {
                self.set(id, seen);
            }
        }
        self.snapshot.subscribe()
    }
}

// --- The fake agent ---------------------------------------------------------------------------

/// One request a vehicle's agent received, in arrival order across all vehicles.
#[derive(Debug, Clone)]
pub enum Call {
    Submit {
        sysid: u8,
        request: Box<DeployRequest>,
    },
    Jobs {
        sysid: u8,
        workload: String,
    },
    Activate {
        sysid: u8,
        job_id: String,
    },
    Cancel {
        sysid: u8,
        job_id: String,
    },
    Rollback {
        sysid: u8,
        request: Box<RollbackRequest>,
    },
}

impl Call {
    pub fn sysid(&self) -> u8 {
        match self {
            Call::Submit { sysid, .. }
            | Call::Jobs { sysid, .. }
            | Call::Activate { sysid, .. }
            | Call::Cancel { sysid, .. }
            | Call::Rollback { sysid, .. } => *sysid,
        }
    }

    pub fn is_cancel(&self) -> bool {
        matches!(self, Call::Cancel { .. })
    }

    pub fn is_rollback(&self) -> bool {
        matches!(self, Call::Rollback { .. })
    }

    pub fn is_activate(&self) -> bool {
        matches!(self, Call::Activate { .. })
    }
}

/// How the agent answers a submit it has not seen before. A request id it already holds is
/// answered from that job first, as the drone's agent does.
#[derive(Debug, Clone)]
pub enum SubmitAnswer {
    /// Takes the job, which is then in this state.
    Accept(&'static str),
    /// Refuses with this error code and detail.
    Refuse(&'static str, &'static str),
    /// The request never arrived.
    LoseRequest,
    /// Takes the job in this state, and the answer is lost.
    LoseReply(&'static str),
}

#[derive(Debug, Clone)]
pub enum ActivateAnswer {
    /// Switches; the job is then in this state.
    Accept(&'static str),
    /// Refuses with this error code.
    Refuse(&'static str),
    /// Switches to this state, and the answer is lost.
    LoseReply(&'static str),
}

/// How the agent answers a cancel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelAnswer {
    /// As the drone's agent: cancels a job that has not switched, answers a job that ended
    /// before the switch as it stands, `already_switched` after the switch, and
    /// `job_not_found` for a job it does not hold.
    Agent,
    /// The request never arrived.
    Unreachable,
    /// Refuses with `already_switched`, whatever the job's state.
    AlreadySwitched,
}

/// The states in which the drone's agent takes a cancel of a rollback job
/// (`ROLLBACK_CANCELABLE_STATES`).
const ROLLBACK_CANCELABLE: &[&str] = &["accepted", "preflight", "waiting_ground"];

#[derive(Debug, Clone)]
struct AgentJob {
    /// `model_deploy` or `model_rollback`.
    kind: &'static str,
    job_id: String,
    request_id: String,
    workload: String,
    release_digest: String,
    state: String,
    reason: Option<String>,
    detail: String,
}

struct AgentVehicle {
    job: Option<AgentJob>,
    submit_once: VecDeque<SubmitAnswer>,
    submit: SubmitAnswer,
    activate_once: VecDeque<ActivateAnswer>,
    activate: ActivateAnswer,
    /// States the next `jobs` reads show instead of the job's own, as a read that raced a
    /// change would.
    stale_reads: VecDeque<&'static str>,
    rollback_once: VecDeque<SubmitAnswer>,
    rollback: SubmitAnswer,
    cancel: CancelAnswer,
}

impl Default for AgentVehicle {
    fn default() -> Self {
        AgentVehicle {
            job: None,
            submit_once: VecDeque::new(),
            submit: SubmitAnswer::Accept("downloading"),
            activate_once: VecDeque::new(),
            activate: ActivateAnswer::Accept("committed"),
            stale_reads: VecDeque::new(),
            rollback_once: VecDeque::new(),
            rollback: SubmitAnswer::Accept("accepted"),
            cancel: CancelAnswer::Agent,
        }
    }
}

type Hook = Arc<dyn Fn(&Call) + Send + Sync>;

/// A `jobs` read held at the agent until the test lets it go.
pub struct HeldRead {
    pub entered: Arc<Notify>,
    release: Option<oneshot::Sender<()>>,
}

impl HeldRead {
    /// Waits until the held request arrived at the agent, failing if a task panicked first.
    pub async fn arrived(&self) {
        loop {
            tokio::select! {
                () = self.entered.notified() => return,
                () = yield_once() => {}
            }
        }
    }

    pub fn release(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
    }
}

struct Hold {
    sysid: u8,
    entered: Arc<Notify>,
    release: oneshot::Receiver<()>,
}

#[derive(Default)]
pub struct FakeAgent {
    vehicles: Mutex<HashMap<u8, AgentVehicle>>,
    calls: Mutex<Vec<Call>>,
    changed: Notify,
    hook: Mutex<Option<Hook>>,
    hold: Mutex<Option<Hold>>,
    send_hold: Mutex<Option<Hold>>,
    /// While set and not yet open, every cancel waits after it was recorded.
    cancel_gate: Mutex<Option<watch::Receiver<bool>>>,
    next_job: Mutex<u32>,
}

/// Cancels held at the agent until [`HeldCancels::release`].
pub struct HeldCancels(watch::Sender<bool>);

impl HeldCancels {
    pub fn release(&self) {
        let _ = self.0.send(true);
    }
}

fn status(job: &AgentJob) -> DeployJobStatus {
    let stage = match serde_json::from_value::<AgentState>(json!(job.state)) {
        Ok(state) => state.stage().map_or("probation", |stage| stage.as_str()),
        Err(_) => job.state.as_str(),
    };
    serde_json::from_value(json!({
        "job_id": job.job_id,
        "request_id": job.request_id,
        "kind": job.kind,
        "workload": job.workload,
        "release_digest": job.release_digest,
        "state": job.state,
        "stage": stage,
        "reason": job.reason,
        "detail": job.detail,
        "created_at": "2026-12-11T00:00:00Z",
        "updated_at": "2026-12-11T00:00:00Z",
        "history": [],
    }))
    .expect("a job status the agent would send")
}

fn word<T: serde::de::DeserializeOwned>(text: &str) -> Word<T> {
    serde_json::from_value(json!(text)).unwrap()
}

fn refused(code: &str, detail: &str) -> AgentError {
    AgentError::Refused {
        code: word::<DeployRefusal>(code),
        detail: detail.to_owned(),
    }
}

impl FakeAgent {
    pub fn new() -> Arc<FakeAgent> {
        Arc::new(FakeAgent::default())
    }

    fn with<T>(&self, id: u8, f: impl FnOnce(&mut AgentVehicle) -> T) -> T {
        f(self.vehicles.lock().unwrap().entry(id).or_default())
    }

    /// How every later new submit to `id` is answered.
    pub fn on_submit(&self, id: u8, answer: SubmitAnswer) {
        self.with(id, |vehicle| vehicle.submit = answer);
    }

    /// How the next new submit to `id` is answered, before [`Self::on_submit`]'s answer.
    pub fn once_submit(&self, id: u8, answer: SubmitAnswer) {
        self.with(id, |vehicle| vehicle.submit_once.push_back(answer));
    }

    pub fn on_activate(&self, id: u8, answer: ActivateAnswer) {
        self.with(id, |vehicle| vehicle.activate = answer);
    }

    pub fn once_activate(&self, id: u8, answer: ActivateAnswer) {
        self.with(id, |vehicle| vehicle.activate_once.push_back(answer));
    }

    /// Moves `id`'s job to `state` with this reason and detail.
    pub fn set_state(&self, id: u8, state: &str) {
        self.end(id, state, None, "");
    }

    pub fn end(&self, id: u8, state: &str, reason: Option<&str>, detail: &str) {
        self.with(id, |vehicle| {
            let job = vehicle.job.as_mut().expect("the vehicle holds a job");
            job.state = state.to_owned();
            job.reason = reason.map(str::to_owned);
            job.detail = detail.to_owned();
        });
    }

    pub fn state(&self, id: u8) -> Option<String> {
        self.with(id, |vehicle| {
            vehicle.job.as_ref().map(|job| job.state.clone())
        })
    }

    /// How every later new rollback to `id` is answered. A request id the agent already holds
    /// is answered from that job first.
    pub fn on_rollback(&self, id: u8, answer: SubmitAnswer) {
        self.with(id, |vehicle| vehicle.rollback = answer);
    }

    pub fn once_rollback(&self, id: u8, answer: SubmitAnswer) {
        self.with(id, |vehicle| vehicle.rollback_once.push_back(answer));
    }

    pub fn on_cancel(&self, id: u8, answer: CancelAnswer) {
        self.with(id, |vehicle| vehicle.cancel = answer);
    }

    /// Drops `id`'s job, so the agent no longer lists it.
    pub fn forget(&self, id: u8) {
        self.with(id, |vehicle| vehicle.job = None);
    }

    pub fn reason(&self, id: u8) -> Option<String> {
        self.with(id, |vehicle| {
            vehicle.job.as_ref().and_then(|job| job.reason.clone())
        })
    }

    pub fn stale_read(&self, id: u8, state: &'static str) {
        self.with(id, |vehicle| vehicle.stale_reads.push_back(state));
    }

    /// Runs `hook` at the start of every request, before the agent answers it.
    pub fn hook(&self, hook: impl Fn(&Call) + Send + Sync + 'static) {
        *self.hook.lock().unwrap() = Some(Arc::new(hook));
    }

    /// Holds the next `jobs` read of `id` at the agent. The read answers with the job as it
    /// stands once released.
    pub fn hold_next_read(&self, id: u8) -> HeldRead {
        let entered = Arc::new(Notify::new());
        let (release, receiver) = oneshot::channel();
        *self.hold.lock().unwrap() = Some(Hold {
            sysid: id,
            entered: entered.clone(),
            release: receiver,
        });
        HeldRead {
            entered,
            release: Some(release),
        }
    }

    /// Holds every cancel at the agent, after it was recorded and before it is answered, until
    /// released. Once released each is answered as the agent then stands.
    pub fn hold_cancels(&self) -> HeldCancels {
        let (open, gate) = watch::channel(false);
        *self.cancel_gate.lock().unwrap() = Some(gate);
        HeldCancels(open)
    }

    /// Holds the next submit or rollback to `id` at the agent, after it was recorded and
    /// before it is answered. Once released it is answered as the agent then stands.
    pub fn hold_next_send(&self, id: u8) -> HeldRead {
        let entered = Arc::new(Notify::new());
        let (release, receiver) = oneshot::channel();
        *self.send_hold.lock().unwrap() = Some(Hold {
            sysid: id,
            entered: entered.clone(),
            release: receiver,
        });
        HeldRead {
            entered,
            release: Some(release),
        }
    }

    fn take_send_hold(&self, id: u8) -> Option<Hold> {
        let mut hold = self.send_hold.lock().unwrap();
        match hold.as_ref() {
            Some(held) if held.sysid == id => hold.take(),
            _ => None,
        }
    }

    pub fn rollbacks(&self, id: u8) -> Vec<RollbackRequest> {
        self.calls_to(id)
            .into_iter()
            .filter_map(|call| match call {
                Call::Rollback { request, .. } => Some(*request),
                _ => None,
            })
            .collect()
    }

    pub fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    pub fn calls_to(&self, id: u8) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|call| call.sysid() == id)
            .collect()
    }

    pub fn submits(&self, id: u8) -> Vec<DeployRequest> {
        self.calls_to(id)
            .into_iter()
            .filter_map(|call| match call {
                Call::Submit { request, .. } => Some(*request),
                _ => None,
            })
            .collect()
    }

    pub fn reads(&self, id: u8) -> usize {
        self.count(id, |call| matches!(call, Call::Jobs { .. }))
    }

    pub fn activates(&self, id: u8) -> usize {
        self.count(id, Call::is_activate)
    }

    pub fn cancels(&self, id: u8) -> usize {
        self.count(id, |call| matches!(call, Call::Cancel { .. }))
    }

    fn count(&self, id: u8, which: impl Fn(&Call) -> bool) -> usize {
        self.calls_to(id).iter().filter(|call| which(call)).count()
    }

    /// Waits until the calls so far satisfy `done`.
    pub async fn until(&self, done: impl Fn(&[Call]) -> bool) {
        loop {
            let changed = self.changed.notified();
            if done(&self.calls.lock().unwrap()) {
                return;
            }
            assert_no_task_panicked();
            tokio::select! {
                () = changed => {}
                () = yield_once() => {}
            }
        }
    }

    /// Waits until `id`'s job has been read `count` times in all.
    pub async fn until_reads(&self, id: u8, count: usize) {
        self.until(|calls| {
            calls
                .iter()
                .filter(|call| call.sysid() == id && matches!(call, Call::Jobs { .. }))
                .count()
                >= count
        })
        .await;
    }

    fn record(&self, call: Call) {
        let hook = self.hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(&call);
        }
        self.calls.lock().unwrap().push(call);
        self.changed.notify_waiters();
    }

    fn job_id(&self, id: u8) -> String {
        let mut next = self.next_job.lock().unwrap();
        *next += 1;
        format!("agent-{id}-{next}")
    }
}

impl AiDeployAgent for FakeAgent {
    fn submit(
        &self,
        sysid: Sysid,
        request: DeployRequest,
    ) -> BoxFuture<'_, Result<AgentAccepted, AgentError>> {
        let id = sysid.get();
        self.record(Call::Submit {
            sysid: id,
            request: Box::new(request.clone()),
        });
        let fresh_id = self.job_id(id);
        let hold = self.take_send_hold(id);
        Box::pin(async move {
            if let Some(hold) = hold {
                hold.entered.notify_one();
                let _ = hold.release.await;
            }
            self.answer_submit(id, &fresh_id, &request)
        })
    }

    fn jobs(
        &self,
        sysid: Sysid,
        workload: String,
    ) -> BoxFuture<'_, Result<Vec<DeployJobStatus>, AgentError>> {
        self.read_jobs(sysid, workload)
    }

    fn activate(
        &self,
        sysid: Sysid,
        job_id: String,
    ) -> BoxFuture<'_, Result<AgentAccepted, AgentError>> {
        self.answer_activate(sysid, &job_id)
    }

    fn cancel(&self, sysid: Sysid, job_id: String) -> BoxFuture<'_, Result<(), AgentError>> {
        self.answer_cancel(sysid, &job_id)
    }
}

impl AiRollbackAgent for FakeAgent {
    fn rollback(
        &self,
        sysid: Sysid,
        request: RollbackRequest,
    ) -> BoxFuture<'_, Result<AgentAccepted, AgentError>> {
        let id = sysid.get();
        self.record(Call::Rollback {
            sysid: id,
            request: Box::new(request.clone()),
        });
        let fresh_id = self.job_id(id);
        let hold = self.take_send_hold(id);
        Box::pin(async move {
            if let Some(hold) = hold {
                hold.entered.notify_one();
                let _ = hold.release.await;
            }
            self.with(id, |vehicle| {
                if let Some(job) = &vehicle.job
                    && job.request_id == request.request_id.as_str()
                {
                    return Ok(AgentAccepted {
                        job_id: job.job_id.clone(),
                        state: word(&job.state),
                    });
                }
                let answer = vehicle
                    .rollback_once
                    .pop_front()
                    .unwrap_or_else(|| vehicle.rollback.clone());
                let take = |state: &str| AgentJob {
                    kind: "model_rollback",
                    job_id: fresh_id.clone(),
                    request_id: request.request_id.as_str().to_owned(),
                    workload: request.workload.clone(),
                    release_digest: String::new(),
                    state: state.to_owned(),
                    reason: None,
                    detail: String::new(),
                };
                match answer {
                    SubmitAnswer::Accept(state) => {
                        vehicle.job = Some(take(state));
                        Ok(AgentAccepted {
                            job_id: fresh_id.clone(),
                            state: word(state),
                        })
                    }
                    SubmitAnswer::Refuse(code, detail) => Err(refused(code, detail)),
                    SubmitAnswer::LoseRequest => Err(AgentError::Unreachable),
                    SubmitAnswer::LoseReply(state) => {
                        vehicle.job = Some(take(state));
                        Err(AgentError::Unreachable)
                    }
                }
            })
        })
    }
}

impl FakeAgent {
    fn answer_submit(
        &self,
        id: u8,
        fresh_id: &str,
        request: &DeployRequest,
    ) -> Result<AgentAccepted, AgentError> {
        self.with(id, |vehicle| {
            if let Some(job) = &vehicle.job
                && job.request_id == request.request_id.as_str()
            {
                return Ok(AgentAccepted {
                    job_id: job.job_id.clone(),
                    state: word(&job.state),
                });
            }
            let answer = vehicle
                .submit_once
                .pop_front()
                .unwrap_or_else(|| vehicle.submit.clone());
            let take = |state: &str| AgentJob {
                kind: "model_deploy",
                job_id: fresh_id.to_owned(),
                request_id: request.request_id.as_str().to_owned(),
                workload: request.workload.clone(),
                release_digest: request.release_digest.clone(),
                state: state.to_owned(),
                reason: None,
                detail: String::new(),
            };
            match answer {
                SubmitAnswer::Accept(state) => {
                    vehicle.job = Some(take(state));
                    Ok(AgentAccepted {
                        job_id: fresh_id.to_owned(),
                        state: word(state),
                    })
                }
                SubmitAnswer::Refuse(code, detail) => Err(refused(code, detail)),
                SubmitAnswer::LoseRequest => Err(AgentError::Unreachable),
                SubmitAnswer::LoseReply(state) => {
                    vehicle.job = Some(take(state));
                    Err(AgentError::Unreachable)
                }
            }
        })
    }

    fn read_jobs(
        &self,
        sysid: Sysid,
        workload: String,
    ) -> BoxFuture<'_, Result<Vec<DeployJobStatus>, AgentError>> {
        let id = sysid.get();
        self.record(Call::Jobs {
            sysid: id,
            workload: workload.clone(),
        });
        let hold = {
            let mut hold = self.hold.lock().unwrap();
            match hold.as_ref() {
                Some(held) if held.sysid == id => hold.take(),
                _ => None,
            }
        };
        Box::pin(async move {
            if let Some(hold) = hold {
                hold.entered.notify_one();
                let _ = hold.release.await;
            }
            let jobs = self.with(id, |vehicle| {
                let stale = vehicle.stale_reads.pop_front();
                vehicle
                    .job
                    .iter()
                    .filter(|job| job.workload == workload)
                    .map(|job| {
                        let mut shown = job.clone();
                        if let Some(state) = stale {
                            shown.state = state.to_owned();
                        }
                        status(&shown)
                    })
                    .collect()
            });
            Ok(jobs)
        })
    }

    fn answer_activate(
        &self,
        sysid: Sysid,
        job_id: &str,
    ) -> BoxFuture<'_, Result<AgentAccepted, AgentError>> {
        let id = sysid.get();
        self.record(Call::Activate {
            sysid: id,
            job_id: job_id.to_owned(),
        });
        let answer = self.with(id, |vehicle| {
            let Some(job) = vehicle.job.as_mut().filter(|job| job.job_id == job_id) else {
                return Err(refused("job_not_found", ""));
            };
            if job.state != "staged" {
                return Err(refused("not_staged", ""));
            }
            let answer = vehicle
                .activate_once
                .pop_front()
                .unwrap_or_else(|| vehicle.activate.clone());
            match answer {
                ActivateAnswer::Accept(state) => {
                    job.state = state.to_owned();
                    Ok(AgentAccepted {
                        job_id: job.job_id.clone(),
                        state: word(state),
                    })
                }
                ActivateAnswer::Refuse(code) => Err(refused(code, "")),
                ActivateAnswer::LoseReply(state) => {
                    job.state = state.to_owned();
                    Err(AgentError::Unreachable)
                }
            }
        });
        Box::pin(async move { answer })
    }

    fn answer_cancel(&self, sysid: Sysid, job_id: &str) -> BoxFuture<'_, Result<(), AgentError>> {
        let id = sysid.get();
        self.record(Call::Cancel {
            sysid: id,
            job_id: job_id.to_owned(),
        });
        let gate = self.cancel_gate.lock().unwrap().clone();
        let job_id = job_id.to_owned();
        Box::pin(async move {
            if let Some(mut gate) = gate {
                let _ = gate.wait_for(|open| *open).await;
            }
            self.cancel_now(id, &job_id)
        })
    }

    fn cancel_now(&self, id: u8, job_id: &str) -> Result<(), AgentError> {
        self.with(id, |vehicle| {
            match vehicle.cancel {
                CancelAnswer::Agent => {}
                CancelAnswer::Unreachable => return Err(AgentError::Unreachable),
                CancelAnswer::AlreadySwitched => return Err(refused("already_switched", "")),
            }
            let Some(job) = vehicle.job.as_mut().filter(|job| job.job_id == job_id) else {
                return Err(refused("job_not_found", ""));
            };
            if job.state == "canceled" || job.state == "failed" {
                return Ok(());
            }
            let cancelable = if job.kind == "model_rollback" {
                ROLLBACK_CANCELABLE.contains(&job.state.as_str())
            } else {
                serde_json::from_value::<AgentState>(json!(job.state))
                    .is_ok_and(AgentState::is_cancelable)
            };
            if !cancelable {
                return Err(refused("already_switched", ""));
            }
            job.state = "canceled".to_owned();
            Ok(())
        })
    }
}

// --- The fake model registry ------------------------------------------------------------------

type GateAnswer = Result<ApprovalState, ModelGateError>;

#[derive(Default)]
pub struct FakeGate {
    answers: Mutex<HashMap<(String, Option<ModelTarget>), GateAnswer>>,
    packages: Mutex<HashMap<String, ModelPackage>>,
    calls: Mutex<Vec<(String, ModelTarget)>>,
    hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl FakeGate {
    pub fn new() -> Arc<FakeGate> {
        Arc::new(FakeGate::default())
    }

    /// How the gate answers for `model` to any target.
    pub fn set(&self, model: &str, answer: GateAnswer) {
        let mut answers = self.answers.lock().unwrap();
        answers.retain(|(sha, _), _| sha != model);
        answers.insert((model.to_owned(), None), answer);
    }

    /// How the gate answers for `model` to `target`, over [`Self::set`].
    pub fn set_for(&self, model: &str, target: ModelTarget, answer: GateAnswer) {
        self.answers
            .lock()
            .unwrap()
            .insert((model.to_owned(), Some(target)), answer);
    }

    pub fn register(&self, model: &str, package: ModelPackage) {
        self.packages
            .lock()
            .unwrap()
            .insert(model.to_owned(), package);
    }

    pub fn calls(&self) -> Vec<(String, ModelTarget)> {
        self.calls.lock().unwrap().clone()
    }

    pub fn calls_for(&self, model: &str) -> usize {
        self.calls().iter().filter(|(sha, _)| sha == model).count()
    }

    /// Runs `hook` at the start of every gate call.
    pub fn hook(&self, hook: impl Fn() + Send + Sync + 'static) {
        *self.hook.lock().unwrap() = Some(Arc::new(hook));
    }
}

impl ModelGate for FakeGate {
    fn gate(
        &self,
        model_sha256: String,
        target: ModelTarget,
    ) -> BoxFuture<'_, Result<ApprovalState, ModelGateError>> {
        let hook = self.hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook();
        }
        self.calls
            .lock()
            .unwrap()
            .push((model_sha256.clone(), target));
        let answers = self.answers.lock().unwrap();
        let answer = answers
            .get(&(model_sha256.clone(), Some(target)))
            .or_else(|| answers.get(&(model_sha256, None)))
            .copied()
            .unwrap_or(Err(ModelGateError::UnknownModel));
        Box::pin(async move { answer })
    }

    fn package(
        &self,
        model_sha256: String,
    ) -> BoxFuture<'_, Result<Option<ModelPackage>, ModelGateError>> {
        let package = self.packages.lock().unwrap().get(&model_sha256).cloned();
        Box::pin(async move { Ok(package) })
    }
}

// --- Releases ---------------------------------------------------------------------------------

/// A model as an `ai_model` job carries it: the payload and the two files a vehicle downloads.
#[derive(Debug, Clone)]
pub struct Model {
    pub sha256: String,
    pub payload: AiModelPayload,
    pub artifacts: Vec<Artifact>,
}

/// Writes a release bundle and blob for `name` under `dir`. The engine hashes them at start;
/// the fake agent never downloads them.
pub fn model(dir: &Path, name: &str, approval_state: ApprovalState) -> Model {
    let blob = format!("onnx bytes of {name}").into_bytes();
    let bundle = format!("release bundle of {name}").into_bytes();
    let blob_path = dir.join(format!("{name}.onnx"));
    let bundle_path = dir.join(format!("{name}.dxrelease"));
    std::fs::write(&blob_path, &blob).unwrap();
    std::fs::write(&bundle_path, &bundle).unwrap();
    let payload = AiModelPayload {
        model_sha256: sha256_hex(format!("package {name}").as_bytes()),
        workload: WORKLOAD.to_owned(),
        release_digest: sha256_hex(format!("release document {name}").as_bytes()),
        release_sha256: sha256_hex(&bundle),
        release_size: bundle.len() as u64,
        blob_sha256: sha256_hex(&blob),
        blob_size: blob.len() as u64,
        approval_state,
        max_kbps: 750,
    };
    let artifacts = vec![
        Artifact {
            route: TransferRoute::AiRelease,
            name: payload.release_digest.clone(),
            sha256: payload.release_sha256.clone(),
            size: payload.release_size,
            path: bundle_path,
        },
        Artifact {
            route: TransferRoute::AiBlob,
            name: payload.blob_sha256.clone(),
            sha256: payload.blob_sha256.clone(),
            size: payload.blob_size,
            path: blob_path,
        },
    ];
    Model {
        sha256: payload.model_sha256.clone(),
        payload,
        artifacts,
    }
}

/// A `.dxmodel` package: a deflated zip of `model.onnx`, `manifest.json`, `labels.txt`,
/// `signature.json` and one test asset, as Studio writes it. `drop` leaves an entry out and
/// `manifest` replaces the manifest's bytes.
pub fn dxmodel(onnx: &[u8], drop: Option<&str>, manifest: Option<&[u8]>) -> Vec<u8> {
    let manifest_json = json!({
        "schema": "dxmodel/1",
        "name": "detector",
        "version": "1.0.0",
        "capability": WORKLOAD,
        "input": { "width": 640, "height": 640 },
    })
    .to_string();
    let entries: Vec<(&str, Vec<u8>)> = vec![
        ("model.onnx", onnx.to_vec()),
        (
            "manifest.json",
            manifest.map_or_else(|| manifest_json.into_bytes(), <[u8]>::to_vec),
        ),
        ("labels.txt", b"person\ncar\n".to_vec()),
        (
            "signature.json",
            br#"{"key_id":"studio-1","signature":"c2lnbmVk"}"#.to_vec(),
        ),
        ("test/sample.jpg", b"\xff\xd8\xff test image".to_vec()),
    ];
    let mut out = std::io::Cursor::new(Vec::new());
    let mut zip = zip::ZipWriter::new(&mut out);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, data) in entries {
        if Some(name) == drop {
            continue;
        }
        zip.start_file(name, options).unwrap();
        zip.write_all(&data).unwrap();
    }
    zip.finish().unwrap();
    out.into_inner()
}

// --- The GCS ----------------------------------------------------------------------------------

pub fn policy(max_failures: u32) -> RolloutPolicy {
    RolloutPolicy {
        strategy: Strategy::AllAtOnce,
        max_concurrent: NonZeroU32::new(16).unwrap(),
        max_failures,
        scheduled_at: None,
    }
}

/// A sim vehicle whose companion is on another PC, which the listener serves.
pub fn sim_pc() -> TransferTarget {
    TransferTarget::Sim {
        host: "192.0.2.10".parse::<IpAddr>().unwrap(),
    }
}

/// Registered vehicles as the rollback route reads them. A vehicle not set is not registered.
#[derive(Default)]
pub struct FakeVehicles {
    vehicles: Mutex<HashMap<u8, RollbackVehicle>>,
}

impl FakeVehicles {
    /// A registered vehicle whose cached report names `active` and `previous` for the workload.
    pub fn register(&self, id: u8, paired: bool, active: Option<&str>, previous: Option<&str>) {
        self.vehicles.lock().unwrap().insert(
            id,
            RollbackVehicle {
                sysid: sysid(id),
                transfer: TransferTarget::Real,
                paired,
                active: active.map(str::to_owned),
                previous: previous.map(str::to_owned),
            },
        );
    }
}

impl RollbackVehicles for FakeVehicles {
    fn vehicle(&self, sysid: Sysid, _workload: String) -> BoxFuture<'_, Option<RollbackVehicle>> {
        let found = self.vehicles.lock().unwrap().get(&sysid.get()).cloned();
        Box::pin(async move { found })
    }
}

/// A kind that is neither `ai_model` nor `ai_rollback`: its vehicle takes the job and works on it
/// until the test ends.
pub struct ParkedKind;

pub const PARKED: &str = "parked";

impl JobKindSpec for ParkedKind {
    fn name(&self) -> &'static str {
        PARKED
    }

    fn gate(&self, _: &Job) -> Gate {
        Gate::Staged(GuardSite::AiActivate)
    }

    fn dispatch<'a>(&'a self, _: Dispatch<'a>) -> BoxFuture<'a, Result<Progress, DispatchError>> {
        Box::pin(async {
            Ok(Progress::Working {
                word: PARKED.into(),
                holds_slot: false,
            })
        })
    }

    fn observe<'a>(&'a self, _: &'a Job) -> BoxFuture<'a, Result<Progress, ObserveError>> {
        Box::pin(async {
            Ok(Progress::Working {
                word: PARKED.into(),
                holds_slot: false,
            })
        })
    }

    fn poll_interval(&self) -> Duration {
        POLL
    }
}

pub struct World {
    pub dir: PathBuf,
    pub store: Store,
    pub fleet: Arc<Fleet>,
    pub agent: Arc<FakeAgent>,
    pub gate: Arc<FakeGate>,
    pub transfer: Transfer,
    pub engine: Engine,
    pub vehicles: Arc<FakeVehicles>,
    /// The engine's control routes and the rollback route, built on first use.
    control: OnceLock<Router>,
}

impl World {
    /// A GCS on `dir`, opening the store found there. The listener binds 127.0.0.1 only.
    pub async fn open(
        dir: &Path,
        fleet: Arc<Fleet>,
        agent: Arc<FakeAgent>,
        gate: Arc<FakeGate>,
    ) -> World {
        World::open_with(dir, fleet, agent, gate, Vec::new()).await
    }

    /// As [`Self::open`], with `extra` kinds beside `ai_model` and `ai_rollback`.
    pub async fn open_with(
        dir: &Path,
        fleet: Arc<Fleet>,
        agent: Arc<FakeAgent>,
        gate: Arc<FakeGate>,
        extra: Vec<Arc<dyn JobKindSpec>>,
    ) -> World {
        watch_panics();
        let store = Store::open(&dir.join("gcs.db")).unwrap();
        store
            .migrate(&[simi_http::MIGRATIONS, fleet_deploy::MIGRATIONS])
            .await
            .unwrap();
        let (identity, _) = GcsIdentity::load_or_create(&dir.join("gcs-identity.key")).unwrap();
        let transfer = Transfer::new(
            store.clone(),
            Arc::new(SystemClock),
            TransferConfig {
                binds: vec!["127.0.0.1:0".parse().unwrap()],
                advertised: Some("127.0.0.1".parse().unwrap()),
            },
        );
        transfer.serve(Arc::new(identity.tls_server_config()));
        while transfer.base_url_for(TransferTarget::Real).is_none() {
            yield_once().await;
        }
        let kind = AiModelKind::new(agent.clone(), gate.clone(), POLL);
        let rollback = AiRollbackKind::new(agent.clone(), agent.clone(), POLL);
        let mut kinds: Vec<Arc<dyn JobKindSpec>> = vec![Arc::new(kind), Arc::new(rollback)];
        kinds.extend(extra);
        let engine = Engine::open(EngineParts {
            store: store.clone(),
            guard: fleet.guard(),
            clock: Arc::new(SystemClock),
            transfer: transfer.clone(),
            kinds,
        })
        .await
        .unwrap();
        World {
            dir: dir.to_owned(),
            store,
            fleet,
            agent,
            gate,
            transfer,
            engine,
            vehicles: Arc::new(FakeVehicles::default()),
            control: OnceLock::new(),
        }
    }

    /// Starts a rollout of `kind` straight on the engine, one job per `(sysid, payload)`.
    pub async fn start_kind(
        &self,
        kind: &str,
        policy: RolloutPolicy,
        targets: &[(u8, Value)],
    ) -> RolloutId {
        self.engine
            .start(NewRollout {
                kind: kind.to_owned(),
                policy,
                targets: targets
                    .iter()
                    .map(|(id, payload)| Target {
                        sysid: sysid(*id),
                        transfer: TransferTarget::Real,
                        payload: payload.clone(),
                        artifacts: Vec::new(),
                    })
                    .collect(),
                created_by: "user:admin".into(),
            })
            .await
            .unwrap()
    }

    /// A one-job `ai_rollback` rollout for `id`, started straight on the engine.
    pub async fn start_rollback(&self, id: u8) -> RolloutId {
        let payload = AiRollbackPayload {
            workload: WORKLOAD.to_owned(),
            from_release: Some("release-b".to_owned()),
            to_release: Some("release-a".to_owned()),
        };
        self.start_kind(
            fleet_deploy::kinds::ai_rollback::KIND,
            policy(0),
            &[(id, serde_json::to_value(payload).unwrap())],
        )
        .await
    }

    fn control_router(&self) -> Router {
        self.control
            .get_or_init(|| {
                let rollbacks = AiRollbacks::new(
                    self.engine.clone(),
                    self.vehicles.clone(),
                    self.fleet.guard(),
                );
                Api::new(ApiContext::new(self.store.clone(), Arc::new(FakeAuth)))
                    .nest(PREFIX, self.engine.routes())
                    .nest(PREFIX, rollbacks.routes())
                    .into_parts()
                    .0
            })
            .clone()
    }

    /// One request to the control routes as `actor`.
    pub async fn control(
        &self,
        actor: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        call(self.control_router(), actor, method, path, body).await
    }

    /// The params of every audit row of `kind`, oldest first, with the row's result.
    pub async fn audits(&self, kind: &'static str) -> Vec<(Value, String)> {
        self.store
            .read(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT params_json, result FROM audit_events WHERE kind = ?1 ORDER BY id",
                )?;
                let rows = statement
                    .query_map([kind], |row| {
                        let params: String = row.get(0)?;
                        Ok((serde_json::from_str(&params).unwrap(), row.get(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
    }

    /// Runs one SQL statement with no parameters straight against the store.
    pub async fn sql(&self, sql: &'static str) -> usize {
        self.store
            .write(Durability::Normal, move |tx| {
                Ok::<_, StoreError>(tx.execute(sql, [])?)
            })
            .await
            .unwrap()
    }

    /// The job as the store has it.
    pub async fn job(&self, id: &JobId) -> Job {
        let jobs = self.all_jobs().await;
        jobs.into_iter()
            .find(|job| &job.id == id)
            .unwrap_or_else(|| panic!("no job {id}"))
    }

    /// Every job of every rollout, by rollout then position.
    pub async fn all_jobs(&self) -> Vec<Job> {
        let ids: Vec<String> = self
            .store
            .read(|conn| {
                let mut statement =
                    conn.prepare("SELECT id FROM rollouts ORDER BY created_at, id")?;
                let rows = statement
                    .query_map([], |row| row.get(0))?
                    .collect::<Result<Vec<String>, _>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap();
        let mut jobs = Vec::new();
        for id in ids {
            let id: RolloutId = serde_json::from_value(Value::String(id)).unwrap();
            jobs.extend(self.view(&id).await.jobs);
        }
        jobs
    }

    pub async fn new(dir: &Path) -> World {
        World::open(dir, Fleet::new(), FakeAgent::new(), FakeGate::new()).await
    }

    /// [`Self::new`] with [`ParkedKind`] beside the AI kinds.
    pub async fn with_parked(dir: &Path) -> World {
        World::open_with(
            dir,
            Fleet::new(),
            FakeAgent::new(),
            FakeGate::new(),
            vec![Arc::new(ParkedKind)],
        )
        .await
    }

    /// A one-job [`ParkedKind`] rollout for `id`, open until the test ends.
    pub async fn start_parked(&self, id: u8) -> RolloutId {
        self.start_kind(PARKED, policy(0), &[(id, json!({}))]).await
    }

    /// A model whose gate answers `approved` to any target.
    pub fn approved(&self, name: &str) -> Model {
        let model = model(&self.dir, name, ApprovalState::Approved);
        self.gate.set(&model.sha256, Ok(ApprovalState::Approved));
        model
    }

    pub async fn start(&self, policy: RolloutPolicy, targets: &[(u8, &Model)]) -> RolloutId {
        self.start_to(
            policy,
            &targets
                .iter()
                .map(|(id, model)| (*id, *model, TransferTarget::Real))
                .collect::<Vec<_>>(),
        )
        .await
    }

    pub async fn start_to(
        &self,
        policy: RolloutPolicy,
        targets: &[(u8, &Model, TransferTarget)],
    ) -> RolloutId {
        self.engine
            .start(NewRollout {
                kind: KIND.to_owned(),
                policy,
                targets: targets
                    .iter()
                    .map(|(id, model, transfer)| Target {
                        sysid: sysid(*id),
                        transfer: *transfer,
                        payload: serde_json::to_value(&model.payload).unwrap(),
                        artifacts: model.artifacts.clone(),
                    })
                    .collect(),
                created_by: "user:admin".into(),
            })
            .await
            .unwrap()
    }

    pub async fn view(&self, id: &RolloutId) -> RolloutView {
        self.engine.rollout(id).await.unwrap().unwrap()
    }

    pub async fn job_of(&self, rollout: &RolloutId, id: u8) -> Job {
        self.view(rollout)
            .await
            .jobs
            .into_iter()
            .find(|job| job.sysid == sysid(id))
            .unwrap()
    }

    /// Waits until `done` holds for the job of `id`, it ends, or the agent has read it `polls`
    /// more times, and answers the job as the store then has it.
    pub async fn settle(
        &self,
        rollout: &RolloutId,
        id: u8,
        polls: usize,
        done: impl Fn(&Job) -> bool,
    ) -> Job {
        let reads = self.agent.reads(id) + polls;
        loop {
            let job = self.job_of(rollout, id).await;
            if done(&job) || job.state.is_terminal() {
                return job;
            }
            if self.agent.reads(id) >= reads {
                return self.job_of(rollout, id).await;
            }
            yield_once().await;
        }
    }

    /// Waits until the job of `id` has been sent at least once and is not being sent now.
    pub async fn after_send(&self, rollout: &RolloutId, id: u8) -> Job {
        loop {
            let job = self.job_of(rollout, id).await;
            let sent = self
                .events(&job.id)
                .await
                .iter()
                .any(|(from, _)| from.as_deref() == Some("dispatching"));
            if sent && job.state != JobState::Dispatching {
                return job;
            }
            yield_once().await;
        }
    }

    /// `(from_state, to_state)` of every event row of `job`, oldest first.
    pub async fn events(&self, job: &JobId) -> Vec<(Option<String>, String)> {
        let job = job.as_str().to_owned();
        self.store
            .read(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT from_state, to_state FROM job_events WHERE job_id = ?1 ORDER BY id",
                )?;
                let rows = statement
                    .query_map([job], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
    }

    pub async fn rollout_count(&self) -> i64 {
        self.store
            .read(|conn| {
                Ok::<_, StoreError>(
                    conn.query_row("SELECT count(*) FROM rollouts", [], |row| row.get(0))?,
                )
            })
            .await
            .unwrap()
    }

    /// Runs one SQL write straight against the store.
    pub async fn execute(&self, sql: &'static str, job: &JobId) -> Result<usize, StoreError> {
        let job = job.as_str().to_owned();
        self.store
            .write(Durability::Normal, move |tx| {
                Ok::<_, StoreError>(tx.execute(sql, [job])?)
            })
            .await
    }
}

// --- The wizard's routes ----------------------------------------------------------------------

pub struct FakeAuth;

impl Authenticator for FakeAuth {
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let actor = headers
            .get("x-test-actor")
            .and_then(|value| value.to_str().ok())
            .map(|name| Actor::User {
                id: if name == OTHER_ADMIN { 2 } else { 1 },
                username: name.to_owned(),
                role: if name == ADMIN || name == OTHER_ADMIN {
                    Role::Admin
                } else {
                    Role::Operator
                },
            });
        Box::pin(async move { Ok(actor) })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

/// Registered vehicles as the preview reads them.
#[derive(Default)]
pub struct FakeFacts {
    pub vehicles: Mutex<Vec<RolloutVehicle>>,
}

impl RolloutFacts for FakeFacts {
    fn vehicles(
        &self,
        _model_sha256: String,
    ) -> BoxFuture<'_, Result<Vec<RolloutVehicle>, FactsUnavailable>> {
        let vehicles = self.vehicles.lock().unwrap().clone();
        Box::pin(async move { Ok(vehicles) })
    }
}

/// A capability report from an agent that deploys, with `free_mb` free and these `deploy`
/// fields. `edit` changes the JSON before it is read.
pub fn report(edit: impl FnOnce(&mut Value)) -> Box<simi_wire::ai::CapabilityReport> {
    let mut body = json!({
        "capabilities": ["ai_deploy", "ai_task_profile", "ai_control"],
        "ai": {
            "schema_version": 1,
            "simulated": false,
            "contracts": ["dx-ai-deploy/1"],
            "storage": { "free_mb": 20_000, "used_mb": 100, "total_mb": 20_100 },
            "workloads": {},
            "deploy": { "version": 1, "active_job_id": null },
        },
    });
    edit(&mut body);
    Box::new(serde_json::from_value(body).unwrap())
}

/// A paired vehicle with a fresh report, compatible with the model.
pub fn vehicle(id: u8, transfer: TransferTarget) -> RolloutVehicle {
    RolloutVehicle {
        sysid: sysid(id),
        name: Some(format!("Survey-{id}")),
        transfer,
        paired: true,
        agent: AgentFacts::Seen {
            report: report(|_| {}),
            compatibility: Compatibility::Compatible,
        },
    }
}

pub struct Gcs {
    pub world: World,
    pub facts: Arc<FakeFacts>,
    pub router: Router,
    pub releases: PathBuf,
}

impl Gcs {
    pub async fn new(dir: &Path) -> Gcs {
        let world = World::new(dir).await;
        let facts = Arc::new(FakeFacts::default());
        let releases = dir.join("deploy-releases");
        let rollouts = AiRollouts::new(AiRolloutParts {
            store: world.store.clone(),
            engine: world.engine.clone(),
            guard: world.fleet.guard(),
            transfer: world.transfer.clone(),
            facts: facts.clone(),
            models: world.gate.clone(),
            releases: releases.clone(),
        });
        let (router, _) = Api::new(ApiContext::new(world.store.clone(), Arc::new(FakeAuth)))
            .nest(PREFIX, rollouts.routes())
            .into_parts();
        Gcs {
            world,
            facts,
            router,
            releases,
        }
    }

    pub fn set_vehicles(&self, vehicles: Vec<RolloutVehicle>) {
        *self.facts.vehicles.lock().unwrap() = vehicles;
    }

    /// Registers a `.dxmodel` with these bytes and answers its sha256.
    pub fn register(&self, format: &str, bytes: &[u8]) -> String {
        let sha256 = sha256_hex(bytes);
        let path = self.world.dir.join(format!("{sha256}.{format}"));
        std::fs::write(&path, bytes).unwrap();
        self.world.gate.register(
            &sha256,
            ModelPackage {
                format: format.to_owned(),
                path,
                size: bytes.len() as u64,
            },
        );
        sha256
    }

    pub async fn call(
        &self,
        actor: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        call(self.router.clone(), actor, method, path, body).await
    }

    pub async fn preview(&self, request: Value) -> (StatusCode, Value) {
        self.call(ADMIN, "POST", "/rollouts/preview", Some(request))
            .await
    }
}

/// One request to `router` under [`PREFIX`] as `actor`, with the answer's JSON body.
pub async fn call(
    router: Router,
    actor: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(format!("{PREFIX}{path}"))
        .header(header::HOST, "localhost")
        .header("x-test-actor", actor);
    let request = match body {
        Some(body) => request
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
    .unwrap();
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A wizard request for `model` to `targets`, all at once.
pub fn request(model: &str, targets: &[u8]) -> Value {
    json!({
        "model_sha256": model,
        "targets": targets,
        "strategy": { "strategy": "all_at_once" },
        "canary_sysid": null,
        "max_concurrent": 4,
        "max_failures": 0,
        "scheduled_at": null,
        "max_kbps": 0,
    })
}

/// The preview's row for `id`.
pub fn row(preview: &Value, id: u8) -> Value {
    preview["targets"]
        .as_array()
        .unwrap_or_else(|| panic!("no targets in {preview}"))
        .iter()
        .find(|row| row["sysid"] == id)
        .unwrap_or_else(|| panic!("no row for {id} in {preview}"))
        .clone()
}
