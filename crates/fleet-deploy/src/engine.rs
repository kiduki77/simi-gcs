//! The engine that drives every rollout: it releases waves, halts at the
//! failure cap, holds vehicles the armed guard refuses, and runs each sent
//! job on its own task so one slow vehicle never delays another.
//!
//! Control is stored intent: a paused or canceled rollout, a job's cancel word, an abandoned
//! job. Routes only write it. A job's own task reads it from the store before every vehicle
//! request, so it alone talks to the vehicle about that job.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ops_api::{
    ArmedGuard, BlockReason, Clock, ConfigPath, GuardDecision, GuardScope, GuardSite, Sysid,
    SysidSet,
};
use serde_json::{Value, json};
use simi_http::{Actor, EventKind, record_audit};
use simi_store::rusqlite::Transaction;
use simi_store::{Durability, Store, StoreError};
use tokio::sync::{Notify, watch};
use tokio::time::Instant;

use crate::book::DeployBook;
use crate::kind::{
    CancelAnswer, DeferReason, Dispatch, DispatchError, Gate, JobKindSpec, ObserveError, Progress,
};
use crate::model::{
    ActivationHold, CancelResult, HoldReason, Job, JobId, JobState, NewRollout, Rollout, RolloutId,
    RolloutView,
};
use crate::routes::ControlFailure;
use crate::state::{self, Event, Finish};
use crate::transfer::{ArtifactError, Transfer, unix_ms};
use crate::views::{JobDetail, JobView, ListQuery, RolloutDetail, RolloutPage, RolloutSummary};
use crate::{store, ticket, waves};

/// How often the scheduler looks at open rollouts when nothing wakes it.
const TICK: Duration = Duration::from_secs(1);
/// A send that did not arrive is tried again after this.
const RESEND_AFTER: Duration = Duration::from_secs(5);
/// A send the vehicle refused for now waits at least [`RESEND_AFTER`], then until the GCS guard
/// passes or this has passed (design §6: at most 60 sends an hour while they disagree).
const DEFERRED_GIVE_UP: Duration = Duration::from_secs(60);
/// An ended job whose cancel the vehicle did not answer is asked again after this (G5-27 §6).
const FOLLOW_UP_EVERY: Duration = Duration::from_secs(30);
/// The deploy book is published at most this often (`FRAME_EVERY`).
const BOOK_EVERY: Duration = Duration::from_millis(500);
/// Closed rollouts the book keeps beside the open ones, so the stream shows how they ended.
const BOOK_FINISHED: u32 = 16;
/// `GET /rollouts` page sizes.
const LIST_LIMIT: std::ops::RangeInclusive<u32> = 1..=200;
const LIST_DEFAULT: u32 = 50;

const PAUSE: EventKind = EventKind::setting("fleet.rollout.pause");
const RESUME: EventKind = EventKind::setting("fleet.rollout.resume");
const CANCEL: EventKind = EventKind::setting("fleet.rollout.cancel");
const JOB_CANCEL: EventKind = EventKind::setting("fleet.job.cancel");
const JOB_ABANDON: EventKind = EventKind::setting("fleet.job.abandon");
const JOB_ACTIVATE: EventKind = EventKind::setting("fleet.job.activate");
const JOB_RETRY: EventKind = EventKind::setting("fleet.job.retry");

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
    /// A list `before` that no page answered.
    InvalidCursor,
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

impl From<StoreError> for ControlError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "deploy store failed");
        ControlError::Storage
    }
}

/// Who asked for a control action, and the request path its audit row names.
#[derive(Debug, Clone)]
pub(crate) struct AuditBy {
    pub actor: Actor,
    pub target: String,
}

impl AuditBy {
    fn record(
        by: Option<&AuditBy>,
        tx: &Transaction<'_>,
        kind: EventKind,
        params: &Value,
    ) -> Result<(), StoreError> {
        if let Some(by) = by {
            record_audit(tx, &by.actor, kind, &by.target, params)?;
        }
        Ok(())
    }
}

fn sysids(jobs: &[Job]) -> Vec<u8> {
    jobs.iter().map(|job| job.sysid.get()).collect()
}

/// A rollout control action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RolloutAction {
    Pause,
    Resume,
    Cancel,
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
    /// Jobs with a task talking to their vehicle: the job's own task, or a follow-up cancel.
    live: Mutex<HashSet<JobId>>,
    /// Jobs put back in the queue, and when to try again. In memory: a restart costs one
    /// extra send.
    resend_at: Mutex<HashMap<JobId, Resend>>,
    /// Ended jobs whose cancel went unanswered, and when to ask again. In memory: a restart asks
    /// at once.
    follow_up_at: Mutex<HashMap<JobId, Instant>>,
    book: watch::Sender<DeployBook>,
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

