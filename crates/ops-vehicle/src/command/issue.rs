//! Issuing a command (spec OPS-06): validate it against the vehicle's snapshot at send time,
//! encode it, send it through the link manager and report only what the vehicle really said.
//!
//! A clean ACK (IN_PROGRESS counts, A-19) is the only "accepted". Every other link result reaches
//! the caller as it is: no ACK, an ACK that may be another command's or another device's
//! (`AckAmbiguous`), a later emergency command that replaced this one (`Superseded`), and every
//! link-stage refusal. For an A-26 emergency command whose ACK was ambiguous, telemetry decides:
//! the vehicle reporting the requested mode after the send confirms it, and nothing else does.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ops_api::{
    Armed, Firmware, GimbalPointing, LinkControl, Profile, RejectReason, SendError, Sysid,
    TargetComponent, VehicleSnapshot, VehicleStates, Verb,
};
use simi_mavlink::{
    CommandAltitude, CommandInt, CommandLong, FlightMode, GlobalPoint, MavCommand, ModeCategory,
    MotorTest, Yaw,
};
use tokio::sync::watch;

use crate::actor::{Input, now};
use crate::command::arm_yield::{self, Latest, LogYield};
use crate::command::gimbal;
use crate::command::types::{Clamp, Command, YawTarget};
use crate::command::validate::{FenceCheck, Validated, validate};
use crate::fleet::Fleet;

/// How long an ambiguous emergency command waits for telemetry to show its mode.
pub const CONFIRM_WINDOW: Duration = Duration::from_secs(3);

/// What made the server call a command done.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Confirmation {
    /// The vehicle's own ACK, tied to this command.
    Ack,
    /// The ACK was ambiguous, and telemetry after the send showed the requested mode.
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
    /// The verb needs a part a later unit builds. Nothing was sent.
    NotWired(Verb),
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
    fences: Arc<dyn FenceCheck + Send + Sync>,
    log_yield: Option<Arc<dyn LogYield>>,
    latest: Arc<Latest>,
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
        fences: Arc<dyn FenceCheck + Send + Sync>,
        log_yield: Option<Arc<dyn LogYield>>,
    ) -> Self {
        Self {
            fleet,
            link,
            fences,
            log_yield,
            latest: Arc::default(),
        }
    }

    pub async fn issue(
        &self,
        sysid: Sysid,
        command: Command,
    ) -> Result<CommandOutcome, IssueError> {
        let ticket = self.latest.take(sysid);
        let mut vehicle = self.snapshot(sysid)?;
        let mut validated = validate(&vehicle, &command, self.fences.as_ref(), now().mono)?;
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
            validated = validate(&vehicle, &command, self.fences.as_ref(), now().mono)?;
        }
        let outgoing = encode(&vehicle, &validated)?;
        if matches!(command, Command::Gimbal { .. }) {
            gimbal::take_back(&self.link, &self.fleet, &vehicle).await;
        }
        let sent_at = now().mono;
        let sent = self
            .link
            .send_command(sysid, outgoing.component, outgoing.command)
            .await;
        let confirmed_by = match sent {
            Ok(()) => {
                self.accepted(sysid, &command).await;
                Confirmation::Ack
            }
            Err(SendError::AckAmbiguous) => match expected_mode(&vehicle, &command) {
                Some(expected) if self.mode_seen(sysid, expected, sent_at).await => {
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

    /// Whether trusted telemetry observed after `sent_at` shows `expected` within
    /// [`CONFIRM_WINDOW`].
    async fn mode_seen(&self, sysid: Sysid, expected: Expected, sent_at: Instant) -> bool {
        let mut fleet = self.fleet.subscribe();
        let seen = |fleet: &watch::Receiver<ops_api::FleetSnapshot>| {
            fleet
                .borrow()
                .get(&sysid)
                .is_some_and(|vehicle| shows(vehicle, expected, sent_at))
        };
        let wait = async {
            loop {
                if seen(&fleet) {
                    return true;
                }
                if fleet.changed().await.is_err() {
                    return false;
                }
            }
        };
        tokio::time::timeout(CONFIRM_WINDOW, wait)
            .await
            .unwrap_or(false)
    }
}

/// The mode an A-26 emergency command puts the vehicle in. A speed change shows in no mode.
#[derive(Debug, Clone, Copy)]
enum Expected {
    Category(ModeCategory),
    Mode(&'static FlightMode),
}

fn expected_mode(vehicle: &VehicleSnapshot, command: &Command) -> Option<Expected> {
    let table = || match vehicle.profile {
        Profile::Resolved { firmware, class } => Some(simi_mavlink::mode_table(firmware, class)),
        Profile::Unresolved => None,
    };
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

fn shows(vehicle: &VehicleSnapshot, expected: Expected, sent_at: Instant) -> bool {
    if !vehicle.identity.observations_trusted() {
        return false;
    }
    let (Some(mode), Some(at)) = (vehicle.mode.value(), vehicle.mode.at()) else {
        return false;
    };
    at.mono >= sent_at
        && match expected {
            Expected::Category(category) => mode.category() == Some(category),
            Expected::Mode(target) => mode.name() == Some(target.name()),
        }
}

fn firmware(vehicle: &VehicleSnapshot) -> Result<Firmware, RejectReason> {
    match vehicle.profile {
        Profile::Resolved { firmware, .. } => Ok(firmware),
        Profile::Unresolved => Err(RejectReason::ProfileUnresolved),
    }
}

fn mode_table(vehicle: &VehicleSnapshot) -> Result<&'static simi_mavlink::ModeTable, RejectReason> {
    match vehicle.profile {
        Profile::Resolved { firmware, class } => Ok(simi_mavlink::mode_table(firmware, class)),
        Profile::Unresolved => Err(RejectReason::ProfileUnresolved),
    }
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
        Command::Goto { lat, lon, alt_m } => {
            let target = validated
                .adjusted()
                .map_or((lat.get(), lon.get()), |clamp| {
                    (clamp.applied.lat_deg, clamp.applied.lon_deg)
                });
            let at = point(target.0, target.1)?;
            autopilot(CommandInt::reposition(at, altitude(vehicle, alt_m.get())?).into())
        }
        Command::LandHere { .. } => return Err(IssueError::NotWired(Verb::LandHere)),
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
