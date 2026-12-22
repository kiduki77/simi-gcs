//! Spec appendix A, A-1 to A-11 and A-26: whether a command may go to a vehicle, judged from one
//! snapshot. Pure. The verdict for a verb ([`verdict`]) is what the snapshot's availability shows;
//! [`validate`] runs it and then checks only what the command's parameters add.
//!
//! Freshness is read as of the `now` the caller passes. The actor previews at its own clock and
//! the issuer validates at issue time, so a snapshot nobody refreshed ages like its fields do.

use std::num::NonZeroU8;
use std::time::Instant;

use ops_api::{
    AglLimit, Armed, FieldGroup, Firmware, Fresh, Freshness, Mode, ParamFault, Position, Profile,
    RejectReason, Source, Sysid, VehicleSnapshot, Verb,
};
use simi_mavlink::{ModeTable, SettableMode};

use crate::command::gimbal;
use crate::command::types::{Clamp, Command};
use crate::fence::FenceRefusal;
use crate::fence::clamp::plausible;
use crate::status::AIRBORNE_ALT_M;

/// The fence registry as validation sees it (spec A-6). `crate::fence::Fences` is the real one.
pub trait FenceCheck {
    /// `None` until the registry was read. Unread is not the same as no fences.
    fn moves(&self) -> Option<&dyn MoveCheck>;
}

/// A read fence registry.
pub trait MoveCheck {
    /// Whether any fence applies to vehicle `sysid`. A fenced move then needs a fresh position.
    fn applies_to(&self, sysid: Sysid) -> bool;

    /// A move of vehicle `sysid` from `here`, its position while fresh and trusted, to `target`.
    /// `Ok(None)` sends the target as is, `Ok(Some)` pulls it in, `Err` says why it is refused.
    fn check_move(
        &self,
        sysid: Sysid,
        here: Option<Position>,
        target: Position,
    ) -> Result<Option<Clamp>, MoveRefusal>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoveRefusal {
    Fence(FenceRefusal),
    /// A fence applies and there is no fresh position to draw the path from.
    NoFreshPosition,
}

/// The altitude limit a command is judged by (spec C-9). No default: every caller says which.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ceiling {
    Known(AglLimit),
    /// The settings could not be read.
    Unreadable,
    /// Not read, because the command sets no altitude.
    NotRead,
}

/// A command that passed validation, the fence clamp and the altitude limit it passed with. Only
/// [`validate`] makes one.
#[derive(Debug, Clone, PartialEq)]
pub struct Validated {
    command: Command,
    adjusted: Option<Clamp>,
    ceiling: Ceiling,
}

impl Validated {
    pub fn command(&self) -> &Command {
        &self.command
    }

    pub fn adjusted(&self) -> Option<&Clamp> {
        self.adjusted.as_ref()
    }

    pub fn ceiling(&self) -> Ceiling {
        self.ceiling
    }
}

pub fn validate(
    vehicle: &VehicleSnapshot,
    command: &Command,
    fences: &dyn FenceCheck,
    ceiling: Ceiling,
    now: Instant,
) -> Result<Validated, RejectReason> {
    validate_for(vehicle, command, fences, ceiling, now, Starter::Operator)
}

/// Who a mission start comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Starter {
    /// Goes only while a fresh mode says the vehicle flies no mission (A-11, #125).
    Operator,
    /// A mission resume's start (G4-12) goes only to a vehicle in its mission mode. The issuer
    /// checks that, so the operator's mission mode refusal does not apply.
    Resume,
}