/// What a retry also checks in the transaction that inserts it, given the attempt it retries.
pub(crate) type RetryCheck =
    Box<dyn FnOnce(&Transaction<'_>, &Job) -> Result<(), ControlFailure> + Send>;

/// What a new rollout also reads and writes in its own transaction, before its jobs are inserted:
/// a check that refuses it with `E`, and more rows such as its audit row.
pub(crate) type WithStart<E> =
    Box<dyn FnOnce(&Transaction<'_>, &RolloutId, &[Job]) -> Result<(), E> + Send>;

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
            follow_up_at: Mutex::new(HashMap::new()),
            book: watch::Sender::new(DeployBook::default()),
        });
        inner.publish().await?;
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
        let publisher = Arc::clone(&inner);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(BOOK_EVERY).await;
                if let Err(error) = publisher.publish().await {
                    tracing::warn!(%error, "deploy book not read");
                }
            }
        });
        Ok(Engine { inner })
    }

    /// Records a rollout with one queued job per target. Every artifact is
    /// hashed first, and a file that does not match starts nothing.
    pub async fn start(&self, new: NewRollout) -> Result<RolloutId, StartError> {
        self.start_with::<StartError>(new, None).await
    }

    /// [`Self::start`], with `with` run in the same transaction first.
    pub(crate) async fn start_with<E>(
        &self,
        new: NewRollout,
        with: Option<WithStart<E>>,
    ) -> Result<RolloutId, E>
    where
        E: From<StartError> + From<StoreError> + Send + 'static,
    {
        let inner = &self.inner;
        if !inner.kinds.contains_key(new.kind.as_str()) {
            return Err(StartError::UnknownKind.into());
        }
        if new.targets.is_empty() {
            return Err(StartError::NoTargets.into());
        }
        let mut seen = HashSet::new();
        for target in &new.targets {
            if !seen.insert(target.sysid) {
                return Err(StartError::DuplicateVehicle(target.sysid).into());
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
                retry_of: None,
                staged: false,
                activate_requested_at: None,
                created_at: now,
                updated_at: now,
                finished_at: None,
            })
            .collect();
        let id = rollout.id.clone();
        inner
            .store
            .write(Durability::Normal, move |tx| {
                if let Some(with) = with {
                    with(tx, &rollout.id, &jobs)?;
                }
                let sysids: Vec<Sysid> = jobs.iter().map(|job| job.sysid).collect();
                let busy = store::busy(tx, &sysids)?;
                if !busy.is_empty() {
                    return Err(E::from(StartError::VehicleBusy(busy)));
                }
                store::insert_rollout(tx, &rollout, &jobs)?;
                Ok::<_, E>(())
            })
            .await?;
        inner.wake.notify_one();
        Ok(id)
    }

    /// The first resume of a paused rollout only lifts the pause. Otherwise it lifts a halt,
    /// accepting the failures so far, and releases the next wave if the released ones have
    /// ended.
    pub async fn resume(&self, id: &RolloutId) -> Result<RolloutDetail, ControlError> {
        self.control(id, RolloutAction::Resume, None).await
    }

    /// Stops new sends and switches of the rollout until [`Self::resume`].
    pub async fn pause(&self, id: &RolloutId) -> Result<RolloutDetail, ControlError> {
        self.control(id, RolloutAction::Pause, None).await
    }

    /// Withdraws every job not yet sent and asks the vehicle to cancel every sent one.
    pub async fn cancel(&self, id: &RolloutId) -> Result<RolloutDetail, ControlError> {
        self.control(id, RolloutAction::Cancel, None).await
    }

    pub(crate) async fn pause_by(
        &self,
        id: &RolloutId,
        by: AuditBy,
    ) -> Result<RolloutDetail, ControlError> {
        self.control(id, RolloutAction::Pause, Some(by)).await
    }

    pub(crate) async fn resume_by(
        &self,
        id: &RolloutId,
        by: AuditBy,
    ) -> Result<RolloutDetail, ControlError> {
        self.control(id, RolloutAction::Resume, Some(by)).await
    }

    pub(crate) async fn cancel_by(
        &self,
        id: &RolloutId,
        by: AuditBy,
    ) -> Result<RolloutDetail, ControlError> {
        self.control(id, RolloutAction::Cancel, Some(by)).await
    }

    /// One control action on a rollout, read and written in one transaction with its audit row.
    async fn control(
        &self,
        id: &RolloutId,
        action: RolloutAction,
        by: Option<AuditBy>,
    ) -> Result<RolloutDetail, ControlError> {
        let now = self.inner.now_ms();
        let id = id.clone();
        let detail = self
            .inner
            .store
            .write(Durability::Normal, move |tx| {
                let Some((rollout, jobs)) = store::rollout(tx, &id)? else {
                    return Err(ControlError::UnknownRollout);
                };
                let canceled = rollout.canceled_at.is_some();
                let ended = jobs.iter().all(|job| job.state.is_terminal());
                let kind = match action {
                    RolloutAction::Pause | RolloutAction::Resume if canceled => {
                        return Err(ControlError::RolloutCanceled);
                    }
                    RolloutAction::Cancel if canceled => CANCEL,
                    _ if ended => return Err(ControlError::RolloutFinished),
                    RolloutAction::Pause => {
                        if rollout.paused_at.is_none() {
                            store::set_paused(tx, &id, Some(now))?;
                        }
                        store::clear_activate_requests(tx, &id)?;
                        PAUSE
                    }
                    RolloutAction::Resume if rollout.paused_at.is_some() => {
                        store::set_paused(tx, &id, None)?;
                        RESUME
                    }
                    RolloutAction::Resume => {
                        let wave = waves::resume_wave(&rollout, &jobs);
                        store::resume(tx, &id, waves::failures(&jobs), wave)?;
                        RESUME
                    }
                    RolloutAction::Cancel => {
                        cancel_in(tx, &id, &jobs, now)?;
                        CANCEL
                    }
                };
                let params = json!({ "rollout_id": id.as_str(), "sysids": sysids(&jobs) });
                AuditBy::record(by.as_ref(), tx, kind, &params)?;
                let (rollout, jobs) = store::rollout(tx, &id)?.ok_or(ControlError::Storage)?;
                Ok(RolloutDetail::of(&rollout, &jobs, now))
            })
            .await?;
        self.inner.wake.notify_one();
        Ok(detail)
    }

    /// Records a cancel of one job; the job's own task asks the vehicle.
    pub async fn cancel_job(&self, id: &JobId) -> Result<JobView, ControlError> {
        self.cancel_job_by(id, None).await
    }

    pub(crate) async fn cancel_job_by(
        &self,
        id: &JobId,
        by: Option<AuditBy>,
    ) -> Result<JobView, ControlError> {
        let now = self.inner.now_ms();
        let id = id.clone();
        let view = self
            .inner
            .store
            .write(Durability::Normal, move |tx| {
                let job = store::job(tx, &id)?.ok_or(ControlError::UnknownJob)?;
                if job.state.is_terminal() {
                    return Err(ControlError::JobFinished);
                }
                withdraw(tx, &job, now)?;
                let params = json!({ "job_id": id.as_str(), "sysid": job.sysid.get() });
                AuditBy::record(by.as_ref(), tx, JOB_CANCEL, &params)?;
                let job = store::job(tx, &id)?.ok_or(ControlError::Storage)?;
                Ok(JobView::from(&job))
            })
            .await?;
        self.inner.wake.notify_one();
        Ok(view)
    }

    /// Closes an open job whatever its vehicle does. `note` is the admin's reason, 1 to 500
    /// characters once trimmed.
    pub async fn abandon_job(&self, id: &JobId, note: &str) -> Result<JobView, ControlError> {
        self.abandon_job_by(id, note, None).await
    }

    pub(crate) async fn abandon_job_by(
        &self,
        id: &JobId,
        note: &str,
        by: Option<AuditBy>,
    ) -> Result<JobView, ControlError> {
        let now = self.inner.now_ms();
        let id = id.clone();
        let note = note.trim().to_owned();
        let view = self
            .inner
            .store
            .write(Durability::Normal, move |tx| {
                let job = store::job(tx, &id)?.ok_or(ControlError::UnknownJob)?;
                if job.state.is_terminal() {
                    return Err(ControlError::JobFinished);
                }
                let cancel = match job.cancel {
                    Some(word @ (CancelResult::Confirmed | CancelResult::TooLate)) => word,
                    _ => store::cancel_word(tx, &job)?,
                };
                let closed = store::close(
                    tx,
                    &job,
                    JobState::Abandoned,
                    Some(cancel),
                    Some(&note),
                    now,
                )?
                .ok_or(ControlError::Storage)?;
                let params = json!({
                    "job_id": id.as_str(),
                    "sysid": job.sysid.get(),
                    "reason": note,
                });
                AuditBy::record(by.as_ref(), tx, JOB_ABANDON, &params)?;
                Ok(JobView::from(&closed))
            })
            .await?;
        self.inner.wake.notify_one();
        Ok(view)
    }

    /// Records an admin's request to switch one prepared job, which its own task honours at its
    /// next observe even while the rollout is paused. Refused up front while the guard refuses the
    /// job's vehicle; the task still asks the guard right before the switch.
    pub(crate) async fn activate_job_by(
        &self,
        id: &JobId,
        by: AuditBy,
    ) -> Result<JobView, ControlFailure> {
        let read = id.clone();
        let job = self
            .inner
            .store
            .read(move |conn| store::job(conn, &read))
            .await?
            .ok_or(ControlError::UnknownJob)?;
        let kind = self.inner.kinds.get(job.kind.as_str()).cloned();
        let site = activation_site(kind.as_deref(), &job)?;
        let scope = GuardScope::Vehicles(SysidSet::one(job.sysid));
        if let GuardDecision::Blocked(blockers) = self.inner.guard.check(site, &scope) {
            return Err(ControlFailure::MaintenanceBlocked { blockers });
        }
        let now = self.inner.now_ms();
        let id = id.clone();
        self.inner
            .store
            .write(Durability::Normal, move |tx| {
                let job = store::job(tx, &id)?.ok_or(ControlError::UnknownJob)?;
                activation_site(kind.as_deref(), &job)?;
                if !store::request_activate(tx, &id, now)? {
                    return Err(ControlFailure::JobNotStaged);
                }
                let params = json!({ "job_id": id.as_str(), "sysid": job.sysid.get() });
                AuditBy::record(Some(&by), tx, JOB_ACTIVATE, &params)?;
                let job = store::job(tx, &id)?.ok_or(ControlError::Storage)?;
                Ok(JobView::from(&job))
            })
            .await
    }

    /// Queues a new job that sends `of`, an ended attempt, to its vehicle again in the same
    /// rollout, with a new request id. `of` stays as it was.
    pub(crate) async fn retry_by(
        &self,
        of: &Job,
        check: RetryCheck,
        by: AuditBy,
    ) -> Result<JobView, ControlFailure> {
        for artifact in &of.artifacts {
            if let Err(error) = self.inner.transfer.verify(artifact).await {
                tracing::warn!(
                    name = artifact.name,
                    ?error,
                    "a retried job's file does not match"
                );
                return Err(ControlFailure::ArtifactUnavailable {
                    name: artifact.name.clone(),
                });
            }
        }
        let now = self.inner.now_ms();
        let retry = Job {
            id: JobId::random(),
            state: JobState::Queued,
            base_url: None,
            hold: None,
            activation_hold: None,
            holds_slot: false,
            word: None,
            reason: None,
            detail: String::new(),
            cancel: None,
            abandon_note: None,
            retry_of: Some(of.id.clone()),
            staged: false,
            activate_requested_at: None,
            created_at: now,
            updated_at: now,
            finished_at: None,
            ..of.clone()
        };
        let of = of.clone();
        let view = self
            .inner
            .store
            .write(Durability::Normal, move |tx| {
                let (rollout, jobs) =
                    store::rollout(tx, &of.rollout)?.ok_or(ControlError::UnknownRollout)?;
                if retry_target(&rollout, &jobs, of.sysid)?.id != of.id {
                    return Err(ControlFailure::NothingToRetry);
                }
                if !store::busy(tx, &[of.sysid])?.is_empty() {
                    return Err(ControlFailure::VehicleBusy {
                        sysids: vec![of.sysid.get()],
                    });
                }
                check(tx, &of)?;
                store::insert_retry(tx, &retry, &of.id)?;
                let params = json!({
                    "rollout_id": of.rollout.as_str(),
                    "job_id": retry.id.as_str(),
                    "retry_of": of.id.as_str(),
                    "sysid": of.sysid.get(),
                });
                AuditBy::record(Some(&by), tx, JOB_RETRY, &params)?;
                let job = store::job(tx, &retry.id)?.ok_or(ControlError::Storage)?;
                Ok(JobView::from(&job))
            })
            .await?;
        self.inner.wake.notify_one();
        Ok(view)
    }

    pub(crate) fn store(&self) -> &Store {
        &self.inner.store
    }

    pub(crate) fn now_ms(&self) -> i64 {
        self.inner.now_ms()
    }

    pub async fn job(&self, id: &JobId) -> Result<Option<JobDetail>, ControlError> {
        let id = id.clone();
        let detail = self
            .inner
            .store
            .read(move |conn| {
                let Some(job) = store::job(conn, &id)? else {
                    return Ok(None);
                };
                let events = store::job_events(conn, &id)?;
                Ok::<_, StoreError>(Some(JobDetail {
                    view: JobView::from(&job),
                    events,
                }))
            })
            .await?;
        Ok(detail)
    }

    pub async fn rollout_detail(&self, id: &RolloutId) -> Result<RolloutDetail, ControlError> {
        let id = id.clone();
        let found = self
            .inner
            .store
            .read(move |conn| store::rollout(conn, &id))
            .await?;
        let (rollout, jobs) = found.ok_or(ControlError::UnknownRollout)?;
        Ok(RolloutDetail::of(&rollout, &jobs, self.inner.now_ms()))
    }

    pub async fn rollouts(&self, query: ListQuery) -> Result<RolloutPage, ControlError> {
        let before = query
            .before
            .as_deref()
            .map(|text| cursor(text).ok_or(ControlError::InvalidCursor))
            .transpose()?;
        let limit = query
            .limit
            .unwrap_or(LIST_DEFAULT)
            .clamp(*LIST_LIMIT.start(), *LIST_LIMIT.end());
        let filter = store::ListFilter {
            kind: query.kind,
            open: query.open,
            from: query.from,
            to: query.to,
            limit: limit + 1,
            before,
        };
        let mut found = self
            .inner
            .store
            .read(move |conn| store::list_rollouts(conn, &filter))
            .await?;
        let more = found.len() > limit as usize;
        found.truncate(limit as usize);
        let next = more
            .then(|| found.last())
            .flatten()
            .map(|(rollout, _)| format!("{}_{}", rollout.created_at, rollout.id));
        let now = self.inner.now_ms();
        Ok(RolloutPage {
            rollouts: found
                .iter()
                .map(|(rollout, jobs)| RolloutSummary::of(rollout, jobs, now))
                .collect(),
            next,
        })
    }

    /// The deploy book, published as rollouts and jobs change.
    pub fn subscribe(&self) -> watch::Receiver<DeployBook> {
        self.inner.book.subscribe()
    }

    /// `/rollouts`, `/rollouts/{id}`, its pause, resume and cancel, `/jobs/{id}`, its cancel and
    /// abandon, for `/api/fleet/v1`.
    pub fn routes(&self) -> simi_http::Routes {
        crate::routes::control(self.clone())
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

/// The guard site a prepared `job` of `kind` switches under, if an admin may ask for the switch.
fn activation_site(kind: Option<&dyn JobKindSpec>, job: &Job) -> Result<GuardSite, ControlFailure> {
    if job.state.is_terminal() {
        return Err(ControlError::JobFinished.into());
    }
    if job.withdrawn() {
        return Err(ControlFailure::JobWithdrawn);
    }
    let Some(Gate::Staged(site)) = kind.map(|kind| kind.gate(job)) else {
        return Err(ControlFailure::ActivationUnsupported);
    };
    if job.state != JobState::Running || !job.staged {
        return Err(ControlFailure::JobNotStaged);
    }
    Ok(site)
}

/// The attempt of `sysid` a retry in `rollout` would send again: its current one, once it ended
/// without succeeding.
pub(crate) fn retry_target<'a>(
    rollout: &Rollout,
    jobs: &'a [Job],
    sysid: Sysid,
) -> Result<&'a Job, ControlFailure> {
    if rollout.canceled_at.is_some() {
        return Err(ControlError::RolloutCanceled.into());
    }
    let job = waves::current(jobs)
        .into_iter()
        .find(|job| job.sysid == sysid)
        .ok_or(ControlFailure::NotInRollout)?;
    match job.state {
        JobState::Succeeded => Err(ControlFailure::NothingToRetry),
        // Another admin's retry is already on its way.
        _ if !job.state.is_terminal() && job.retry_of.is_some() => {
            Err(ControlFailure::NothingToRetry)
        }
        _ if !job.state.is_terminal() => Err(ControlFailure::JobNotFinished),
        _ => Ok(job),
    }
}

