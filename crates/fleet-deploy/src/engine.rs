//! The engine that drives every rollout: it releases waves, halts at the
//! failure cap, holds vehicles the armed guard refuses, and runs each sent
//! job on its own task so one slow vehicle never delays another.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ops_api::{
    ArmedGuard, BlockReason, Clock, ConfigPath, GuardDecision, GuardScope, GuardSite, Sysid,
    SysidSet,
};
use simi_store::{Durability, Store, StoreError};
use tokio::sync::{Notify, watch};
use tokio::time::Instant;

use crate::book::DeployBook;
use crate::kind::{
    DeferReason, Dispatch, DispatchError, Gate, JobKindSpec, ObserveError, Progress,
};
use crate::model::{
    ActivationHold, HoldReason, Job, JobId, JobState, NewRollout, Rollout, RolloutId, RolloutView,
};
use crate::state::{self, Event, Finish};
use crate::transfer::{ArtifactError, Transfer, unix_ms};
use crate::views::{JobDetail, JobView, ListQuery, RolloutDetail, RolloutPage};
use crate::{store, ticket, waves};

/// How often the scheduler looks at open rollouts when nothing wakes it.
const TICK: Duration = Duration::from_secs(1);
/// A send that did not arrive is tried again after this.
const RESEND_AFTER: Duration = Duration::from_secs(5);
/// A send the vehicle refused for now waits at least [`RESEND_AFTER`], then until the GCS guard
/// passes or this has passed (design §6: at most 60 sends an hour while they disagree).
const DEFERRED_GIVE_UP: Duration = Duration::from_secs(60);

pub struct EngineParts {
    /// With [`crate::MIGRATIONS`] applied.
    pub store: Store,
    /// Required: no job is sent without passing it.
    pub guard: ArmedGuard,
    pub clock: Arc<dyn Clock>,
    pub transfer: Transfer,
    pub kinds: Vec<Arc<dyn JobKindSpec>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartError {
    UnknownKind,
    NoTargets,
    DuplicateVehicle(Sysid),
    /// These vehicles already run an unfinished job.
    VehicleBusy(Vec<Sysid>),
    Artifact {
        name: String,
        error: ArtifactError,
    },
    Storage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineError {
    UnknownRollout,
    Storage,
}

/// Why a control action or a read of the deploy book did not happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlError {
    UnknownRollout,
    UnknownJob,
    RolloutFinished,
    RolloutCanceled,
    JobFinished,
    Storage,
}

impl From<StoreError> for StartError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "deploy store failed");
        StartError::Storage
    }
}

impl From<StoreError> for EngineError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "deploy store failed");
        EngineError::Storage
    }
}

#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    guard: ArmedGuard,
    clock: Arc<dyn Clock>,
    transfer: Transfer,
    kinds: BTreeMap<&'static str, Arc<dyn JobKindSpec>>,
    wake: Notify,
    /// Jobs with a task running them.
    live: Mutex<HashSet<JobId>>,
    /// Jobs put back in the queue, and when to try again. In memory: a restart costs one
    /// extra send.
    resend_at: Mutex<HashMap<JobId, Resend>>,
}

/// When a job put back in the queue may be sent again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resend {
    /// The send may not have arrived.
    After(Instant),
    /// The vehicle refused for now: not before `not_before`, then once the GCS guard passes or
    /// `give_up` has passed.
    Deferred {
        not_before: Instant,
        give_up: Instant,
    },
}

impl Resend {
    fn deferred(now: Instant) -> Resend {
        Resend::Deferred {
            not_before: now + RESEND_AFTER,
            give_up: now + DEFERRED_GIVE_UP,
        }
    }

    /// Whether the job may be sent at `now`. `guard_passes` is asked only when it matters.
    fn due(self, now: Instant, guard_passes: impl FnOnce() -> bool) -> bool {
        match self {
            Resend::After(at) => now >= at,
            Resend::Deferred {
                not_before,
                give_up,
            } => now >= give_up || (now >= not_before && guard_passes()),
        }
    }
}

enum Start {
    Send,
    Watch,
}

