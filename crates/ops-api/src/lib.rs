//! What the realtime core (`ops-link`, `ops-vehicle`) shows the rest of Simi GCS: vehicle
//! snapshots, link control, and `ArmedGuard`, the one place that decides whether a maintenance or
//! write operation may touch a vehicle (spec appendix B).

pub mod altitude;
pub mod command;
pub mod fence;
pub mod guard;
pub mod lineage;
pub mod link;
pub mod mission;
pub mod pending;
pub mod permit;
pub mod readiness;
pub mod safety;
pub mod sortie;
pub mod time;
pub mod vehicle;

pub use altitude::{AglLimit, AltitudeLimit, LimitUnreadable};
pub use command::{
    Availabilities, Availability, FenceName, FieldGroup, ParamFault, RejectReason, Verb,
};
pub use fence::{Breach, ClearReason, FenceBlock, FenceKind, PositionBasis};
pub use guard::{
    AI_PROFILE_LIVE_PREFIXES, ArmedGuard, BlockReason, Blocker, CONFIG_LIVE_PREFIXES, ConfigPath,
    Confirmation, GROUND_RETRIEVAL_TRUST, GuardDecision, GuardPolicy, GuardScope, GuardSite,
    SysidSet,
};
pub use link::{
    AnchorFeed, Baud, BeaconRejection, BoardId, ClockAnchor, EarlierCopies, GcsHost,
    GcsHostRefusal, Host, LinkAdmin, LinkAdminError, LinkControl, LinkEndpoint, LinkId, LinkOrigin,
    LinkPhase, LinkRole, LinkSigningStatus, LinkSpec, LinkState, LinkStatus, LinkUnavailable,
    MavlinkFrame, ParamError, ParamName, ParamReading, Priority, QueuedBy, RadioStatus,
    RouteSummary, SendError, SerialDevice, SigningCounts, SigningFloors, SigningKey,
    SigningObservation, SigningObservations, SigningSave, SigningStream, SigningTable,
    SigningTimestampStore, SigningTimestamps, SigningTimestampsUnreadable, TargetComponent,
    VehicleKeys, VehicleResult, VehicleSigning, VersionedKey,
};
pub use mission::{Downloaded, MissionError, MissionTransfer, Onboard};
pub use pending::{
    LandHereWait, PadBlocker, PadHold, PadOrderId, PadOrderWait, PadPhase, Pending, WaitReason,
};
pub use permit::{Permit, PermitError};
pub use safety::{OnboardItem, SafetyVerify, UnverifiedCause, UnverifiedKind, VerifyReuse};
pub use time::{Clock, Fresh, Freshness, STALE_AFTER, Stamp, SystemClock};
pub use vehicle::{
    Airborne, Altitude, Armed, ArmedBasis, Battery, ComponentAddress, FixType, FleetSnapshot,
    GimbalPointing, GpsFix, Hdop, Heading, Home, IdentityState, ItemNumber, LinkEpoch,
    MissionCurrent, MissionProgress, MissionState, Position, ProgressBasis, ProgressUnknown,
    SensorHealth, SensorState, Source, SourceSwitch, SwitchReason, Sysid, TargetIntel,
    TelemetrySource, UploadId, VehicleOrigin, VehicleSnapshot, VehicleStates, VehicleStatus,
    Velocity,
};

pub use simi_mavlink::{Firmware, MavCommand, Mode, ParamEncodeError, ParamType, Profile};
