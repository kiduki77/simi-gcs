//! The Claude Code and Codex adapters. Both CLIs run in the operator's desktop shell, which this
//! server reaches over the shell's bridge pipe; the server picks only typed slot values.
//!
//! One connection to the shell carries every op of both adapters. A turn that is dropped, by its
//! timeout or by its request going away, kills its CLI. Anything unknown about the shell makes a
//! provider unreachable, never usable.

mod claude;
mod codex;

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cli_sandbox::bridge::{
    BridgeRequest, CHUNK_BYTES, Cli, ClientFrame, GCS_PORT, McpRequest, PROTOCOL_VERSION,
    ServerFrame, decode_server_frame, encode_client_frame, read_frame,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::sync::{mpsc, oneshot};

pub use claude::ClaudeCode;
pub use codex::Codex;

use crate::provider::{
    BoxFuture, ProviderFailure, ProviderRequest, ProviderStatus, Speaker, ToolAccess,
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

/// How long the shell has to take a connection and say hello.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// The longest line a CLI may print. A longer one ends the turn.
const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
/// Frames one stream may have waiting: 8 frames of at most 4 MiB, the 32 MiB unread cap.
const STREAM_QUEUE: usize = 8;
/// The most bytes of a CLI's standard error kept to tell its errors apart. It is never logged.
const STDERR_TAIL_BYTES: usize = 8 * 1024;
/// The longest text a status field holds, as the old backend read it.
const MAX_LABEL_CHARS: usize = 256;
const MAX_PATH_CHARS: usize = 1024;

/// Where this server serves HTTP, so a CLI can reach [`MCP_PATH`](crate::MCP_PATH).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpTarget {
    pub listen: IpAddr,
    pub http_port: u16,
}

impl McpTarget {
    /// The URL the shell lets a CLI reach, when this server serves it.
    fn shell_url(self) -> Option<String> {
        let serves_loopback = matches!(
            self.listen,
            IpAddr::V4(address) if address == Ipv4Addr::LOCALHOST || address.is_unspecified()
        );
        (serves_loopback && self.http_port == GCS_PORT)
            .then(|| format!("http://127.0.0.1:{}{}", self.http_port, crate::MCP_PATH))
    }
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
pub struct ShellBridge {
    dial: Arc<dyn Dial>,
    shell_exe: PathBuf,
    mcp: McpTarget,
    link: tokio::sync::Mutex<Option<Arc<Link>>>,
}

impl ShellBridge {
    /// `shell_exe` is the only executable whose pipe the bridge talks to.
    pub fn new(dial: Arc<dyn Dial>, shell_exe: PathBuf, mcp: McpTarget) -> Arc<ShellBridge> {
        Arc::new(ShellBridge {
            dial,
            shell_exe,
            mcp,
            link: tokio::sync::Mutex::new(None),
        })
    }

    /// The bridge to the shell installed beside this server's executable.
    pub fn installed(mcp: McpTarget) -> Arc<ShellBridge> {
        let shell_exe = std::env::current_exe()
            .ok()
            .and_then(|exe| Some(exe.parent()?.join(SHELL_EXE)))
            .unwrap_or_default();
        ShellBridge::new(Arc::new(PipeDial), shell_exe, mcp)
    }

    /// The turn's MCP slot, or `None` when the shell would refuse this server's URL.
    fn mcp_request(&self, tools: &ToolAccess) -> Option<McpRequest> {
        let Some(url) = self.mcp.shell_url() else {
            tracing::warn!(
                listen = %self.mcp.listen,
                http_port = self.mcp.http_port,
                "assistant turn not sent: the desktop shell accepts mcp.url only on 127.0.0.1:{GCS_PORT}"
            );
            return None;
        };
        Some(McpRequest {
            url,
            credential: tools.credential.expose().to_owned(),
            tool_names: tools.tool_names.clone(),
        })
    }

    async fn status(&self, cli: Cli) -> ProviderStatus {
        let Some(mut stream) = self.open(BridgeRequest::Status { cli }).await else {
            return ProviderStatus::Unreachable;
        };
        match stream.next().await {
            Some(ServerFrame::Result { data, .. }) => status_of(data),
            Some(ServerFrame::Refused { reason, .. }) => {
                tracing::warn!(?cli, reason, "the desktop shell refused a status");
                ProviderStatus::Unreachable
            }
            _ => ProviderStatus::Unreachable,
        }
    }

    /// Opens a stream for `request`, dialing the shell when no connection is up. `None` when the
    /// shell cannot be reached or is not the installed one.
    async fn open(&self, request: BridgeRequest) -> Option<Stream> {
        let link = {
            let mut slot = self.link.lock().await;
            match slot.as_ref() {
                Some(link) if link.is_open() => Arc::clone(link),
                _ => {
                    *slot = None;
                    let link = self.connect().await?;
                    *slot = Some(Arc::clone(&link));
                    link
                }
            }
        };
        let request = serde_json::to_value(&request).ok()?;
        let (route, frames) = mpsc::channel(STREAM_QUEUE);
        let s = {
            let mut routes = link.routes.lock().expect("bridge routes lock");
            if !routes.open {
                return None;
            }
            routes.last += 1;
            let s = routes.last;
            routes.streams.insert(s, route);
            // Ids reach the shell in the order they are given, because both happen here.
            link.frames.send(ClientFrame::Open { s, request }).ok()?;
            s
        };
        Some(Stream {
            s,
            frames,
            link,
            ended: false,
        })
    }

    async fn connect(&self) -> Option<Arc<Link>> {
        let dialed = match tokio::time::timeout(CONNECT_TIMEOUT, self.dial.dial()).await {
            Ok(Ok(dialed)) => dialed,
            Ok(Err(error)) => {
                tracing::debug!(kind = ?error.kind(), "the desktop shell's pipe did not open");
                return None;
            }
            Err(_) => {
                tracing::warn!("the desktop shell's pipe did not open in time");
                return None;
            }
        };
        if !self.is_installed_shell(dialed.server_exe.as_deref()) {
            tracing::warn!(
                "the assistant bridge pipe is not served by the installed desktop shell"
            );
            return None;
        }
        let (mut reader, mut writer) = tokio::io::split(dialed.stream);
        let greeted = tokio::time::timeout(CONNECT_TIMEOUT, async {
            let hello = encode_client_frame(&ClientFrame::Hello {
                v: PROTOCOL_VERSION,
            })
            .ok()?;
            writer.write_all(&hello).await.ok()?;
            writer.flush().await.ok()?;
            let body = read_frame(&mut reader).await.ok()??;
            match decode_server_frame(&body).ok()? {
                ServerFrame::Hello { v, .. } if v == PROTOCOL_VERSION => Some(()),
                _ => None,
            }
        })
        .await;
        if !matches!(greeted, Ok(Some(()))) {
            tracing::warn!("the desktop shell did not greet the assistant bridge");
            return None;
        }
        let routes = Arc::new(Mutex::new(Routes {
            open: true,
            last: 0,
            streams: HashMap::new(),
        }));
        let (frames, outgoing) = mpsc::unbounded_channel();
        let (stop, stopped) = oneshot::channel();
        tokio::spawn(write_frames(writer, outgoing, Arc::clone(&routes)));
        tokio::spawn(read_frames(reader, Arc::clone(&routes), stopped));
        Some(Arc::new(Link {
            frames,
            routes,
            _stop: stop,
        }))
    }

    /// Whether `server_exe` is the shell installed beside this server. Unknown is not.
    fn is_installed_shell(&self, server_exe: Option<&Path>) -> bool {
        let canonical = |path: &Path| {
            std::fs::canonicalize(path)
                .ok()
                .map(|path| path.to_string_lossy().to_lowercase())
        };
        match (server_exe.and_then(canonical), canonical(&self.shell_exe)) {
            (Some(server), Some(installed)) => server == installed,
            _ => false,
        }
    }
}

/// One live connection.
struct Link {
    frames: mpsc::UnboundedSender<ClientFrame>,
    routes: Arc<Mutex<Routes>>,
    /// Dropped with the link, which ends its reader.
    _stop: oneshot::Sender<()>,
}

impl Link {
    fn is_open(&self) -> bool {
        self.routes.lock().expect("bridge routes lock").open
    }
}

struct Routes {
    open: bool,
    last: u32,
    streams: HashMap<u32, mpsc::Sender<ServerFrame>>,
}

/// The connection is gone: every stream ends, and the next op dials again.
fn close(routes: &Mutex<Routes>) {
    let mut routes = routes.lock().expect("bridge routes lock");
    routes.open = false;
    routes.streams.clear();
}

async fn write_frames(
    mut writer: WriteHalf<Box<dyn BridgeIo>>,
    mut outgoing: mpsc::UnboundedReceiver<ClientFrame>,
    routes: Arc<Mutex<Routes>>,
) {
    while let Some(frame) = outgoing.recv().await {
        let Ok(bytes) = encode_client_frame(&frame) else {
            break;
        };
        if writer.write_all(&bytes).await.is_err() || writer.flush().await.is_err() {
            break;
        }
    }
    close(&routes);
}

async fn read_frames(
    mut reader: ReadHalf<Box<dyn BridgeIo>>,
    routes: Arc<Mutex<Routes>>,
    mut stop: oneshot::Receiver<()>,
) {
    loop {
        let body = tokio::select! {
            body = read_frame(&mut reader) => body,
            _ = &mut stop => break,
        };
        let Ok(Some(body)) = body else {
            break;
        };
        // A shell that breaks the wire is cut off.
        let Ok(frame) = decode_server_frame(&body) else {
            tracing::warn!("the desktop shell sent a frame outside the bridge wire");
            break;
        };
        let (s, ends) = match &frame {
            ServerFrame::Hello { .. } => break,
            ServerFrame::Started { s, .. }
            | ServerFrame::Out { s, .. }
            | ServerFrame::Err { s, .. } => (*s, false),
            ServerFrame::Result { s, .. }
            | ServerFrame::Refused { s, .. }
            | ServerFrame::Exit { s, .. } => (*s, true),
        };
        let route = {
            let mut routes = routes.lock().expect("bridge routes lock");
            if ends {
                routes.streams.remove(&s)
            } else {
                routes.streams.get(&s).cloned()
            }
        };
        if let Some(route) = route {
            let _ = route.send(frame).await;
        }
    }
    close(&routes);
}

/// One op on the shell. Dropped before its end, it kills the op.
struct Stream {
    s: u32,
    frames: mpsc::Receiver<ServerFrame>,
    link: Arc<Link>,
    ended: bool,
}

impl Stream {
    /// The next frame of this op; `None` once the connection is gone.
    async fn next(&mut self) -> Option<ServerFrame> {
        let frame = self.frames.recv().await;
        if matches!(
            frame,
            None | Some(
                ServerFrame::Result { .. } | ServerFrame::Refused { .. } | ServerFrame::Exit { .. }
            )
        ) {
            self.ended = true;
        }
        frame
    }

    /// Waits for the CLI to start: its version and catalog digest.
    async fn started(&mut self) -> Result<(Option<String>, Option<String>), ProviderFailure> {
        match self.next().await {
            Some(ServerFrame::Started {
                cli_version,
                catalog_sha,
                ..
            }) => Ok((cli_version, catalog_sha)),
            Some(ServerFrame::Refused { reason, .. }) => {
                tracing::warn!(reason, "the desktop shell refused an assistant op");
                Err(ProviderFailure::Unreachable)
            }
            _ => Err(ProviderFailure::Unreachable),
        }
    }

    /// Sends `text` to the CLI's stdin, then closes it.
    fn send_all(&self, text: &str) {
        for data in stdin_chunks(text) {
            let _ = self.link.frames.send(ClientFrame::Stdin {
                s: self.s,
                data: data.to_owned(),
            });
        }
        let _ = self.link.frames.send(ClientFrame::StdinClose { s: self.s });
    }
}

/// `text` in pieces of at most [`CHUNK_BYTES`], cut on character boundaries, so each fits a frame
/// after JSON escaping.
fn stdin_chunks(text: &str) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let mut cut = rest.len().min(CHUNK_BYTES);
        while !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        let (chunk, tail) = rest.split_at(cut);
        chunks.push(chunk);
        rest = tail;
    }
    chunks
}