impl Engine {
    /// Opens the engine, picks up every job a vehicle had taken when the GCS
    /// stopped, and starts the scheduler.
    pub async fn open(parts: EngineParts) -> Result<Engine, EngineError> {
        let kinds = parts
            .kinds
            .into_iter()
            .map(|kind| (kind.name(), kind))
            .collect();
        let inner = Arc::new(Inner {
            store: parts.store,
            guard: parts.guard,
            clock: parts.clock,
            transfer: parts.transfer,
            kinds,
            wake: Notify::new(),
            live: Mutex::new(HashSet::new()),
            resend_at: Mutex::new(HashMap::new()),
        });
        let sent = inner.store.read(store::sent_jobs).await?;
        for job in sent {
            if inner.kinds.contains_key(job.kind.as_str()) {
                Inner::spawn_job(&inner, job, Start::Watch);
            } else {
                tracing::warn!(job = %job.id, kind = job.kind, "no kind runs this job");
            }
        }
        let scheduler = Arc::clone(&inner);
        tokio::spawn(async move {
            loop {
                if let Err(error) = scheduler.tick().await {
                    tracing::warn!(%error, "deploy scheduler tick failed");
                }
                tokio::select! {
                    () = scheduler.wake.notified() => {}
                    () = tokio::time::sleep(TICK) => {}
                }
            }
        });
        Ok(Engine { inner })
    }

    /// Records a rollout with one queued job per target. Every artifact is
    /// hashed first, and a file that does not match starts nothing.
    pub async fn start(&self, new: NewRollout) -> Result<RolloutId, StartError> {
        let inner = &self.inner;
        if !inner.kinds.contains_key(new.kind.as_str()) {
            return Err(StartError::UnknownKind);
        }
        if new.targets.is_empty() {
            return Err(StartError::NoTargets);
        }
        let mut seen = HashSet::new();
        for target in &new.targets {
            if !seen.insert(target.sysid) {
                return Err(StartError::DuplicateVehicle(target.sysid));
            }
            for artifact in &target.artifacts {
                inner
                    .transfer
                    .verify(artifact)
                    .await
                    .map_err(|error| StartError::Artifact {
                        name: artifact.name.clone(),
                        error,
                    })?;
            }
        }
        let now = inner.now_ms();
        let rollout = Rollout {
            id: RolloutId::random(),
            kind: new.kind.clone(),
            policy: new.policy,
            released_wave: 0,
            failures_acknowledged: 0,
            halted: None,
            paused_at: None,
            canceled_at: None,
            created_by: new.created_by,
            created_at: now,
        };
        let waves = new.policy.strategy.waves(new.targets.len());
        let jobs: Vec<Job> = new
            .targets
            .into_iter()
            .zip(waves)
            .map(|(target, wave)| Job {
                id: JobId::random(),
                rollout: rollout.id.clone(),
                kind: new.kind.clone(),
                sysid: target.sysid,
                wave,
                transfer: target.transfer,
                payload: target.payload,
                artifacts: target.artifacts,
                base_url: None,
                state: JobState::Queued,
                hold: None,
                activation_hold: None,
                holds_slot: false,
                word: None,
                reason: None,
                detail: String::new(),
                cancel: None,
                abandon_note: None,
                created_at: now,
                updated_at: now,
                finished_at: None,
            })
            .collect();
        let id = rollout.id.clone();
        inner
            .store
            .write(Durability::Normal, move |tx| {
                let sysids: Vec<Sysid> = jobs.iter().map(|job| job.sysid).collect();
                let busy = store::busy(tx, &sysids)?;
                if !busy.is_empty() {
                    return Err(StartError::VehicleBusy(busy));
                }
                store::insert_rollout(tx, &rollout, &jobs)?;
                Ok(())
            })
            .await?;
        inner.wake.notify_one();
        Ok(id)
    }

