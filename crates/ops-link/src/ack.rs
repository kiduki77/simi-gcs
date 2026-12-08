//! COMMAND_ACK correlation and single flight (spec A-17, A-18).
//!
//! MAVLink replies carry no request id, so two requests that a reply could answer must never be
//! in flight together. Each request claims a [`FlightKey`]; a second claim of the same key is
//! `request_in_flight`. A COMMAND_ACK answers only the request whose key it matches exactly,
//! component included, that went out on the link the ACK came from, and only when nothing says
//! another requester asked.
//!
//! A command key is held until the vehicle's final ACK. IN_PROGRESS answers the caller (spec
//! A-19) and keeps the key until the final ACK. A command that ends without one (timeout,
//! IN_PROGRESS and then silence, an identity conflict) keeps its key for [`ACK_QUARANTINE`] more,
//! so a late ACK cannot confirm the next command with the same key.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ops_api::{LinkId, ParamName, SendError, Sysid, VehicleResult};
use simi_mavlink::mavlink::dialects::ardupilotmega::{COMMAND_ACK_DATA, MavCmd, MavResult};
use simi_mavlink::{GCS_COMPONENT_ID, GCS_SYSTEM_ID};
use tokio::sync::oneshot;

use crate::link_task::LINK_TASK_COMMANDS;

/// A COMMAND_ACK later than this leaves the command unknown: sent, maybe acted on.
pub const ACK_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a key stays claimed after its command ended without a final ACK.
pub const ACK_QUARANTINE: Duration = ACK_TIMEOUT;

/// What one request waits on. One of each may be in flight.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum FlightKey {
    Command(CommandKey),
    Param { sysid: Sysid, name: ParamName },
    ParamList(Sysid),
    Mission(Sysid),
}

/// The vehicle, command and the component it was sent to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct CommandKey {
    pub sysid: Sysid,
    pub command: u32,
    pub component: u8,
}

impl CommandKey {
    pub fn new(sysid: Sysid, command: MavCmd, component: u8) -> Self {
        Self {
            sysid,
            command: command as u32,
            component,
        }
    }
}

/// The keys in flight, shared with guards that callers hold (a mission transaction).
#[derive(Debug, Clone, Default)]
pub(crate) struct InFlight(Arc<Mutex<HashSet<FlightKey>>>);

/// Holds a key in flight until dropped.
#[derive(Debug)]
pub(crate) struct Flight {
    key: FlightKey,
    owner: InFlight,
}

impl InFlight {
    pub fn claim(&self, key: FlightKey) -> Result<Flight, SendError> {
        let mut keys = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if !keys.insert(key.clone()) {
            return Err(SendError::RequestInFlight);
        }
        Ok(Flight {
            key,
            owner: self.clone(),
        })
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        let mut keys = self.owner.0.lock().unwrap_or_else(PoisonError::into_inner);
        keys.remove(&self.key);
    }
}

/// Who a COMMAND_ACK says asked. MAVLink 2 ACKs name the requester; an older or terse one leaves
/// both fields zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Requester {
    Gcs,
    Other,
    Unstated,
}

fn requester(ack: &COMMAND_ACK_DATA) -> Requester {
    match (ack.target_system, ack.target_component) {
        (0, 0) => Requester::Unstated,
        (GCS_SYSTEM_ID, GCS_COMPONENT_ID) => Requester::Gcs,
        _ => Requester::Other,
    }
}

/// Whether an ACK can answer an operator command at all. One addressed to the link task, another
/// GCS or another component of ours cannot. One that names nobody cannot when the link task sends
/// the same command on its own.
fn answers_operator(ack: &COMMAND_ACK_DATA) -> bool {
    match requester(ack) {
        Requester::Gcs => true,
        Requester::Other => false,
        Requester::Unstated => !LINK_TASK_COMMANDS.contains(&ack.command),
    }
}

/// What the caller hears. Spec A-19: IN_PROGRESS counts as accepted.
fn outcome(result: MavResult) -> Result<(), SendError> {
    let refused = match result {
        MavResult::MAV_RESULT_ACCEPTED | MavResult::MAV_RESULT_IN_PROGRESS => return Ok(()),
        MavResult::MAV_RESULT_TEMPORARILY_REJECTED => VehicleResult::TemporarilyRejected,
        MavResult::MAV_RESULT_DENIED => VehicleResult::Denied,
        MavResult::MAV_RESULT_FAILED => VehicleResult::Failed,
        MavResult::MAV_RESULT_CANCELLED => VehicleResult::Cancelled,
        _ => VehicleResult::Unsupported,
    };
    Err(SendError::VehicleRejected(refused))
}

/// A COMMAND_ACK and where it came from.
pub(crate) struct Ack<'a> {
    pub link: LinkId,
    pub sysid: Sysid,
    pub source_component: u8,
    pub data: &'a COMMAND_ACK_DATA,
    /// The component the vehicle's route names as its autopilot.
    pub autopilot_component: Option<u8>,
}

enum Stage {
    /// The caller waits for the first ACK.
    Awaiting(oneshot::Sender<Result<(), SendError>>),
    /// The vehicle said IN_PROGRESS and the caller has its answer. Each IN_PROGRESS moves the
    /// deadline; the final ACK frees the key.
    Running,
    /// The caller was answered without a final ACK. Every ACK for the key is absorbed until the
    /// deadline.
    Quarantined,
}

