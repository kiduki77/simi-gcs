//! Issuing a command (spec OPS-06): validate it against the vehicle's snapshot at send time,
//! encode it, send it through the link manager and report only what the vehicle really said.
//!
//! A clean ACK (IN_PROGRESS counts, A-19) is "accepted". Every other link result reaches the
//! caller as it is: the vehicle's refusal, a later emergency command that replaced this one
//! (`Superseded`), and every link-stage refusal. When no ACK came, or it may be another command's or another device's
//! (`AckAmbiguous`), the vehicle's telemetry decides for a mode change, arm and disarm
//! ([`crate::command::confirm`]).

use std::sync::Arc;

use ops_api::{
    Armed, EarlierCopies, Firmware, GimbalPointing, LinkControl, PadOrderId, QueuedBy,
    RejectReason, SendError, Sysid, TargetComponent, VehicleSnapshot, VehicleStates,
};
use simi_mavlink::{
    CommandAltitude, CommandInt, CommandLong, GlobalPoint, MavCommand, Mode, MotorTest, Yaw,
};
use tokio::sync::watch;

use crate::actor::{Input, now};
use crate::command::arm_yield::{self, LogYield};
pub use crate::command::confirm::CONFIRM_WINDOW;
use crate::command::confirm::Witness;
use crate::command::gimbal;
use crate::command::lane::InternalKind;
use crate::command::latest::{Latest, Ticket};
use crate::command::types::{Clamp, Command, Reach, YawTarget};
use crate::command::validate::{self, Validated, validate};
use crate::fence::Fences;
use crate::fleet::Fleet;
use crate::sequencer::land_here::LandHere;
use crate::sequencer::pad_order::{Gate, Layer, PadOrders};

/// Who issued a command. Only the server sets it: the HTTP body has no such field (spec A-22).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommandSource {
    Operator,
    /// Built only inside this crate: a client can never claim it (A-22).
    Internal(Internal),
}

/// A command the server sends on its own: a pad order's pause or resume, or a land_here landing.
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssueError {
    UnknownVehicle,
    /// Validation refused it before anything was sent (spec appendix A).
    Rejected(RejectReason),
    /// A newer request to the vehicle came while this one waited to go out, for the log download
    /// pause (A-23) or a fence clamp. Nothing was sent (A-19).
    Overtaken,
    /// A pad order's own command for a vehicle the order no longer flies. Nothing was sent.
    SequencerReleased,
    /// The link manager refused it, or the vehicle's answer was not a clean accept.
    Send(SendError),
    /// The same request to the vehicle is still deciding (A-17). Nothing was sent for this one.
    Repeat,
    /// Too many requests wait for the vehicle's turn, or the fleet could not take the gimbal
    /// take-back in time. Nothing was sent.
    Busy,
    /// No clean ACK came, and telemetry after the send shows a mode that is neither the requested
    /// one nor the one before the send, such as a failsafe RTL. The vehicle may or may not have
    /// taken the command first.
    OtherMode {
        ack: AckGap,
        mode: Mode,
    },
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
    latest: Arc<Latest>,
    land_here: Arc<LandHere>,
    pad_orders: Arc<PadOrders>,
}

/// One command ready for the wire.
struct Outgoing {
    component: TargetComponent,
    command: MavCommand,
}

