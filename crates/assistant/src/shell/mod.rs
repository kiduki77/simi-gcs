//! The Claude Code and Codex adapters. Both CLIs run in the operator's desktop shell, which this
//! server reaches over the shell's bridge pipe; the server picks only typed slot values.

use std::io;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;

use simi_secrets::Secret;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::provider::{
    BoxFuture, Provider, ProviderAnswer, ProviderFailure, ProviderRequest, ProviderStatus,
};

/// The JSON Schema of [`RawAnswer`](crate::RawAnswer), the answer every CLI is held to.
pub const ANSWER_SCHEMA: &str = concat!(
    r#"{"type":"object","additionalProperties":false,"#,
    r#""required":["reply","facts","guesses","next_checks"],"properties":{"#,
    r#""reply":{"type":["string","null"]},"#,
    r#""facts":{"type":"array","items":{"type":"object","additionalProperties":false,"#,
    r#""required":["source_id","path"],"properties":{"source_id":{"type":"string"},"#,
    r#""path":{"type":"string"}}}},"#,
    r#""guesses":{"type":"array","items":{"type":"object","additionalProperties":false,"#,
    r#""required":["text","facts"],"properties":{"text":{"type":"string"},"#,
    r#""facts":{"type":"array","items":{"type":"object","additionalProperties":false,"#,
    r#""required":["source_id","path"],"properties":{"source_id":{"type":"string"},"#,
    r#""path":{"type":"string"}}}}}}},"#,
    r#""next_checks":{"type":"array","items":{"type":"string"}}}}"#,
);

/// The shell's executable, beside this server's.
pub const SHELL_EXE: &str = "simi-gcs-shell.exe";

/// Where this server serves HTTP, so a CLI can reach [`MCP_PATH`](crate::MCP_PATH).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpTarget {
    pub listen: IpAddr,
    pub http_port: u16,
}

/// A connection to the shell's pipe.
pub trait BridgeIo: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin> BridgeIo for T {}

pub struct Dialed {
    pub stream: Box<dyn BridgeIo>,
    /// The executable of the process serving the pipe, when it could be read.
    pub server_exe: Option<PathBuf>,
}

/// How the bridge reaches the shell. Production dials the named pipe; tests dial a fake shell.
pub trait Dial: Send + Sync + 'static {
    fn dial(&self) -> BoxFuture<'_, io::Result<Dialed>>;
}

/// One connection to the shell, shared by both adapters.
pub struct ShellBridge {}

impl ShellBridge {
    /// `shell_exe` is the only executable whose pipe the bridge talks to.
    pub fn new(_dial: Arc<dyn Dial>, _shell_exe: PathBuf, _mcp: McpTarget) -> Arc<ShellBridge> {
        todo!()
    }
}

pub struct ClaudeCode {}

impl ClaudeCode {
    pub fn new(_bridge: Arc<ShellBridge>) -> ClaudeCode {
        todo!()
    }
}

impl Provider for ClaudeCode {
    fn status<'a>(&'a self, _key: Option<&'a Secret>) -> BoxFuture<'a, ProviderStatus> {
        todo!()
    }

    fn answer<'a>(
        &'a self,
        _request: ProviderRequest,
        _key: Option<Secret>,
    ) -> BoxFuture<'a, Result<ProviderAnswer, ProviderFailure>> {
        todo!()
    }
}

pub struct Codex {}

impl Codex {
    pub fn new(_bridge: Arc<ShellBridge>) -> Codex {
        todo!()
    }
}

impl Provider for Codex {
    fn status<'a>(&'a self, _key: Option<&'a Secret>) -> BoxFuture<'a, ProviderStatus> {
        todo!()
    }

    fn answer<'a>(
        &'a self,
        _request: ProviderRequest,
        _key: Option<Secret>,
    ) -> BoxFuture<'a, Result<ProviderAnswer, ProviderFailure>> {
        todo!()
    }
}
