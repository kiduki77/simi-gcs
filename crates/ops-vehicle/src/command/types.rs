//! Commands as operators issue them. Every parameter is a type whose constructor checks its range,
//! so validation never sees a value out of range.

use ops_api::{FenceName, Permit, Position, Verb};

/// A parameter outside its range. Carries the range's name for the HTTP error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OutOfRange(pub &'static str);

macro_rules! bounded {
    ($(#[$doc:meta])* $name:ident, |$value:ident| $valid:expr) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
        pub struct $name(f64);

        impl $name {
            pub fn new($value: f64) -> Result<Self, OutOfRange> {
                if $value.is_finite() && $valid {
                    Ok(Self($value))
                } else {
                    Err(OutOfRange(stringify!($name)))
                }
            }

            pub fn get(self) -> f64 {
                self.0
            }
        }
    };
}

bounded!(
    /// Degrees north, -90 to 90.
    Lat,
    |value| (-90.0..=90.0).contains(&value)
);
bounded!(
    /// Degrees east, -180 to 180.
    Lon,
    |value| (-180.0..=180.0).contains(&value)
);
bounded!(
    /// Metres above home, more than 0 and at most [`AltM::MAX`].
    AltM,
    |value| positive_on_wire(value) && value <= AltM::MAX
);
bounded!(
    /// Metres per second, more than 0 (spec A-26) and at most [`Mps::MAX`].
    Mps,
    |value| positive_on_wire(value) && value <= Mps::MAX
);
bounded!(
    /// A heading to hold, 0 to 360 degrees clockwise from north (spec A-9).
    HeadingDeg,
    |value| (0.0..=360.0).contains(&value)
);
bounded!(
    /// A turn from the current heading, -360 to 360 degrees, positive clockwise (spec A-9).
    TurnDeg,
    |value| (-360.0..=360.0).contains(&value)
);
bounded!(
    /// Gimbal pitch, -90 to 90 degrees, positive up (spec A-14).
    GimbalPitch,
    |value| (-90.0..=90.0).contains(&value)
);
bounded!(
    /// Gimbal yaw from the nose, -180 to 180 degrees, positive right (spec A-14).
    GimbalYaw,
    |value| (-180.0..=180.0).contains(&value)
);
bounded!(
    /// Motor test throttle, more than 0 and at most 30 percent (spec A-10).
    ThrottlePct,
    |value| positive_on_wire(value) && value <= 30.0
);
bounded!(
    /// Motor test duration, more than 0 and at most 3 seconds (spec A-10).
    TestSecs,
    |value| positive_on_wire(value) && value <= 3.0
);

/// A motor number, 1 or more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MotorNo(u8);

impl MotorNo {
    pub fn new(value: u8) -> Result<Self, OutOfRange> {
        if value >= 1 {
            Ok(Self(value))
        } else {
            Err(OutOfRange("MotorNo"))
        }
    }

    pub fn get(self) -> u8 {
        self.0
    }
}

/// A mission item number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ItemNo(pub u16);

/// A mode name as the operator asked for it. Whether the vehicle has it is validation's question.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModeName(String);

impl ModeName {
    pub fn new(value: &str) -> Result<Self, OutOfRange> {
        if value.is_empty() {
            Err(OutOfRange("ModeName"))
        } else {
            Ok(Self(value.to_owned()))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum YawTarget {
    Absolute(HeadingDeg),
    Relative(TurnDeg),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Arm,
    Disarm,
    /// `permit` passes the altitude limit (spec C-9). It is part of the request, so the same
    /// takeoff with another number is a new request (A-19).
    Takeoff {
        alt_m: AltM,
        permit: Option<Permit>,
    },
    Land,
    Rtl,
    SetMode {
        mode: ModeName,
    },
    ChangeSpeed {
        mps: Mps,
    },
    Pause,
    Continue,
    MissionStart {
        first_item: ItemNo,
    },
    SetCurrent {
        item: ItemNo,
    },
    Goto {
        lat: Lat,
        lon: Lon,
        alt_m: AltM,
        permit: Option<Permit>,
    },
    LandHere {
        lat: Lat,
        lon: Lon,
    },
    ChangeAltitude {
        alt_m: AltM,
        permit: Option<Permit>,
    },
    SetYaw {
        target: YawTarget,
    },
    HoldYaw,
    Capture,
    Gimbal {
        pitch: GimbalPitch,
        yaw: GimbalYaw,
    },
    PointGimbalAt {
        lat: Lat,
        lon: Lon,
    },
    PointGimbalClear,
    StopTracking,
    MotorTest {
        motor: MotorNo,
        throttle_pct: ThrottlePct,
        duration: TestSecs,
    },
    /// The motor is required on PX4 and ignored on ArduPilot (spec A-10).
    MotorStop {
        motor: Option<MotorNo>,
    },
}

impl Command {
    pub fn verb(&self) -> Verb {
        match self {
            Self::Arm => Verb::Arm,
            Self::Disarm => Verb::Disarm,
            Self::Takeoff { .. } => Verb::Takeoff,
            Self::Land => Verb::Land,
            Self::Rtl => Verb::Rtl,
            Self::SetMode { .. } => Verb::SetMode,
            Self::ChangeSpeed { .. } => Verb::ChangeSpeed,
            Self::Pause => Verb::Pause,
            Self::Continue => Verb::Continue,
            Self::MissionStart { .. } => Verb::MissionStart,
            Self::SetCurrent { .. } => Verb::SetCurrent,
            Self::Goto { .. } => Verb::Goto,
            Self::LandHere { .. } => Verb::LandHere,
            Self::ChangeAltitude { .. } => Verb::ChangeAltitude,
            Self::SetYaw { .. } => Verb::SetYaw,
            Self::HoldYaw => Verb::HoldYaw,
            Self::Capture => Verb::Capture,
            Self::Gimbal { .. } => Verb::Gimbal,
            Self::PointGimbalAt { .. } => Verb::PointGimbalAt,
            Self::PointGimbalClear => Verb::PointGimbalClear,
            Self::StopTracking => Verb::StopTracking,
            Self::MotorTest { .. } => Verb::MotorTest,
            Self::MotorStop { .. } => Verb::MotorStop,
        }
    }

    /// Spec A-26. Return, land, mode change, pause, continue and speed change: the operator can
    /// always send these, and nothing the server does on its own holds them back.
    pub(crate) fn emergency(&self) -> bool {
        match self {
            Self::Rtl
            | Self::Land
            | Self::SetMode { .. }
            | Self::Pause
            | Self::Continue
            | Self::ChangeSpeed { .. } => true,
            Self::Arm
            | Self::Disarm
            | Self::Takeoff { .. }
            | Self::MissionStart { .. }
            | Self::SetCurrent { .. }
            | Self::Goto { .. }
            | Self::LandHere { .. }
            | Self::ChangeAltitude { .. }
            | Self::SetYaw { .. }
            | Self::HoldYaw
            | Self::Capture
            | Self::Gimbal { .. }
            | Self::PointGimbalAt { .. }
            | Self::PointGimbalClear
            | Self::StopTracking
            | Self::MotorTest { .. }
            | Self::MotorStop { .. } => false,
        }
    }

    /// Spec C-9. The altitude a command sets, judged against the altitude limit, and the approval
    /// number that passes it.
    pub fn altitude(&self) -> Option<(AltM, Option<&Permit>)> {
        match self {
            Self::Takeoff { alt_m, permit }
            | Self::Goto { alt_m, permit, .. }
            | Self::ChangeAltitude { alt_m, permit } => Some((*alt_m, permit.as_ref())),
            Self::Arm
            | Self::Disarm
            | Self::Land
            | Self::Rtl
            | Self::SetMode { .. }
            | Self::ChangeSpeed { .. }
            | Self::Pause
            | Self::Continue
            | Self::MissionStart { .. }
            | Self::SetCurrent { .. }
            | Self::LandHere { .. }
            | Self::SetYaw { .. }
            | Self::HoldYaw
            | Self::Capture
            | Self::Gimbal { .. }
            | Self::PointGimbalAt { .. }
            | Self::PointGimbalClear
            | Self::StopTracking
            | Self::MotorTest { .. }
            | Self::MotorStop { .. } => None,
        }
    }

    /// What the command moves. Only a command to the flight controller can contradict an earlier
    /// flight command, so only such a command overrides one (spec A-19, A-23).
    pub(crate) fn reach(&self) -> Reach {
        match self {
            Self::Arm
            | Self::Disarm
            | Self::Takeoff { .. }
            | Self::Land
            | Self::Rtl
            | Self::SetMode { .. }
            | Self::ChangeSpeed { .. }
            | Self::Pause
            | Self::Continue
            | Self::MissionStart { .. }
            | Self::SetCurrent { .. }
            | Self::Goto { .. }
            | Self::LandHere { .. }
            | Self::ChangeAltitude { .. }
            | Self::SetYaw { .. }
            | Self::HoldYaw
            | Self::MotorTest { .. }
            | Self::MotorStop { .. } => Reach::Flight,
            Self::Capture
            | Self::Gimbal { .. }
            | Self::PointGimbalAt { .. }
            | Self::PointGimbalClear
            | Self::StopTracking => Reach::Payload,
        }
    }

    /// Where a move ends, for the fence check. Only goto and land_here are fenced (spec A-6).
    pub fn fenced_target(&self) -> Option<Position> {
        match self {
            Self::Goto { lat, lon, .. } | Self::LandHere { lat, lon } => Some(Position {
                lat_deg: lat.get(),
                lon_deg: lon.get(),
            }),
            _ => None,
        }
    }
}

/// What a command moves: the vehicle's flight, or only its camera and gimbal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reach {
    Flight,
    Payload,
}

/// A fence pulled a move's target in. The command sent carries `applied`.
#[derive(Debug, Clone, PartialEq)]
pub struct Clamp {
    pub requested: Position,
    pub applied: Position,
    pub fence: FenceName,
}

impl AltM {
    /// No multicopter or small fixed-wing reaches 10 km above home. This bound only keeps the
    /// value sane on the wire. The altitude limit setting (spec C-9) and fences set the
    /// operational limit.
    pub const MAX: f64 = 10_000.0;
}

impl Mps {
    /// Faster than any ArduPilot or PX4 vehicle this GCS flies. The spec names no limit.
    pub const MAX: f64 = 100.0;
}

/// More than 0, and still more than 0 as the f32 MAVLink carries.
fn positive_on_wire(value: f64) -> bool {
    value > 0.0 && value as f32 > 0.0
}
