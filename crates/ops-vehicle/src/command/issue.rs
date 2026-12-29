//! Issuing a command (spec OPS-06): validate it against the vehicle's snapshot at send time,
//! encode it, send it through the link manager and report only what the vehicle really said.
//!
//! Every request runs to its end on a task of its own, so a caller that goes away never cancels
//! a request that took its place in the vehicle's order. Requests to one vehicle meet in its lane
//! ([`crate::command::lane`]). Only an operator request is new intent: on arrival it takes the
//! vehicle's newest place, stops the copies of earlier commands, ends a land_here wait and
//! cancels an earlier request still waiting to go out. A command the server sends on its own (a
//! pad order's step, a land_here landing) changes none of that; it goes out only if the operator
//! input it observes did not move, checked when it is handed to the link (spec A-5, A-19, A-22,
//! A-26).
//!
//! A clean ACK (IN_PROGRESS counts, A-19) is "accepted". Every other link result reaches the
//! caller as it is: the vehicle's refusal, a later emergency command that replaced this one
//! (`Superseded`), and every link-stage refusal. When no ACK came, or it may be another command's
//! or another device's (`AckAmbiguous`), the vehicle's telemetry decides for a mode change, arm,
//! disarm and a PX4 takeoff ([`crate::command::confirm`]).

use std::sync::Arc;
use std::time::Instant;

use ops_api::link::CommandAnswer;
use ops_api::{
    AltitudeLimit, Armed, EarlierCopies, Firmware, FleetSnapshot, GimbalPointing, IdentityState,
    LimitUnreadable, LinkControl, LinkEpoch, LinkUnavailable, MissionError, MissionState,
    MissionTransfer, Onboard, PadOrderId, QueuedBy, RejectReason, SafetyVerify, SendError, Sysid,
    TargetComponent, VehicleSnapshot, VehicleStates, Verb, VerifyReuse,
};
use simi_mavlink::{
    CommandAltitude, CommandInt, CommandLong, GlobalPoint, MavCommand, Mode, ModeCategory,
    MotorTest, Yaw,
};
use tokio::sync::{oneshot, watch};

use crate::actor::{Input, now};
use crate::command::arm_yield::{self, LogYield};
pub use crate::command::confirm::CONFIRM_WINDOW;
use crate::command::confirm::{VerdictWait, Witness};
use crate::command::gimbal;
use crate::command::lane::{Arrival, Holds, InternalKind, Lane, Lanes, Rest, Ticket, Turn};
use crate::command::types::{Clamp, Command, ItemNo, Reach, YawTarget};
use crate::command::validate::{self, Ceiling, Starter, Validated, validate_for};
use crate::fence::Fences;
use crate::fleet::Fleet;
use crate::fresh::fresh_value;
use crate::sequencer::land_here::LandHere;
use crate::sequencer::pad_order::{Layer, PadOrders};
use crate::sequencer::resume::{self, ResumeStage, ResumeStopped};

/// Who issued a command. Only the server sets it: the HTTP body has no such field (spec A-22).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommandSource {
    Operator,
    /// Built only inside this crate: a client can never claim it (A-22).
    Internal(Internal),
}

/// A command the server sends on its own: a pad order's pause or resume, a land_here landing, or
/// a mission resume's step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Internal(pub(crate) InternalKind);

/// What made the server call a command done.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Confirmation {
    /// The vehicle's own ACK, tied to this command.
    Ack,
    /// No clean ACK came, and telemetry after the send showed the vehicle change into the
    /// requested mode or armed state.
    Telemetry { ack: AckGap },
}

/// Why the link had no clean ACK for a command that went out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AckGap {
    /// No ACK came before the deadline: the command or its ACK was lost.
    NoAck,
    /// The ACK may have been another command's or another device's.
    Ambiguous,
}

impl AckGap {
    fn of(error: SendError) -> Option<Self> {
        match error {
            SendError::NoAck => Some(Self::NoAck),
            SendError::AckAmbiguous => Some(Self::Ambiguous),
            _ => None,
        }
    }

