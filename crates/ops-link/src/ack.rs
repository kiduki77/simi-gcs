//! COMMAND_ACK correlation and single flight (spec A-17, A-18, A-19, A-26).
//!
//! MAVLink replies carry no request id. A COMMAND_ACK answers a command only when its key matches
//! exactly, component included, it came from a link the command went out on, and nothing says
//! another requester asked.
//!
//! Each command key keeps every command an ACK may still answer. One rule settles every overlap:
//! an ACK that either of two commands on the key could have caused, or that came on a link where
//! the identity rule does not trust the device (A-15), never resolves the waiting command as a
//! clean result. The caller hears `AckAmbiguous` and telemetry decides.
//! - A second send while a command on the key waits for its ACK is `request_in_flight`. An A-26
//!   emergency command that differs from the waiting one is never refused: it goes out and the
//!   waiting caller hears `Superseded`.
//! - IN_PROGRESS answers the caller as accepted and frees the key (A-19). The command stays on the
//!   key until its final ACK, or until [`ACK_TIMEOUT`] plus [`ACK_QUARANTINE`] pass without an
//!   IN_PROGRESS, and never before a later command on the key stops waiting, so its final ACK
//!   cannot confirm the next command.
//! - A command answered without its own ACK (timeout, identity conflict, superseded, ambiguous)
//!   holds the key for [`ACK_QUARANTINE`] more. Only a byte-identical command or an emergency
//!   command goes out then.
//! - A byte-identical command replaces a quarantined or running one: an ACK for either says the
//!   same thing.
//! - Frames get lost on real links, so a command whose repeat means the same thing (the A-26
//!   emergency commands, arm and disarm) goes out again every [`RESEND_AFTER`] while it waits for
//!   its first ACK, as the MAVLink command protocol asks. The deadline does not move. A copy goes
//!   only while the vehicle's latest HEARTBEAT from a link the identity rule trusts, no older than
//!   [`HEARTBEAT_FRESH_FOR`], shows the armed bit and custom mode it showed at the first send, so a
//!   copy never undoes a failsafe, an RC mode switch or an RC disarm. A command sent past an
//!   identity conflict mute has no trusted link: each link it went out on may carry its own board,
//!   so every one of them must show its first-send state. The link manager stops every earlier
//!   command's copies, on every key, when a later operator flight request goes out or is refused
//!   ([`ops_api::EarlierCopies::Stop`]), so a copy never undoes the operator's latest command
//!   ([`CommandWaits::stop_resends`]). A repeat of the same command does not: it asks for what the
//!   copies carry. Each copy on each link may draw its own ACK, so the command stays on its key
//!   until every one is answered or its window ends, and a late copy's ACK cannot confirm the next
//!   command. A router that forwards one ACK
//!   onto two links delivers the same frame twice; it counts once.
//! - A command whose copies a different request stopped no longer carries the operator's latest
//!   intent, so the operator's identical repeat goes out past it when the command is on
//!   [`REPEAT_AFTER_STOP`]. When a different autopilot command went out in between, the earlier
//!   one stays on the key for its late ACK: that ACK no longer means what the repeat's would, so
//!   it answers the repeat `AckAmbiguous` and telemetry decides.
//! - While a copy is unanswered a refusal does not answer the caller: the vehicle may refuse one
//!   copy and carry out the next. ACCEPTED or IN_PROGRESS from any copy is accepted. A refusal with
//!   a copy still unanswered at the deadline is `AckAmbiguous`; a refusal of every copy is the
//!   refusal.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ops_api::{LinkId, ParamName, QueuedBy, SendError, Sysid, VehicleResult};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    COMMAND_ACK_DATA, HEARTBEAT_DATA, MavCmd, MavMessage, MavModeFlag, MavResult,
};
use simi_mavlink::{GCS_COMPONENT_ID, GCS_SYSTEM_ID};
use simi_mavlink::{MavCommand, Wire};
use tokio::sync::oneshot;

