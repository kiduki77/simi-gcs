//! The argv, env and files of every CLI the shell runs. The server picks only slot values; each is
//! checked here, and a [`Plan`] comes only from [`plan`].

use std::path::Path;

use super::wire::{BridgeRequest, Cli};

/// The server's MCP route, the one a bridged CLI may reach.
pub const MCP_PATH: &str = "/api/assistant/v1/mcp";
/// The variable that hands Codex the MCP bearer.
pub const MCP_TOKEN_ENV: &str = "GCS_ASSISTANT_MCP_TOKEN";

/// What the shell accepts beyond the fixed argv.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Allowed {
    pub gcs_port: u16,
}

/// A file written into the op's run dir before the CLI starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFile {
    pub name: &'static str,
    pub content: String,
}

/// One process op, ready to start under `run_dir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {}

impl Plan {
    pub fn cli(&self) -> Cli {
        todo!()
    }

    /// The argv after the executable.
    pub fn args(&self) -> &[String] {
        todo!()
    }

    /// Variables set for the CLI on top of the kept ones.
    pub fn env(&self) -> &[(String, String)] {
        todo!()
    }

    pub fn files(&self) -> &[RunFile] {
        todo!()
    }

    /// Codex runs with a catalog pinned to this one model.
    pub fn pin_catalog_for(&self) -> Option<&str> {
        todo!()
    }
}

/// Refused with the wire reason, such as `invalid_argument:model`.
pub fn plan(_request: &BridgeRequest, _allowed: &Allowed, _run_dir: &Path) -> Result<Plan, String> {
    todo!()
}

/// Commands whose argv takes no slot at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixedCommand {
    Version,
    CodexDebugModels,
    Status(Cli),
    Login(Cli),
    Logout(Cli),
}

/// The argv after the executable.
pub fn fixed_args(_command: FixedCommand) -> &'static [&'static str] {
    todo!()
}