impl Drop for Stream {
    fn drop(&mut self) {
        if !self.ended {
            let _ = self.link.frames.send(ClientFrame::Kill { s: self.s });
        }
        self.link
            .routes
            .lock()
            .expect("bridge routes lock")
            .streams
            .remove(&self.s);
    }
}

/// What a CLI printed, until it exits.
#[derive(Default)]
struct Output {
    pending: String,
    stderr: String,
}

/// How a CLI op ended.
enum Ended {
    Exited(Option<i32>),
    /// A line over [`MAX_LINE_BYTES`].
    LineTooLong,
    /// The line handler refused a line.
    Refused(ProviderFailure),
}

impl Output {
    /// Reads `stream` to its exit, handing each whole stdout line to `line`.
    async fn read(
        &mut self,
        stream: &mut Stream,
        mut line: impl FnMut(&str) -> Result<(), ProviderFailure>,
    ) -> Result<Ended, ProviderFailure> {
        loop {
            match stream.next().await {
                Some(ServerFrame::Out { data, eol, .. }) => {
                    self.pending.push_str(&data);
                    if self.pending.len() > MAX_LINE_BYTES {
                        return Ok(Ended::LineTooLong);
                    }
                    if eol {
                        let whole = std::mem::take(&mut self.pending);
                        if let Err(failure) = line(&whole) {
                            return Ok(Ended::Refused(failure));
                        }
                    }
                }
                Some(ServerFrame::Err { data, .. }) => {
                    self.stderr.push_str(&data);
                    if self.stderr.len() > STDERR_TAIL_BYTES {
                        let mut cut = self.stderr.len() - STDERR_TAIL_BYTES;
                        while !self.stderr.is_char_boundary(cut) {
                            cut += 1;
                        }
                        self.stderr.drain(..cut);
                    }
                }
                Some(ServerFrame::Exit { code, .. }) => {
                    if !self.pending.is_empty() {
                        let rest = std::mem::take(&mut self.pending);
                        if let Err(failure) = line(&rest) {
                            return Ok(Ended::Refused(failure));
                        }
                    }
                    return Ok(Ended::Exited(code));
                }
                _ => return Err(ProviderFailure::Unreachable),
            }
        }
    }
}