use crate::link_task::LINK_TASK_COMMANDS;

/// A COMMAND_ACK later than this leaves the command unknown: sent, maybe acted on.
pub const ACK_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a command answered without its own ACK still holds its key.
pub const ACK_QUARANTINE: Duration = ACK_TIMEOUT;
/// How long a resendable command waits for its first ACK before the same command goes out again.
/// Copies go at 0, 1 and 2 s inside the [`ACK_TIMEOUT`].
pub const RESEND_AFTER: Duration = Duration::from_secs(1);
/// A HEARTBEAT older than this says nothing about the vehicle now. Two HEARTBEAT periods: one lost
/// HEARTBEAT does not stop a resend.
pub const HEARTBEAT_FRESH_FOR: Duration = Duration::from_secs(2);

/// Spec A-26: return, land, every mode change (hold and continue are mode changes) and speed
/// change. The operator can always send these to a flying vehicle.
const EMERGENCY_COMMANDS: [MavCmd; 4] = [
    MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH,
    MavCmd::MAV_CMD_NAV_LAND,
    MavCmd::MAV_CMD_DO_SET_MODE,
    MavCmd::MAV_CMD_DO_CHANGE_SPEED,
];

/// Commands a vehicle answers the same way however many copies arrive: a second copy of a mode
/// change, return, land, speed change, arm or disarm finds the vehicle already there.
const RESENDABLE_COMMANDS: [MavCmd; 5] = [
    MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH,
    MavCmd::MAV_CMD_NAV_LAND,
    MavCmd::MAV_CMD_DO_SET_MODE,
    MavCmd::MAV_CMD_DO_CHANGE_SPEED,
    MavCmd::MAV_CMD_COMPONENT_ARM_DISARM,
];

/// Commands whose repeat after a different request asks for the same thing again: the resendable
/// set and DO_REPOSITION (goto, land_here, change_altitude). mission_start, takeoff, motor_test and
/// every payload command keep single flight (spec A-17, A-19).
const REPEAT_AFTER_STOP: [MavCmd; 6] = [
    MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH,
    MavCmd::MAV_CMD_NAV_LAND,
    MavCmd::MAV_CMD_DO_SET_MODE,
    MavCmd::MAV_CMD_DO_CHANGE_SPEED,
    MavCmd::MAV_CMD_COMPONENT_ARM_DISARM,
    MavCmd::MAV_CMD_DO_REPOSITION,
];

/// What one request waits on, other than commands. One of each may be in flight.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum FlightKey {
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

/// A command as it goes on the wire, compared bit for bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sent(Wire);

impl Sent {
    pub fn of(command: &MavCommand) -> Self {
        Self(command.wire())
    }

    pub fn emergency(self) -> bool {
        EMERGENCY_COMMANDS
            .iter()
            .any(|command| *command as u32 == self.0.command())
    }

    fn resendable(self) -> bool {
        RESENDABLE_COMMANDS
            .iter()
            .any(|command| *command as u32 == self.0.command())
    }

    fn repeats_after_stop(self) -> bool {
        REPEAT_AFTER_STOP
            .iter()
            .any(|command| *command as u32 == self.0.command())
    }
}

/// A command's messages as they went out, one per link, and whether they went past an identity
/// conflict mute.
#[derive(Debug, Clone)]
pub(crate) struct Copies {
    pub messages: Vec<(LinkId, MavMessage)>,
    pub past_mute: bool,
}

impl Copies {
    /// The next copy. COMMAND_LONG counts its copies in `confirmation`; COMMAND_INT has no such
    /// field.
    fn next(&mut self) -> Copies {
        for (_, message) in &mut self.messages {
            if let MavMessage::COMMAND_LONG(long) = message {
                long.confirmation = long.confirmation.saturating_add(1);
            }
        }
        self.clone()
    }
}

