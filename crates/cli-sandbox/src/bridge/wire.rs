//! Frames: a u32 LE length, then that many bytes of UTF-8 JSON.

use std::fmt;
use std::io;

use serde_json::Value;
use tokio::io::AsyncRead;

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// The most text one `out`, `err` or `stdin` frame carries. Escaped, it still fits a frame.
pub const CHUNK_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cli {
    Claude,
    Codex,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpRequest {
    pub url: String,
    pub credential: String,
    pub tool_names: Vec<String>,
}

/// Every operation the shell runs. Nothing outside it parses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeRequest {
    Status {
        cli: Cli,
    },
    Login {
        cli: Cli,
    },
    Logout {
        cli: Cli,
    },
    ClaudeStream {
        model: String,
        system: String,
        schema: String,
        mcp: Option<McpRequest>,
    },
    CodexExec {
        model: String,
        mcp: Option<McpRequest>,
    },
    CodexProbe {
        model: String,
        mcp: Option<McpRequest>,
    },
}

/// What the server sends. An `open` request is parsed on its own, so an unknown operation refuses
/// only its stream.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientFrame {
    Hello { v: u32 },
    Open { s: u32, request: Value },
    Stdin { s: u32, data: String },
    StdinClose { s: u32 },
    Kill { s: u32 },
}

/// What the shell sends.
#[derive(Debug, Clone, PartialEq)]
pub enum ServerFrame {
    Hello {
        v: u32,
        shell: String,
        user: String,
    },
    Started {
        s: u32,
        cli_version: Option<String>,
        catalog_sha: Option<String>,
    },
    Result {
        s: u32,
        data: Value,
    },
    Refused {
        s: u32,
        reason: String,
    },
    Out {
        s: u32,
        data: String,
        eol: bool,
    },
    Err {
        s: u32,
        data: String,
    },
    Exit {
        s: u32,
        code: Option<i32>,
        killed: bool,
    },
}

#[derive(Debug)]
pub enum WireError {
    Io(io::Error),
    TooLarge(usize),
    Malformed(String),
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WireError::Io(error) => write!(f, "io: {error}"),
            WireError::TooLarge(length) => write!(f, "frame of {length} bytes"),
            WireError::Malformed(reason) => write!(f, "malformed: {reason}"),
        }
    }
}

impl std::error::Error for WireError {}

pub fn parse_request(_request: Value) -> Option<BridgeRequest> {
    todo!()
}

pub fn decode_client_frame(_body: &[u8]) -> Result<ClientFrame, WireError> {
    todo!()
}

pub fn decode_server_frame(_body: &[u8]) -> Result<ServerFrame, WireError> {
    todo!()
}

/// The frame with its length prefix.
pub fn encode_client_frame(_frame: &ClientFrame) -> io::Result<Vec<u8>> {
    todo!()
}

/// The frame with its length prefix.
pub fn encode_server_frame(_frame: &ServerFrame) -> io::Result<Vec<u8>> {
    todo!()
}

/// The body of the next frame, or `None` when the stream ends at a frame boundary.
pub async fn read_frame<R: AsyncRead + Unpin>(
    _reader: &mut R,
) -> Result<Option<Vec<u8>>, WireError> {
    todo!()
}
