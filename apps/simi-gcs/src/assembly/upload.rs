//! The mission upload's vehicle port over the fleet and the link (G4-09).

use ops_api::{IdentityState, MavlinkFrame, Sysid};
use ops_mission::plan::PlanPoint;

/// The home `frame` gives for `sysid`: a HOME_POSITION from its autopilot, on a link whose
/// telemetry counts under `identity` (spec A-15). Its position and reported altitude above sea
/// level, in metres.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the upload port reads homes through it")
)]
pub(crate) fn home_reading(
    frame: &MavlinkFrame,
    sysid: Sysid,
    identity: &IdentityState,
) -> Option<(PlanPoint, f64)> {
    let _ = (frame, sysid, identity);
    todo!("G4-09")
}

#[cfg(test)]
#[path = "upload_tests.rs"]
mod tests;