/// What a vehicle's autopilot HEARTBEAT shows that another actor may change while a command
/// waits: a failsafe or the pilot's RC switch changes the mode, an RC disarm the armed bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HeartbeatState {
    armed: bool,
    custom_mode: u32,
}

impl HeartbeatState {
    pub fn of(heartbeat: &HEARTBEAT_DATA) -> Self {
        Self {
            armed: heartbeat
                .base_mode
                .contains(MavModeFlag::MAV_MODE_FLAG_SAFETY_ARMED),
            custom_mode: heartbeat.custom_mode,
        }
    }
}

/// The latest autopilot HEARTBEAT a link carried for a vehicle.
#[derive(Debug, Clone, Copy)]
struct Heard {
    state: HeartbeatState,
    at: Instant,
    /// Whether the identity rule trusted the link for the vehicle then.
    trusted: bool,
}

/// Every vehicle's latest autopilot HEARTBEAT on each link.
#[derive(Default)]
struct Heartbeats(HashMap<(Sysid, LinkId), Heard>);

impl Heartbeats {
    fn fresh(heard: &Heard, now: Instant) -> bool {
        now.saturating_duration_since(heard.at) < HEARTBEAT_FRESH_FOR
    }

    /// The vehicle's state in its latest fresh HEARTBEAT from a link the identity rule trusted.
    fn trusted(&self, sysid: Sysid, now: Instant) -> Option<HeartbeatState> {
        self.0
            .iter()
            .filter(|((vehicle, _), heard)| *vehicle == sysid && heard.trusted)
            .map(|(_, heard)| heard)
            .max_by_key(|heard| heard.at)
            .filter(|heard| Self::fresh(heard, now))
            .map(|heard| heard.state)
    }

    /// The state in the vehicle's fresh HEARTBEAT on `link`, trusted or not.
    fn on(&self, sysid: Sysid, link: LinkId, now: Instant) -> Option<HeartbeatState> {
        self.0
            .get(&(sysid, link))
            .filter(|heard| Self::fresh(heard, now))
            .map(|heard| heard.state)
    }

    /// What `copies` go out under now: the trusted state, or past an identity conflict mute, the
    /// state on each link. `None` while a state is unknown or stale.
    fn before(&self, sysid: Sysid, copies: &Copies, now: Instant) -> Option<Before> {
        if !copies.past_mute {
            return self.trusted(sysid, now).map(Before::Trusted);
        }
        copies
            .messages
            .iter()
            .map(|(link, _)| Some((*link, self.on(sysid, *link, now)?)))
            .collect::<Option<Vec<_>>>()
            .map(Before::EachLink)
    }
}

/// What the vehicle's HEARTBEATs showed at a command's first send.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Before {
    /// The latest HEARTBEAT from a link the identity rule trusts.
    Trusted(HeartbeatState),
    /// Sent past an identity conflict mute, when no link is trusted (A-15): the HEARTBEAT on each
    /// link the command went out on, each maybe from its own board.
    EachLink(Vec<(LinkId, HeartbeatState)>),
}

impl Before {
    /// Whether a HEARTBEAT just heard on `link` shows a change.
    fn changed_by(&self, link: LinkId, heard: &Heard) -> bool {
        match self {
            Self::Trusted(state) => heard.trusted && *state != heard.state,
            Self::EachLink(states) => states
                .iter()
                .any(|(on, state)| *on == link && *state != heard.state),
        }
    }
}

/// When a resendable command goes out again, what goes, and the vehicle state it goes under.
struct Resend {
    at: Instant,
    copies: Copies,
    before: Before,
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
            return Err(SendError::RequestInFlight { by: None });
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
    /// The frame's sequence number. The same frame forwarded onto two links carries the same one.
    pub seq: u8,
    /// The component the vehicle's route names as its autopilot.
    pub autopilot_component: Option<u8>,
}

type Reply = oneshot::Sender<Result<(), SendError>>;

