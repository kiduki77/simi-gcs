//! One fair turn per vehicle. Previews, pushes, start checks and readiness reads of one vehicle
//! take it in the order they asked, so two of them never read the same name at once. A waiter or
//! holder dropped at any point gives its place up at once.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ops_api::Sysid;
use tokio::sync::OwnedMutexGuard;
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
pub struct VehicleTurns {
    slots: Arc<Mutex<HashMap<Sysid, Arc<Slot>>>>,
}

/// One vehicle's queue. The tokio mutex hands the lock out in the order it was asked for, and a
/// waiter dropped before its turn leaves the queue.
struct Slot {
    lock: Arc<tokio::sync::Mutex<()>>,
    holder: Mutex<Option<Holder>>,
}

/// The vehicle's turn, held until dropped.
pub struct Turn {
    slot: Arc<Slot>,
    _guard: OwnedMutexGuard<()>,
}

impl Drop for Turn {
    fn drop(&mut self) {
        // Runs before the guard field is dropped, so the mark is gone before the next holder runs.
        *lock(&self.slot.holder) = None;
    }
}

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
        Self {
            slots: Arc::default(),
        }
    }

    /// Waits up to `within`. On timeout, leaves the queue and says who holds the turn.
    pub async fn take(&self, sysid: Sysid, holder: Holder, within: Duration) -> Result<Turn, Busy> {
        let slot = self.slot(sysid);
        match tokio::time::timeout(within, Arc::clone(&slot.lock).lock_owned()).await {
            Ok(guard) => Ok(Turn::new(slot, guard, holder)),
            Err(_) => Err(Busy {
                holder: *lock(&slot.holder),
            }),
        }
    }

    /// For readiness reads: waits as long as it takes.
    pub async fn take_for_read(&self, sysid: Sysid) -> Turn {
        let slot = self.slot(sysid);
        let guard = Arc::clone(&slot.lock).lock_owned().await;
        Turn::new(slot, guard, Holder::Readiness)
    }

    /// Sysids are at most 255, so slots are never removed.
    fn slot(&self, sysid: Sysid) -> Arc<Slot> {
        let mut slots = lock(&self.slots);
        Arc::clone(slots.entry(sysid).or_insert_with(|| {
            Arc::new(Slot {
                lock: Arc::default(),
                holder: Mutex::new(None),
            })
        }))
    }
}

impl Turn {
    fn new(slot: Arc<Slot>, guard: OwnedMutexGuard<()>, holder: Holder) -> Turn {
        *lock(&slot.holder) = Some(holder);
        Turn {
            slot,
            _guard: guard,
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
