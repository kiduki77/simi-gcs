//! Spec appendix A, A-1 to A-11 and A-26: whether a command may go to a vehicle, judged from one
//! snapshot. Pure. The verdict for a verb ([`verdict`]) is what the snapshot's availability shows;
//! [`validate`] runs it and then checks only what the command's parameters add.
//!
//! Freshness is read as of the snapshot's `updated` stamp, so a snapshot carries one verdict. The
//! issuer validates against a snapshot taken at issue time.

use std::time::Instant;

use ops_api::{
    Armed, FenceName, FieldGroup, Firmware, Fresh, Freshness, Mode, ParamFault, Position, Profile,
    RejectReason, VehicleClass, VehicleSnapshot, Verb,
};
use simi_mavlink::{ModeTable, SettableMode};

use crate::command::types::{Clamp, Command};
use crate::status::AIRBORNE_ALT_M;

/// The fence registry as validation sees it (spec A-6). G2-16 supplies the real one.
pub trait FenceCheck {
    /// `None` until the registry was read. Unread is not the same as no fences.
    fn moves(&self) -> Option<&dyn MoveCheck>;
}

/// A read fence registry.
pub trait MoveCheck {
    /// A move of `vehicle` to `target`. `Ok(None)` sends the target as is, `Ok(Some)` pulls it in,
    /// `Err` names the fence that blocks it.
    fn check_move(
        &self,
        vehicle: &VehicleSnapshot,
        target: Position,
    ) -> Result<Option<Clamp>, FenceName>;
}

/// Until G2-16 the vehicle actor knows no fences, so every fenced move is `GeofenceUnknown`.
#[derive(Debug, Clone, Copy, Default)]
pub struct FencesNotLoaded;

impl FenceCheck for FencesNotLoaded {
    fn moves(&self) -> Option<&dyn MoveCheck> {
        None
    }
}

/// A command that passed validation, and the fence clamp it passed with. Only [`validate`] makes
/// one.
#[derive(Debug, Clone, PartialEq)]
pub struct Validated {
    command: Command,
    adjusted: Option<Clamp>,
}

impl Validated {
    pub fn command(&self) -> &Command {
        &self.command
    }

    pub fn adjusted(&self) -> Option<&Clamp> {
        self.adjusted.as_ref()
    }
}

pub fn validate(
    vehicle: &VehicleSnapshot,
    command: &Command,
    fences: &dyn FenceCheck,
) -> Result<Validated, RejectReason> {
    let reading = Reading::of(vehicle);
    verdict(&reading, command.verb(), fences)?;
    let adjusted = parameters(&reading, command, fences)?;
    Ok(Validated {
        command: command.clone(),
        adjusted,
    })
}

/// The part of validation that depends on the verb alone. Availability shows exactly this.
pub(crate) fn verdict(
    reading: &Reading,
    verb: Verb,
    fences: &dyn FenceCheck,
) -> Result<(), RejectReason> {
    match verb {
        Verb::Rtl
        | Verb::Land
        | Verb::ChangeSpeed
        | Verb::SetCurrent
        | Verb::Capture
        | Verb::Gimbal => Ok(()),
        Verb::SetMode => reading.mode_table().map(drop),
        Verb::Pause => mode_change(reading, ModeTable::hold),
        Verb::Continue => mode_change(reading, ModeTable::resume),
        Verb::Arm => match reading.armed() {
            Seen::Fresh(Armed::Armed) => Err(RejectReason::AlreadyArmed),
            _ => Ok(()),
        },
        Verb::Disarm => disarm(reading),
        Verb::Takeoff => {
            altitude_frame(reading)?;
            not_disarmed(reading)?;
            guided_if_ardupilot(reading)
        }
        Verb::MissionStart => not_disarmed(reading),
        Verb::Goto => {
            altitude_frame(reading)?;
            airborne_only(reading)?;
            fences_loaded(fences)
        }
        Verb::LandHere => {
            altitude_frame(reading)?;
            current(reading.position(), FieldGroup::Position)?;
            airborne_only(reading)?;
            fences_loaded(fences)
        }
        Verb::ChangeAltitude => {
            observed(reading.position(), FieldGroup::Position)?;
            altitude_frame(reading)?;
            current(reading.position(), FieldGroup::Position)?;
            airborne_only(reading)
        }
        Verb::SetYaw => {
            yaw_firmware(reading)?;
            airborne_only(reading)?;
            guided_if_ardupilot(reading)
        }
        Verb::HoldYaw => {
            yaw_firmware(reading)?;
            observed(reading.heading(), FieldGroup::Heading)?;
            current(reading.heading(), FieldGroup::Heading)?;
            airborne_only(reading)?;
            guided_if_ardupilot(reading)
        }
        // The snapshot carries no tracking capability yet, so no tracking component is known.
        Verb::PointGimbalAt | Verb::PointGimbalClear | Verb::StopTracking => {
            Err(RejectReason::NoTrackingComponent)
        }
        Verb::MotorTest => {
            motor_firmware(reading)?;
            match reading.armed() {
                Seen::Fresh(Armed::Disarmed) => Ok(()),
                Seen::Fresh(Armed::Armed) => Err(RejectReason::ArmedForMotorTest),
                Seen::Stale(_) => Err(RejectReason::Stale(FieldGroup::Armed)),
                Seen::Unknown(cause) => Err(cause.reason(FieldGroup::Armed)),
            }
        }
        Verb::MotorStop => motor_firmware(reading).map(drop),
    }
}

