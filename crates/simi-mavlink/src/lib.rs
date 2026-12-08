//! Firmware-neutral MAVLink vocabulary on the `mavlink` crate's ardupilotmega dialect: which
//! firmware a vehicle runs, its mode table, the commands the GCS sends, and parameter wire
//! values. No I/O.

pub mod encode;
pub mod modes;
pub mod param;
pub mod profile;

/// Re-exported so every crate that parses frames uses the same dialect and version.
pub use mavlink;

pub use encode::{
    CommandAltitude, CommandInt, CommandLong, GlobalPoint, HomeUnknown, MotorTest, Target,
    Unsupported, Yaw,
};
pub use modes::{FlightMode, Mode, ModeCategory, ModeTable, SettableMode, mode_table};
pub use param::{IntType, ParamConvention, ParamEncodeError, ParamType, ParamValue};
pub use profile::{Firmware, Profile, VehicleClass};

/// The GCS identity on every link. Gimbal manager commands carry these values as parameters, and
/// PX4 takes component 0 as primary control.
pub const GCS_SYSTEM_ID: u8 = 255;
pub const GCS_COMPONENT_ID: u8 = 0;