enum Stage {
    /// The caller waits for the first ACK. Only an ACK from a link in `clean` may answer it
    /// cleanly. Another link may carry a device the identity rule does not trust (A-15).
    /// `refused` is the latest refusal while a copy is still unanswered.
    Awaiting {
        reply: Reply,
        clean: Vec<LinkId>,
        refused: Option<MavResult>,
    },
    /// IN_PROGRESS answered the caller and freed the key. Each IN_PROGRESS keeps the command on
    /// the key longer; the final ACK ends it.
    Running,
    /// The caller was answered without the command's own ACK. Holds the key and absorbs ACKs.
    Quarantined,
}

/// One command an ACK on its key may still answer.
struct Outstanding {
    sent: Sent,
    /// The links it went out on.
    links: Vec<LinkId>,
    /// When it stops counting.
    until: Instant,
    stage: Stage,
    /// Messages sent, one per copy per link, not yet answered by a final ACK.
    unanswered: usize,
    resend: Option<Resend>,
    /// The ACK frames applied, by sequence number and link.
    acks: Vec<(u8, LinkId)>,
    by: QueuedBy,
    /// A different request stopped its copies: they no longer carry the operator's latest intent.
    stopped: bool,
    /// A different command to the autopilot went out after it: its ACK no longer means what a
    /// later identical command's ACK would.
    contradicted: bool,
}

impl Outstanding {
    /// Answers a waiting caller with `error` and holds the key for [`ACK_QUARANTINE`]. A command
    /// already answered keeps its stage: a running one stays answerable.
    fn end(&mut self, error: SendError, now: Instant) {
        if !self.awaiting() {
            return;
        }
        if let Stage::Awaiting { reply, .. } =
            std::mem::replace(&mut self.stage, Stage::Quarantined)
        {
            let _ = reply.send(Err(error));
            self.until = self.until.max(now) + ACK_QUARANTINE;
        }
    }

    fn awaiting(&self) -> bool {
        matches!(self.stage, Stage::Awaiting { .. })
    }

    /// False for a frame already applied from another link: one ACK a router forwarded onto both.
    /// Two ACKs that share a sequence number by chance count once, which only keeps the command
    /// answerable longer.
    fn first_sight(&mut self, seq: u8, link: LinkId) -> bool {
        if self
            .acks
            .iter()
            .any(|(seen, on)| *seen == seq && *on != link)
        {
            return false;
        }
        self.acks.push((seq, link));
        true
    }

    fn refused(&self) -> bool {
        matches!(
            self.stage,
            Stage::Awaiting {
                refused: Some(_),
                ..
            }
        )
    }
}

/// Applies an ACK that only `command` could have caused. True when the command is done: a final
/// ACK came for every message sent.
fn answer_one(command: &mut Outstanding, link: LinkId, result: MavResult, now: Instant) -> bool {
    let running = result == MavResult::MAV_RESULT_IN_PROGRESS;
    if !running {
        command.unanswered = command.unanswered.saturating_sub(1);
    }
    let done = !running && command.unanswered == 0;
    if let Stage::Awaiting { clean, refused, .. } = &mut command.stage {
        if !clean.contains(&link) {
            command.end(SendError::AckAmbiguous, now);
            return false;
        }
        if outcome(result).is_err() && !done {
            *refused = Some(result);
            command.resend = None;
            return false;
        }
        if let Stage::Awaiting { reply, .. } = std::mem::replace(&mut command.stage, Stage::Running)
        {
            let _ = reply.send(outcome(result));
        }
    }
    match command.stage {
        Stage::Quarantined => false,
        Stage::Awaiting { .. } | Stage::Running => {
            command.until = now + ACK_TIMEOUT + ACK_QUARANTINE;
            done
        }
    }
}

/// Every command key with commands an ACK may still answer, oldest first.
#[derive(Default)]
pub(crate) struct CommandWaits {
    keys: HashMap<CommandKey, Vec<Outstanding>>,
    heartbeats: Heartbeats,
}

