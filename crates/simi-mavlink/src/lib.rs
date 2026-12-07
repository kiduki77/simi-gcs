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
