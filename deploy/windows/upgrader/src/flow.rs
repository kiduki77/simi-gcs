//! The upgrade: guard, prove, stop, copy, install, verify, and the rollback that converges from
//! any step.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::host::Host;
use crate::journal::Phase;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// `simi-upgrader upgrade --release <dir> [--previous <dir>]`.
    Upgrade {
        release: PathBuf,
        previous: Option<PathBuf>,
    },
    /// `simi-upgrader resume`: finishes the journal's upgrade.
    Resume,
}

/// A point where the flow calls its hook. `n` counts the hook calls within `phase` from 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Step {
    pub phase: Phase,
    pub n: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeKind {
    Upgraded,
    /// Nothing was changed.
    Refused,
    /// Changed, then put back as found; the version did not change.
    Aborted,
    RolledBack,
    Stuck,
}

/// The end of one run, as `var/upgrade/last.json` records it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Outcome {
    pub outcome: OutcomeKind,
    pub code: String,
    /// An object.
    pub params: Value,
    pub reboot_required: bool,
    /// STOP requests sent during the whole upgrade, across resumes.
    pub stops_sent: u32,
}

impl Outcome {
    /// 0 upgraded, 3 refused or aborted, 4 rolled back, 5 stuck.
    pub fn exit_code(&self) -> u8 {
        todo!("G8-06: exit codes")
    }
}

/// Runs `command` against the GCS installed at `root`. `hook` is called at each [`Step`].
pub fn run(
    _host: &mut dyn Host,
    _root: &Path,
    _command: &Command,
    _hook: &mut dyn FnMut(Step),
) -> Outcome {
    todo!("G8-06: the upgrade flow")
}