    pub fn error(self) -> SendError {
        match self {
            Self::NoAck => SendError::NoAck,
            Self::Ambiguous => SendError::AckAmbiguous,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CommandOutcome {
    pub confirmed_by: Confirmation,
    /// A fence pulled the target in (spec A-6).
    pub adjusted: Option<Clamp>,
    /// An ArduPilot arm paused the companion's flight log download first (spec A-23).
    pub log_download_paused: bool,
}

/// A request's end, and the altitude limit it was last judged by (spec C-9), for its audit row.
#[derive(Debug, Clone, PartialEq)]
pub struct Issued {
    pub result: Result<CommandOutcome, IssueError>,
    pub ceiling: Ceiling,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssueError {
    UnknownVehicle,
    /// Validation refused it before anything was sent (spec appendix A).
    Rejected(RejectReason),
    /// A newer request to the vehicle came while this one waited to go out, for the log download
    /// pause (A-23), a fence clamp or the safety check (C-8). Nothing was sent (A-19).
    Overtaken,
    /// A pad order's own command for a vehicle the order no longer flies, or a resume's arm or
    /// mission start for a vehicle no longer seen in the mission mode. Nothing was sent.
    SequencerReleased,
    /// The link manager refused it, or the vehicle's answer was not a clean accept.
    Send(SendError),
    /// The same request to the vehicle is still deciding (A-17). Nothing was sent for this one,
    /// and nothing was cancelled.
    Repeat,
    /// Too many requests wait for the vehicle's turn, the fleet could not take the gimbal
    /// take-back in time, or a transfer holds the vehicle's mission slot (a PX4 mission_start).
    /// Nothing was sent. A gimbal request already ended a land_here wait.
    Busy,
    /// No clean ACK came, and telemetry after the send shows a mode that is neither the requested
    /// one nor the one before the send, such as a failsafe RTL, or a PX4 takeoff that left
    /// TAKEOFF for a mode other than its hold mode. The vehicle may or may not have taken the
    /// command first.
    OtherMode {
        ack: AckGap,
        mode: Mode,
    },
    /// A two-step mission start that ended after its item frame or message may have reached the
    /// vehicle and moved its current item (spec A-11, #125, #126).
    PartlySent {
        stage: StartStage,
        cause: AfterItem,
    },
    /// #136. An ArduPilot resume of an armed vehicle went out and was answered, but its first
    /// running MISSION_CURRENT did not show the vehicle flying on from the item it stopped at.
    MissionItem(MissionItemFault),
}

/// #136. What the reports after an ArduPilot resume showed about the item it flies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MissionItemFault {
    /// The first running report showed `shown`, an item before `expected`.
    Restarted { expected: u16, shown: u16 },
    /// No running report came inside the window. `None` when no fresh item was known at the send.
    Unconfirmed { expected: Option<u16> },
}

/// Which step of a two-step start an error is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StartStage {
    SetCurrent,
    Start,
}

/// What ended a two-step start after its item frame or message may have reached the vehicle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AfterItem {
    Send(SendError),
    Rejected(RejectReason),
    Overtaken,
    UnknownVehicle,
}

impl From<RejectReason> for IssueError {
    fn from(reason: RejectReason) -> Self {
        Self::Rejected(reason)
    }
}

/// Issues commands to the fleet's vehicles. Clones share one issuer.
#[derive(Clone)]
pub struct Commander {
    fleet: Fleet,
    link: Arc<dyn LinkControl>,
    fences: watch::Receiver<Fences>,
    log_yield: Option<Arc<dyn LogYield>>,
    safety: Arc<dyn SafetyVerify>,
    altitude: Arc<dyn AltitudeLimit>,
    transfer: Arc<dyn MissionTransfer>,
    lanes: Arc<Lanes>,
    land_here: Arc<LandHere>,
    pad_orders: Arc<PadOrders>,
}

/// The frames one operator request puts on the wire, first to last.
enum Frames {
    One(Outgoing),
    /// A PX4 set_current: one MISSION_SET_CURRENT, which MISSION_CURRENT confirms. PX4 refuses
    /// DO_SET_MISSION_CURRENT (224) as unsupported (appendix A judgement step 6).
    Current(ItemNo),
    /// Spec A-11. Moves the vehicle's current mission item, then enters the mission with a frame
    /// that does not move it. `start` goes out only after `item` took, and only while the request
    /// would still be admitted.
    ItemThenStart {
        item: Item,
        start: Outgoing,
    },
}

/// How a mission start moves the vehicle's current item (spec A-11, #125, #126).
enum Item {
    /// A command with its own ACK: ArduPilot's DO_SET_MISSION_CURRENT.
    Frame(Outgoing),
    /// A MISSION_SET_CURRENT message, which MISSION_CURRENT confirms: PX4 refuses command 224.
    Current(ItemNo),
}

impl Item {
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Frame(frame), Self::Frame(other)) => frame.same(other),
            (Self::Current(item), Self::Current(other)) => item == other,
            (Self::Frame(_), Self::Current(_)) | (Self::Current(_), Self::Frame(_)) => false,
        }
    }
}

/// One command ready for the wire.
struct Outgoing {
    component: TargetComponent,
    command: MavCommand,
}

impl Outgoing {
    /// The same target and the same bytes.
    fn same(&self, other: &Self) -> bool {
        self.component == other.component && self.command.wire() == other.command.wire()
    }
}

/// #136. What an ArduPilot resume of a vehicle not seen disarmed is judged by once answered.
enum ItemCheck {
    /// No fresh item from a trusted identity showed when the frame went out.
    Unknown,
    Expected(ItemWatch),
}

/// The item the vehicle showed when the frame went out, and whose reports may judge it.
struct ItemWatch {
    expected: u16,
    identity: IdentityState,
    epoch: LinkEpoch,
    sent_at: Instant,
}

impl ItemCheck {
    /// `None` when `command` is no ArduPilot resume into the mission, or the vehicle shows itself
    /// disarmed: a disarmed vehicle flies the mission again from its start.
    fn before_send(vehicle: &VehicleSnapshot, command: &Command, sent_at: Instant) -> Option<Self> {
        match firmware(vehicle).ok()? {
            Firmware::ArduPilot => {}
            Firmware::Px4 => return None,
        }
        let resumes = match command {
            Command::Continue => true,
            Command::SetMode { mode } => enters_mission(vehicle, mode.as_str()),
            _ => false,
        };
        let disarmed = fresh_value(&vehicle.armed, sent_at)
            .is_some_and(|(armed, _)| *armed == Armed::Disarmed);
        if !resumes || disarmed {
            return None;
        }
        let shown = fresh_value(&vehicle.mission, sent_at)
            .filter(|_| vehicle.identity.observations_trusted());
        Some(match shown {
            Some(mission) => Self::Expected(ItemWatch {
                expected: mission.seq,
                identity: vehicle.identity.clone(),
                epoch: vehicle.link_epoch,
                sent_at,
            }),
            None => Self::Unknown,
        })
    }

    /// Spec A-11. Reads the vehicle's reports from the answer on, without its turn, for at most
    /// [`resume::SET_CURRENT_CONFIRM`]. The first running MISSION_CURRENT after the send decides:
    /// the expected item or a later one passes. Reports of another identity or link epoch never
    /// decide.
    async fn judge(
        self,
        mut fleet: watch::Receiver<FleetSnapshot>,
        sysid: Sysid,
    ) -> Result<(), MissionItemFault> {
        let watch = match self {
            Self::Unknown => return Err(MissionItemFault::Unconfirmed { expected: None }),
            Self::Expected(watch) => watch,
        };
        let deadline = tokio::time::Instant::now() + resume::SET_CURRENT_CONFIRM;
        let mut trusted = true;
        loop {
            {
                let fleet = fleet.borrow_and_update();
                let vehicle = fleet.get(&sysid);
                trusted &= vehicle.is_some_and(|vehicle| {
                    vehicle.identity == watch.identity && vehicle.link_epoch == watch.epoch
                });
                if let Some(shown) = vehicle.filter(|_| trusted).and_then(|v| watch.running(v)) {
                    return if shown >= watch.expected {
                        Ok(())
                    } else {
                        Err(MissionItemFault::Restarted {
                            expected: watch.expected,
                            shown,
                        })
                    };
                }
            }
            match tokio::time::timeout_at(deadline, fleet.changed()).await {
                Ok(Ok(())) => {}
                Err(_) | Ok(Err(_)) => {
                    return Err(MissionItemFault::Unconfirmed {
                        expected: Some(watch.expected),
                    });
                }
            }
        }
    }
}

