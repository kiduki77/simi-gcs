//! Firmware-neutral MAVLink vocabulary on the `mavlink` crate's ardupilotmega dialect: which
//! firmware a vehicle runs, its mode table, the commands the GCS sends, parameter wire values,
//! mission and fence items, and MAVLink 2 signing. No I/O.

pub mod encode;
pub mod fence_codec;
pub mod keyring;
pub mod mission_codec;
pub mod modes;
pub mod param;
pub mod profile;
pub mod rally_codec;

/// Re-exported so every crate that parses frames uses the same dialect and version.
pub use mavlink;

pub use encode::{
    CalibrationSensor, CommandAltitude, CommandInt, CommandLong, GlobalPoint, HomeUnknown,
    MavCommand, MotorTest, Target, Unsupported, Wire, Yaw,
};
pub use fence_codec::{FenceKind, FencePolygon, Vertex};
pub use keyring::{SigningKey, SigningStream, SigningTimestamps, VersionedKey};
pub use mission_codec::{CodecError, MissionCodec, MissionKind, WireItem};
pub use modes::{FlightMode, Mode, ModeCategory, ModeTable, SettableMode, mode_table};
pub use param::{IntType, ParamConvention, ParamEncodeError, ParamType, ParamValue};
pub use profile::{
    Firmware, FirmwareBuild, FirmwareVersion, PX4_VERIFIED_RELEASES, Profile, px4_release_verified,
};
pub use rally_codec::RallyItem;

/// The GCS identity on every link. Gimbal manager commands carry these values as parameters, and
/// PX4 takes component 0 as primary control.
pub const GCS_SYSTEM_ID: u8 = 255;
pub const GCS_COMPONENT_ID: u8 = 0;