/// What a command's parameters add once its verb passed.
fn parameters(
    reading: &Reading,
    command: &Command,
    fences: &dyn FenceCheck,
) -> Result<Option<Clamp>, RejectReason> {
    match command {
        Command::SetMode { mode } => reading
            .mode_table()?
            .settable(mode.as_str())
            .map(|_| None)
            .ok_or(RejectReason::InvalidParam(ParamFault::UnknownMode)),
        Command::MotorStop { motor: None } if motor_firmware(reading)? == Firmware::Px4 => {
            Err(RejectReason::InvalidParam(ParamFault::MotorRequired))
        }
        _ => match command.fenced_target() {
            Some(target) => fences
                .moves()
                .ok_or(RejectReason::GeofenceUnknown)?
                .check_move(reading.vehicle, target)
                .map_err(|fence| RejectReason::GeofenceBlocked { fence }),
            None => Ok(None),
        },
    }
}

/// One observation as validation may use it.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Seen<T> {
    Unknown(Cause),
    Stale(T),
    Fresh(T),
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Cause {
    Unobserved,
    Identity,
}

impl Cause {
    fn reason(self, field: FieldGroup) -> RejectReason {
        match self {
            Self::Unobserved => RejectReason::Unknown(field),
            Self::Identity => RejectReason::IdentityUnverified,
        }
    }
}

impl<T: Copy> Seen<T> {
    fn fresh(self) -> Option<T> {
        match self {
            Self::Fresh(value) => Some(value),
            Self::Stale(_) | Self::Unknown(_) => None,
        }
    }

    /// The last value seen, however old.
    fn last(self) -> Option<T> {
        match self {
            Self::Fresh(value) | Self::Stale(value) => Some(value),
            Self::Unknown(_) => None,
        }
    }

    fn map<U>(self, f: impl FnOnce(T) -> U) -> Seen<U> {
        match self {
            Self::Unknown(cause) => Seen::Unknown(cause),
            Self::Stale(value) => Seen::Stale(f(value)),
            Self::Fresh(value) => Seen::Fresh(f(value)),
        }
    }
}

/// A snapshot read once for validation: freshness as of `updated`, and nothing trusted when the
/// identity state does not trust the observations (spec A-15).
pub(crate) struct Reading<'a> {
    vehicle: &'a VehicleSnapshot,
    now: Instant,
    trusted: bool,
}

impl<'a> Reading<'a> {
    pub(crate) fn of(vehicle: &'a VehicleSnapshot) -> Self {
        Self {
            vehicle,
            now: vehicle.updated.mono,
            trusted: vehicle.identity.observations_trusted(),
        }
    }

    fn seen<T: Copy>(&self, field: &Fresh<T>) -> Seen<T> {
        if !self.trusted {
            return Seen::Unknown(Cause::Identity);
        }
        match field.as_of(self.now) {
            Freshness::Unknown => Seen::Unknown(Cause::Unobserved),
            Freshness::Stale { value, .. } => Seen::Stale(*value),
            Freshness::Fresh { value, .. } => Seen::Fresh(*value),
        }
    }

    fn armed(&self) -> Seen<Armed> {
        self.seen(&self.vehicle.armed).map(|(armed, _)| armed)
    }

    fn altitude_m(&self) -> Seen<f64> {
        self.seen(&self.vehicle.altitude)
            .map(|altitude| altitude.above_home_m)
    }

    fn mode(&self) -> Seen<Mode> {
        self.seen(&self.vehicle.mode)
    }

    /// A position that is not finite means nothing and reads as never observed.
    fn position(&self) -> Seen<Position> {
        match self.seen(&self.vehicle.position) {
            Seen::Fresh(p) | Seen::Stale(p)
                if !(p.lat_deg.is_finite() && p.lon_deg.is_finite()) =>
            {
                Seen::Unknown(Cause::Unobserved)
            }
            seen => seen,
        }
    }

    /// A heading outside 0 to 360 degrees means nothing and reads as never observed.
    fn heading(&self) -> Seen<f64> {
        match self.seen(&self.vehicle.heading).map(|heading| heading.deg) {
            Seen::Fresh(deg) | Seen::Stale(deg) if !(0.0..=360.0).contains(&deg) => {
                Seen::Unknown(Cause::Unobserved)
            }
            seen => seen,
        }
    }

    fn profile(&self) -> Result<(Firmware, VehicleClass), RejectReason> {
        if !self.trusted {
            return Err(RejectReason::IdentityUnverified);
        }
        match self.vehicle.profile {
            Profile::Resolved { firmware, class } => Ok((firmware, class)),
            Profile::Unresolved => Err(RejectReason::ProfileUnresolved),
        }
    }

