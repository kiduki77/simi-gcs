//! The field analyser (G6-20) as the GCS wires it: its reshoot requests go to G4-34 intake as
//! `Arrival::Field`, which only takes them in.

use ops_mission::reshoot::ReshootIntake;
use ops_records::field_analysis::{ReshootRequest, ReshootSink, SinkAnswer};
use simi_http::BoxFuture;

/// [`ReshootIntake`] behind the analyser's port. It holds no decision handle.
#[cfg_attr(not(test), expect(dead_code, reason = "G6-20 wires the analyser"))]
pub(crate) struct FieldReshootSink {
    intake: ReshootIntake,
}

#[cfg_attr(not(test), expect(dead_code, reason = "G6-20 wires the analyser"))]
impl FieldReshootSink {
    pub(crate) fn new(intake: ReshootIntake) -> Self {
        FieldReshootSink { intake }
    }
}

impl ReshootSink for FieldReshootSink {
    fn submit(&self, request: ReshootRequest) -> BoxFuture<'_, SinkAnswer> {
        let _ = (&self.intake, request);
        todo!("G6-20: submit a field request")
    }
}

#[cfg(test)]
#[path = "field_analysis_tests.rs"]
mod tests;