impl ItemWatch {
    /// The item of `vehicle`'s latest MISSION_CURRENT, when it came after the send and shows the
    /// mission running.
    fn running(&self, vehicle: &VehicleSnapshot) -> Option<u16> {
        let mission = vehicle.mission.value()?;
        let after_send = vehicle.mission.at()?.mono >= self.sent_at;
        (after_send && mission.state == MissionState::Active).then_some(mission.seq)
    }
}

/// Runs `request` to its end on a task of its own and waits for its result. A caller that goes
/// away never cancels it; its result is then logged. A panic in the request reaches the caller.
async fn detached<T>(
    sysid: Sysid,
    verb: Option<Verb>,
    request: impl Future<Output = T> + Send + 'static,
) -> T
where
    T: std::fmt::Debug + Send + 'static,
{
    let (answer, answered) = oneshot::channel();
    let task = tokio::spawn(async move {
        let result = request.await;
        if let Err(result) = answer.send(result) {
            tracing::warn!(
                sysid = sysid.get(),
                ?verb,
                ?result,
                "the caller went away; the request ended"
            );
        }
    });
    match answered.await {
        Ok(result) => result,
        Err(_) => match task.await {
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            // Cancelled with the runtime, which drops this caller too.
            _ => std::future::pending().await,
        },
    }
}

impl Commander {
    /// `log_yield` is `None` until a companion can be asked; ArduPilot arms then go out at once.
    /// `safety` checks a mission entry against the last verified safety push (spec C-8).
    /// `altitude` is the limit takeoff, goto and change_altitude are judged against (spec C-9).
    /// `transfer` moves a PX4 mission start's current item (spec A-11, #126).
    pub fn new(
        fleet: Fleet,
        link: Arc<dyn LinkControl>,
        fences: watch::Receiver<Fences>,
        log_yield: Option<Arc<dyn LogYield>>,
        safety: Arc<dyn SafetyVerify>,
        altitude: Arc<dyn AltitudeLimit>,
        transfer: Arc<dyn MissionTransfer>,
    ) -> Self {
        Self {
            fleet,
            link,
            fences,
            log_yield,
            safety,
            altitude,
            transfer,
            lanes: Arc::default(),
            land_here: Arc::default(),
            pad_orders: Arc::default(),
        }
    }

    pub(crate) fn fleet(&self) -> &Fleet {
        &self.fleet
    }

    pub(crate) fn land_here(&self) -> &LandHere {
        &self.land_here
    }

    pub(crate) fn pad_orders(&self) -> &PadOrders {
        &self.pad_orders
    }

    pub(crate) fn lane(&self, sysid: Sysid) -> Arc<Lane> {
        self.lanes.get(sysid)
    }

    /// Registers vehicles that take off and land from one pad (spec FLT-11).
    pub fn register_pad_order(&self, layers: &[Layer], vertical_minimum_m: f64) -> PadOrderId {
        self.pad_orders.register(self, layers, vertical_minimum_m)
    }

    /// Resumes the PX4 mission `sysid` holds from `item` (spec MIS-26): the current item moved
    /// by MISSION_SET_CURRENT and confirmed by telemetry, the mission mode, the arm confirmed by
    /// telemetry and the mission start. Each step goes only while no operator input came since
    /// the resume began. The first step that fails ends it; nothing sent is undone.
    pub async fn resume_mission(
        &self,
        transfer: Arc<dyn MissionTransfer>,
        sysid: Sysid,
        item: ItemNo,
    ) -> Result<Vec<ResumeStage>, ResumeStopped> {
        resume::run(self, transfer.as_ref(), sysid, item).await
    }

    /// Ends a pad order; false for an unknown id. Vehicles it holds stay held.
    pub fn delete_pad_order(&self, id: PadOrderId) -> bool {
        self.pad_orders.delete(&self.fleet, id)
    }

    /// Spec A-5, A-19, A-23. A request to the vehicle that does not parse ends its land_here
    /// wait, stops the copies of every earlier command and cancels a request still waiting to go
    /// out: nothing tells what it asked for.
    pub async fn interrupt(&self, sysid: Sysid) {
        let commander = self.clone();
        detached(sysid, None, async move {
            let lane = commander.lanes.get(sysid);
            let Ok(mut turn) = lane.enter(true).await else {
                return;
            };
            let _ = turn
                .arrive(
                    sysid,
                    Arrival::Unparsed,
                    Holds::One,
                    commander.link.as_ref(),
                )
                .await;
            commander.land_here.cancel(&commander.fleet, sysid);
        })
        .await;
    }

    /// The registry as it stands now; a command is judged by the fences of the moment it goes.
    fn current_fences(&self) -> Fences {
        self.fences.borrow().clone()
    }

    pub async fn issue(
        &self,
        sysid: Sysid,
        command: Command,
        source: CommandSource,
    ) -> Result<CommandOutcome, IssueError> {
        self.issue_judged(sysid, command, source).await.result
    }

    /// [`Self::issue`], and the altitude limit the request was last judged by.
    pub async fn issue_judged(
        &self,
        sysid: Sysid,
        command: Command,
        source: CommandSource,
    ) -> Issued {
        let commander = self.clone();
        detached(sysid, Some(command.verb()), async move {
            let lane = commander.lanes.get(sysid);
            match source {
                CommandSource::Operator => {
                    let mut ceiling = Ceiling::NotRead;
                    let result = commander
                        .operator(&lane, sysid, command, &mut ceiling)
                        .await;
                    Issued { result, ceiling }
                }
                CommandSource::Internal(Internal(kind)) => Issued {
                    result: commander.internal(&lane, sysid, command, kind).await,
                    ceiling: Ceiling::NotRead,
                },
            }
        })
        .await
    }