    fn firmware(&self) -> Result<Firmware, RejectReason> {
        self.profile().map(|(firmware, _)| firmware)
    }

    fn mode_table(&self) -> Result<&'static ModeTable, RejectReason> {
        self.profile()
            .map(|(firmware, class)| simi_mavlink::mode_table(firmware, class))
    }

    fn home_amsl_m(&self) -> Result<f64, RejectReason> {
        if !self.trusted {
            return Err(RejectReason::IdentityUnverified);
        }
        self.vehicle
            .home
            .map(|home| home.amsl_m)
            .filter(|amsl| amsl.is_finite())
            .ok_or(RejectReason::HomeUnknown)
    }
}

fn observed<T: Copy>(seen: Seen<T>, field: FieldGroup) -> Result<T, RejectReason> {
    match seen {
        Seen::Unknown(cause) => Err(cause.reason(field)),
        Seen::Stale(value) | Seen::Fresh(value) => Ok(value),
    }
}

/// A-4. A command that carries the observation needs it fresh, whatever else is fresh.
fn current<T: Copy>(seen: Seen<T>, field: FieldGroup) -> Result<T, RejectReason> {
    match seen {
        Seen::Unknown(cause) => Err(cause.reason(field)),
        Seen::Stale(_) => Err(RejectReason::Stale(field)),
        Seen::Fresh(value) => Ok(value),
    }
}

fn mode_change(
    reading: &Reading,
    target: fn(&ModeTable) -> Option<SettableMode>,
) -> Result<(), RejectReason> {
    target(reading.mode_table()?)
        .map(drop)
        .ok_or(RejectReason::FirmwareUnsupported)
}

/// A-1, A-2. Seen disarmed just now is refused as pointless. Last seen armed above 1 m is refused
/// however old that is; an unknown altitude is left to the vehicle's own landed check.
fn disarm(reading: &Reading) -> Result<(), RejectReason> {
    let armed = reading.armed();
    if let Seen::Fresh(Armed::Disarmed) = armed {
        return Err(RejectReason::AlreadyDisarmed);
    }
    let airborne = armed.last() == Some(Armed::Armed)
        && reading
            .altitude_m()
            .last()
            .is_some_and(|alt| alt > AIRBORNE_ALT_M);
    if airborne {
        return Err(RejectReason::Airborne);
    }
    Ok(())
}

/// A-8, A-11. Only a fresh disarm refuses.
fn not_disarmed(reading: &Reading) -> Result<(), RejectReason> {
    match reading.armed() {
        Seen::Fresh(Armed::Disarmed) => Err(RejectReason::Disarmed),
        _ => Ok(()),
    }
}

/// A-3 and its 2026-12-08 decision. Armed never observed refuses at any altitude. A stale armed
/// passes. A fresh armed refuses only with a fresh altitude at or below 1 m.
fn airborne_only(reading: &Reading) -> Result<(), RejectReason> {
    match reading.armed() {
        Seen::Unknown(cause) => Err(cause.reason(FieldGroup::Armed)),
        Seen::Stale(_) => Ok(()),
        Seen::Fresh(Armed::Disarmed) => Err(RejectReason::Disarmed),
        Seen::Fresh(Armed::Armed) => match reading.altitude_m().fresh() {
            Some(alt) if alt <= AIRBORNE_ALT_M => Err(RejectReason::NotAirborne),
            _ => Ok(()),
        },
    }
}

/// A-8, A-9. ArduPilot in a fresh, known mode other than GUIDED accepts and does nothing.
fn guided_if_ardupilot(reading: &Reading) -> Result<(), RejectReason> {
    if reading.firmware()? != Firmware::ArduPilot {
        return Ok(());
    }
    match reading.mode().fresh() {
        Some(Mode::Known(mode)) if mode.name() != "GUIDED" => Err(RejectReason::ModeNotGuided),
        _ => Ok(()),
    }
}

/// A-7. ArduPilot takes altitude above home. PX4 takes it above sea level, so it needs home.
fn altitude_frame(reading: &Reading) -> Result<(), RejectReason> {
    match reading.firmware()? {
        Firmware::ArduPilot => Ok(()),
        Firmware::Px4 => reading.home_amsl_m().map(drop),
    }
}

/// A-9. Only ArduPilot acts on CONDITION_YAW.
fn yaw_firmware(reading: &Reading) -> Result<(), RejectReason> {
    match reading.firmware()? {
        Firmware::ArduPilot => Ok(()),
        Firmware::Px4 => Err(RejectReason::FirmwareUnsupported),
    }
}

/// A-10. Motor commands exist only for ArduPilot and PX4, so an unknown firmware has none.
fn motor_firmware(reading: &Reading) -> Result<Firmware, RejectReason> {
    reading.firmware().map_err(|reason| match reason {
        RejectReason::ProfileUnresolved => RejectReason::FirmwareUnsupported,
        other => other,
    })
}

fn fences_loaded(fences: &dyn FenceCheck) -> Result<(), RejectReason> {
    fences
        .moves()
        .map(drop)
        .ok_or(RejectReason::GeofenceUnknown)
}
