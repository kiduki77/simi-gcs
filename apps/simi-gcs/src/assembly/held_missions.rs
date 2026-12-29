//! The held-mission book (G4-16): what this GCS's upload records say each vehicle holds now, kept
//! on the fleet so the vehicle actors can number mission progress by the upload record.
//!
//! One resolver task reads `mission_uploads` with `ops_mission::upload::mission_at_arm` at
//! `i64::MAX`: every sysid once at start, then each sysid the upload port marks after a committed
//! row change.

use std::collections::BTreeSet;
use std::mem;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ops_api::{Firmware, Sysid, UploadId};
use ops_mission::safety::FirmwareName;
use ops_mission::upload::{HeldUpload, MissionAtArm, mission_at_arm};
use ops_vehicle::{Fleet, HeldMission};
use simi_store::Store;
use tokio::sync::{Notify, watch};

/// Cheap to clone; clones mark the same resolver.
#[derive(Clone)]
pub(crate) struct MissionBook {
    shared: Arc<Shared>,
}

struct Shared {
    marks: Mutex<Marks>,
    wake: Notify,
    /// The last mark generation the resolver has read and set on the fleet, `None` until the
    /// start scan is done.
    resolved: watch::Sender<Option<u64>>,
}

#[derive(Default)]
struct Marks {
    /// At most one entry per sysid, so at most 255.
    sysids: BTreeSet<Sysid>,
    /// Counts every mark ever made.
    generation: u64,
}

impl MissionBook {
    /// Starts the resolver on the current runtime. It scans every sysid, then resolves marks.
    pub(crate) fn spawn(store: Store, fleet: Fleet) -> MissionBook {
        let shared = Arc::new(Shared {
            marks: Mutex::new(Marks::default()),
            wake: Notify::new(),
            resolved: watch::Sender::new(None),
        });
        tokio::spawn(resolve(store, fleet, Arc::clone(&shared)));
        MissionBook { shared }
    }

    /// A row of `sysid` changed and is committed; the book reads it again.
    pub(crate) fn mark(&self, sysid: Sysid) {
        let mut marks = lock(&self.shared.marks);
        marks.sysids.insert(sysid);
        marks.generation += 1;
        drop(marks);
        self.shared.wake.notify_one();
    }

    /// Resolves once the start scan and every mark made before the call are read and set on the
    /// fleet.
    #[cfg(test)]
    pub(crate) async fn settled(&self) {
        let target = lock(&self.shared.marks).generation;
        let _ = self
            .shared
            .resolved
            .subscribe()
            .wait_for(|resolved| resolved.is_some_and(|resolved| resolved >= target))
            .await;
    }
}

async fn resolve(store: Store, fleet: Fleet, shared: Arc<Shared>) {
    for sysid in (1..=u8::MAX).filter_map(Sysid::new) {
        fleet.hold_mission(sysid, held(&store, sysid).await);
    }
    loop {
        let (sysids, generation) = {
            let mut marks = lock(&shared.marks);
            (mem::take(&mut marks.sysids), marks.generation)
        };
        let idle = sysids.is_empty();
        for sysid in sysids {
            fleet.hold_mission(sysid, held(&store, sysid).await);
        }
        shared.resolved.send_replace(Some(generation));
        if idle {
            shared.wake.notified().await;
        }
    }
}

/// What the records say `sysid` holds now. A read that fails says nothing, so it is unknown.
async fn held(store: &Store, sysid: Sysid) -> HeldMission {
    match mission_at_arm(store, sysid, i64::MAX).await {
        Ok(MissionAtArm::Uploaded(upload)) => uploaded(&upload),
        Ok(MissionAtArm::NoUpload) => HeldMission::NoUpload,
        Ok(MissionAtArm::Unknown) => HeldMission::Unknown,
        Err(error) => {
            tracing::warn!(%error, sysid = sysid.get(), "mission upload record unreadable");
            HeldMission::Unknown
        }
    }
}

/// The record's logical item count: ArduPilot's wire starts with home, PX4's does not.
fn uploaded(upload: &HeldUpload) -> HeldMission {
    let (firmware, items) = match upload.firmware {
        FirmwareName::ArduPilot => (Firmware::ArduPilot, upload.wire.len().checked_sub(1)),
        FirmwareName::Px4 => (Firmware::Px4, Some(upload.wire.len())),
    };
    match items.and_then(|items| u16::try_from(items).ok()) {
        Some(items) => HeldMission::Upload {
            id: UploadId(upload.id),
            firmware,
            items,
        },
        None => HeldMission::Unknown,
    }
}

fn lock(marks: &Mutex<Marks>) -> MutexGuard<'_, Marks> {
    marks.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
#[path = "held_missions_tests.rs"]
mod tests;