    /// An operator request: arrival, validation, the pad order's gate and admission. A request
    /// with nothing to wait for does all of it in one turn; a fenced move, an altitude command
    /// reading the limit or an arm waiting for the log download gives the turn back for its wait
    /// and takes it again to go out. `ceiling` ends as the limit it was last judged by.
    async fn operator(
        &self,
        lane: &Arc<Lane>,
        sysid: Sysid,
        command: Command,
        ceiling: &mut Ceiling,
    ) -> Result<CommandOutcome, IssueError> {
        let snapshot = self.fleet.snapshot(sysid);
        let hook = self.log_yield.as_deref().filter(|_| {
            snapshot
                .as_deref()
                .is_some_and(|vehicle| arm_yield::applies(vehicle, &command))
        });
        let verifies = snapshot
            .as_deref()
            .is_some_and(|vehicle| needs_verify(vehicle, &command, now().mono));
        // The safety check may take seconds, so the request gives the turn back while it runs.
        let holds = if verifies {
            Holds::Two
        } else {
            Holds::of(&command, hook.is_some())
        };
        let mut turn = lane.enter(!command.emergency()).await?;
        let arrival = match command.reach() {
            Reach::Flight => Arrival::Flight {
                command: &command,
                keep: snapshot
                    .as_deref()
                    .and_then(|vehicle| frames(vehicle, &command, None).ok())
                    .and_then(Frames::first)
                    .map(|first| first.command),
            },
            Reach::Payload => Arrival::Payload,
        };
        let ticket = turn
            .arrive(sysid, arrival, holds, self.link.as_ref())
            .await?;
        let inputs = self.land_here.cancel(&self.fleet, sysid);
        let mut vehicle = snapshot.ok_or(IssueError::UnknownVehicle)?;
        let mut validated;
        let mut log_download_paused = false;
        match holds {
            Holds::One => {
                validated = self
                    .validate(&vehicle, &command, *ceiling, Starter::Operator)
                    .await?;
            }
            Holds::Two => {
                drop(turn);
                *ceiling = self.ceiling(&command).await;
                validated = self
                    .validate(&vehicle, &command, *ceiling, Starter::Operator)
                    .await?;
                if let Some(hook) = hook {
                    log_download_paused = arm_yield::pause(hook, sysid).await;
                    vehicle = self.snapshot(sysid)?;
                    validated = self
                        .validate(&vehicle, &command, *ceiling, Starter::Operator)
                        .await?;
                }
                if verifies {
                    self.safety
                        .verify(sysid, VerifyReuse::Fresh)
                        .await
                        .map_err(RejectReason::SafetyUnverified)?;
                    vehicle = self.snapshot(sysid)?;
                    *ceiling = self.ceiling(&command).await;
                    validated = self
                        .validate(&vehicle, &command, *ceiling, Starter::Operator)
                        .await?;
                }
                turn = lane.enter(false).await?;
            }
        }
        let frames = frames(&vehicle, &command, validated.adjusted())?;
        if let Some(ticket) = &ticket {
            let moved = matches!(command, Command::LandHere { .. })
                && self.land_here.generation(sysid) != inputs;
            if turn.overtaken(ticket) || moved {
                return Err(IssueError::Overtaken);
            }
        }
        self.pad_orders.gate(&self.fleet, sysid, command.verb())?;
        let outgoing = match frames {
            Frames::One(outgoing) => outgoing,
            Frames::ItemThenStart { item, start } => {
                let Some(ticket) = &ticket else {
                    unreachable!("a mission start is a flight request, which takes a ticket");
                };
                turn.admit(ticket, Rest::More)?;
                self.item_then_start(lane, turn, sysid, &command, ticket, item, start)
                    .await?;
                return Ok(CommandOutcome {
                    confirmed_by: Confirmation::Ack,
                    adjusted: validated.adjusted().cloned(),
                    log_download_paused,
                });
            }
            Frames::Current(item) => {
                let Some(ticket) = &ticket else {
                    unreachable!("a set_current is a flight request, which takes a ticket");
                };
                turn.admit(ticket, Rest::Last)?;
                self.set_current(turn, sysid, item)
                    .await
                    .map_err(set_current_alone)?;
                return Ok(CommandOutcome {
                    confirmed_by: Confirmation::Ack,
                    adjusted: validated.adjusted().cloned(),
                    log_download_paused,
                });
            }
        };
        let earlier = match &ticket {
            Some(ticket) => {
                turn.admit(ticket, Rest::Last)?;
                EarlierCopies::Stop
            }
            None => {
                if matches!(command, Command::Gimbal { .. }) {
                    gimbal::take_back(&self.link, &self.fleet, &vehicle).await?;
                }
                EarlierCopies::Keep
            }
        };
        let confirmed_by = self
            .send(turn, sysid, &command, outgoing, QueuedBy::Operator, earlier)
            .await?;
        if confirmed_by == Confirmation::Ack {
            self.accepted(sysid, &command).await;
            if let Command::LandHere { .. } = command {
                let target = fenced_point(&command, validated.adjusted());
                let from = vehicle.position.value().copied();
                self.land_here.start(self, sysid, inputs, from, target);
            }
        }
        Ok(CommandOutcome {
            confirmed_by,
            adjusted: validated.adjusted().cloned(),
            log_download_paused,
        })
    }

    /// A command the server sends on its own. It takes no place in the operator's order and stops
    /// no copy; it goes out only if the operator input it observes did not move since it was
    /// decided (spec A-5, A-22).
    async fn internal(
        &self,
        lane: &Arc<Lane>,
        sysid: Sysid,
        command: Command,
        kind: InternalKind,
    ) -> Result<CommandOutcome, IssueError> {
        let vehicle = self.snapshot(sysid)?;
        let at = now().mono;
        if needs_verify(&vehicle, &command, at) {
            self.safety
                .verify(sysid, verify_reuse(&vehicle, &command, kind, at))
                .await
                .map_err(RejectReason::SafetyUnverified)?;
        }
        let turn = lane.enter(false).await?;
        let vehicle = self.snapshot(sysid)?;
        let starter = match kind {
            InternalKind::Resume {
                in_mission: true, ..
            } => Starter::Resume,
            _ => Starter::Operator,
        };
        let validated = self
            .validate(&vehicle, &command, Ceiling::NotRead, starter)
            .await?;
        // Only a PX4 resume (G4-12) sends its own mission start, one frame, so no `frames` here.
        let outgoing = encode(&vehicle, &command, validated.adjusted())?;
        let by = match kind {
            InternalKind::PadOrder { order } => {
                if !self.pad_orders.admits(&self.fleet, order, &vehicle) {
                    return Err(IssueError::SequencerReleased);
                }
                QueuedBy::PadOrder
            }
            InternalKind::LandHere { wait } => {
                if self.land_here.generation(sysid) != wait {
                    return Err(IssueError::Overtaken);
                }
                QueuedBy::LandHere
            }
            InternalKind::Resume { after, in_mission } => {
                if self.land_here.generation(sysid) != after {
                    return Err(IssueError::Overtaken);
                }
                let mode = fresh_value(&vehicle.mode, now().mono).and_then(|mode| mode.category());
                if in_mission && mode != Some(ModeCategory::AutoMission) {
                    return Err(IssueError::SequencerReleased);
                }
                QueuedBy::Operator
            }
        };
        let confirmed_by = self
            .send(turn, sysid, &command, outgoing, by, EarlierCopies::Keep)
            .await?;
        Ok(CommandOutcome {
            confirmed_by,
            adjusted: validated.adjusted().cloned(),
            log_download_paused: false,
        })
    }