impl CommandWaits {
    /// Whether `sent` may go out on `key` now. A refusal names who queued the command that blocks.
    pub fn admit(&self, key: CommandKey, sent: Sent) -> Result<(), SendError> {
        let blocker = self.keys.get(&key).and_then(|outstanding| {
            outstanding.iter().find(|earlier| match earlier.stage {
                Stage::Awaiting { .. } if earlier.sent == sent => {
                    !(earlier.stopped && sent.repeats_after_stop())
                }
                Stage::Awaiting { .. } => !sent.emergency(),
                Stage::Quarantined => earlier.sent != sent && !sent.emergency(),
                Stage::Running => false,
            })
        });
        match blocker {
            Some(earlier) => Err(SendError::RequestInFlight {
                by: Some(earlier.by),
            }),
            None => Ok(()),
        }
    }

    /// Records a command [`Self::admit`] let out as `copies`, answered cleanly only from links in
    /// `clean`. It supersedes the one waiting and replaces earlier identical commands, except one
    /// a different autopilot command contradicted, which stays for its late ACK. A running command
    /// stays answerable at least as long as the new one waits, so its final ACK cannot confirm it.
    #[expect(
        clippy::too_many_arguments,
        reason = "one record, built once by the link manager"
    )]
    pub fn insert(
        &mut self,
        key: CommandKey,
        sent: Sent,
        copies: Copies,
        clean: Vec<LinkId>,
        by: QueuedBy,
        now: Instant,
        reply: Reply,
    ) {
        let links = copies.messages.iter().map(|(link, _)| *link).collect();
        let unanswered = copies.messages.len();
        let resend = sent
            .resendable()
            .then(|| self.heartbeats.before(key.sysid, &copies, now))
            .flatten()
            .map(|before| Resend {
                at: now + RESEND_AFTER,
                copies,
                before,
            });
        let outstanding = self.keys.entry(key).or_default();
        let until = now + ACK_TIMEOUT;
        for earlier in outstanding.iter_mut() {
            if matches!(earlier.stage, Stage::Running) {
                earlier.until = earlier.until.max(until);
            }
            earlier.end(SendError::Superseded, now);
        }
        outstanding.retain(|earlier| earlier.sent != sent || earlier.contradicted);
        outstanding.push(Outstanding {
            sent,
            links,
            until,
            stage: Stage::Awaiting {
                reply,
                clean,
                refused: None,
            },
            unanswered,
            resend,
            acks: Vec::new(),
            by,
            stopped: false,
            contradicted: false,
        });
    }

    /// Marks every command to the same component of the vehicle as `key` that differs from `sent`
    /// contradicted: `sent` goes out to the autopilot after them and may change what their ACK
    /// reports.
    pub fn contradict(&mut self, key: CommandKey, sent: Sent) {
        for (other, outstanding) in &mut self.keys {
            if other.sysid == key.sysid && other.component == key.component {
                for earlier in outstanding
                    .iter_mut()
                    .filter(|earlier| earlier.sent != sent)
                {
                    earlier.contradicted = true;
                }
            }
        }
    }

    /// Stops the copies of every command to `sysid` on every key, except those of a command the
    /// same as `keep`, and marks each one stopped, copies or not: a later request to the vehicle
    /// overrides them, whether it goes out or is refused, unless it asks for the same thing.
    pub fn stop_resends(&mut self, sysid: Sysid, keep: Option<Sent>) {
        for (key, outstanding) in &mut self.keys {
            if key.sysid == sysid {
                for earlier in outstanding {
                    if keep != Some(earlier.sent) {
                        earlier.resend = None;
                        earlier.stopped = true;
                    }
                }
            }
        }
    }

    /// Forgets a removed link: its HEARTBEATs, and its share of every command's copies, so the
    /// boards on the remaining links still decide.
    pub fn link_removed(&mut self, link: LinkId) {
        self.heartbeats.0.retain(|(_, on), _| *on != link);
        for earlier in self.keys.values_mut().flatten() {
            let Some(resend) = earlier.resend.as_mut() else {
                continue;
            };
            resend.copies.messages.retain(|(on, _)| *on != link);
            if let Before::EachLink(states) = &mut resend.before {
                states.retain(|(on, _)| *on != link);
            }
            if resend.copies.messages.is_empty() {
                earlier.resend = None;
            }
        }
    }

    /// Forgets the HEARTBEATs of a vehicle no link carries any more.
    pub fn forget_vehicle(&mut self, sysid: Sysid) {
        self.heartbeats
            .0
            .retain(|(vehicle, _), _| *vehicle != sysid);
    }

    /// Records the vehicle's latest autopilot HEARTBEAT on `link`, `trusted` when the identity
    /// rule trusts the link for it. A command whose first send saw another state is never sent
    /// again.
    pub fn on_heartbeat(
        &mut self,
        sysid: Sysid,
        link: LinkId,
        state: HeartbeatState,
        at: Instant,
        trusted: bool,
    ) {
        let heard = Heard { state, at, trusted };
        self.heartbeats.0.insert((sysid, link), heard);
        for (key, outstanding) in &mut self.keys {
            if key.sysid != sysid {
                continue;
            }
            for earlier in outstanding {
                if earlier
                    .resend
                    .as_ref()
                    .is_some_and(|resend| resend.before.changed_by(link, &heard))
                {
                    earlier.resend = None;
                }
            }
        }
    }

    /// Hands every copy due now to `send`, which says whether it queued the message: the next
    /// copy of each resendable command still waiting for its first ACK, while the vehicle's fresh
    /// HEARTBEATs show the state of the first send.
    pub fn resend(
        &mut self,
        now: Instant,
        mut send: impl FnMut(Sysid, LinkId, MavMessage, bool) -> bool,
    ) {
        for (key, outstanding) in &mut self.keys {
            for earlier in outstanding.iter_mut().filter(|earlier| earlier.awaiting()) {
                let Some(resend) = earlier.resend.as_mut() else {
                    continue;
                };
                if resend.at > now {
                    continue;
                }
                let unchanged = self
                    .heartbeats
                    .before(key.sysid, &resend.copies, now)
                    .as_ref()
                    == Some(&resend.before);
                if resend.at >= earlier.until || !unchanged {
                    earlier.resend = None;
                    continue;
                }
                resend.at = now + RESEND_AFTER;
                let copies = resend.copies.next();
                for (link, message) in copies.messages {
                    if send(key.sysid, link, message, copies.past_mute) {
                        earlier.unanswered += 1;
                    }
                }
            }
        }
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
        for key in [Some(direct), alias].into_iter().flatten() {
            self.answer(key, ack, now);
        }
    }

    fn answer(&mut self, key: CommandKey, ack: &Ack<'_>, now: Instant) {
        let (link, result) = (ack.link, ack.data.result);
        let Some(outstanding) = self.keys.get_mut(&key) else {
            return;
        };
        let candidates: Vec<usize> = (0..outstanding.len())
            .filter(|index| outstanding[*index].links.contains(&link))
            .collect();
        match candidates.as_slice() {
            [] => {}
            [index] => {
                let command = &mut outstanding[*index];
                if command.first_sight(ack.seq, link) && answer_one(command, link, result, now) {
                    outstanding.remove(*index);
                }
            }
            several => {
                for index in several {
                    let command = &mut outstanding[*index];
                    if matches!(command.stage, Stage::Running) {
                        command.until = now + ACK_TIMEOUT + ACK_QUARANTINE;
                    }
                    command.end(SendError::AckAmbiguous, now);
                }
            }
        }
        if outstanding.is_empty() {
            self.keys.remove(&key);
        }
    }

    /// Takes the `refused` links off the clean list of every command still waiting on `sysid`:
    /// once the identity rule stops trusting a link, its ACK may be another device's (A-15). No
    /// copy goes there either, unless the command went past an identity conflict mute.
    pub fn distrust(&mut self, sysid: Sysid, refused: impl Fn(LinkId) -> bool) {
        for (key, outstanding) in &mut self.keys {
            if key.sysid != sysid {
                continue;
            }
            for earlier in outstanding {
                if let Stage::Awaiting { clean, .. } = &mut earlier.stage {
                    clean.retain(|link| !refused(*link));
                }
                let Some(resend) = earlier.resend.as_mut() else {
                    continue;
                };
                if resend.copies.past_mute {
                    continue;
                }
                resend.copies.messages.retain(|(link, _)| !refused(*link));
                if resend.copies.messages.is_empty() {
                    earlier.resend = None;
                }
            }
        }
    }

    /// Answers every caller waiting on `sysid` with `error` and quarantines the keys.
    pub fn fail_vehicle(&mut self, sysid: Sysid, error: SendError, now: Instant) {
        for (key, outstanding) in &mut self.keys {
            if key.sysid == sysid {
                for earlier in outstanding {
                    earlier.end(error, now);
                }
            }
        }
    }

    /// Fails every caller past its deadline and quarantines its key: `NoAck`, or `AckAmbiguous`
    /// when a copy was refused and another went unanswered. Forgets the commands no ACK may
    /// answer any more.
    pub fn expire(&mut self, now: Instant) {
        for outstanding in self.keys.values_mut() {
            outstanding.retain_mut(|earlier| {
                if earlier.until > now {
                    return true;
                }
                if earlier.awaiting() {
                    let error = if earlier.refused() {
                        SendError::AckAmbiguous
                    } else {
                        SendError::NoAck
                    };
                    earlier.end(error, now);
                    return true;
                }
                false
            });
        }
        self.keys.retain(|_, outstanding| !outstanding.is_empty());
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.keys
            .values()
            .flatten()
            .flat_map(|earlier| {
                let resend = earlier
                    .resend
                    .as_ref()
                    .filter(|resend| earlier.awaiting() && resend.at < earlier.until)
                    .map(|resend| resend.at);
                [Some(earlier.until), resend]
            })
            .flatten()
            .min()
    }
}

