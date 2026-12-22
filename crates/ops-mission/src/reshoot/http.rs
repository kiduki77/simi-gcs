//! `POST /reshoot-requests`, `GET /reshoot-requests/{id}/plan`,
//! `POST /reshoot-requests/{id}/approve` and `POST /reshoot-requests/{id}/reject` under
//! `/api/ops/v1`, all for a logged-in operator.

use simi_http::Routes;

use super::{ReshootDecisions, ReshootIntake};

pub fn routes(_intake: ReshootIntake, _decisions: ReshootDecisions) -> Routes {
    todo!("G4-34: reshoot routes")
}
