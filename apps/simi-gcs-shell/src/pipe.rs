//! The bridge pipe. Only the GCS service account and the shell's own account read and write it; no
//! other account and no remote machine does.

use crate::runner::RunContext;

pub const PIPE_NAME: &str = r"\\.\pipe\simi-gcs-assistant-bridge";
/// The GCS Windows service.
pub const SERVICE_NAME: &str = "SimiGCS";

/// The service SID of `name` (`S-1-5-80-...`), computed from the name alone.
pub fn service_sid(_name: &str) -> String {
    todo!()
}

/// The pipe's DACL in release builds, for the service whose SID is given.
pub fn pipe_sddl(_service_sid: &str) -> String {
    todo!()
}

/// The pipe's DACL in debug builds: only the shell's own account reads and writes it.
pub fn debug_sddl() -> String {
    todo!()
}

/// What every connection of the pipe is served with.
pub struct BridgeContext {
    pub shell_version: String,
    /// The operator's account name, sent in `hello`.
    pub user: String,
    pub run: RunContext,
}

#[cfg(windows)]
pub use windows::{Listener, create_listener, serve};

#[cfg(windows)]
mod windows {
    use std::io;
    use std::sync::Arc;

    use super::BridgeContext;

    /// The pipe, made and listening.
    pub struct Listener {}

    /// Makes the pipe's first instance with `sddl`. Fails when any process already has the name.
    /// Call it inside a tokio runtime.
    pub fn create_listener(_name: &str, _sddl: &str) -> io::Result<Listener> {
        todo!()
    }

    /// Accepts connections for as long as the shell runs, each served in its own task.
    pub async fn serve(_listener: Listener, _context: Arc<BridgeContext>) {
        todo!()
    }
}