    /// Spec A-11, #125, #126. Sends a two-step mission start whose item step was admitted in
    /// `turn`. The start frame goes only after the item took (the item frame's clean answer, or
    /// MISSION_CURRENT showing the message's item), in the turn taken again and judged again as
    /// the item step was: still the newest request, validation, the same frames and the pad
    /// order's gate. The safety check (C-8) ran once, before the item step.
    #[expect(
        clippy::too_many_arguments,
        reason = "one request's lane, turn, ticket and frames"
    )]
    async fn item_then_start(
        &self,
        lane: &Arc<Lane>,
        turn: Turn,
        sysid: Sysid,
        command: &Command,
        ticket: &Ticket,
        item: Item,
        start: Outgoing,
    ) -> Result<(), IssueError> {
        debug_assert!(
            self.fleet
                .snapshot(sysid)
                .is_none_or(|before| Witness::before_send(
                    self.fleet.subscribe(),
                    &before,
                    command,
                    now().mono
                )
                .is_none()),
            "telemetry never confirms a mission start, so its frames go without a witness"
        );
        match &item {
            Item::Frame(frame) => {
                let answer = self
                    .queue(turn, sysid, frame, QueuedBy::Operator, EarlierCopies::Stop)
                    .await;
                if let Err(error) = answer.await {
                    return Err(if went_out(error) {
                        IssueError::PartlySent {
                            stage: StartStage::SetCurrent,
                            cause: AfterItem::Send(error),
                        }
                    } else {
                        IssueError::Send(error)
                    });
                }
            }
            Item::Current(seq) => self.set_current(turn, sysid, *seq).await?,
        }
        self.start_frame(lane, sysid, command, ticket, &item, start)
            .await
            .map_err(|cause| IssueError::PartlySent {
                stage: StartStage::Start,
                cause,
            })
    }

    /// #126. Sends MISSION_SET_CURRENT in `turn`, gives the turn back and waits for a fresh
    /// MISSION_CURRENT to show `seq`. The message has no ACK; the vehicle's MISSION_CURRENT is its
    /// answer.
    async fn set_current(&self, turn: Turn, sysid: Sysid, seq: ItemNo) -> Result<(), IssueError> {
        let sent = self.transfer.set_mission_current(sysid, seq.0).await;
        drop(turn);
        sent.map_err(current_refused)?;
        let shown = resume::until(
            &self.fleet,
            sysid,
            resume::SET_CURRENT_CONFIRM,
            |vehicle, at| {
                fresh_value(&vehicle.mission, at).is_some_and(|mission| mission.seq == seq.0)
            },
        )
        .await;
        if shown {
            Ok(())
        } else {
            Err(IssueError::PartlySent {
                stage: StartStage::SetCurrent,
                cause: AfterItem::Send(SendError::NoAck),
            })
        }
    }

    /// The start frame of a two-step mission start whose item took.
    async fn start_frame(
        &self,
        lane: &Arc<Lane>,
        sysid: Sysid,
        command: &Command,
        ticket: &Ticket,
        item: &Item,
        start: Outgoing,
    ) -> Result<(), AfterItem> {
        let mut turn = lane.rejoin().await;
        let vehicle = self
            .fleet
            .snapshot(sysid)
            .ok_or(AfterItem::UnknownVehicle)?;
        self.validate(&vehicle, command, Ceiling::NotRead, Starter::Operator)
            .await
            .map_err(AfterItem::Rejected)?;
        // Spec A-15. A trusted identity whose firmware or profile changed encodes other frames.
        let same = match frames(&vehicle, command, None) {
            Ok(Frames::ItemThenStart {
                item: item_now,
                start: start_now,
            }) => item_now.same(item) && start_now.same(&start),
            Ok(Frames::One(_) | Frames::Current(_)) | Err(_) => false,
        };
        if !same {
            return Err(AfterItem::Rejected(RejectReason::IdentityUnverified));
        }
        if turn.overtaken(ticket) {
            return Err(AfterItem::Overtaken);
        }
        self.pad_orders
            .gate(&self.fleet, sysid, command.verb())
            .map_err(AfterItem::Rejected)?;
        turn.admit(ticket, Rest::Last)
            .map_err(|_| AfterItem::Overtaken)?;
        let answer = self
            .queue(turn, sysid, &start, QueuedBy::Operator, EarlierCopies::Stop)
            .await;
        answer.await.map_err(AfterItem::Send)
    }

    /// Queues `outgoing` in the vehicle's turn and gives the turn back. The answer comes apart.
    async fn queue(
        &self,
        turn: Turn,
        sysid: Sysid,
        outgoing: &Outgoing,
        by: QueuedBy,
        earlier: EarlierCopies,
    ) -> CommandAnswer {
        let answer = self
            .link
            .queue_command(sysid, outgoing.component, outgoing.command, by, earlier)
            .await;
        drop(turn);
        answer
    }

    /// Queues `outgoing` in the vehicle's turn and waits for its answer outside it. The telemetry
    /// witness and an ArduPilot resume's expected item (#136) are taken as the command is queued,
    /// from the vehicle's state then. A resume the vehicle took is then judged by its item.
    async fn send(
        &self,
        turn: Turn,
        sysid: Sysid,
        command: &Command,
        outgoing: Outgoing,
        by: QueuedBy,
        earlier: EarlierCopies,
    ) -> Result<Confirmation, IssueError> {
        let sent_at = now().mono;
        let before = self.fleet.snapshot(sysid);
        let check = before
            .as_deref()
            .and_then(|before| ItemCheck::before_send(before, command, sent_at));
        let reports = self.fleet.subscribe();
        let mut witness = before.and_then(|before| {
            Witness::before_send(self.fleet.subscribe(), &before, command, sent_at)
        });
        let answer = self.queue(turn, sysid, &outgoing, by, earlier).await;
        let sent = match witness.as_mut() {
            Some(witness) => witness.during(answer).await,
            None => answer.await,
        };
        let confirmed = match sent {
            Ok(()) => Confirmation::Ack,
            Err(error) => {
                // A pad order sends a failed pause again at its next judgment while the vehicle
                // climbs toward the layer above, so waiting out the window only delays the retry.
                // A resume waits: the vehicle holds meanwhile.
                let wait = match (by, command) {
                    (QueuedBy::PadOrder, Command::Pause) => VerdictWait::AtAnswer,
                    _ => VerdictWait::Window,
                };
                match (AckGap::of(error), witness) {
                    (Some(gap), Some(witness)) => witness.verdict(gap, wait).await?,
                    _ => return Err(IssueError::Send(error)),
                }
            }
        };
        if let Some(check) = check {
            check
                .judge(reports, sysid)
                .await
                .map_err(IssueError::MissionItem)?;
        }
        Ok(confirmed)
    }

    /// A fenced command's clamp may take tens of milliseconds, so it runs off the async threads.
    /// Every other command is validated in place, so an emergency command never waits for a
    /// blocking thread.
    async fn validate(
        &self,
        vehicle: &Arc<VehicleSnapshot>,
        command: &Command,
        ceiling: Ceiling,
        starter: Starter,
    ) -> Result<Validated, RejectReason> {
        let fences = self.current_fences();
        let at = now().mono;
        if command.fenced_target().is_none() {
            return validate_for(vehicle, command, &fences, ceiling, at, starter);
        }
        let (vehicle, command) = (Arc::clone(vehicle), command.clone());
        tokio::task::spawn_blocking(move || {
            validate_for(&vehicle, &command, &fences, ceiling, at, starter)
        })
        .await
        .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
    }

    /// Spec C-9, A-26. The limit an altitude command is judged by, read anew before it is judged
    /// and only outside the vehicle's turn: the settings read may wait on the store. Every other
    /// command never reads it.
    async fn ceiling(&self, command: &Command) -> Ceiling {
        if command.altitude().is_none() {
            return Ceiling::NotRead;
        }
        match self.altitude.max_agl().await {
            Ok(limit) => Ceiling::Known(limit),
            Err(LimitUnreadable) => Ceiling::Unreadable,
        }
    }

    fn snapshot(&self, sysid: Sysid) -> Result<Arc<VehicleSnapshot>, IssueError> {
        self.fleet.snapshot(sysid).ok_or(IssueError::UnknownVehicle)
    }

    /// What a clean accept changes in the vehicle's state.
    async fn accepted(&self, sysid: Sysid, command: &Command) {
        let input = match command {
            Command::Arm => Input::ArmAck {
                armed: Armed::Armed,
                at: now(),
            },
            Command::Disarm => Input::ArmAck {
                armed: Armed::Disarmed,
                at: now(),
            },
            Command::PointGimbalAt { lat, lon } => Input::Pointing(GimbalPointing::Active {
                at: ops_api::Position {
                    lat_deg: lat.get(),
                    lon_deg: lon.get(),
                },
                since: now(),
            }),
            Command::PointGimbalClear | Command::StopTracking => {
                Input::Pointing(GimbalPointing::Cleared)
            }
            _ => return,
        };
        self.fleet.input(sysid, input).await;
    }
}

