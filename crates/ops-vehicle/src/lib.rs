//! Vehicle actors: every vehicle's telemetry merged from all its sources into one snapshot that
//! says how fresh each value is (spec OPS-03).

// Each crate test that shares the integration tests' support module includes it by path.
#![cfg_attr(test, allow(clippy::duplicate_mod))]

// Lets the crate's own tests share the integration tests' support module, which names the crate.
#[cfg(test)]
extern crate self as ops_vehicle;

mod actor;
pub mod alerts;
pub mod command;
pub mod decode;
pub mod fence;
mod fleet;
pub mod fresh;
mod heard;
pub mod http;
pub mod mission_progress;
pub mod readiness;
pub mod sequencer;
pub mod status;

pub use actor::{Delivery, VehicleEvent, VehicleEventKind, VehicleEvents};
pub use alerts::{Alert, AlertId, AlertKind, AlertPort, Alerts, Condition, Severity};
pub use command::arm_yield::{LOG_YIELD_WAIT, LogYield};
pub use command::availability::availability;
pub use command::issue::{
    AckGap, AfterItem, CONFIRM_WINDOW, CommandOutcome, CommandSource, Commander, Confirmation,
    Internal, IssueError, Issued, MissionItemFault, StartStage,
};
pub use command::types::{
    AltM, Clamp, Command, GimbalPitch, GimbalYaw, HeadingDeg, ItemNo, Lat, Lon, ModeName, MotorNo,
    Mps, OutOfRange, TestSecs, ThrottlePct, TurnDeg, YawTarget,
};
pub use command::validate::{Ceiling, FenceCheck, MoveCheck, MoveRefusal, Validated, validate};
pub use decode::{DecodedTelemetry, SourceTag, Tagged, companion_mode, decode};
pub use fence::{FenceRefusal, FenceRegistry, Fences};
pub use fleet::{
    CompanionQueueFull, Fleet, LinkView, LinkViews, SimRun, SimRuns, telemetry_counts,
};
pub use mission_progress::{HeldMission, HeldMissions, progress};
pub use readiness::{
    Check, Outcome, Readiness, ReadinessCheckPort, ReadinessJudge, ReadinessStatus, Thresholds,
    UnknownCause,
};
pub use sequencer::pad_order::Layer;
pub use sequencer::resume::{ResumeFault, ResumeStage, ResumeStopped};
pub use status::derive_status;

/// Every error type of this crate with its `parity/error_semantics/table.tsv` claims.
pub fn error_situations() -> Vec<simi_http::ErrorSituations> {
    vec![
        simi_http::situations_of::<crate::alerts::UnknownAlert>(),
        simi_http::situations_of::<crate::command::http::CommandError>(),
        simi_http::situations_of::<crate::fence::http::FenceError>(),
        simi_http::situations_of::<crate::fence::onboard::OnboardError>(),
        simi_http::situations_of::<crate::http::UnknownVehicle>(),
        simi_http::situations_of::<crate::sequencer::http::PadOrderError>(),
    ]
}
