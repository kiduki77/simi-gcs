//! The held-mission book (G4-16): what this GCS's upload records say each vehicle holds now, kept
//! on the fleet so the vehicle actors can number mission progress by the upload record.
//!
//! One resolver task reads `mission_uploads` with `ops_mission::upload::mission_at_arm` at
//! `i64::MAX`: every sysid once at start, then each sysid the upload port marks after a committed
//! row change.

// Scaffolding for the frozen acceptance tests; the implementer wires it into `upload::api`.
#![cfg_attr(not(test), allow(dead_code))]

use ops_api::Sysid;
use ops_vehicle::Fleet;
use simi_store::Store;

/// Cheap to clone; clones mark the same resolver.
#[derive(Clone)]
pub(crate) struct MissionBook {}

impl MissionBook {
    /// Starts the resolver on the current runtime. It scans every sysid, then resolves marks.
    pub(crate) fn spawn(store: Store, fleet: Fleet) -> MissionBook {
        let _ = (store, fleet);
        todo!("G4-16")
    }

    /// A row of `sysid` changed and is committed; the book reads it again.
    pub(crate) fn mark(&self, sysid: Sysid) {
        let _ = sysid;
        todo!("G4-16")
    }

    /// Resolves once the start scan and every mark made before the call are read and set on the
    /// fleet.
    #[cfg(test)]
    pub(crate) async fn settled(&self) {
        todo!("G4-16")
    }
}

#[cfg(test)]
#[path = "held_missions_tests.rs"]
mod tests;