/// Where a fenced move goes: the clamped point, or the requested one.
fn fenced_point(command: &Command, adjusted: Option<&Clamp>) -> ops_api::Position {
    match adjusted {
        Some(clamp) => clamp.applied,
        None => command
            .fenced_target()
            .expect("only goto and land_here ask"),
    }
}

fn firmware(vehicle: &VehicleSnapshot) -> Result<Firmware, RejectReason> {
    validate::firmware(vehicle.profile)
}

fn mode_table(vehicle: &VehicleSnapshot) -> Result<&'static simi_mavlink::ModeTable, RejectReason> {
    firmware(vehicle).map(simi_mavlink::mode_table)
}

fn altitude(vehicle: &VehicleSnapshot, alt_m: f64) -> Result<CommandAltitude, RejectReason> {
    let home = vehicle.home.map(|home| home.amsl_m);
    CommandAltitude::above_home(firmware(vehicle)?, alt_m, home)
        .map_err(|_| RejectReason::HomeUnknown)
}

fn point(lat: f64, lon: f64) -> Result<GlobalPoint, RejectReason> {
    // Lat and Lon are in range by construction, so this never refuses.
    GlobalPoint::from_degrees(lat, lon).ok_or(RejectReason::Unknown(ops_api::FieldGroup::Position))
}

/// Spec C-8, G4-22 V9, V11, V27-V29. Whether the command enters the mission, so the vehicle's
/// safety values are checked against the last verified push first. An arm counts while the mode
/// it arms in is the mission or cannot be told: a fresh mode outside the mission is the only way
/// out. Emergency verbs never wait for the check.
fn needs_verify(vehicle: &VehicleSnapshot, command: &Command, now: Instant) -> bool {
    match command {
        Command::MissionStart { .. } | Command::Continue => true,
        Command::SetMode { mode } => enters_mission(vehicle, mode.as_str()),
        Command::Arm => fresh_value(&vehicle.mode, now)
            .and_then(|mode| mode.category())
            .is_none_or(|category| category == ModeCategory::AutoMission),
        Command::Disarm
        | Command::Takeoff { .. }
        | Command::Land
        | Command::Rtl
        | Command::ChangeSpeed { .. }
        | Command::Pause
        | Command::SetCurrent { .. }
        | Command::Goto { .. }
        | Command::LandHere { .. }
        | Command::ChangeAltitude { .. }
        | Command::SetYaw { .. }
        | Command::HoldYaw
        | Command::Capture
        | Command::Gimbal { .. }
        | Command::PointGimbalAt { .. }
        | Command::PointGimbalClear
        | Command::StopTracking
        | Command::MotorTest { .. }
        | Command::MotorStop { .. } => false,
    }
}