#[cfg(test)]
mod tests {
    use simi_mavlink::mavlink::dialects::ardupilotmega::COMMAND_ACK_DATA;
    use simi_mavlink::{CommandLong, Firmware, Target, mode_table};

    use super::*;

    const A: LinkId = LinkId::new(1);
    const B: LinkId = LinkId::new(2);
    const SET_MODE: MavCmd = MavCmd::MAV_CMD_DO_SET_MODE;
    const STEADY: HeartbeatState = HeartbeatState {
        armed: true,
        custom_mode: 5,
    };

    fn sysid() -> Sysid {
        Sysid::new(7).unwrap()
    }

    fn mode(name: &str) -> MavCommand {
        CommandLong::set_mode(mode_table(Firmware::ArduPilot).settable(name).unwrap()).into()
    }

    /// Sends `command` on `links`, every one clean, and hands back the caller's answer.
    fn send(
        waits: &mut CommandWaits,
        command: &MavCommand,
        links: &[LinkId],
        past_mute: bool,
        now: Instant,
    ) -> oneshot::Receiver<Result<(), SendError>> {
        let target = Target {
            system: 7,
            component: 1,
        };
        let copies = Copies {
            messages: links
                .iter()
                .map(|link| (*link, command.to_message(target)))
                .collect(),
            past_mute,
        };
        let key = CommandKey::new(sysid(), SET_MODE, 1);
        let (reply, answer) = oneshot::channel();
        waits.insert(
            key,
            Sent::of(command),
            copies,
            links.to_vec(),
            QueuedBy::Operator,
            now,
            reply,
        );
        answer
    }