    /// Lifts a halt, accepting the failures so far, and releases the next
    /// wave if the released ones have ended.
    pub async fn resume(&self, id: &RolloutId) -> Result<(), EngineError> {
        let id = id.clone();
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                let Some((rollout, jobs)) = store::rollout(tx, &id)? else {
                    return Err(EngineError::UnknownRollout);
                };
                let wave = waves::resume_wave(&rollout, &jobs);
                store::resume(tx, &id, waves::failures(&jobs), wave)?;
                Ok(())
            })
            .await?;
        self.inner.wake.notify_one();
        Ok(())
    }

    /// Stops new sends and switches of the rollout until [`Self::resume`].
    pub async fn pause(&self, _id: &RolloutId) -> Result<RolloutDetail, ControlError> {
        todo!("G5-27 pause")
    }

    /// Withdraws every job not yet sent and asks the vehicle to cancel every sent one.
    pub async fn cancel(&self, _id: &RolloutId) -> Result<RolloutDetail, ControlError> {
        todo!("G5-27 rollout cancel")
    }

    /// Records a cancel of one job; the job's own task asks the vehicle.
    pub async fn cancel_job(&self, _id: &JobId) -> Result<JobView, ControlError> {
        todo!("G5-27 job cancel")
    }

    /// Closes an open job whatever its vehicle does. `note` is the admin's reason.
    pub async fn abandon_job(&self, _id: &JobId, _note: &str) -> Result<JobView, ControlError> {
        todo!("G5-27 abandon")
    }

    pub async fn job(&self, _id: &JobId) -> Result<Option<JobDetail>, ControlError> {
        todo!("G5-27 job detail")
    }

    pub async fn rollouts(&self, _query: ListQuery) -> Result<RolloutPage, ControlError> {
        todo!("G5-27 rollout list")
    }

    /// The deploy book, published as rollouts and jobs change.
    pub fn subscribe(&self) -> watch::Receiver<DeployBook> {
        todo!("G5-27 deploy book")
    }

    /// `/rollouts`, `/rollouts/{id}`, its pause, resume and cancel, `/jobs/{id}`, its cancel and
    /// abandon, for `/api/fleet/v1`.
    pub fn routes(&self) -> simi_http::Routes {
        todo!("G5-27 control routes")
    }

    /// Whether `sysid` runs an unfinished job of any kind, so [`Self::start`] would refuse it.
    pub async fn busy(&self, sysid: Sysid) -> Result<bool, EngineError> {
        let busy = self
            .inner
            .store
            .read(move |conn| store::busy(conn, &[sysid]))
            .await?;
        Ok(!busy.is_empty())
    }

    pub async fn rollout(&self, id: &RolloutId) -> Result<Option<RolloutView>, EngineError> {
        let id = id.clone();
        let found = self
            .inner
            .store
            .read(move |conn| store::rollout(conn, &id))
            .await?;
        let now = self.inner.now_ms();
        Ok(found.map(|(rollout, jobs)| RolloutView {
            status: waves::status(&rollout, &jobs, now),
            rollout,
            jobs,
        }))
    }
}

impl Inner {
    fn now_ms(&self) -> i64 {
        unix_ms(self.clock.now().wall)
    }

    /// Why the guard refuses `site` for `job`'s vehicle now, if it does.
    fn blocked(
        &self,
        site: GuardSite,
        paths: Option<&[ConfigPath]>,
        job: &Job,
    ) -> Option<BlockReason> {
        let scope = GuardScope::Vehicles(SysidSet::one(job.sysid));
        let decision = match paths {
            None => self.guard.check(site, &scope),
            Some(paths) => self.guard.check_changed_keys(site, &scope, paths),
        };
        match decision {
            GuardDecision::Clear => None,
            GuardDecision::Blocked(blockers) => Some(
                blockers
                    .first()
                    .map_or(BlockReason::ArmedUnknown, |blocker| blocker.reason),
            ),
        }
    }

    /// Why a prepared `job` may not switch now. Synchronous, so nothing comes between it and
    /// the activate request.
    fn activation_hold(&self, kind: &dyn JobKindSpec, job: &Job) -> Option<ActivationHold> {
        let reason = match kind.gate(job) {
            Gate::Site(site) | Gate::Staged(site) => self.blocked(site, None, job),
            Gate::ChangedKeys(site, paths) => self.blocked(site, Some(&paths), job),
        };
        reason.map(ActivationHold::from)
    }

    /// Why `job` may not be sent now, asked right before every send. A staged send only
    /// downloads and prepares, so it passes no guard.
    fn hold_for(&self, kind: &dyn JobKindSpec, job: &Job) -> Option<HoldReason> {
        let blocked = match kind.gate(job) {
            Gate::Site(site) => self.blocked(site, None, job),
            Gate::ChangedKeys(site, paths) => self.blocked(site, Some(&paths), job),
            Gate::Staged(_) => None,
        };
        if let Some(reason) = blocked {
            return Some(reason.into());
        }
        let unreachable = !job.artifacts.is_empty()
            && job.base_url.is_none()
            && self.transfer.base_url_for(job.transfer).is_none();
        unreachable.then_some(HoldReason::TransferUnavailable)
    }