/// [`validate`], for a start from `starter`.
pub(crate) fn validate_for(
    vehicle: &VehicleSnapshot,
    command: &Command,
    fences: &dyn FenceCheck,
    ceiling: Ceiling,
    now: Instant,
    starter: Starter,
) -> Result<Validated, RejectReason> {
    let reading = Reading::of(vehicle, now);
    match verdict(&reading, command.verb(), fences) {
        // The mission mode refusal is the start's last check, so every other one passed.
        Err(RejectReason::InMissionMode { .. }) if starter == Starter::Resume => {}
        verdict => verdict?,
    }
    below_ceiling(command, ceiling)?;
    let adjusted = parameters(&reading, command, fences)?;
    Ok(Validated {
        command: command.clone(),
        adjusted,
        ceiling,
    })
}

/// Spec C-9. An altitude above the limit, or with no limit known, passes only with an approval
/// number. The limit itself passes.
fn below_ceiling(command: &Command, ceiling: Ceiling) -> Result<(), RejectReason> {
    let Some((alt_m, None)) = command.altitude() else {
        return Ok(());
    };
    match ceiling {
        Ceiling::Known(limit) if alt_m.get() > f64::from(limit.get()) => {
            Err(RejectReason::AltitudeAboveLimit { limit_m: limit })
        }
        Ceiling::Known(_) => Ok(()),
        Ceiling::Unreadable | Ceiling::NotRead => Err(RejectReason::AltitudeLimitUnknown),
    }
}

/// The part of validation that depends on the verb alone. Availability shows exactly this.
pub(crate) fn verdict(
    reading: &Reading,
    verb: Verb,
    fences: &dyn FenceCheck,
) -> Result<(), RejectReason> {
    // A-15. During an identity conflict only the emergency frames go out.
    let emergency = matches!(verb, Verb::Rtl | Verb::Land | Verb::ChangeSpeed);
    if !reading.trusted && !emergency {
        return Err(RejectReason::IdentityUnverified);
    }
    known_multirotor(reading, verb)?;
    match verb {
        Verb::Rtl
        | Verb::Land
        | Verb::ChangeSpeed
        | Verb::SetCurrent
        | Verb::Capture
        | Verb::Gimbal
        | Verb::MotorStop => Ok(()),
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
        Verb::MissionStart => {
            match reading.firmware()? {
                Firmware::ArduPilot => not_disarmed(reading),
                Firmware::Px4 => armed_now(reading),
            }?;
            // Last: a resume skips only this refusal (`validate_for`).
            outside_mission(reading)
        }
        Verb::Goto => {
            altitude_frame(reading)?;
            airborne_only(reading)?;
            fenced_move(reading, fences)
        }
        Verb::LandHere => {
            altitude_frame(reading)?;
            current(reading.position(), FieldGroup::Position)?;
            airborne_only(reading)?;
            fenced_move(reading, fences)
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
        Verb::PointGimbalAt => reading.pointing_component().map(drop),
        Verb::PointGimbalClear | Verb::StopTracking => reading.tracking_component().map(drop),
        Verb::MotorTest => match reading.armed() {
            Seen::Fresh(Armed::Disarmed) => Ok(()),
            Seen::Fresh(Armed::Armed) => Err(RejectReason::ArmedForMotorTest),
            Seen::Stale(_) => Err(RejectReason::Stale(FieldGroup::Armed)),
            Seen::Unknown => Err(RejectReason::Unknown(FieldGroup::Armed)),
        },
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
        Command::MissionStart { first_item }
            if first_item.0 > 1 && reading.firmware()? == Firmware::ArduPilot =>
        {
            Err(RejectReason::InvalidParam(ParamFault::FirstItemUnsupported))
        }
        _ => match command.fenced_target() {
            Some(target) => fences
                .moves()
                .ok_or(RejectReason::GeofenceUnknown)?
                .check_move(reading.vehicle.sysid, reading.position().fresh(), target)
                .map_err(|refusal| match refusal {
                    MoveRefusal::Fence(refusal) => RejectReason::GeofenceBlocked {
                        fence: refusal.fence,
                        why: refusal.why,
                    },
                    MoveRefusal::NoFreshPosition => {
                        not_fresh(reading.position(), FieldGroup::Position)
                    }
                }),
            None => Ok(None),
        },
    }
}

/// One observation as validation may use it.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Seen<T> {
    Unknown,
    Stale(T),
    Fresh(T),
}