    fn accept(waits: &mut CommandWaits, link: LinkId, seq: u8, now: Instant) {
        let data = COMMAND_ACK_DATA {
            command: SET_MODE,
            result: MavResult::MAV_RESULT_ACCEPTED,
            target_system: GCS_SYSTEM_ID,
            target_component: GCS_COMPONENT_ID,
            ..COMMAND_ACK_DATA::DEFAULT
        };
        let ack = Ack {
            link,
            sysid: sysid(),
            source_component: 1,
            data: &data,
            seq,
            autopilot_component: Some(1),
        };
        waits.on_ack(&ack, now);
    }

    /// The links a copy went out on at `now`.
    fn resent(waits: &mut CommandWaits, now: Instant) -> Vec<LinkId> {
        let mut links = Vec::new();
        waits.resend(now, |_, link, _, _| {
            links.push(link);
            true
        });
        links
    }

    #[test]
    fn a_late_ack_from_the_other_link_never_confirms_the_next_command() {
        let mut waits = CommandWaits::default();
        let t0 = Instant::now();
        waits.on_heartbeat(sysid(), A, STEADY, t0, true);
        let mut guided = send(&mut waits, &mode("GUIDED"), &[A, B], false, t0);
        accept(&mut waits, A, 1, t0);
        assert_eq!(guided.try_recv().unwrap(), Ok(()));
        let mut loiter = send(&mut waits, &mode("LOITER"), &[B], false, t0);
        accept(&mut waits, B, 2, t0);
        assert_eq!(
            loiter.try_recv().unwrap(),
            Err(SendError::AckAmbiguous),
            "the ACK may answer the GUIDED message sent on B"
        );
    }