/// What the shell reports of a CLI. Every field must be present.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CliStatus {
    installed: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    path: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    version: Option<String>,
    logged_in: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    auth_method: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    subscription: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    account: Option<String>,
}

fn status_of(data: Value) -> ProviderStatus {
    let Ok(status) = serde_json::from_value::<CliStatus>(data) else {
        tracing::warn!("the desktop shell sent a status outside the bridge wire");
        return ProviderStatus::Unreachable;
    };
    let within = |text: &Option<String>, limit: usize| {
        text.as_ref()
            .is_none_or(|text| text.chars().count() <= limit)
    };
    let labels = [
        &status.version,
        &status.auth_method,
        &status.subscription,
        &status.account,
    ];
    if !within(&status.path, MAX_PATH_CHARS)
        || !labels.iter().all(|label| within(label, MAX_LABEL_CHARS))
    {
        tracing::warn!("the desktop shell sent a status outside the bridge wire");
        return ProviderStatus::Unreachable;
    }
    match (status.installed, status.logged_in) {
        (false, _) => ProviderStatus::NotInstalled,
        (true, false) => ProviderStatus::NotLoggedIn,
        (true, true) => ProviderStatus::Ready,
    }
}

/// The turn as a CLI reads it: the conversation so far, the turn's rows and the question.
fn prompt_document(request: &ProviderRequest, image_withheld: bool) -> Value {
    let history: Vec<Value> = request
        .history
        .iter()
        .map(|message| {
            let speaker = match message.speaker {
                Speaker::Operator => "operator",
                Speaker::Assistant => "assistant",
            };
            json!({ "speaker": speaker, "text": message.text })
        })
        .collect();
    let mut document = json!({
        "history": history,
        "evidence": request.evidence,
        "utterance": request.utterance,
    });
    if image_withheld {
        document["image_withheld"] = Value::Bool(true);
    }
    document
}

