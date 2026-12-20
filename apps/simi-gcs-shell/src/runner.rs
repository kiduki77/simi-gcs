//! One process op of the bridge: its run dir, its CLI under a kill-on-close Job, and the pump
//! between the CLI's standard streams and the op's stream frames.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use cli_sandbox::bridge::{Allowed, BridgeRequest, ServerFrame};
use tokio::sync::mpsc;

use crate::locator::LocateEnv;

/// Every op's run dir under the run root starts with this.
pub const RUN_DIR_PREFIX: &str = "run-";

/// Called with the executable before every process the shell starts.
pub type SpawnHook = Arc<dyn Fn(&Path) + Send + Sync>;

/// What every op of the shell runs with.
pub struct RunContext {
    pub allowed: Allowed,
    /// Where run dirs are made: `%LOCALAPPDATA%\Simi GCS\assistant-runs`.
    pub run_root: PathBuf,
    pub locate: Arc<dyn LocateEnv>,
    pub on_spawn: Option<SpawnHook>,
}

/// What the connection asks of a running op.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Control {
    Stdin(String),
    CloseStdin,
    Kill,
}

/// One stream's way to its connection. A closed `frames` or `control` channel means the
/// connection is gone.
pub struct StreamIo {
    pub s: u32,
    pub frames: mpsc::Sender<ServerFrame>,
    pub control: mpsc::UnboundedReceiver<Control>,
}

/// Runs a `claude_stream`, `codex_exec` or `codex_probe` op to its end, then deletes its run dir.
pub async fn run_process_op(_request: BridgeRequest, _context: &RunContext, _io: StreamIo) {
    todo!()
}

/// Deletes every run dir an earlier shell left under `root`.
pub fn sweep_run_dirs(_root: &Path) {
    todo!()
}