/// `<created_at>_<rollout id>`, as a page's `next` names its last rollout.
fn cursor(text: &str) -> Option<store::Cursor> {
    let (at, id) = text.split_once('_')?;
    let valid = !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-');
    valid.then_some(store::Cursor {
        created_at: at.parse().ok()?,
        id: RolloutId::from_db(id.to_owned()),
    })
}

/// Cancels the rollout `id` of `jobs` inside `tx`, withdrawing every job. The vehicles whose
/// unfinished jobs were withdrawn, in target order.
pub(crate) fn cancel_in(
    tx: &Transaction<'_>,
    id: &RolloutId,
    jobs: &[Job],
    now: i64,
) -> Result<Vec<u8>, StoreError> {
    store::set_canceled(tx, id, now)?;
    let mut withdrawn = Vec::new();
    for job in jobs {
        if !job.state.is_terminal() {
            withdrawn.push(job.sysid.get());
        }
        withdraw(tx, job, now)?;
    }
    Ok(withdrawn)
}

/// A person's cancel of `job`: one not yet sent ends `canceled` at once, a sent one gets the
/// cancel word its task acts on.
fn withdraw(tx: &Transaction<'_>, job: &Job, now: i64) -> Result<(), StoreError> {
    match job.state {
        JobState::Queued => {
            let word = store::cancel_word(tx, job)?;
            store::close(tx, job, JobState::Canceled, Some(word), None, now)?;
        }
        JobState::Dispatching | JobState::Running if job.cancel != Some(CancelResult::Pending) => {
            store::set_cancel(tx, &job.id, job.cancel, CancelResult::Pending, now)?;
        }
        _ => {}
    }
    Ok(())
}

