//! Issuing a command (spec OPS-06): validate it against the vehicle's snapshot at send time,
//! encode it, send it through the link manager and report only what the vehicle really said.
//!
//! A clean ACK (IN_PROGRESS counts, A-19) is the only "accepted". Every other link result reaches
//! the caller as it is: no ACK, an ACK that may be another command's or another device's
//! (`AckAmbiguous`), a later emergency command that replaced this one (`Superseded`), and every
//! link-stage refusal. For an A-26 emergency command whose ACK was ambiguous, telemetry decides:
//! the vehicle changing into the requested mode within 3 s of the send, under the identity it had
//! at the send, confirms it, and nothing else does.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ops_api::{
    Armed, Firmware, GimbalPointing, IdentityState, LinkControl, PadOrderId, RejectReason,
    SafetyVerify, SendError, Sysid, TargetComponent, VehicleSnapshot, VehicleStates, VerifyReuse,
};
use simi_mavlink::{
    CommandAltitude, CommandInt, CommandLong, FlightMode, GlobalPoint, MavCommand, Mode,
    ModeCategory, MotorTest, Yaw,
};
use tokio::sync::watch;

use crate::actor::{Input, now};
use crate::command::arm_yield::{self, Latest, LogYield};
use crate::command::gimbal;
use crate::command::types::{Clamp, Command, YawTarget};
use crate::command::validate::{self, Validated, validate};
use crate::fence::Fences;
use crate::fleet::Fleet;
use crate::fresh::fresh_value;
use crate::sequencer::land_here::LandHere;
use crate::sequencer::pad_order::{Gate, Layer, PadOrders};

/// Who issued a command. Only the server sets it: the HTTP body has no such field (spec A-22).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommandSource {
    Operator,
    /// The landing a land_here wait sends on arrival (spec A-5).
    LandHere,
    /// A pad order's pause or resume (spec A-22). It skips the order's own gate.
    PadOrder,
}

/// How long after the send an ambiguous emergency command may be confirmed by telemetry.
pub const CONFIRM_WINDOW: Duration = Duration::from_secs(3);

