//! The engine that drives every rollout: it releases waves, halts at the
//! failure cap, holds vehicles the armed guard refuses, and runs each sent
//! job on its own task so one slow vehicle never delays another.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ops_api::{ArmedGuard, Clock, GuardDecision, GuardScope, Sysid, SysidSet};
use simi_store::{Durability, Store, StoreError};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::kind::{Dispatch, DispatchError, Gate, JobKindSpec, ObserveError, Progress};
use crate::model::{HoldReason, Job, JobId, JobState, NewRollout, Rollout, RolloutId, RolloutView};
use crate::state::{self, Event};
use crate::transfer::{ArtifactError, Transfer, unix_ms};
use crate::{store, ticket, waves};

/// How often the scheduler looks at open rollouts when nothing wakes it.
const TICK: Duration = Duration::from_secs(1);
/// A send that did not arrive is tried again after this.
const RESEND_AFTER: Duration = Duration::from_secs(5);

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
    /// Jobs whose last send did not arrive, and when to try again.
    resend_at: Mutex<HashMap<JobId, Instant>>,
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

    /// Why `job` may not be sent now, asked right before every send.
    fn hold_for(&self, kind: &dyn JobKindSpec, job: &Job) -> Option<HoldReason> {
        let scope = GuardScope::Vehicles(SysidSet::one(job.sysid));
        let decision = match kind.gate(job) {
            Gate::Site(site) => self.guard.check(site, &scope),
            Gate::ChangedKeys(site, paths) => self.guard.check_changed_keys(site, &scope, &paths),
            Gate::Staged(_) => todo!("G5-26: a staged gate passes no guard at dispatch"),
        };
        if let GuardDecision::Blocked(blockers) = decision {
            let reason = blockers
                .first()
                .map_or(HoldReason::ArmedUnknown, |b| b.reason.into());
            return Some(reason);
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
            if self.resend_pending(&job.id) {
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

    fn resend_pending(&self, id: &JobId) -> bool {
        let mut resend = self.resend_at.lock().expect("resend lock");
        match resend.get(id) {
            Some(at) if *at > Instant::now() => true,
            Some(_) => {
                resend.remove(id);
                false
            }
            None => false,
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
        Ok(self.write(job.state, &moved, now).await?.then_some(moved))
    }

    async fn progressed(&self, job: &Job, progress: Progress) -> Result<Option<Job>, StoreError> {
        match progress {
            Progress::Working { word, holds_slot } => {
                self.step(job, Event::Accepted, |job| {
                    job.word = Some(word);
                    job.holds_slot = holds_slot;
                })
                .await
            }
            Progress::Staged { .. } => todo!("G5-26: the guarded activation step"),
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
            .insert(job.id.clone(), Instant::now() + RESEND_AFTER);
        self.step(job, Event::Requeue, |job| job.hold = hold)
            .await?;
        Ok(())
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
                Ok(progress) => self.progressed(&job, progress).await?,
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
                Err(DispatchError::Deferred(_)) => todo!("G5-26: a deferred send requeues"),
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
                Ok(progress) => self.progressed(&job, progress).await?,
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