    async fn tick(self: &Arc<Self>) -> Result<(), StoreError> {
        let now = self.now_ms();
        let open = self.store.read(store::open_rollouts).await?;
        for (mut rollout, jobs) in open {
            match waves::decide(&rollout, &jobs, now) {
                waves::WaveDecision::Release(wave) => {
                    let id = rollout.id.clone();
                    self.store
                        .write(Durability::Normal, move |tx| store::release(tx, &id, wave))
                        .await?;
                    rollout.released_wave = wave;
                }
                waves::WaveDecision::Halt(reason) => {
                    let id = rollout.id.clone();
                    self.store
                        .write(Durability::Normal, move |tx| {
                            store::halt(tx, &id, reason, now)
                        })
                        .await?;
                    tracing::warn!(rollout = %rollout.id, reason = reason.as_str(), "rollout halted");
                    rollout.halted = Some((now, reason));
                }
                waves::WaveDecision::Wait => {}
            }
            self.dispatch_ready(&rollout, &jobs, now).await?;
        }
        Ok(())
    }

    async fn dispatch_ready(
        self: &Arc<Self>,
        rollout: &Rollout,
        jobs: &[Job],
        now: i64,
    ) -> Result<(), StoreError> {
        if rollout.halted.is_some() || rollout.policy.scheduled_at.is_some_and(|at| at > now) {
            return Ok(());
        }
        let Some(kind) = self.kinds.get(rollout.kind.as_str()) else {
            return Ok(());
        };
        let busy = jobs.iter().filter(|job| job.busy()).count();
        let mut slots = (rollout.policy.max_concurrent.get() as usize).saturating_sub(busy);
        let waiting = jobs
            .iter()
            .filter(|job| job.state == JobState::Queued && job.wave <= rollout.released_wave);
        for job in waiting {
            if self.resend_pending(kind.as_ref(), job) {
                continue;
            }
            let hold = self.hold_for(kind.as_ref(), job);
            if hold.is_some() || slots == 0 {
                if job.hold != hold {
                    let id = job.id.clone();
                    self.store
                        .write(Durability::Normal, move |tx| {
                            store::set_hold(tx, &id, hold, now)
                        })
                        .await?;
                }
                continue;
            }
            let mut sent = job.clone();
            sent.state = JobState::Dispatching;
            sent.hold = None;
            if !sent.artifacts.is_empty() && sent.base_url.is_none() {
                sent.base_url = self.transfer.base_url_for(sent.transfer);
            }
            if self.write(JobState::Queued, &sent, now).await? {
                slots -= 1;
                Self::spawn_job(self, sent, Start::Send);
            }
        }
        Ok(())
    }

    fn resend_pending(&self, kind: &dyn JobKindSpec, job: &Job) -> bool {
        let mut resend = self.resend_at.lock().expect("resend lock");
        let Some(&at) = resend.get(&job.id) else {
            return false;
        };
        if at.due(Instant::now(), || self.activation_hold(kind, job).is_none()) {
            resend.remove(&job.id);
            false
        } else {
            true
        }
    }

    async fn write(&self, from: JobState, job: &Job, now: i64) -> Result<bool, StoreError> {
        let job = job.clone();
        self.store
            .write(Durability::Normal, move |tx| {
                store::transition(tx, from, &job, now)
            })
            .await
    }

    fn spawn_job(inner: &Arc<Self>, job: Job, start: Start) {
        if !inner.live.lock().expect("live lock").insert(job.id.clone()) {
            return;
        }
        let inner = Arc::clone(inner);
        tokio::spawn(async move {
            let id = job.id.clone();
            let mut next = Some((job, start));
            // A store failure must not leave a sent job without a task: the
            // scheduler only starts queued ones.
            while let Some((job, start)) = next.take() {
                let Err(error) = inner.run_job(job, start).await else {
                    break;
                };
                tracing::warn!(job = %id, %error, "deploy job task failed, watching again");
                next = inner.still_sent(&id).await.map(|job| (job, Start::Watch));
            }
            inner.live.lock().expect("live lock").remove(&id);
            inner.wake.notify_one();
        });
    }

    /// Moves `job` by `event`, with `edit` filling the fields that come with
    /// it. `None` when the event does not apply or another writer moved the
    /// job first; the caller reads it again.
    async fn step(
        &self,
        job: &Job,
        event: Event,
        edit: impl FnOnce(&mut Job),
    ) -> Result<Option<Job>, StoreError> {
        let Some(to) = state::next(job.state, event) else {
            return Ok(None);
        };
        let now = self.now_ms();
        let mut moved = job.clone();
        moved.state = to;
        edit(&mut moved);
        if to.is_terminal() {
            moved.holds_slot = false;
            moved.finished_at = Some(now);
        }
        if to != JobState::Queued {
            moved.hold = None;
        }
        if to != JobState::Running {
            moved.activation_hold = None;
        }
        Ok(self.write(job.state, &moved, now).await?.then_some(moved))
    }