/// Whether the mode named `mode` is the vehicle's mission mode.
fn enters_mission(vehicle: &VehicleSnapshot, mode: &str) -> bool {
    mode_table(vehicle)
        .ok()
        .and_then(|table| table.settable(mode))
        .is_some_and(|settable| settable.mode().category() == Some(ModeCategory::AutoMission))
}

/// G4-22 V21. Only a pad order's resume and a mission resume's start of a vehicle seen armed just
/// now may reuse a recent pass: while armed, no parameter write path can change the values it
/// passed on.
fn verify_reuse(
    vehicle: &VehicleSnapshot,
    command: &Command,
    kind: InternalKind,
    now: Instant,
) -> VerifyReuse {
    let armed = fresh_value(&vehicle.armed, now).is_some_and(|(armed, _)| *armed == Armed::Armed);
    let reuses = match kind {
        InternalKind::PadOrder { .. } => matches!(command, Command::Continue),
        InternalKind::Resume { .. } => matches!(command, Command::MissionStart { .. }),
        InternalKind::LandHere { .. } => false,
    };
    if reuses && armed {
        VerifyReuse::RecentPass
    } else {
        VerifyReuse::Fresh
    }
}

/// Whether a frame the link answered with `error` may have gone out to the vehicle. Only the
/// refusals the link gives before it queues a frame say that it did not (spec A-11, #125).
fn went_out(error: SendError) -> bool {
    match error {
        SendError::RequestInFlight { .. }
        | SendError::LinkUnavailable(
            LinkUnavailable::Congested
            | LinkUnavailable::IdentityRestricted
            | LinkUnavailable::SigningPending,
        ) => false,
        // A second device or a stopped manager ends a command on the wire with these too.
        SendError::LinkUnavailable(
            LinkUnavailable::NoRoute | LinkUnavailable::IdentityConflict,
        )
        | SendError::NoAck
        | SendError::AckAmbiguous
        | SendError::VehicleRejected(_)
        | SendError::Superseded => true,
    }
}

/// #126, spec A-11. A MISSION_SET_CURRENT the transfer refused. One that touched nothing on the
/// vehicle names no stage, as a refused item frame does; one that may have reached it names
/// `set_current`.
/// A set_current that is the whole request has no start step to be partly sent before.
fn set_current_alone(error: IssueError) -> IssueError {
    match error {
        IssueError::PartlySent {
            stage: StartStage::SetCurrent,
            cause: AfterItem::Send(error),
        } => IssueError::Send(error),
        other => other,
    }
}

fn current_refused(error: MissionError) -> IssueError {
    match error.onboard() {
        Onboard::Untouched => match error {
            MissionError::Busy => IssueError::Busy,
            MissionError::LinkUnavailable { reason, .. } => {
                IssueError::Send(SendError::LinkUnavailable(reason))
            }
            MissionError::Codec(_)
            | MissionError::NoResponse { .. }
            | MissionError::Rejected { .. }
            | MissionError::IncompleteAck { .. } => {
                IssueError::Send(SendError::LinkUnavailable(LinkUnavailable::NoRoute))
            }
        },
        Onboard::Unknown => IssueError::PartlySent {
            stage: StartStage::SetCurrent,
            cause: AfterItem::Send(match error {
                MissionError::LinkUnavailable { reason, .. } => SendError::LinkUnavailable(reason),
                MissionError::Busy
                | MissionError::Codec(_)
                | MissionError::NoResponse { .. }
                | MissionError::Rejected { .. }
                | MissionError::IncompleteAck { .. } => SendError::NoAck,
            }),
        },
    }
}

impl Frames {
    /// The first command the request puts on the wire, `None` when it begins with a message. A
    /// request's arrival keeps the copies of this command only (spec A-19).
    fn first(self) -> Option<Outgoing> {
        match self {
            Self::One(outgoing)
            | Self::ItemThenStart {
                item: Item::Frame(outgoing),
                ..
            } => Some(outgoing),
            Self::Current(_)
            | Self::ItemThenStart {
                item: Item::Current(_),
                ..
            } => None,
        }
    }
}

/// The frames of an operator request (spec A-11, #125, #126). A mission start moves the current
/// item to the first one before it enters the mission: ArduPilot ignores or refuses
/// MISSION_START's items, so it takes a frame of its own; PX4 refuses that frame and arms on
/// MISSION_START, so it takes MISSION_SET_CURRENT and then the mission mode. A PX4 set_current is
/// that message alone. A server's own command
/// uses [`encode`]: one frame, so an internal ArduPilot mission start would need this instead.
fn frames(
    vehicle: &VehicleSnapshot,
    command: &Command,
    adjusted: Option<&Clamp>,
) -> Result<Frames, IssueError> {
    if let Command::SetCurrent { item } = command
        && matches!(firmware(vehicle), Ok(Firmware::Px4))
    {
        return Ok(Frames::Current(*item));
    }
    let last = encode(vehicle, command, adjusted)?;
    match command {
        Command::MissionStart { first_item } => match firmware(vehicle)? {
            Firmware::ArduPilot => Ok(Frames::ItemThenStart {
                item: Item::Frame(Outgoing {
                    component: TargetComponent::Autopilot,
                    command: CommandLong::set_mission_current(0).into(),
                }),
                start: last,
            }),
            Firmware::Px4 => Ok(Frames::ItemThenStart {
                item: Item::Current(*first_item),
                start: last,
            }),
        },
        _ => Ok(Frames::One(last)),
    }
}