impl<T: Copy> Seen<T> {
    fn fresh(self) -> Option<T> {
        match self {
            Self::Fresh(value) => Some(value),
            Self::Stale(_) | Self::Unknown => None,
        }
    }

    /// The last value seen, however old.
    fn last(self) -> Option<T> {
        match self {
            Self::Fresh(value) | Self::Stale(value) => Some(value),
            Self::Unknown => None,
        }
    }

    fn map<U>(self, f: impl FnOnce(T) -> U) -> Seen<U> {
        match self {
            Self::Unknown => Seen::Unknown,
            Self::Stale(value) => Seen::Stale(f(value)),
            Self::Fresh(value) => Seen::Fresh(f(value)),
        }
    }
}

/// A snapshot read once for validation, with freshness as of `now`. An untrusted identity
/// refuses every verb but the emergency ones before any field is read (spec A-15).
pub(crate) struct Reading<'a> {
    vehicle: &'a VehicleSnapshot,
    now: Instant,
    trusted: bool,
}

impl<'a> Reading<'a> {
    pub(crate) fn of(vehicle: &'a VehicleSnapshot, now: Instant) -> Self {
        Self {
            vehicle,
            now,
            trusted: vehicle.identity.observations_trusted(),
        }
    }

    fn seen<T: Copy>(&self, field: &Fresh<T>) -> Seen<T> {
        match field.as_of(self.now) {
            Freshness::Unknown => Seen::Unknown,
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

    /// A position that cannot be a real fix (not finite, out of range, or 0, 0 from a receiver
    /// with no fix) means nothing and reads as never observed.
    fn position(&self) -> Seen<Position> {
        match self.seen(&self.vehicle.position) {
            Seen::Fresh(p) | Seen::Stale(p) if !plausible(&p) => Seen::Unknown,
            seen => seen,
        }
    }

    /// A heading outside 0 to 360 degrees means nothing and reads as never observed.
    fn heading(&self) -> Seen<f64> {
        match self.seen(&self.vehicle.heading).map(|heading| heading.deg) {
            Seen::Fresh(deg) | Seen::Stale(deg) if !(0.0..=360.0).contains(&deg) => Seen::Unknown,
            seen => seen,
        }
    }

    fn firmware(&self) -> Result<Firmware, RejectReason> {
        firmware(self.vehicle.profile)
    }

    fn mode_table(&self) -> Result<&'static ModeTable, RejectReason> {
        self.firmware().map(simi_mavlink::mode_table)
    }

    fn tracking_component(&self) -> Result<NonZeroU8, RejectReason> {
        gimbal::tracking_component(self.vehicle).ok_or(RejectReason::NoTrackingComponent)
    }

    /// A-13. Pointing at a location also needs the companion to say it can point now.
    fn pointing_component(&self) -> Result<NonZeroU8, RejectReason> {
        let component = self.tracking_component()?;
        match self.vehicle.target_intel {
            Some(intel) if intel.available && intel.pointing => Ok(component),
            _ => Err(RejectReason::PointingUnavailable),
        }
    }

    fn home_amsl_m(&self) -> Result<f64, RejectReason> {
        self.vehicle
            .home
            .map(|home| home.amsl_m)
            .filter(|amsl| amsl.is_finite())
            .ok_or(RejectReason::HomeUnknown)
    }
}

fn observed<T: Copy>(seen: Seen<T>, field: FieldGroup) -> Result<T, RejectReason> {
    match seen {
        Seen::Unknown => Err(RejectReason::Unknown(field)),
        Seen::Stale(value) | Seen::Fresh(value) => Ok(value),
    }
}

/// A-4. A command that carries the observation needs it fresh, whatever else is fresh.
fn current<T: Copy>(seen: Seen<T>, field: FieldGroup) -> Result<T, RejectReason> {
    match seen {
        Seen::Fresh(value) => Ok(value),
        Seen::Unknown | Seen::Stale(_) => Err(not_fresh(seen, field)),
    }
}

/// Why an observation that is not fresh refuses.
fn not_fresh<T: Copy>(seen: Seen<T>, field: FieldGroup) -> RejectReason {
    match seen {
        Seen::Stale(_) => RejectReason::Stale(field),
        Seen::Unknown | Seen::Fresh(_) => RejectReason::Unknown(field),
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

/// A-11, #126. A PX4 start goes only while the autopilot is seen armed now. Armed from a leading
/// companion computer is not the autopilot's HEARTBEAT, so it does not count.
fn armed_now(reading: &Reading) -> Result<(), RejectReason> {
    if reading.vehicle.source.current == Source::Companion {
        return Err(RejectReason::Unknown(FieldGroup::Armed));
    }
    match reading.armed() {
        Seen::Fresh(Armed::Armed) => Ok(()),
        Seen::Fresh(Armed::Disarmed) => Err(RejectReason::Disarmed),
        seen => Err(not_fresh(seen, FieldGroup::Armed)),
    }
}

/// A-11, #125. A start's first frame restarts a mission the vehicle flies now, so a start goes
/// only while a fresh mode in the table says the vehicle flies no mission.
fn outside_mission(reading: &Reading) -> Result<(), RejectReason> {
    let table = reading.mode_table()?;
    match reading.mode() {
        Seen::Fresh(Mode::Known(mode)) if table.flies_mission(mode) => {
            Err(RejectReason::InMissionMode { mode })
        }
        Seen::Fresh(Mode::Known(_)) => Ok(()),
        Seen::Fresh(Mode::Unknown { .. }) => Err(RejectReason::Unknown(FieldGroup::Mode)),
        seen => Err(not_fresh(seen, FieldGroup::Mode)),
    }
}

/// A-3 and its 2026-12-08 decision. Armed never observed refuses at any altitude. A stale armed
/// passes. A fresh armed refuses only with a fresh altitude at or below 1 m.
fn airborne_only(reading: &Reading) -> Result<(), RejectReason> {
    match reading.armed() {
        Seen::Unknown => Err(RejectReason::Unknown(FieldGroup::Armed)),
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

/// A-7. A command is encoded only for a multirotor on a known firmware.
pub(crate) fn firmware(profile: Profile) -> Result<Firmware, RejectReason> {
    match profile {
        Profile::Resolved { firmware } => Ok(firmware),
        Profile::Unresolved => Err(RejectReason::ProfileUnresolved),
        Profile::Unsupported { mav_type } => Err(RejectReason::VehicleUnsupported { mav_type }),
    }
}

/// A-7, decision 2026-12-09. A vehicle that is not a multirotor on a known firmware gets only
/// the emergency verbs and disarm, so an aircraft the GCS does not fly can still be brought down.
fn known_multirotor(reading: &Reading, verb: Verb) -> Result<(), RejectReason> {
    match verb {
        Verb::Rtl | Verb::Land | Verb::ChangeSpeed | Verb::Disarm => Ok(()),
        Verb::MotorTest | Verb::MotorStop => motor_firmware(reading).map(drop),
        _ => reading.firmware().map(drop),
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

/// A-6. The registry must be read. When a fence applies, the path is drawn from a fresh
/// position, so a move without one is refused rather than judged by its target alone
/// (decision 2026-12-09).
fn fenced_move(reading: &Reading, fences: &dyn FenceCheck) -> Result<(), RejectReason> {
    let moves = fences.moves().ok_or(RejectReason::GeofenceUnknown)?;
    if moves.applies_to(reading.vehicle.sysid) {
        current(reading.position(), FieldGroup::Position)?;
    }
    Ok(())
}
