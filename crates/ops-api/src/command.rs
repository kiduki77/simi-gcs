//! What a vehicle snapshot says about commands: for every verb, whether it may be issued now and
//! why not. `ops-vehicle` computes it with the same function that validates a command at issue
//! time (spec OPS-07, appendix A), so the screen reads a verdict instead of judging again.

use crate::altitude::AglLimit;
use crate::fence::FenceBlock;
use crate::safety::UnverifiedCause;
use crate::vehicle::Sysid;

macro_rules! verbs {
    ($($verb:ident,)+) => {
        /// Every command an operator can issue, without its parameters.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum Verb {
            $($verb,)+
        }

        impl Verb {
            pub const ALL: &'static [Verb] = &[$(Verb::$verb,)+];
        }
    };
}

verbs! {
    Arm,
    Disarm,
    Takeoff,
    Land,
    Rtl,
    SetMode,
    ChangeSpeed,
    Pause,
    Continue,
    MissionStart,
    SetCurrent,
    Goto,
    LandHere,
    ChangeAltitude,
    SetYaw,
    HoldYaw,
    Capture,
    Gimbal,
    PointGimbalAt,
    PointGimbalClear,
    StopTracking,
    MotorTest,
    MotorStop,
}

/// The observations a rejection can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FieldGroup {
    Armed,
    Position,
    Heading,
    /// The flight mode, from HEARTBEAT.
    Mode,
}

/// A parameter that is in range by itself but not for this vehicle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ParamFault {
    /// The vehicle's mode table has no settable mode by that name.
    UnknownMode,
    /// PX4 has no command that stops every motor at once, so motor_stop needs a motor number.
    MotorRequired,
    /// ArduCopter enters its mission at the first item whatever MIS_RESTART says, but at any later
    /// item only while MIS_RESTART is 0. The safety check reads it as 0 before the start, but a
    /// change between that read and the send still sends the vehicle to the first item (spec A-11,
    /// #125, #136).
    FirstItemUnsupported,
}

/// A fence's name. Never empty.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FenceName(String);

impl FenceName {
    pub fn new(value: &str) -> Option<Self> {
        (!value.is_empty()).then(|| Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Why the GCS refuses a command before sending it (spec appendix A).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RejectReason {
    /// A-1. Disarming in the air drops the vehicle.
    Airborne,
    /// A-3. Seen armed on the ground, where the vehicle would accept and not move.
    NotAirborne,
    /// A-2. Seen armed just now.
    AlreadyArmed,
    /// A-2. Seen disarmed just now.
    AlreadyDisarmed,
    /// A-3, A-8, A-11. Seen disarmed just now.
    Disarmed,
    /// A-10. A motor test spins props, so it needs a vehicle seen disarmed just now.
    ArmedForMotorTest,
    /// Never observed, or observed as a value that means nothing.
    Unknown(FieldGroup),
    /// Observed, but too long ago to act on.
    Stale(FieldGroup),
    /// Two boards answer as this sysid, or the kept board is heard on no trusted link, so no
    /// observation of it can be trusted (spec A-15).
    IdentityUnverified,
    /// A-7. The firmware is not known, so the command cannot be encoded.
    ProfileUnresolved,
    /// A-7. The vehicle is not a multirotor, and Simi commands nothing else (appendix B).
    VehicleUnsupported {
        mav_type: u8,
    },
    /// A-7, A-9, A-10, A-26. The firmware is known and has no such command.
    FirmwareUnsupported,
    /// A-7. PX4 takes altitudes above sea level and home's altitude has not arrived.
    HomeUnknown,
    /// A-8, A-9. ArduPilot accepts the command outside GUIDED and does nothing.
    ModeNotGuided,
    /// A-6. The move ends in or crosses a fence.
    GeofenceBlocked {
        fence: FenceName,
        why: FenceBlock,
    },
    /// A-6. The fence registry has not been read, which is not the same as no fences.
    GeofenceUnknown,
    /// A-22. A pad order holds the vehicle for its turn; `waiting_for` is the vehicle it waits
    /// for, when known.
    PadOrderHeld {
        waiting_for: Option<Sysid>,
    },
    /// A-13. Tracking goes only to the tracking component the vehicle reported, on its own sysid,
    /// and none was reported.
    NoTrackingComponent,
    /// A-13. The vehicle reported that it cannot point its gimbal at a location now.
    PointingUnavailable,
    InvalidParam(ParamFault),
    /// C-8. A mission entry whose safety values do not match the last verified push.
    SafetyUnverified(UnverifiedCause),
    /// C-9. Takeoff, goto or change_altitude above the altitude limit, with no approval number.
    AltitudeAboveLimit {
        limit_m: AglLimit,
    },
    /// C-9. The altitude limit could not be read, and the request carries no approval number.
    AltitudeLimitUnknown,
    /// A-11, #125. The vehicle flies its mission now, where the start's first frame alone would
    /// restart it. The operator pauses first.
    InMissionMode {
        mode: &'static simi_mavlink::FlightMode,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Availability {
    Allowed,
    Blocked(RejectReason),
}

/// One verdict for every verb, so no verb can be missing.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Availabilities(Vec<Availability>);

impl Availabilities {
    pub fn from_fn(verdict: impl FnMut(Verb) -> Availability) -> Self {
        Self(Verb::ALL.iter().copied().map(verdict).collect())
    }

    pub fn get(&self, verb: Verb) -> &Availability {
        &self.0[verb as usize]
    }

    pub fn iter(&self) -> impl Iterator<Item = (Verb, &Availability)> {
        Verb::ALL.iter().copied().zip(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_verb_indexes_its_own_verdict() {
        let all = Availabilities::from_fn(|verb| {
            if verb == Verb::Goto {
                Availability::Blocked(RejectReason::GeofenceUnknown)
            } else {
                Availability::Allowed
            }
        });
        for (index, verb) in Verb::ALL.iter().enumerate() {
            assert_eq!(*verb as usize, index);
        }
        assert_eq!(
            all.get(Verb::Goto),
            &Availability::Blocked(RejectReason::GeofenceUnknown)
        );
        assert_eq!(all.get(Verb::MotorStop), &Availability::Allowed);
        assert_eq!(all.iter().count(), Verb::ALL.len());
    }
}