/// The tools of this turn, as their MCP names.
fn turn_tools(request: &ProviderRequest) -> &[String] {
    request
        .tools
        .as_ref()
        .map_or(&[], |tools| tools.tool_names.as_slice())
}

/// The named pipe of the shell, with the executable of the process serving it.
struct PipeDial;

impl Dial for PipeDial {
    fn dial(&self) -> BoxFuture<'_, io::Result<Dialed>> {
        Box::pin(dial_pipe())
    }
}

#[cfg(windows)]
async fn dial_pipe() -> io::Result<Dialed> {
    use interprocess::os::windows::named_pipe::pipe_mode::Bytes;
    use interprocess::os::windows::named_pipe::tokio::DuplexPipeStream;

    let stream = DuplexPipeStream::<Bytes>::connect_by_path(cli_sandbox::bridge::PIPE_NAME).await?;
    let server_exe = stream.server_process_id().ok().and_then(process_exe);
    Ok(Dialed {
        stream: Box::new(stream),
        server_exe,
    })
}

#[cfg(windows)]
fn process_exe(pid: u32) -> Option<PathBuf> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

    let pid = Pid::from_u32(pid);
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().with_exe(UpdateKind::Always),
    );
    system.process(pid)?.exe().map(Path::to_path_buf)
}