    /// Records `progress`. A [`Progress::Staged`] job switches only when `may_activate` (an
    /// observe, never a dispatch's answer) and the guard passes right then.
    async fn progressed(
        &self,
        kind: &dyn JobKindSpec,
        job: &Job,
        progress: Progress,
        may_activate: bool,
    ) -> Result<Option<Job>, StoreError> {
        match progress {
            Progress::Staged { word, handle } => {
                let hold = self.activation_hold(kind, job);
                if hold.is_some() || !may_activate {
                    return self.waiting(job, word, hold).await;
                }
                // The guard passed above and nothing awaited since: this is the one request.
                let answer = kind.activate(job, &handle).await;
                self.activated(job, word, answer).await
            }
            progress => self.recorded(job, progress).await,
        }
    }

    /// A prepared job that does not switch now, and why.
    async fn waiting(
        &self,
        job: &Job,
        word: String,
        hold: Option<ActivationHold>,
    ) -> Result<Option<Job>, StoreError> {
        self.step(job, Event::Accepted, |job| {
            job.word = Some(word);
            job.holds_slot = false;
            job.activation_hold = hold;
        })
        .await
    }

    async fn activated(
        &self,
        job: &Job,
        word: String,
        answer: Result<Progress, DispatchError>,
    ) -> Result<Option<Job>, StoreError> {
        match answer {
            Ok(Progress::Staged { word, .. }) => self.waiting(job, word, None).await,
            Ok(progress) => self.recorded(job, progress).await,
            // The switch may have begun; the next observe says.
            Err(DispatchError::Unreachable) => self.waiting(job, word, None).await,
            Err(DispatchError::Deferred(reason)) => {
                let hold = match reason {
                    DeferReason::Flight(reason) => Some(reason.into()),
                    DeferReason::ThermalHigh => Some(ActivationHold::ThermalHigh),
                    DeferReason::GateUnavailable => None,
                };
                let word = match hold {
                    Some(_) => word,
                    None => reason.word().to_owned(),
                };
                self.waiting(job, word, hold).await
            }
            Err(DispatchError::Rejected { reason, detail }) => {
                self.step(job, Event::Finished(Finish::Failed), |job| {
                    job.reason = Some(reason);
                    job.detail = detail;
                })
                .await
            }
        }
    }

    async fn recorded(&self, job: &Job, progress: Progress) -> Result<Option<Job>, StoreError> {
        match progress {
            Progress::Working { word, holds_slot } => {
                self.step(job, Event::Accepted, |job| {
                    job.word = Some(word);
                    job.holds_slot = holds_slot;
                    job.activation_hold = None;
                })
                .await
            }
            Progress::Staged { word, .. } => self.waiting(job, word, None).await,
            Progress::Done {
                finish,
                word,
                reason,
                detail,
            } => {
                self.step(job, Event::Finished(finish), |job| {
                    job.word = Some(word);
                    job.reason = reason;
                    job.detail = detail;
                })
                .await
            }
        }
    }

    async fn reload(&self, id: &JobId) -> Result<Option<Job>, StoreError> {
        let id = id.clone();
        self.store.read(move |conn| store::job(conn, &id)).await
    }

    /// The job once the store answers again, if it is still sent.
    async fn still_sent(&self, id: &JobId) -> Option<Job> {
        loop {
            tokio::time::sleep(RESEND_AFTER).await;
            match self.reload(id).await {
                Ok(Some(job)) if matches!(job.state, JobState::Dispatching | JobState::Running) => {
                    return Some(job);
                }
                Ok(_) => return None,
                Err(error) => tracing::warn!(job = %id, %error, "deploy job unreadable"),
            }
        }
    }

    /// Puts a sent job back in the queue. The scheduler leaves it alone for
    /// a while, so it never picks the job up while this task still holds it.
    async fn requeue(&self, job: &Job, hold: Option<HoldReason>) -> Result<(), StoreError> {
        self.resend_at
            .lock()
            .expect("resend lock")
            .insert(job.id.clone(), Resend::After(Instant::now() + RESEND_AFTER));
        self.step(job, Event::Requeue, |job| job.hold = hold)
            .await?;
        Ok(())
    }

