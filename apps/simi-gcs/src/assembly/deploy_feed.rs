//! Deploy rollouts, jobs and each vehicle's AI state as app stream frames (spec DEP-25):
//! `deploy` `rollout`, `deploy` `job` and `deploy` `vehicle_ai`, once each on connect and again
//! whenever one changes.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::Message;
use fleet_deploy::{DeployBook, JobView, RolloutSummary};
use fleet_models::{Observed, VehicleAi, VehicleFacts};
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream};
use serde::Serialize;
use tokio::sync::watch;
use utoipa::ToSchema;

use super::stream::GcsStreamMessage;

/// How often the cached capability reports are read again (G5-27 §6).
const FACTS_EVERY: Duration = Duration::from_secs(1);

/// Deploy changes, sent when they happen and once when a client connects.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum DeployMessage {
    /// A rollout whose summary changed.
    Rollout(RolloutSummary),
    /// A job that changed, other than its `updated_at`.
    Job(JobView),
    /// A vehicle whose open job or cached model slots changed.
    VehicleAi(VehicleAiFrame),
}

/// How the GCS last reached a vehicle's agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentSeen {
    /// Paired, never reached since start.
    Never,
    /// No paired companion.
    NoCompanion,
    /// The agent has no capabilities route.
    TooOld,
    /// The agent's answer did not read.
    Unreadable,
    Seen,
}

