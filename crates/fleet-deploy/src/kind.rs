//! What differs between job kinds (AI model, AI rollback, AI profile, drone
//! software): the request a vehicle gets, the words it answers with, and
//! the guard site it must pass. One [`JobKindSpec`] implementation each.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use ops_api::{BlockReason, ConfigPath, GuardSite};
use simi_wire::ai::Ticket;

use crate::model::Job;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The guard a job passes right before every send. There is no way to send
/// without one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    Site(GuardSite),
    /// A change confined to these config paths, for sites whose policy
    /// allows some paths while armed.
    ChangedKeys(GuardSite, Vec<ConfigPath>),
    /// The send only downloads and prepares, so it passes no guard. The
    /// switch to what was prepared, [`JobKindSpec::activate`], passes this
    /// site.
    Staged(GuardSite),
    /// Judged right before every send, like [`Gate::Site`], but a vehicle
    /// the guard blocks fails the job instead of holding it (appendix B
    /// 거부).
    Refuse(GuardSite),
}

/// What the vehicle says about a job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    Working {
        /// The kind's word for the step, shown as is.
        word: String,
        /// Still downloading or otherwise using a concurrent slot.
        holds_slot: bool,
    },
    /// Prepared and waiting for [`JobKindSpec::activate`]. `handle` is the
    /// vehicle's own id for the job, used in the same poll only and never
    /// stored.
    Staged { word: String, handle: String },
    Done {
        finish: crate::state::Finish,
        word: String,
        reason: Option<String>,
        detail: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchError {
    /// The request may not have arrived. The job waits and is sent again,
    /// and the vehicle treats the same request id as the same job.
    Unreachable,
    /// The vehicle refused it.
    Rejected { reason: String, detail: String },
    /// Not now, and never a failure.
    Deferred(DeferReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferReason {
    /// The vehicle's own flight check refused.
    Flight(BlockReason),
    ThermalHigh,
    /// The model registry could not answer.
    GateUnavailable,
}

impl DeferReason {
    /// The job's word while it waits.
    pub const fn word(self) -> &'static str {
        match self {
            Self::Flight(BlockReason::Armed) => "armed",
            Self::Flight(BlockReason::ArmedUnknown) => "armed_unknown",
            Self::Flight(BlockReason::Stale) => "stale",
            Self::Flight(BlockReason::LinkLost) => "link_lost",
            Self::ThermalHigh => "thermal_high",
            Self::GateUnavailable => "gate_unavailable",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObserveError {
    Unreachable,
    /// The vehicle does not know the job's request id.
    NotFound,
}

/// How the vehicle answered a cancel of a job it was sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelAnswer {
    /// The vehicle took the cancel.
    Sent,
    /// The vehicle had already switched, or the kind has no cancel.
    TooLate,
    /// The vehicle does not have the job.
    NotFound,
    /// No answer; the cancel is asked again.
    Unreachable,
}

/// One send of a job.
#[derive(Debug)]
pub struct Dispatch<'a> {
    pub job: &'a Job,
    /// Present when the job has artifacts. Its sha256 is stored before the
    /// send; the ticket itself lives only in this request.
    pub ticket: Option<Ticket>,
    /// `https://host:port` of the transfer listener this vehicle reaches.
    /// Present when the job has artifacts.
    pub base_url: Option<&'a str>,
}

pub trait JobKindSpec: Send + Sync + 'static {
    /// The `kind` rollouts and jobs are stored with, such as `ai_model`.
    fn name(&self) -> &'static str;

    fn gate(&self, job: &Job) -> Gate;

    /// Sends the job. Must be idempotent by [`crate::JobId::request_id`].
    fn dispatch<'a>(&'a self, send: Dispatch<'a>)
    -> BoxFuture<'a, Result<Progress, DispatchError>>;

    /// Asks the vehicle how the job stands. It may wait for a change, up to
    /// about [`Self::poll_interval`].
    fn observe<'a>(&'a self, job: &'a Job) -> BoxFuture<'a, Result<Progress, ObserveError>>;

    /// Switches a [`Progress::Staged`] job to what it prepared. Exactly one
    /// vehicle request; the engine calls it right after the guard passed.
    fn activate<'a>(
        &'a self,
        _job: &'a Job,
        _handle: &'a str,
    ) -> BoxFuture<'a, Result<Progress, DispatchError>> {
        Box::pin(async {
            Err(DispatchError::Rejected {
                reason: "no_activation".to_owned(),
                detail: String::new(),
            })
        })
    }

    /// Cancels a sent job on the vehicle. At most a read and the cancel request; never while the
    /// job is being sent. A kind with no cancel answers [`CancelAnswer::TooLate`].
    fn cancel<'a>(&'a self, _job: &'a Job) -> BoxFuture<'a, CancelAnswer> {
        Box::pin(async { CancelAnswer::TooLate })
    }

    /// The pause between two [`Self::observe`] calls.
    fn poll_interval(&self) -> Duration {
        Duration::from_secs(2)
    }
}