    /// Puts a job the vehicle refused for now back in the queue, never as a failure. The
    /// vehicle refused, so no ticket of this send is in use.
    async fn defer(&self, job: &Job, reason: DeferReason) -> Result<(), StoreError> {
        self.resend_at
            .lock()
            .expect("resend lock")
            .insert(job.id.clone(), Resend::deferred(Instant::now()));
        let Some(to) = state::next(job.state, Event::Requeue) else {
            return Ok(());
        };
        let now = self.now_ms();
        let mut moved = job.clone();
        moved.state = to;
        moved.hold = match reason {
            DeferReason::Flight(reason) => Some(reason.into()),
            DeferReason::ThermalHigh | DeferReason::GateUnavailable => None,
        };
        moved.activation_hold = None;
        moved.holds_slot = false;
        moved.word = Some(reason.word().to_owned());
        let from = job.state;
        self.store
            .write(Durability::Normal, move |tx| {
                if store::transition(tx, from, &moved, now)? {
                    store::delete_tickets(tx, &moved.id)?;
                }
                Ok::<_, StoreError>(())
            })
            .await
    }

    async fn run_job(self: &Arc<Self>, mut job: Job, start: Start) -> Result<(), StoreError> {
        let Some(kind) = self.kinds.get(job.kind.as_str()).cloned() else {
            return Ok(());
        };
        if let Start::Send = start {
            let ticket = (!job.artifacts.is_empty()).then(ticket::mint);
            if let Some(ticket) = &ticket {
                let (sha256, id, now) =
                    (ticket::stored_form(ticket), job.id.clone(), self.now_ms());
                let ttl = i64::try_from(ticket::TICKET_TTL.as_millis()).unwrap_or(i64::MAX);
                self.store
                    .write(Durability::Normal, move |tx| {
                        store::insert_ticket(tx, &sha256, &id, now, now.saturating_add(ttl))
                    })
                    .await?;
            }
            // Nothing awaits between this check and the send, so the guard
            // decides on the state the vehicle is sent in.
            if let Some(hold) = self.hold_for(kind.as_ref(), &job) {
                return self.requeue(&job, Some(hold)).await;
            }
            let send = Dispatch {
                job: &job,
                ticket,
                base_url: job.base_url.as_deref(),
            };
            let moved = match kind.dispatch(send).await {
                Ok(progress) => {
                    self.progressed(kind.as_ref(), &job, progress, false)
                        .await?
                }
                // The request may have arrived and the vehicle may be using
                // its ticket. The job stays sent; watching it finds out
                // (`NotFound` puts it back in the queue).
                Err(DispatchError::Unreachable) => None,
                Err(DispatchError::Rejected { reason, detail }) => {
                    self.step(&job, Event::Rejected, |job| {
                        job.reason = Some(reason);
                        job.detail = detail;
                    })
                    .await?
                }
                Err(DispatchError::Deferred(reason)) => return self.defer(&job, reason).await,
            };
            job = match moved {
                Some(moved) => moved,
                None => match self.reload(&job.id).await? {
                    Some(current) => current,
                    None => return Ok(()),
                },
            };
        }
        while !job.state.is_terminal() {
            tokio::time::sleep(kind.poll_interval()).await;
            let moved = match kind.observe(&job).await {
                Ok(progress) => self.progressed(kind.as_ref(), &job, progress, true).await?,
                Err(ObserveError::Unreachable) => continue,
                Err(ObserveError::NotFound) if job.state == JobState::Dispatching => {
                    return self.requeue(&job, None).await;
                }
                Err(ObserveError::NotFound) => self.step(&job, Event::Lost, |_| {}).await?,
            };
            job = match moved {
                Some(moved) => moved,
                None => match self.reload(&job.id).await? {
                    Some(current) => current,
                    None => return Ok(()),
                },
            };
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deferred_send_waits_for_the_guard_or_a_minute() {
        let start = Instant::now();
        let resend = Resend::deferred(start);
        let at = |seconds| start + Duration::from_secs(seconds);
        assert!(!resend.due(at(4), || true), "never before 5 s");
        assert!(resend.due(at(5), || true), "at 5 s once the guard passes");
        assert!(!resend.due(at(30), || false), "while the guard refuses");
        assert!(
            resend.due(at(60), || false),
            "at 60 s whatever the guard says"
        );
    }

    #[test]
    fn an_unanswered_send_waits_five_seconds() {
        let start = Instant::now();
        let resend = Resend::After(start + RESEND_AFTER);
        assert!(!resend.due(start, || panic!("no guard for a lost send")));
        assert!(resend.due(start + RESEND_AFTER, || panic!("no guard for a lost send")));
    }
}