    #[test]
    fn one_ack_forwarded_onto_two_links_answers_one_copy() {
        let mut waits = CommandWaits::default();
        let t0 = Instant::now();
        let mut guided = send(&mut waits, &mode("GUIDED"), &[A, B], false, t0);
        accept(&mut waits, A, 9, t0);
        accept(&mut waits, B, 9, t0);
        assert_eq!(guided.try_recv().unwrap(), Ok(()));
        let mut loiter = send(&mut waits, &mode("LOITER"), &[A], false, t0);
        accept(&mut waits, A, 10, t0);
        assert_eq!(
            loiter.try_recv().unwrap(),
            Err(SendError::AckAmbiguous),
            "the ACK may answer the GUIDED copy sent on B"
        );
    }

    #[test]
    fn a_late_timer_never_sends_two_copies_back_to_back() {
        let mut waits = CommandWaits::default();
        let t0 = Instant::now();
        waits.on_heartbeat(sysid(), A, STEADY, t0, true);
        let _guided = send(&mut waits, &mode("GUIDED"), &[A], false, t0);
        waits.on_heartbeat(sysid(), A, STEADY, t0 + Duration::from_millis(1500), true);
        assert_eq!(resent(&mut waits, t0 + Duration::from_millis(1900)), [A]);
        assert!(resent(&mut waits, t0 + Duration::from_secs(2)).is_empty());
    }

    #[test]
    fn a_distrusted_link_gets_no_more_copies_unless_the_command_passed_a_mute() {
        for (past_mute, expected) in [(false, vec![A]), (true, vec![A, B])] {
            let mut waits = CommandWaits::default();
            let t0 = Instant::now();
            waits.on_heartbeat(sysid(), A, STEADY, t0, true);
            waits.on_heartbeat(sysid(), B, STEADY, t0, true);
            let _guided = send(&mut waits, &mode("GUIDED"), &[A, B], past_mute, t0);
            waits.distrust(sysid(), |link| link == B);
            assert_eq!(resent(&mut waits, t0 + RESEND_AFTER), expected);
        }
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
            SendError::RequestInFlight { by: None }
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
