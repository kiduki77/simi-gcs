//! The in-flight analyser (G4-35) as the GCS wires it. Frames come from the link manager's raw
//! feed, decoded here under each sysid's identity state, and the requests go to G4-34 intake
//! through the field analyser's sink. Nothing here reaches a vehicle.

use ops_api::{IdentityState, MavlinkFrame};
use ops_records::in_flight::LiveFrame;

/// What the analyser reads of `frame`, under the identity state of its sysid when it arrived.
/// `None` for a message the analyser does not read.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "G4-35 frozen tests; the implementation wires it")
)]
pub(crate) fn live_frame(frame: &MavlinkFrame, identity: &IdentityState) -> Option<LiveFrame> {
    let _ = (frame, identity);
    todo!("G4-35: decode a frame for the in-flight analyser")
}

#[cfg(test)]
#[path = "in_flight_tests.rs"]
mod tests;