/// The wire form of a command, with the clamp validation applied to a fenced move. Validation
/// checks everything this needs, so a refusal here is the same reason validation would give.
fn encode(
    vehicle: &VehicleSnapshot,
    command: &Command,
    adjusted: Option<&Clamp>,
) -> Result<Outgoing, IssueError> {
    let autopilot = |command: MavCommand| Outgoing {
        component: TargetComponent::Autopilot,
        command,
    };
    let tracking = |command: MavCommand| -> Result<Outgoing, IssueError> {
        let component =
            gimbal::tracking_component(vehicle).ok_or(RejectReason::NoTrackingComponent)?;
        Ok(Outgoing {
            component: TargetComponent::Id(component),
            command,
        })
    };
    let outgoing = match command {
        Command::Arm => autopilot(CommandLong::arm().into()),
        Command::Disarm => autopilot(CommandLong::disarm().into()),
        Command::Takeoff { alt_m, .. } => {
            autopilot(CommandLong::takeoff(altitude(vehicle, alt_m.get())?).into())
        }
        Command::Land => autopilot(CommandLong::land().into()),
        Command::Rtl => autopilot(CommandLong::rtl().into()),
        Command::SetMode { mode } => {
            let settable = mode_table(vehicle)?
                .settable(mode.as_str())
                .ok_or(RejectReason::InvalidParam(ops_api::ParamFault::UnknownMode))?;
            autopilot(CommandLong::set_mode(settable).into())
        }
        Command::ChangeSpeed { mps } => {
            autopilot(CommandLong::change_speed(mps.get() as f32).into())
        }
        Command::Pause => {
            let hold = mode_table(vehicle)?
                .hold()
                .ok_or(RejectReason::FirmwareUnsupported)?;
            autopilot(CommandLong::set_mode(hold).into())
        }
        Command::Continue => {
            let resume = mode_table(vehicle)?
                .resume()
                .ok_or(RejectReason::FirmwareUnsupported)?;
            autopilot(CommandLong::set_mode(resume).into())
        }
        Command::MissionStart { first_item } => match firmware(vehicle)? {
            // Spec A-11, #125. ArduCopter ignores or refuses an item here; `frames` sets it first.
            Firmware::ArduPilot if first_item.0 <= 1 => {
                autopilot(CommandLong::mission_start(0).into())
            }
            Firmware::ArduPilot => {
                return Err(
                    RejectReason::InvalidParam(ops_api::ParamFault::FirstItemUnsupported).into(),
                );
            }
            // Spec A-11, #126. PX4 arms on MISSION_START, so its start is the mission mode, which
            // does not; `frames` moves the item first, a resume moved it itself.
            Firmware::Px4 => {
                let mission = mode_table(vehicle)?
                    .settable("MISSION")
                    .ok_or(RejectReason::FirmwareUnsupported)?;
                autopilot(CommandLong::set_mode(mission).into())
            }
        },
        Command::SetCurrent { item } => autopilot(CommandLong::set_mission_current(item.0).into()),
        Command::Goto { alt_m, .. } => {
            let target = fenced_point(command, adjusted);
            let at = point(target.lat_deg, target.lon_deg)?;
            autopilot(CommandInt::reposition(at, altitude(vehicle, alt_m.get())?).into())
        }
        Command::LandHere { .. } => {
            // The transit keeps the altitude the vehicle flies at now.
            let alt_m = vehicle
                .altitude
                .value()
                .ok_or(RejectReason::Unknown(ops_api::FieldGroup::Position))?
                .above_home_m;
            let target = fenced_point(command, adjusted);
            let at = point(target.lat_deg, target.lon_deg)?;
            autopilot(CommandInt::reposition(at, altitude(vehicle, alt_m)?).into())
        }
        Command::ChangeAltitude { alt_m, .. } => {
            let here = vehicle
                .position
                .value()
                .ok_or(RejectReason::Unknown(ops_api::FieldGroup::Position))?;
            let at = point(here.lat_deg, here.lon_deg)?;
            autopilot(CommandInt::reposition(at, altitude(vehicle, alt_m.get())?).into())
        }
        Command::SetYaw { target } => {
            let yaw = match target {
                YawTarget::Absolute(heading) => Yaw::Absolute(heading.get() as f32),
                YawTarget::Relative(turn) => Yaw::Relative(turn.get() as f32),
            };
            let long = CommandLong::condition_yaw(firmware(vehicle)?, yaw)
                .map_err(|_| RejectReason::FirmwareUnsupported)?;
            autopilot(long.into())
        }
        Command::HoldYaw => {
            let heading = vehicle
                .heading
                .value()
                .ok_or(RejectReason::Unknown(ops_api::FieldGroup::Heading))?;
            let long =
                CommandLong::condition_yaw(firmware(vehicle)?, Yaw::Absolute(heading.deg as f32))
                    .map_err(|_| RejectReason::FirmwareUnsupported)?;
            autopilot(long.into())
        }
        Command::Capture => Outgoing {
            component: TargetComponent::Id(gimbal::DEFAULT_PAYLOAD_COMPONENT),
            command: CommandLong::image_capture().into(),
        },
        Command::Gimbal { pitch, yaw } => Outgoing {
            component: gimbal::angles_target(vehicle),
            command: CommandLong::gimbal_pitch_yaw(pitch.get() as f32, yaw.get() as f32).into(),
        },
        Command::PointGimbalAt { lat, lon } => {
            tracking(CommandInt::roi_location(point(lat.get(), lon.get())?, None, None).into())?
        }
        Command::PointGimbalClear => tracking(CommandLong::roi_none().into())?,
        Command::StopTracking => tracking(CommandLong::stop_tracking().into())?,
        Command::MotorTest {
            motor,
            throttle_pct,
            duration,
        } => autopilot(
            CommandLong::motor_test(
                firmware(vehicle)?,
                MotorTest {
                    motor: motor.get(),
                    throttle_pct: throttle_pct.get() as f32,
                    duration_s: duration.get() as f32,
                },
            )
            .into(),
        ),
        Command::MotorStop { motor } => {
            let firmware = firmware(vehicle)?;
            let motor = match (firmware, motor) {
                (_, Some(motor)) => motor.get(),
                // ArduPilot stops every motor and ignores the number.
                (Firmware::ArduPilot, None) => 1,
                (Firmware::Px4, None) => {
                    return Err(
                        RejectReason::InvalidParam(ops_api::ParamFault::MotorRequired).into(),
                    );
                }
            };
            autopilot(CommandLong::motor_stop(firmware, motor).into())
        }
    };
    Ok(outgoing)
}

#[cfg(test)]
#[path = "issue_tests.rs"]
mod tests;