impl Inner {
    fn now_ms(&self) -> i64 {
        unix_ms(self.clock.now().wall)
    }

    /// Reads the book and publishes it if it changed.
    async fn publish(&self) -> Result<(), StoreError> {
        let rows = self
            .store
            .read(|conn| store::book_rollouts(conn, BOOK_FINISHED))
            .await?;
        let now = self.now_ms();
        let mut book = DeployBook::default();
        for (rollout, jobs) in &rows {
            book.rollouts.push(RolloutSummary::of(rollout, jobs, now));
            book.jobs.extend(jobs.iter().map(JobView::from));
        }
        self.book.send_if_modified(|current| {
            let changed = *current != book;
            if changed {
                *current = book;
            }
            changed
        });
        Ok(())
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
            Gate::Site(site) | Gate::Staged(site) | Gate::Refuse(site) => {
                self.blocked(site, None, job)
            }
            Gate::ChangedKeys(site, paths) => self.blocked(site, Some(&paths), job),
        };
        reason.map(ActivationHold::from)
    }

    /// Why `job` may not be sent now, asked right before every send. A staged send only
    /// downloads and prepares, so it passes no guard. A refusing gate never holds: [`Self::refused`]
    /// judges it in the send itself.
    fn hold_for(&self, kind: &dyn JobKindSpec, job: &Job) -> Option<HoldReason> {
        let blocked = match kind.gate(job) {
            Gate::Site(site) => self.blocked(site, None, job),
            Gate::ChangedKeys(site, paths) => self.blocked(site, Some(&paths), job),
            Gate::Staged(_) | Gate::Refuse(_) => None,
        };
        if let Some(reason) = blocked {
            return Some(reason.into());
        }
        let unreachable = !job.artifacts.is_empty()
            && job.base_url.is_none()
            && self.transfer.base_url_for(job.transfer).is_none();
        unreachable.then_some(HoldReason::TransferUnavailable)
    }

    /// Why a [`Gate::Refuse`] kind's `job` fails instead of being sent now (appendix B 거부).
    fn refused(&self, kind: &dyn JobKindSpec, job: &Job) -> Option<HoldReason> {
        match kind.gate(job) {
            Gate::Refuse(site) => self.blocked(site, None, job).map(HoldReason::from),
            Gate::Site(_) | Gate::ChangedKeys(..) | Gate::Staged(_) => None,
        }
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
        self.follow_up().await
    }

    async fn dispatch_ready(
        self: &Arc<Self>,
        rollout: &Rollout,
        jobs: &[Job],
        now: i64,
    ) -> Result<(), StoreError> {
        if rollout.halted.is_some()
            || rollout.stopped()
            || rollout.policy.scheduled_at.is_some_and(|at| at > now)
        {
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
            let claimed = sent.clone();
            let taken = self
                .store
                .write(Durability::Normal, move |tx| {
                    store::claim(tx, &claimed, now)
                })
                .await?;
            if taken {
                slots -= 1;
                Self::spawn_job(self, sent, Start::Send);
            }
        }
        Ok(())
    }

    /// Asks the vehicle of every ended job whose cancel it has not answered, each at most every
    /// [`FOLLOW_UP_EVERY`]. Only the follow-up talks to such a job's vehicle.
    async fn follow_up(self: &Arc<Self>) -> Result<(), StoreError> {
        let jobs = self.store.read(store::follow_ups).await?;
        let now = Instant::now();
        for job in jobs {
            let due = self
                .follow_up_at
                .lock()
                .expect("follow-up lock")
                .get(&job.id)
                .is_none_or(|at| now >= *at);
            let Some(kind) = self.kinds.get(job.kind.as_str()).cloned() else {
                continue;
            };
            if !due || !self.live.lock().expect("live lock").insert(job.id.clone()) {
                continue;
            }
            let inner = Arc::clone(self);
            tokio::spawn(async move {
                let id = job.id.clone();
                let answer = kind.cancel(&job).await;
                let word = match answer {
                    CancelAnswer::Sent => Some(CancelResult::Confirmed),
                    CancelAnswer::TooLate => Some(CancelResult::TooLate),
                    CancelAnswer::NotFound => Some(CancelResult::Unsent),
                    CancelAnswer::Unreachable => None,
                };
                let asked_again = match word {
                    Some(word) => inner
                        .set_cancel(&job, Some(CancelResult::Pending), word)
                        .await
                        .is_err(),
                    None => true,
                };
                let mut at = inner.follow_up_at.lock().expect("follow-up lock");
                if asked_again {
                    at.insert(id.clone(), Instant::now() + FOLLOW_UP_EVERY);
                } else {
                    at.remove(&id);
                }
                drop(at);
                inner.live.lock().expect("live lock").remove(&id);
            });
        }
        Ok(())
    }

    async fn set_cancel(
        &self,
        job: &Job,
        from: Option<CancelResult>,
        to: CancelResult,
    ) -> Result<bool, StoreError> {
        let (id, now) = (job.id.clone(), self.now_ms());
        self.store
            .write(Durability::Normal, move |tx| {
                store::set_cancel(tx, &id, from, to, now)
            })
            .await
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
    /// job first; the caller reads it again. A job the vehicle ended answers its unanswered
    /// cancel in the same write.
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
            moved.staged = false;
            moved.activate_requested_at = None;
        }
        let (from, written) = (job.state, moved.clone());
        let ended = self
            .store
            .write(Durability::Normal, move |tx| {
                if !store::transition(tx, from, &written, now)? {
                    return Ok(false);
                }
                if let Some(word) = ended_cancel(written.state) {
                    store::set_cancel(tx, &written.id, Some(CancelResult::Pending), word, now)?;
                }
                Ok::<_, StoreError>(true)
            })
            .await?;
        Ok(ended.then_some(moved))
    }

    /// Records `progress`. A [`Progress::Staged`] job switches only when `may_activate` (an
    /// observe of a job nobody withdrew in a rollout that is not stopped, never a dispatch's
    /// answer) and the guard passes right then.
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
            job.staged = true;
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
                    job.staged = false;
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

    /// The job and its rollout as the store has them now.
    async fn current(&self, id: &JobId) -> Result<Option<(Job, Rollout)>, StoreError> {
        let id = id.clone();
        self.store
            .read(move |conn| store::job_and_rollout(conn, &id))
            .await
    }

    /// The job once the store answers again, if it is still sent.
    async fn still_sent(&self, id: &JobId) -> Option<Job> {
        loop {
            tokio::time::sleep(RESEND_AFTER).await;
            match self.current(id).await {
                Ok(Some((job, _)))
                    if matches!(job.state, JobState::Dispatching | JobState::Running) =>
                {
                    return Some(job);
                }
                Ok(_) => return None,
                Err(error) => tracing::warn!(job = %id, %error, "deploy job unreadable"),
            }
        }
    }

    /// Writes a sent job's way back to the queue, or its refusal. A job someone canceled since
    /// ends `canceled` instead and is never sent again; `unsent` says the vehicle has no such
    /// job, which answers its cancel. The state written, if the job was still being sent.
    async fn back(&self, moved: Job, unsent: bool) -> Result<Option<JobState>, StoreError> {
        let (from, now) = (JobState::Dispatching, self.now_ms());
        let id = moved.id.clone();
        let written = self
            .store
            .write(Durability::Normal, move |tx| {
                let Some(written) = store::transition_unless_canceled(tx, from, &moved, now)?
                else {
                    return Ok(None);
                };
                if written.state == JobState::Canceled && unsent {
                    store::set_cancel(
                        tx,
                        &written.id,
                        Some(CancelResult::Pending),
                        CancelResult::Unsent,
                        now,
                    )?;
                }
                store::delete_tickets(tx, &written.id)?;
                Ok::<_, StoreError>(Some(written.state))
            })
            .await?;
        if written != Some(JobState::Queued) {
            self.resend_at.lock().expect("resend lock").remove(&id);
        }
        Ok(written)
    }

    /// Puts a sent job back in the queue. The scheduler leaves it alone for
    /// a while, so it never picks the job up while this task still holds it.
    async fn requeue(
        &self,
        job: &Job,
        hold: Option<HoldReason>,
        unsent: bool,
    ) -> Result<(), StoreError> {
        self.resend_at
            .lock()
            .expect("resend lock")
            .insert(job.id.clone(), Resend::After(Instant::now() + RESEND_AFTER));
        if state::next(job.state, Event::Requeue).is_none() {
            return Ok(());
        }
        let mut moved = job.clone();
        moved.state = JobState::Queued;
        moved.hold = hold;
        moved.activation_hold = None;
        self.back(moved, unsent).await?;
        Ok(())
    }

    /// Puts a job the vehicle refused for now back in the queue, never as a failure. The
    /// vehicle refused, so no ticket of this send is in use.
    async fn defer(&self, job: &Job, reason: DeferReason) -> Result<(), StoreError> {
        self.resend_at
            .lock()
            .expect("resend lock")
            .insert(job.id.clone(), Resend::deferred(Instant::now()));
        if state::next(job.state, Event::Requeue).is_none() {
            return Ok(());
        }
        let mut moved = job.clone();
        moved.state = JobState::Queued;
        moved.hold = match reason {
            DeferReason::Flight(reason) => Some(reason.into()),
            DeferReason::ThermalHigh | DeferReason::GateUnavailable => None,
        };
        moved.activation_hold = None;
        moved.holds_slot = false;
        moved.word = Some(reason.word().to_owned());
        self.back(moved, false).await?;
        Ok(())
    }

    /// The vehicle refused the send for good.
    async fn rejected(&self, job: &Job, reason: String, detail: String) -> Result<(), StoreError> {
        if state::next(job.state, Event::Rejected).is_none() {
            return Ok(());
        }
        let mut moved = job.clone();
        moved.state = JobState::Failed;
        moved.reason = Some(reason);
        moved.detail = detail;
        moved.hold = None;
        moved.activation_hold = None;
        moved.holds_slot = false;
        moved.finished_at = Some(self.now_ms());
        self.back(moved, false).await?;
        Ok(())
    }

    /// The vehicle does not know a job it was sent. One being sent goes back to the queue;
    /// one it took is lost.
    async fn not_found(&self, job: &Job, unsent: bool) -> Result<(), StoreError> {
        if job.state == JobState::Dispatching {
            return self.requeue(job, None, unsent).await;
        }
        self.step(job, Event::Lost, |_| {}).await?;
        Ok(())
    }

    async fn run_job(self: &Arc<Self>, job: Job, start: Start) -> Result<(), StoreError> {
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
                return self.requeue(&job, Some(hold), false).await;
            }
            if let Some(reason) = self.refused(kind.as_ref(), &job) {
                return self
                    .rejected(&job, reason.as_str().to_owned(), String::new())
                    .await;
            }
            let send = Dispatch {
                job: &job,
                ticket,
                base_url: job.base_url.as_deref(),
            };
            match kind.dispatch(send).await {
                Ok(progress) => {
                    self.progressed(kind.as_ref(), &job, progress, false)
                        .await?;
                }
                // The request may have arrived and the vehicle may be using
                // its ticket. The job stays sent; watching it finds out
                // (`NotFound` puts it back in the queue).
                Err(DispatchError::Unreachable) => {}
                Err(DispatchError::Rejected { reason, detail }) => {
                    self.rejected(&job, reason, detail).await?;
                }
                Err(DispatchError::Deferred(reason)) => return self.defer(&job, reason).await,
            }
        }
        self.watch(kind.as_ref(), &job.id).await
    }

    /// Polls a sent job until it ends. Every round reads the job from the store first, so a
    /// cancel, an abandon or a pause written meanwhile decides what is asked next.
    async fn watch(&self, kind: &dyn JobKindSpec, id: &JobId) -> Result<(), StoreError> {
        loop {
            tokio::time::sleep(kind.poll_interval()).await;
            let Some((job, _)) = self.current(id).await? else {
                return Ok(());
            };
            if !matches!(job.state, JobState::Dispatching | JobState::Running) {
                return Ok(());
            }
            if job.cancel == Some(CancelResult::Pending) {
                match kind.cancel(&job).await {
                    CancelAnswer::Sent | CancelAnswer::Unreachable => {}
                    CancelAnswer::TooLate => {
                        self.set_cancel(&job, Some(CancelResult::Pending), CancelResult::TooLate)
                            .await?;
                    }
                    CancelAnswer::NotFound => return self.not_found(&job, true).await,
                }
            }
            let observed = kind.observe(&job).await;
            // Read again after the vehicle answered: a control written during the read stops
            // a switch the answer would otherwise lead to.
            let Some((job, rollout)) = self.current(id).await? else {
                return Ok(());
            };
            if !matches!(job.state, JobState::Dispatching | JobState::Running) {
                return Ok(());
            }
            match observed {
                Ok(Progress::Staged { word, .. }) if job.cancel == Some(CancelResult::TooLate) => {
                    // Prepared again, so not switched: the cancel is asked once more.
                    self.set_cancel(&job, Some(CancelResult::TooLate), CancelResult::Pending)
                        .await?;
                    let hold = self.activation_hold(kind, &job);
                    self.waiting(&job, word, hold).await?;
                }
                Ok(progress) => {
                    self.progressed(kind, &job, progress, may_activate(&job, &rollout))
                        .await?;
                }
                Err(ObserveError::Unreachable) => {}
                Err(ObserveError::NotFound) => {
                    let unsent = job.cancel == Some(CancelResult::Pending);
                    return self.not_found(&job, unsent).await;
                }
            }
        }
    }
}