#[cfg(not(windows))]
async fn dial_pipe() -> io::Result<Dialed> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the desktop shell runs only on Windows",
    ))
}

#[cfg(test)]
mod tests {
    use cli_sandbox::bridge::{ClientFrame, MAX_FRAME_BYTES, encode_client_frame};
    use serde_json::{Value, json};

    use super::*;
    use crate::provider::RawAnswer;

    /// The property names of every object in `schema`, by JSON Pointer.
    fn objects(schema: &Value, at: &str, found: &mut Vec<(String, Vec<String>)>) {
        if let Some(properties) = schema["properties"].as_object() {
            assert_eq!(schema["additionalProperties"], false, "{at}");
            let mut names: Vec<String> = properties.keys().cloned().collect();
            names.sort();
            let mut required: Vec<String> = schema["required"]
                .as_array()
                .unwrap()
                .iter()
                .map(|name| name.as_str().unwrap().to_owned())
                .collect();
            required.sort();
            assert_eq!(required, names, "every property is required: {at}");
            found.push((at.to_owned(), names));
            for (name, property) in properties {
                objects(property, &format!("{at}/{name}"), found);
            }
        }
        if schema.get("items").is_some() {
            objects(&schema["items"], &format!("{at}[]"), found);
        }
    }

    #[test]
    fn the_answer_schema_matches_raw_answer() {
        let schema: Value = serde_json::from_str(ANSWER_SCHEMA).unwrap();
        let mut found = Vec::new();
        objects(&schema, "", &mut found);
        let fact = vec!["path".to_owned(), "source_id".to_owned()];
        assert_eq!(
            found,
            [
                (
                    String::new(),
                    ["facts", "guesses", "next_checks", "reply"]
                        .map(str::to_owned)
                        .to_vec()
                ),
                ("/facts[]".to_owned(), fact.clone()),
                (
                    "/guesses[]".to_owned(),
                    ["facts", "text"].map(str::to_owned).to_vec()
                ),
                ("/guesses[]/facts[]".to_owned(), fact),
            ],
            "the objects of RawAnswer, RawFact and RawGuess"
        );

        let full = json!({
            "reply": "배터리가 낮습니다.",
            "facts": [{ "source_id": "ops_get_vehicle#1", "path": "/battery/value/remaining_pct" }],
            "guesses": [{ "text": "곧 바닥납니다.", "facts": [{ "source_id": "turn", "path": "/now" }] }],
            "next_checks": ["충전기를 확인하세요."],
        });
        let answer: RawAnswer = serde_json::from_value(full).unwrap();
        assert_eq!(answer.facts[0].source_id, "ops_get_vehicle#1");
        assert_eq!(answer.guesses[0].facts[0].path, "/now");
        let empty = json!({ "reply": null, "facts": [], "guesses": [], "next_checks": [] });
        assert!(serde_json::from_value::<RawAnswer>(empty).is_ok());
    }

    #[test]
    fn a_large_prompt_is_split_into_frames() {
        let document = format!("{}\n", "가\"\u{1}".repeat(6 * 1024 * 1024 / 5));
        let chunks = stdin_chunks(&document);
        assert!(chunks.len() > 1);
        assert_eq!(chunks.concat(), document);
        for data in chunks {
            assert!(data.len() <= CHUNK_BYTES);
            let frame = encode_client_frame(&ClientFrame::Stdin {
                s: u32::MAX,
                data: data.to_owned(),
            })
            .expect("an escaped chunk still fits a frame");
            assert!(frame.len() <= MAX_FRAME_BYTES + 4);
        }
        assert_eq!(stdin_chunks(""), Vec::<&str>::new());
    }

    #[test]
    fn the_mcp_url_is_the_loopback_on_the_shell_port() {
        let target = |listen: IpAddr, http_port| McpTarget { listen, http_port }.shell_url();
        let url = format!("http://127.0.0.1:{GCS_PORT}{}", crate::MCP_PATH);
        assert_eq!(
            target(Ipv4Addr::LOCALHOST.into(), GCS_PORT),
            Some(url.clone())
        );
        assert_eq!(target(Ipv4Addr::UNSPECIFIED.into(), GCS_PORT), Some(url));
        assert_eq!(target(Ipv4Addr::LOCALHOST.into(), GCS_PORT + 1), None);
        assert_eq!(
            target(std::net::Ipv6Addr::UNSPECIFIED.into(), GCS_PORT),
            None
        );
    }
}
