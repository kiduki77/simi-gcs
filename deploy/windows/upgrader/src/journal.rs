//! `var/upgrade/journal.json`: where an unfinished upgrade stands, written atomically before
//! each phase.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Prepared,
    Stopping,
    Stopped,
    Copied,
    Installing,
    Verifying,
    RollingBack,
}