impl Commander {
    /// `log_yield` is `None` until a companion can be asked; ArduPilot arms then go out at once.
    pub fn new(
        fleet: Fleet,
        link: Arc<dyn LinkControl>,
        fences: watch::Receiver<Fences>,
        log_yield: Option<Arc<dyn LogYield>>,
    ) -> Self {
        Self {
            fleet,
            link,
            fences,
            log_yield,
            latest: Arc::default(),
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

    /// Registers vehicles that take off and land from one pad (spec FLT-11).
    pub fn register_pad_order(&self, layers: &[Layer], vertical_minimum_m: f64) -> PadOrderId {
        self.pad_orders.register(self, layers, vertical_minimum_m)
    }

    /// Ends a pad order; false for an unknown id. Vehicles it holds stay held.
    pub fn delete_pad_order(&self, id: PadOrderId) -> bool {
        self.pad_orders.delete(&self.fleet, id)
    }

    /// Spec A-5. Any command to the vehicle ends its land_here wait, even one refused or one that
    /// does not parse.
    pub fn cancel_land_here(&self, sysid: Sysid) {
        let _ = self.land_here.cancel(&self.fleet, sysid);
    }

    /// Spec A-5, A-19, A-23. A request to the vehicle that does not parse ends its land_here
    /// wait, stops the copies of every earlier command and cancels a request still waiting to go
    /// out: nothing tells what it asked for.
    pub async fn interrupt(&self, sysid: Sysid) {
        self.cancel_land_here(sysid);
        self.overtake(sysid, None).await;
    }

    /// Spec A-19. A flight request becomes the vehicle's newest: a request still waiting to go
    /// out will not, and the copies of earlier commands stop, except those of `same`, the command
    /// this request sends. A repeat of the same command asks for what the copies carry.
    async fn overtake(&self, sysid: Sysid, same: Option<MavCommand>) -> Ticket {
        let ticket = self.latest.take(sysid);
        self.latest
            .in_turn(None, || self.link.stop_resends(sysid, same))
            .await;
        ticket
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
        let inputs = self.land_here.cancel(&self.fleet, sysid);
        let snapshot = self.fleet.snapshot(sysid);
        let ticket = match command.reach() {
            Reach::Flight => {
                let same = snapshot
                    .as_deref()
                    .and_then(|vehicle| encode(vehicle, &command, None).ok())
                    .map(|outgoing| outgoing.command);
                Some(self.overtake(sysid, same).await)
            }
            Reach::Payload => None,
        };
        let mut vehicle = snapshot.ok_or(IssueError::UnknownVehicle)?;
        let mut validated = self.validate(&vehicle, &command).await?;
        self.pad_orders
            .gate(&self.fleet, sysid, command.verb(), source)
            .map_err(|gate| match gate {
                Gate::Held(reason) => IssueError::Rejected(reason),
                Gate::Released => IssueError::SequencerReleased,
            })?;
        let mut log_download_paused = false;
        if let Some(hook) = self
            .log_yield
            .as_deref()
            .filter(|_| arm_yield::applies(&vehicle, &command))
        {
            log_download_paused = arm_yield::pause(hook, sysid).await;
            vehicle = self.snapshot(sysid)?;
            validated = self.validate(&vehicle, &command).await?;
        }
        let outgoing = encode(&vehicle, &command, validated.adjusted())?;
        if matches!(command, Command::Gimbal { .. }) {
            gimbal::take_back(&self.link, &self.fleet, &vehicle).await;
        }
        let sent_at = now().mono;
        let mut witness = self.fleet.snapshot(sysid).and_then(|before| {
            Witness::before_send(self.fleet.subscribe(), &before, &command, sent_at)
        });
        let send = async {
            let queue = || {
                let earlier = match outgoing.component {
                    TargetComponent::Autopilot => EarlierCopies::Stop,
                    TargetComponent::Id(_) => EarlierCopies::Keep,
                };
                self.link.queue_command(
                    sysid,
                    outgoing.component,
                    outgoing.command,
                    QueuedBy::Operator,
                    earlier,
                )
            };
            Some(self.latest.in_turn(ticket, queue).await?.await)
        };
        let sent = match witness.as_mut() {
            Some(witness) => witness.during(send).await,
            None => send.await,
        }
        .ok_or(IssueError::Overtaken)?;
        let confirmed_by = match sent {
            Ok(()) => {
                self.accepted(sysid, &command).await;
                if let Command::LandHere { .. } = command {
                    let target = fenced_point(&command, validated.adjusted());
                    let from = vehicle.position.value().copied();
                    self.land_here.start(self, sysid, inputs, from, target);
                }
                Confirmation::Ack
            }
            Err(error) => match (AckGap::of(error), witness) {
                (Some(gap), Some(witness)) => witness.verdict(gap).await?,
                _ => return Err(IssueError::Send(error)),
            },
        };
        Ok(CommandOutcome {
            confirmed_by,
            adjusted: validated.adjusted().cloned(),
            log_download_paused,
        })
    }

    /// A fenced command's clamp may take tens of milliseconds, so it runs off the async threads.
    /// Every other command is validated in place, so an emergency command never waits for a
    /// blocking thread.
    async fn validate(
        &self,
        vehicle: &Arc<VehicleSnapshot>,
        command: &Command,
    ) -> Result<Validated, RejectReason> {
        let fences = self.current_fences();
        let at = now().mono;
        if command.fenced_target().is_none() {
            return validate(vehicle, command, &fences, at);
        }
        let (vehicle, command) = (Arc::clone(vehicle), command.clone());
        tokio::task::spawn_blocking(move || validate(&vehicle, &command, &fences, at))
            .await
            .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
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
        Command::Takeoff { alt_m } => {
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
        Command::MissionStart { first_item } => {
            autopilot(CommandLong::mission_start(first_item.0).into())
        }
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
        Command::ChangeAltitude { alt_m } => {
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