/// Whether a prepared `job` may switch at this observe: nobody withdrew it, and its rollout is
/// not stopped, or is paused (never canceled) with an admin's activate request no pause cleared.
fn may_activate(job: &Job, rollout: &Rollout) -> bool {
    let requested = job.activate_requested_at.is_some() && rollout.canceled_at.is_none();
    !job.withdrawn() && (!rollout.stopped() || requested)
}

/// How a job the vehicle ended answers a cancel it had not answered: it canceled or failed,
/// switched to the end, or does not know the job.
fn ended_cancel(state: JobState) -> Option<CancelResult> {
    match state {
        JobState::Canceled | JobState::Failed => Some(CancelResult::Confirmed),
        JobState::Succeeded => Some(CancelResult::TooLate),
        JobState::Lost => Some(CancelResult::Unsent),
        JobState::Queued | JobState::Dispatching | JobState::Running | JobState::Abandoned => None,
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

    #[test]
    fn cursors_name_a_time_and_a_rollout() {
        let id = "8c1f2a90-1b2c-4d3e-8f00-0123456789ab";
        let parsed = cursor(&format!("1000_{id}")).unwrap();
        assert_eq!(parsed.created_at, 1000);
        assert_eq!(parsed.id.as_str(), id);
        for bad in [
            "",
            "1000",
            "x_abc",
            "1000_",
            "1000_no spaces",
            "1000_<script>",
        ] {
            assert_eq!(cursor(bad), None, "{bad:?}");
        }
    }
}