struct CommandWait {
    _flight: Flight,
    /// The link the command went out on.
    link: LinkId,
    deadline: Instant,
    stage: Stage,
}

impl CommandWait {
    /// Answers a waiting caller with `error` and holds the key for [`ACK_QUARANTINE`].
    fn quarantine(&mut self, error: SendError, now: Instant) {
        if let Stage::Quarantined = self.stage {
            return;
        }
        if let Stage::Awaiting(reply) = std::mem::replace(&mut self.stage, Stage::Quarantined) {
            let _ = reply.send(Err(error));
        }
        self.deadline = now + ACK_QUARANTINE;
    }
}

/// Commands sent and waiting for their COMMAND_ACK, and keys still held after their caller was
/// answered.
#[derive(Default)]
pub(crate) struct CommandWaits {
    waiting: HashMap<CommandKey, CommandWait>,
}

impl CommandWaits {
    pub fn insert(
        &mut self,
        key: CommandKey,
        flight: Flight,
        link: LinkId,
        deadline: Instant,
        reply: oneshot::Sender<Result<(), SendError>>,
    ) {
        self.waiting.insert(
            key,
            CommandWait {
                _flight: flight,
                link,
                deadline,
                stage: Stage::Awaiting(reply),
            },
        );
    }

    /// Answers the command this ACK is for, if any. The key includes the component the ACK came
    /// from. An autopilot may answer from component 0 or 1 whichever it was sent to, so an ACK
    /// from 0 or 1 also answers the vehicle's autopilot component; a payload component gets no
    /// such allowance.
    pub fn on_ack(&mut self, ack: &Ack<'_>, now: Instant) {
        if !answers_operator(ack.data) {
            return;
        }
        let command = ack.data.command;
        let direct = CommandKey::new(ack.sysid, command, ack.source_component);
        let alias = ack
            .autopilot_component
            .filter(|autopilot| {
                matches!(ack.source_component, 0 | 1) && *autopilot != ack.source_component
            })
            .map(|autopilot| CommandKey::new(ack.sysid, command, autopilot));
        let running = ack.data.result == MavResult::MAV_RESULT_IN_PROGRESS;
        for key in [Some(direct), alias].into_iter().flatten() {
            let Some(wait) = self.waiting.get_mut(&key) else {
                continue;
            };
            if wait.link != ack.link {
                continue;
            }
            match std::mem::replace(&mut wait.stage, Stage::Running) {
                Stage::Awaiting(reply) => {
                    let _ = reply.send(outcome(ack.data.result));
                }
                Stage::Running => {}
                Stage::Quarantined => {
                    wait.stage = Stage::Quarantined;
                    continue;
                }
            }
            if running {
                wait.deadline = now + ACK_TIMEOUT;
            } else {
                self.waiting.remove(&key);
            }
        }
    }

    /// Answers every caller waiting on `sysid` with `error` and quarantines the keys.
    pub fn fail_vehicle(&mut self, sysid: Sysid, error: SendError, now: Instant) {
        for (key, wait) in &mut self.waiting {
            if key.sysid == sysid {
                wait.quarantine(error, now);
            }
        }
    }

    /// Fails every caller past its deadline with `NoAck` and quarantines its key. Frees keys
    /// whose quarantine is over.
    pub fn expire(&mut self, now: Instant) {
        self.waiting.retain(|_, wait| {
            if wait.deadline > now {
                return true;
            }
            if let Stage::Quarantined = wait.stage {
                return false;
            }
            wait.quarantine(SendError::NoAck, now);
            true
        });
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.waiting.values().map(|wait| wait.deadline).min()
    }
}

#[cfg(test)]
mod tests {
    use simi_mavlink::mavlink::dialects::ardupilotmega::COMMAND_ACK_DATA;

    use super::*;

    fn sysid() -> Sysid {
        Sysid::new(7).unwrap()
    }

    fn ack(command: MavCmd, target: (u8, u8)) -> COMMAND_ACK_DATA {
        COMMAND_ACK_DATA {
            command,
            result: MavResult::MAV_RESULT_ACCEPTED,
            target_system: target.0,
            target_component: target.1,
            ..COMMAND_ACK_DATA::DEFAULT
        }
    }

    #[test]
    fn second_claim_of_a_key_is_refused_until_the_first_drops() {
        let flights = InFlight::default();
        let key = FlightKey::Mission(sysid());
        let first = flights.claim(key.clone()).unwrap();
        assert_eq!(
            flights.claim(key.clone()).unwrap_err(),
            SendError::RequestInFlight
        );
        drop(first);
        assert!(flights.claim(key).is_ok());
    }

    #[test]
    fn requester_decides_who_an_ack_can_answer() {
        let arm = MavCmd::MAV_CMD_COMPONENT_ARM_DISARM;
        let interval = MavCmd::MAV_CMD_SET_MESSAGE_INTERVAL;
        assert!(answers_operator(&ack(
            arm,
            (GCS_SYSTEM_ID, GCS_COMPONENT_ID)
        )));
        assert!(answers_operator(&ack(arm, (0, 0))));
        assert!(!answers_operator(&ack(arm, (GCS_SYSTEM_ID, 190))));
        assert!(!answers_operator(&ack(arm, (250, 0))));
        assert!(answers_operator(&ack(
            interval,
            (GCS_SYSTEM_ID, GCS_COMPONENT_ID)
        )));
        assert!(!answers_operator(&ack(interval, (0, 0))));
    }
}
