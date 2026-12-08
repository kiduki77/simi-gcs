//! Spec A-23. ArduPilot refuses to arm while the companion computer downloads its flight logs
//! ("PreArm: Downloading logs"), so an arm first asks the companion to pause the download and
//! waits up to [`LOG_YIELD_WAIT`]. The arm goes out whatever the answer. A command that reaches
//! the same vehicle meanwhile cancels the arm, and the arm is validated again on the state after
//! the wait. PX4 arms while logs download and is never asked.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use ops_api::link::BoxFuture;
use ops_api::{Firmware, Profile, Sysid, VehicleSnapshot};

use crate::command::types::Command;

pub const LOG_YIELD_WAIT: Duration = Duration::from_secs(2);

/// The companion computer's flight log download, as the arm sees it. The fleet agent supplies it.
pub trait LogYield: Send + Sync {
    /// Asks the companion of `sysid` to pause its flight log download. True once it paused.
    fn pause_log_download(&self, sysid: Sysid) -> BoxFuture<'_, bool>;
}

/// Whether this command waits for the log download to pause.
pub(crate) fn applies(vehicle: &VehicleSnapshot, command: &Command) -> bool {
    matches!(command, Command::Arm)
        && matches!(
            vehicle.profile,
            Profile::Resolved {
                firmware: Firmware::ArduPilot,
                ..
            }
        )
}

/// True when the companion paused within [`LOG_YIELD_WAIT`]. A failure or a timeout is false.
pub(crate) async fn pause(hook: &dyn LogYield, sysid: Sysid) -> bool {
    tokio::time::timeout(LOG_YIELD_WAIT, hook.pause_log_download(sysid))
        .await
        .unwrap_or(false)
}

/// The newest command per vehicle. An arm that waited is still the newest only if nothing came
/// after it.
#[derive(Debug, Default)]
pub(crate) struct Latest(Mutex<HashMap<Sysid, u64>>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ticket {
    sysid: Sysid,
    number: u64,
}

impl Latest {
    pub fn take(&self, sysid: Sysid) -> Ticket {
        let mut latest = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let number = latest.entry(sysid).or_default();
        *number += 1;
        Ticket {
            sysid,
            number: *number,
        }
    }

    pub fn is_newest(&self, ticket: Ticket) -> bool {
        let latest = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        latest.get(&ticket.sysid) == Some(&ticket.number)
    }
}
