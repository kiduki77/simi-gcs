//! Frames: a u32 LE length, then that many bytes of UTF-8 JSON.

use std::fmt;
use std::io;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};

/// The pipe the desktop shell serves the bridge on.
pub const PIPE_NAME: &str = r"\\.\pipe\simi-gcs-assistant-bridge";
pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// The most text one `out`, `err` or `stdin` frame carries. Escaped, it still fits a frame.
pub const CHUNK_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cli {
    Claude,
    Codex,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpRequest {
    pub url: String,
    pub credential: String,
    pub tool_names: Vec<String>,
}

/// Every operation the shell runs. Nothing outside it parses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case", deny_unknown_fields)]
pub enum ClientFrame {
    Hello { v: u32 },
    Open { s: u32, request: Value },
    Stdin { s: u32, data: String },
    StdinClose { s: u32 },
    Kill { s: u32 },
}

/// What the shell sends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case", deny_unknown_fields)]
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

pub fn parse_request(request: Value) -> Option<BridgeRequest> {
    serde_json::from_value(request).ok()
}

pub fn decode_client_frame(body: &[u8]) -> Result<ClientFrame, WireError> {
    serde_json::from_slice(body).map_err(|error| WireError::Malformed(error.to_string()))
}

pub fn decode_server_frame(body: &[u8]) -> Result<ServerFrame, WireError> {
    serde_json::from_slice(body).map_err(|error| WireError::Malformed(error.to_string()))
}

fn framed(body: &[u8]) -> io::Result<Vec<u8>> {
    let length = u32::try_from(body.len())
        .ok()
        .filter(|_| body.len() <= MAX_FRAME_BYTES)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "frame over the cap"))?;
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&length.to_le_bytes());
    out.extend_from_slice(body);
    Ok(out)
}

/// The frame with its length prefix.
pub fn encode_client_frame(frame: &ClientFrame) -> io::Result<Vec<u8>> {
    framed(&serde_json::to_vec(frame).map_err(io::Error::other)?)
}

/// The frame with its length prefix.
pub fn encode_server_frame(frame: &ServerFrame) -> io::Result<Vec<u8>> {
    framed(&serde_json::to_vec(frame).map_err(io::Error::other)?)
}

/// The body of the next frame, or `None` when the stream ends at a frame boundary.
pub async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<Vec<u8>>, WireError> {
    let mut head = [0u8; 4];
    let first = reader.read(&mut head[..1]).await.map_err(WireError::Io)?;
    if first == 0 {
        return Ok(None);
    }
    reader
        .read_exact(&mut head[1..])
        .await
        .map_err(WireError::Io)?;
    let length = usize::try_from(u32::from_le_bytes(head)).unwrap_or(usize::MAX);
    if length > MAX_FRAME_BYTES {
        return Err(WireError::TooLarge(length));
    }
    // The body grows as it arrives, so a prefix that lies costs nothing.
    let mut body = Vec::new();
    reader
        .take(u64::try_from(length).unwrap_or(u64::MAX))
        .read_to_end(&mut body)
        .await
        .map_err(WireError::Io)?;
    if body.len() != length {
        return Err(WireError::Io(io::ErrorKind::UnexpectedEof.into()));
    }
    Ok(Some(body))
}