/// One vehicle's open deploy job and the cached slots of each workload it runs.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct VehicleAiFrame {
    pub sysid: u8,
    pub job: Option<VehicleJobRef>,
    pub observed: AgentSeen,
    /// When the report was read, Unix milliseconds.
    pub observed_at: Option<i64>,
    pub workloads: Vec<WorkloadSlots>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct VehicleJobRef {
    pub job_id: String,
    pub rollout_id: String,
    pub kind: String,
    pub state: String,
    pub word: Option<String>,
    pub hold: Option<String>,
    pub activation_hold: Option<String>,
    pub cancel: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct WorkloadSlots {
    pub workload: String,
    pub active: Option<AiSlotRef>,
    pub previous: Option<AiSlotRef>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct AiSlotRef {
    pub release_digest: String,
    pub model_id: Option<String>,
    pub version: Option<String>,
}

/// Every registered vehicle's frame, by sysid.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VehicleAiBook {
    pub vehicles: Vec<VehicleAiFrame>,
}

fn job_ref(job: &JobView) -> VehicleJobRef {
    VehicleJobRef {
        job_id: job.job_id.as_str().to_owned(),
        rollout_id: job.rollout_id.as_str().to_owned(),
        kind: job.kind.clone(),
        state: job.state.as_str().to_owned(),
        word: job.word.clone(),
        hold: job.hold.map(|hold| hold.as_str().to_owned()),
        activation_hold: job.activation_hold.map(|hold| hold.as_str().to_owned()),
        cancel: job.cancel.map(|cancel| cancel.as_str().to_owned()),
    }
}

/// A capability report's slot as a frame shows it.
macro_rules! slot_ref {
    ($slot:expr) => {
        $slot.as_ref().map(|slot| AiSlotRef {
            release_digest: slot.release_digest.clone(),
            model_id: slot.model_id.clone(),
            version: slot.version.clone(),
        })
    };
}

/// A vehicle's frame. The report's age is left out, so a frame changes only with the job or
/// the report.
fn frame(vehicle: &VehicleAi, book: &DeployBook) -> VehicleAiFrame {
    let job = book
        .jobs
        .iter()
        .find(|job| job.sysid.get() == vehicle.sysid && !job.state.is_terminal())
        .map(job_ref);
    let (observed, observed_at, workloads) = match &vehicle.observed {
        Observed::Never => (AgentSeen::Never, None, Vec::new()),
        Observed::NoCompanion => (AgentSeen::NoCompanion, None, Vec::new()),
        Observed::AgentTooOld { at_ms, .. } => (AgentSeen::TooOld, Some(*at_ms), Vec::new()),
        Observed::Unreadable { at_ms, .. } => (AgentSeen::Unreadable, Some(*at_ms), Vec::new()),
        Observed::Seen { report, at_ms, .. } => {
            let workloads = report
                .ai
                .iter()
                .flat_map(|ai| &ai.workloads)
                .map(|(workload, state)| WorkloadSlots {
                    workload: workload.clone(),
                    active: slot_ref!(state.slots.active),
                    previous: slot_ref!(state.slots.previous),
                })
                .collect();
            (AgentSeen::Seen, Some(*at_ms), workloads)
        }
    };
    VehicleAiFrame {
        sysid: vehicle.sysid,
        job,
        observed,
        observed_at,
        workloads,
    }
}

/// Each vehicle's frame from the deploy book and the cached capability reports `facts` holds,
/// read every second.
pub fn vehicle_ai_book(
    mut deploy: watch::Receiver<DeployBook>,
    facts: Arc<dyn VehicleFacts>,
) -> watch::Receiver<VehicleAiBook> {
    let (sender, receiver) = watch::channel(VehicleAiBook::default());
    tokio::spawn(async move {
        let mut known: Vec<VehicleAi> = Vec::new();
        loop {
            match facts.known().await {
                Ok(vehicles) => known = vehicles,
                Err(_) => tracing::debug!("capability reports unavailable, frames kept"),
            }
            let book = {
                let deploy = deploy.borrow_and_update();
                VehicleAiBook {
                    vehicles: known
                        .iter()
                        .map(|vehicle| frame(vehicle, &deploy))
                        .collect(),
                }
            };
            sender.send_if_modified(|current| {
                let changed = *current != book;
                if changed {
                    *current = book;
                }
                changed
            });
            tokio::select! {
                () = sender.closed() => return,
                changed = deploy.changed() => if changed.is_err() { return },
                () = tokio::time::sleep(FACTS_EVERY) => {}
            }
        }
    });
    receiver
}

fn text(message: DeployMessage) -> Message {
    let text = serde_json::to_string(&GcsStreamMessage::Deploy(message))
        .expect("a deploy frame serializes");
    Message::Text(text.into())
}

/// Two views of a job differ by more than the time of their last write.
fn moved(sent: &JobView, now: &JobView) -> bool {
    let unstamped = |job: &JobView| JobView {
        updated_at: 0,
        ..job.clone()
    };
    unstamped(sent) != unstamped(now)
}

/// The rollouts and jobs of `book` this connection has not seen as they are now.
#[derive(Default)]
struct SentBook {
    rollouts: HashMap<String, RolloutSummary>,
    jobs: HashMap<String, JobView>,
}

impl SentBook {
    fn changes(&mut self, book: &DeployBook) -> Vec<Message> {
        let mut batch = Vec::new();
        for rollout in &book.rollouts {
            let id = rollout.id.as_str();
            if self.rollouts.get(id) != Some(rollout) {
                self.rollouts.insert(id.to_owned(), rollout.clone());
                batch.push(text(DeployMessage::Rollout(rollout.clone())));
            }
        }
        for job in &book.jobs {
            let id = job.job_id.as_str();
            if self.jobs.get(id).is_none_or(|sent| moved(sent, job)) {
                self.jobs.insert(id.to_owned(), job.clone());
                batch.push(text(DeployMessage::Job(job.clone())));
            }
        }
        self.rollouts.retain(|id, _| {
            book.rollouts
                .iter()
                .any(|rollout| rollout.id.as_str() == id)
        });
        self.jobs
            .retain(|id, _| book.jobs.iter().any(|job| job.job_id.as_str() == id));
        batch
    }
}

/// The `deploy` frames of one connection: every rollout, job and vehicle once, then each one
/// that changed.
pub fn deploy_messages(
    mut book: watch::Receiver<DeployBook>,
    mut vehicle_ai: watch::Receiver<VehicleAiBook>,
) -> BoxStream<'static, Message> {
    book.mark_changed();
    vehicle_ai.mark_changed();
    let deploy = stream::unfold(
        (book, SentBook::default()),
        |(mut book, mut sent)| async move {
            book.changed().await.ok()?;
            let batch = sent.changes(&book.borrow_and_update());
            Some((stream::iter(batch), (book, sent)))
        },
    )
    .flatten();
    let vehicles = stream::unfold(
        (vehicle_ai, HashMap::<u8, VehicleAiFrame>::new()),
        |(mut vehicle_ai, mut sent)| async move {
            vehicle_ai.changed().await.ok()?;
            let mut batch = Vec::new();
            for vehicle in &vehicle_ai.borrow_and_update().vehicles {
                if sent.get(&vehicle.sysid) != Some(vehicle) {
                    sent.insert(vehicle.sysid, vehicle.clone());
                    batch.push(text(DeployMessage::VehicleAi(vehicle.clone())));
                }
            }
            Some((stream::iter(batch), (vehicle_ai, sent)))
        },
    )
    .flatten();
    stream::select(deploy, vehicles).boxed()
}

#[cfg(test)]
#[path = "deploy_feed_tests.rs"]
mod tests;
