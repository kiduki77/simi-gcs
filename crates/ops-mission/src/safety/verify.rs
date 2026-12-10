//! The last verified push of each vehicle, and the check every GCS mission entry runs against it
//! (spec C-8): the recorded names read again, by name, and compared within what each records.

use std::time::Duration;

use ops_api::{Sysid, UnverifiedCause};
use simi_store::Store;

use super::{SafetyReader, VehicleTurns};

/// The whole check, turn and reads included.
pub const VERIFY_DEADLINE: Duration = Duration::from_secs(13);
/// How long a pad order's resume may reuse a pass.
pub const PASS_REUSE: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reuse {
    Fresh,
    /// Only a pad order's resume of an armed vehicle.
    RecentPass,
}

/// Recent passes of `RecentPass` checks, by sysid, with the epoch and record they passed in.
/// Cheap to clone; clones share it.
#[derive(Clone, Default)]
pub struct PassCache {}

impl PassCache {
    pub fn new() -> Self {
        Self {}
    }

    pub fn forget(&self, _sysid: Sysid) {
        todo!()
    }
}

pub async fn verify_safety(
    _reader: &dyn SafetyReader,
    _turns: &VehicleTurns,
    _store: &Store,
    _cache: &PassCache,
    _sysid: Sysid,
    _reuse: Reuse,
) -> Result<(), UnverifiedCause> {
    todo!()
}
