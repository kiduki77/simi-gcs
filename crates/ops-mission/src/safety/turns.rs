//! One fair turn per vehicle. Previews, pushes, start checks and readiness reads of one vehicle
//! take it in the order they asked, so two of them never read the same name at once. A waiter or
//! holder dropped at any point gives its place up at once.

use std::time::Duration;

use ops_api::Sysid;
use serde::Serialize;
use utoipa::ToSchema;

/// How long a preview or push waits for the turn: longer than one readiness read (3 s at most).
pub const TURN_WAIT: Duration = Duration::from_secs(4);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Holder {
    Preview,
    Push,
    Verify,
    Readiness,
}

/// Cheap to clone; clones share the turns.
#[derive(Clone)]
pub struct VehicleTurns {}

/// The vehicle's turn, held until dropped.
pub struct Turn {}

/// The turn was not free within the wait. `holder` is who held it then, when known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Busy {
    pub holder: Option<Holder>,
}

impl Default for VehicleTurns {
    fn default() -> Self {
        Self::new()
    }
}

impl VehicleTurns {
    pub fn new() -> Self {
        Self {}
    }

    /// Waits up to `within`. On timeout, leaves the queue and says who holds the turn.
    pub async fn take(
        &self,
        _sysid: Sysid,
        _holder: Holder,
        _within: Duration,
    ) -> Result<Turn, Busy> {
        todo!()
    }

    /// For readiness reads: waits as long as it takes.
    pub async fn take_for_read(&self, _sysid: Sysid) -> Turn {
        todo!()
    }
}