/// What made the server call a command done.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Confirmation {
    /// The vehicle's own ACK, tied to this command.
    Ack,
    /// The ACK was ambiguous, and telemetry after the send showed the vehicle change into the
    /// requested mode.
    ModeObserved,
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
    /// Another command reached the vehicle while the arm waited for the log download (A-23).
    ArmCancelled,
    /// A pad order's own command for a vehicle the order no longer flies. Nothing was sent.
    SequencerReleased,
    /// A newer command to the vehicle came while the safety check of this one ran. Nothing was
    /// sent.
    Superseded,
    /// The link manager refused it, or the vehicle's answer was not a clean accept.
    Send(SendError),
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
    /// `safety` checks a mission entry against the last verified safety push (spec C-8).
    pub fn new(
        fleet: Fleet,
        link: Arc<dyn LinkControl>,
        fences: watch::Receiver<Fences>,
        log_yield: Option<Arc<dyn LogYield>>,
        safety: Arc<dyn SafetyVerify>,
    ) -> Self {
        Self {
            fleet,
            link,
            fences,
            log_yield,
            safety,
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
        let ticket = self.latest.take(sysid);
        let mut vehicle = self.snapshot(sysid)?;
        let mut validated = self.validate(&vehicle, &command).await?;
        self.gate(sysid, &command, source)?;
        let mut log_download_paused = false;
        if let Some(hook) = self
            .log_yield
            .as_deref()
            .filter(|_| arm_yield::applies(&vehicle, &command))
        {
            log_download_paused = arm_yield::pause(hook, sysid).await;
            if !self.latest.is_newest(ticket) {
                return Err(IssueError::ArmCancelled);
            }
            vehicle = self.snapshot(sysid)?;
            validated = self.validate(&vehicle, &command).await?;
        }
        let at = now().mono;
        if needs_verify(&vehicle, &command, at) {
            let reuse = verify_reuse(&vehicle, &command, source, at);
            self.safety
                .verify(sysid, reuse)
                .await
                .map_err(RejectReason::SafetyUnverified)?;
            if !self.latest.is_newest(ticket) {
                return Err(IssueError::Superseded);
            }
            vehicle = self.snapshot(sysid)?;
            validated = self.validate(&vehicle, &command).await?;
            // The check may take seconds; the pad order may have let the vehicle go meanwhile.
            self.gate(sysid, &command, source)?;
        }
        let outgoing = encode(&vehicle, &validated)?;
        if matches!(command, Command::Gimbal { .. }) {
            gimbal::take_back(&self.link, &self.fleet, &vehicle).await;
        }
        let sent_at = now().mono;
        let candidate = self
            .fleet
            .snapshot(sysid)
            .and_then(|before| Candidate::before_send(&before, &command, sent_at));
        let sent = self
            .link
            .send_command(sysid, outgoing.component, outgoing.command)
            .await;
        let confirmed_by = match sent {
            Ok(()) => {
                self.accepted(sysid, &command).await;
                if let Command::LandHere { .. } = command {
                    let target = fenced_point(&validated);
                    let from = vehicle.position.value().copied();
                    self.land_here.start(self, sysid, inputs, from, target);
                }
                Confirmation::Ack
            }
            Err(SendError::AckAmbiguous) => match candidate {
                Some(candidate) if self.mode_seen(sysid, &candidate).await => {
                    Confirmation::ModeObserved
                }
                _ => return Err(IssueError::Send(SendError::AckAmbiguous)),
            },
            Err(error) => return Err(IssueError::Send(error)),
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

    fn gate(
        &self,
        sysid: Sysid,
        command: &Command,
        source: CommandSource,
    ) -> Result<(), IssueError> {
        self.pad_orders
            .gate(&self.fleet, sysid, command.verb(), source)
            .map_err(|gate| match gate {
                Gate::Held(reason) => IssueError::Rejected(reason),
                Gate::Released => IssueError::SequencerReleased,
            })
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

    /// Whether the vehicle showed `candidate`'s mode change before its deadline. A closed fleet
    /// ends the wait with what it last showed.
    async fn mode_seen(&self, sysid: Sysid, candidate: &Candidate) -> bool {
        let mut fleet = self.fleet.subscribe();
        let mut verdict = None;
        let decided = fleet.wait_for(|fleet| {
            verdict = fleet
                .get(&sysid)
                .and_then(|vehicle| candidate.verdict(vehicle));
            verdict.is_some()
        });
        let deadline = tokio::time::Instant::from_std(candidate.deadline());
        let _ = tokio::time::timeout_at(deadline, decided).await;
        verdict == Some(Verdict::Confirmed)
    }
}

/// Spec C-8, G4-22 V9, V11, V27-V29. Whether the command enters the mission, so the vehicle's
/// safety values are checked against the last verified push first. An arm counts while the mode
/// it arms in is the mission or cannot be told: a fresh mode outside the mission is the only way
/// out. Emergency verbs never wait for the check.
fn needs_verify(vehicle: &VehicleSnapshot, command: &Command, now: Instant) -> bool {
    match command {
        Command::MissionStart { .. } | Command::Continue => true,
        Command::SetMode { mode } => mode_table(vehicle)
            .ok()
            .and_then(|table| table.settable(mode.as_str()))
            .is_some_and(|settable| settable.mode().category() == Some(ModeCategory::AutoMission)),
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

/// G4-22 V21. Only a pad order's resume of a vehicle seen armed just now may reuse a recent pass:
/// while armed, no parameter write path can change the values it passed on.
fn verify_reuse(
    vehicle: &VehicleSnapshot,
    command: &Command,
    source: CommandSource,
    now: Instant,
) -> VerifyReuse {
    let armed = fresh_value(&vehicle.armed, now).is_some_and(|(armed, _)| *armed == Armed::Armed);
    if source == CommandSource::PadOrder && matches!(command, Command::Continue) && armed {
        VerifyReuse::RecentPass
    } else {
        VerifyReuse::Fresh
    }
}

/// What an ambiguous A-26 command needs telemetry to show: the expected mode, reported after the
/// send and inside the window, under the identity of the send. Exists only when the mode just
/// before the send was trusted, fresh, and not already the expected one, so that report is a
/// change the vehicle made after the send.
struct Candidate {
    expected: Expected,
    identity: IdentityState,
    sent_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Confirmed,
    /// The identity changed during the wait, so whose mode it is cannot be told.
    IdentityChanged,
}

impl Candidate {
    fn before_send(before: &VehicleSnapshot, command: &Command, sent_at: Instant) -> Option<Self> {
        let expected = expected_mode(before, command)?;
        if !before.identity.observations_trusted() {
            return None;
        }
        let mode = fresh_value(&before.mode, sent_at)?;
        (!expected.matches(*mode)).then(|| Self {
            expected,
            identity: before.identity.clone(),
            sent_at,
        })
    }

    fn deadline(&self) -> Instant {
        self.sent_at + CONFIRM_WINDOW
    }

    fn verdict(&self, vehicle: &VehicleSnapshot) -> Option<Verdict> {
        if vehicle.identity != self.identity {
            return Some(Verdict::IdentityChanged);
        }
        let (Some(mode), Some(at)) = (vehicle.mode.value(), vehicle.mode.at()) else {
            return None;
        };
        let in_window = at.mono >= self.sent_at && at.mono <= self.deadline();
        (in_window && self.expected.matches(*mode)).then_some(Verdict::Confirmed)
    }
}

/// The mode an A-26 emergency command puts the vehicle in. A speed change shows in no mode.
#[derive(Debug, Clone, Copy)]
enum Expected {
    Category(ModeCategory),
    Mode(&'static FlightMode),
}

impl Expected {
    fn matches(self, mode: Mode) -> bool {
        match self {
            Self::Category(category) => mode.category() == Some(category),
            Self::Mode(target) => mode.name() == Some(target.name()),
        }
    }
}

fn expected_mode(vehicle: &VehicleSnapshot, command: &Command) -> Option<Expected> {
    let table = || vehicle.profile.mode_table();
    let mode =
        |settable: Option<simi_mavlink::SettableMode>| settable.map(|m| Expected::Mode(m.mode()));
    match command {
        Command::Rtl => Some(Expected::Category(ModeCategory::Return)),
        Command::Land => Some(Expected::Category(ModeCategory::Landing)),
        Command::SetMode { mode: name } => mode(table()?.settable(name.as_str())),
        Command::Pause => mode(table()?.hold()),
        Command::Continue => mode(table()?.resume()),
        _ => None,
    }
}

/// Where a fenced move goes: the clamped point, or the requested one.
fn fenced_point(validated: &Validated) -> ops_api::Position {
    match validated.adjusted() {
        Some(clamp) => clamp.applied,
        None => validated
            .command()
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

/// The wire form of a validated command. Validation already checked everything this needs, so a
/// refusal here is the same reason validation would give.
fn encode(vehicle: &VehicleSnapshot, validated: &Validated) -> Result<Outgoing, IssueError> {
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
    let outgoing = match validated.command() {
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
            let target = fenced_point(validated);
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
            let target = fenced_point(validated);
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
