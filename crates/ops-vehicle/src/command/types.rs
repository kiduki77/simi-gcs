//! Commands as operators issue them. Every parameter is a type whose constructor checks its range,
//! so validation never sees a value out of range.

use ops_api::{FenceName, Position, Verb};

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
    /// Metres above home, more than 0.
    AltM,
    |value| value > 0.0
);
bounded!(
    /// Metres per second, more than 0 (spec A-26).
    Mps,
    |value| value > 0.0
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
    |value| value > 0.0 && value <= 30.0
);
bounded!(
    /// Motor test duration, more than 0 and at most 3 seconds (spec A-10).
    TestSecs,
    |value| value > 0.0 && value <= 3.0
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
    Takeoff {
        alt_m: AltM,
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
    },
    LandHere {
        lat: Lat,
        lon: Lon,
    },
    ChangeAltitude {
        alt_m: AltM,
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

/// A fence pulled a move's target in. The command sent carries `applied`.
#[derive(Debug, Clone, PartialEq)]
pub struct Clamp {
    pub requested: Position,
    pub applied: Position,
    pub fence: FenceName,
}
