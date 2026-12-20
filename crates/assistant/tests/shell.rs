//! The Claude Code and Codex adapters against a fake desktop shell over an in-memory pipe. The
//! fake keeps the shell's connection rules with `cli_sandbox::bridge::Connection`. Every wait runs
//! on a paused clock, so a wait that never ends fails instead of hanging, and no wait depends on
//! how fast this machine is.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use assistant::shell::{
    ANSWER_SCHEMA, ClaudeCode, Codex, Dial, Dialed, McpTarget, SHELL_EXE, ShellBridge,
};
use assistant::{
    Assistant, BoxFuture, INSTRUCTIONS, ImageMediaType, Provider, ProviderFailure, ProviderRequest,
    ProviderStatus, Providers, RawAnswer, RawFact, TURN_TIMEOUT, TaskKind, ToolAccess, TurnImage,
};
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use cli_sandbox::bridge::{
    BridgeRequest, CHUNK_BYTES, Cli, Connection, MAX_LIVE_STREAMS, ServerFrame, Step,
    decode_client_frame, encode_server_frame, read_frame, test_vectors,
};
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, Role};
use simi_secrets::{Secret, Secrets};
use simi_store::Store;
use tempfile::TempDir;
use tokio::io::{AsyncWriteExt, DuplexStream, WriteHalf};
use tokio::sync::{Notify, oneshot};
use tower::ServiceExt;

const CREDENTIAL: &str = "0123456789abcdef0123456789abcdef";
const TOOLS: [&str; 2] = ["ops_list_vehicles", "ops_get_vehicle"];
/// Long enough that only a wait that can never end reaches it.
const NEVER: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Clone)]
enum StatusScript {
    Data(Value),
    Busy,
    Hangs,
}

#[derive(Debug, Clone)]
enum OpScript {
    /// `started`, then, once the prompt is in, these stdout lines and the exit code.
    Answers {
        lines: Vec<String>,
        code: i32,
    },
    /// `started` and these stdout lines, then nothing until killed.
    Emits(Vec<String>),
    Refused(&'static str),
    /// `started`, then the shell goes away.
    Vanishes,
    /// `started`, then one stdout line of this many bytes that never ends.
    LongLine(usize),
}

#[derive(Debug, Clone)]
struct Script {
    claude_status: StatusScript,
    codex_status: StatusScript,
    claude: OpScript,
    codex_exec: OpScript,
    codex_probe: OpScript,
}

#[derive(Debug, Default)]
struct Seen {
    dials: usize,
    /// Every client frame, as JSON.
    frames: Vec<Value>,
    kills: Vec<u32>,
}

impl Seen {
    fn opens(&self, op: &str) -> Vec<Value> {
        self.frames
            .iter()
            .filter(|frame| frame["t"] == "open" && frame["request"]["op"] == op)
            .map(|frame| frame["request"].clone())
            .collect()
    }
}

struct FakeShell {
    script: Mutex<Script>,
    seen: Mutex<Seen>,
    changed: Notify,
    up: AtomicBool,
    server_exe: Mutex<Option<PathBuf>>,
    connections: Mutex<Vec<oneshot::Sender<()>>>,
}

fn status_ready() -> Value {
    test_vectors()["status_results"]["valid"][0].clone()
}

fn answer() -> Value {
    json!({
        "reply": "기체가 없습니다.",
        "facts": [{ "source_id": "ops_list_vehicles#1", "path": "" }],
        "guesses": [],
        "next_checks": [],
    })
}

fn raw_answer() -> RawAnswer {
    RawAnswer {
        reply: Some("기체가 없습니다.".to_owned()),
        facts: vec![RawFact {
            source_id: "ops_list_vehicles#1".to_owned(),
            path: String::new(),
        }],
        guesses: Vec::new(),
        next_checks: Vec::new(),
    }
}

fn line(value: &Value) -> String {
    value.to_string()
}

fn claude_init() -> String {
    line(&json!({ "type": "system", "subtype": "init", "claude_code_version": "2.1.326" }))
}

fn claude_tool_use(name: &str) -> String {
    line(
        &json!({ "type": "assistant", "message": { "role": "assistant", "content": [
        { "type": "tool_use", "id": "toolu_1", "name": name, "input": {} },
    ] } }),
    )
}

fn claude_result(structured: Option<Value>) -> String {
    let mut result =
        json!({ "type": "result", "subtype": "success", "is_error": false, "result": "" });
    if let Some(structured) = structured {
        result["structured_output"] = structured;
    }
    line(&result)
}

fn claude_error(text: &str) -> String {
    line(&json!({ "type": "result", "subtype": "success", "is_error": true, "result": text }))
}

fn claude_answers() -> OpScript {
    OpScript::Answers {
        lines: vec![
            claude_init(),
            claude_tool_use("mcp__gcs__ops_list_vehicles"),
            claude_result(Some(answer())),
        ],
        code: 0,
    }
}

fn codex_item(kind: &str, item: &Value) -> String {
    line(&json!({ "type": kind, "item": item }))
}

fn codex_message(text: &str) -> String {
    codex_item(
        "item.completed",
        &json!({ "id": "i2", "type": "agent_message", "text": text }),
    )
}

fn codex_answers() -> OpScript {
    let call = json!({ "id": "i1", "type": "mcp_tool_call", "server": "gcs",
        "tool": "ops_list_vehicles", "status": "completed" });
    OpScript::Answers {
        lines: vec![
            line(&json!({ "type": "thread.started", "thread_id": "t1" })),
            line(&json!({ "type": "turn.started" })),
            codex_item("item.started", &call),
            codex_item("item.completed", &call),
            codex_message(&answer().to_string()),
            line(&json!({ "type": "turn.completed", "usage": {} })),
        ],
        code: 0,
    }
}

/// What `codex debug prompt-input` shows when the model sees exactly `tools` of the gcs server.
fn prompt_input(tools: &[&str]) -> Value {
    let mut items = vec![json!({ "type": "message", "role": "developer", "content": [] })];
    if !tools.is_empty() {
        let tools: Vec<Value> = tools.iter().map(|name| json!({ "name": name })).collect();
        items.push(json!({ "type": "additional_tools", "tools": [
            { "type": "namespace", "name": "mcp__gcs", "tools": tools },
        ] }));
    }
    Value::Array(items)
}

fn probe_shows(input: &Value) -> OpScript {
    OpScript::Answers {
        lines: vec![input.to_string()],
        code: 0,
    }
}

impl FakeShell {
    fn new(server_exe: Option<PathBuf>) -> Arc<FakeShell> {
        Arc::new(FakeShell {
            script: Mutex::new(Script {
                claude_status: StatusScript::Data(status_ready()),
                codex_status: StatusScript::Data(status_ready()),
                claude: claude_answers(),
                codex_exec: codex_answers(),
                codex_probe: probe_shows(&prompt_input(&TOOLS)),
            }),
            seen: Mutex::new(Seen::default()),
            changed: Notify::new(),
            up: AtomicBool::new(true),
            server_exe: Mutex::new(server_exe),
            connections: Mutex::new(Vec::new()),
        })
    }

    fn script(&self, change: impl FnOnce(&mut Script)) {
        change(&mut self.script.lock().unwrap());
    }

    fn record(&self, change: impl FnOnce(&mut Seen)) {
        change(&mut self.seen.lock().unwrap());
        self.changed.notify_waiters();
    }

    fn seen<T>(&self, read: impl FnOnce(&Seen) -> T) -> T {
        read(&self.seen.lock().unwrap())
    }

    /// Waits until `done` holds of what the shell has seen.
    async fn until(&self, done: impl Fn(&Seen) -> bool) {
        let wait = async {
            loop {
                let changed = self.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if self.seen(&done) {
                    return;
                }
                changed.await;
            }
        };
        tokio::time::timeout(NEVER, wait)
            .await
            .expect("the shell never saw it");
    }

    /// The shell exits: every connection drops.
    fn exit(&self) {
        self.up.store(false, Ordering::SeqCst);
        self.connections.lock().unwrap().clear();
    }

    fn start(&self) {
        self.up.store(true, Ordering::SeqCst);
    }
}

struct FakeDial(Arc<FakeShell>);

impl Dial for FakeDial {
    fn dial(&self) -> BoxFuture<'_, io::Result<Dialed>> {
        Box::pin(async move {
            let shell = Arc::clone(&self.0);
            shell.record(|seen| seen.dials += 1);
            if !shell.up.load(Ordering::SeqCst) {
                return Err(io::Error::from(io::ErrorKind::NotFound));
            }
            let (client, server) = tokio::io::duplex(64 << 20);
            let (gone_tx, gone) = oneshot::channel();
            shell.connections.lock().unwrap().push(gone_tx);
            let server_exe = shell.server_exe.lock().unwrap().clone();
            tokio::spawn(serve(shell, server, gone));
            Ok(Dialed {
                stream: Box::new(client),
                server_exe,
            })
        })
    }
}

struct Live {
    op: OpScript,
    cli: Cli,
    stdin: String,
}

type Writer = WriteHalf<DuplexStream>;

async fn send(writer: &mut Writer, frame: ServerFrame) -> bool {
    writer
        .write_all(&encode_server_frame(&frame).unwrap())
        .await
        .is_ok()
}

async fn out_lines(writer: &mut Writer, s: u32, lines: &[String]) -> bool {
    for data in lines {
        let frame = ServerFrame::Out {
            s,
            data: data.clone(),
            eol: true,
        };
        if !send(writer, frame).await {
            return false;
        }
    }
    true
}

/// Starts the op of `request` as the script says. `false` ends the connection.
async fn start(
    writer: &mut Writer,
    live: &mut HashMap<u32, Live>,
    script: &Script,
    s: u32,
    request: BridgeRequest,
) -> bool {
    let (op, cli, probe) = match request {
        BridgeRequest::Status { cli } => {
            let status = match cli {
                Cli::Claude => script.claude_status.clone(),
                Cli::Codex => script.codex_status.clone(),
            };
            return match status {
                StatusScript::Data(data) => send(writer, ServerFrame::Result { s, data }).await,
                StatusScript::Busy => {
                    let reason = "busy".to_owned();
                    send(writer, ServerFrame::Refused { s, reason }).await
                }
                StatusScript::Hangs => {
                    let op = OpScript::Emits(Vec::new());
                    let stdin = String::new();
                    live.insert(s, Live { op, cli, stdin });
                    true
                }
            };
        }
        BridgeRequest::ClaudeStream { .. } => (script.claude.clone(), Cli::Claude, false),
        BridgeRequest::CodexExec { .. } => (script.codex_exec.clone(), Cli::Codex, false),
        BridgeRequest::CodexProbe { .. } => (script.codex_probe.clone(), Cli::Codex, true),
        BridgeRequest::Login { .. } | BridgeRequest::Logout { .. } => {
            let reason = "unknown_request".to_owned();
            return send(writer, ServerFrame::Refused { s, reason }).await;
        }
    };
    if let OpScript::Refused(reason) = op {
        let reason = reason.to_owned();
        return send(writer, ServerFrame::Refused { s, reason }).await;
    }
    let started = match cli {
        Cli::Claude => ServerFrame::Started {
            s,
            cli_version: Some("2.1.326".to_owned()),
            catalog_sha: None,
        },
        Cli::Codex => ServerFrame::Started {
            s,
            cli_version: Some("0.167.0".to_owned()),
            catalog_sha: Some("ab12".to_owned()),
        },
    };
    if !send(writer, started).await {
        return false;
    }
    match &op {
        OpScript::Vanishes => return false,
        OpScript::Emits(lines) => {
            if !out_lines(writer, s, lines).await {
                return false;
            }
        }
        OpScript::LongLine(bytes) => {
            let chunk = "a".repeat(CHUNK_BYTES);
            for _ in 0..bytes.div_ceil(CHUNK_BYTES) {
                let data = chunk.clone();
                if !send(
                    writer,
                    ServerFrame::Out {
                        s,
                        data,
                        eol: false,
                    },
                )
                .await
                {
                    return false;
                }
            }
        }
        OpScript::Answers { lines, code } if probe => {
            let code = Some(*code);
            return out_lines(writer, s, lines).await
                && send(
                    writer,
                    ServerFrame::Exit {
                        s,
                        code,
                        killed: false,
                    },
                )
                .await;
        }
        OpScript::Answers { .. } | OpScript::Refused(_) => {}
    }
    let stdin = String::new();
    live.insert(s, Live { op, cli, stdin });
    true
}

/// The prompt of stream `s` is in: an answering op answers and exits.
async fn finish(writer: &mut Writer, live: &mut HashMap<u32, Live>, s: u32) -> bool {
    let Some(stream) = live.remove(&s) else {
        return true;
    };
    match stream.op {
        OpScript::Answers { lines, code } => {
            let code = Some(code);
            out_lines(writer, s, &lines).await
                && send(
                    writer,
                    ServerFrame::Exit {
                        s,
                        code,
                        killed: false,
                    },
                )
                .await
        }
        _ => {
            live.insert(s, stream);
            true
        }
    }
}

/// One connection of the fake shell. Returns when the client closes it, breaks a rule, or the
/// shell exits.
async fn serve(shell: Arc<FakeShell>, stream: DuplexStream, mut gone: oneshot::Receiver<()>) {
    let (mut reader, mut writer) = tokio::io::split(stream);
    let mut connection = Connection::new("1.0.0", "pilot");
    let mut live: HashMap<u32, Live> = HashMap::new();
    loop {
        let body = tokio::select! {
            body = read_frame(&mut reader) => body,
            _ = &mut gone => return,
        };
        let Ok(Some(body)) = body else {
            return;
        };
        let json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        shell.record(|seen| seen.frames.push(json));
        let Ok(frame) = decode_client_frame(&body) else {
            return;
        };
        let script = shell.script.lock().unwrap().clone();
        let open = match connection.step(frame, live.len()) {
            Step::Reply(frame) => send(&mut writer, frame).await,
            Step::Close => false,
            Step::Start { s, request } => start(&mut writer, &mut live, &script, s, request).await,
            Step::Stdin { s, data } => {
                let prompt_in = live.get_mut(&s).is_some_and(|stream| {
                    stream.stdin.push_str(&data);
                    stream.cli == Cli::Claude && stream.stdin.ends_with('\n')
                });
                !prompt_in || finish(&mut writer, &mut live, s).await
            }
            Step::CloseStdin { s } => finish(&mut writer, &mut live, s).await,
            Step::Kill { s } => {
                let ended = live.remove(&s).is_some();
                let exit = ServerFrame::Exit {
                    s,
                    code: None,
                    killed: true,
                };
                let open = !ended || send(&mut writer, exit).await;
                shell.record(|seen| seen.kills.push(s));
                open
            }
        };
        if !open {
            return;
        }
    }
}

/// The installed shell beside this server, the fake that serves its pipe, and both adapters.
struct Rig {
    shell: Arc<FakeShell>,
    claude: Arc<ClaudeCode>,
    codex: Arc<Codex>,
    installed: PathBuf,
    _dir: TempDir,
}

fn rig_on(mcp: McpTarget) -> Rig {
    let dir = TempDir::new().unwrap();
    let installed = dir.path().join(SHELL_EXE);
    std::fs::write(&installed, b"").unwrap();
    let shell = FakeShell::new(Some(installed.clone()));
    let bridge = ShellBridge::new(
        Arc::new(FakeDial(Arc::clone(&shell))),
        installed.clone(),
        mcp,
    );
    Rig {
        shell,
        claude: Arc::new(ClaudeCode::new(Arc::clone(&bridge))),
        codex: Arc::new(Codex::new(bridge)),
        installed,
        _dir: dir,
    }
}

fn loopback() -> McpTarget {
    McpTarget {
        listen: IpAddr::V4(Ipv4Addr::LOCALHOST),
        http_port: 8000,
    }
}

fn fresh() -> Rig {
    rig_on(loopback())
}

fn request(task: TaskKind, tools: bool) -> ProviderRequest {
    ProviderRequest {
        instructions: INSTRUCTIONS,
        task,
        model: None,
        tools: tools.then(|| ToolAccess {
            credential: Secret::new(CREDENTIAL.to_owned()),
            tool_names: TOOLS.iter().map(|name| (*name).to_owned()).collect(),
        }),
        history: Vec::new(),
        utterance: "기체 목록 보여 줘".to_owned(),
        evidence: Vec::new(),
        image: None,
    }
}

fn lookup() -> ProviderRequest {
    request(TaskKind::Lookup, true)
}

async fn settle<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(NEVER, future)
        .await
        .expect("it never ended")
}

async fn ask(
    provider: &dyn Provider,
    request: ProviderRequest,
) -> Result<RawAnswer, ProviderFailure> {
    settle(provider.answer(request, None))
        .await
        .map(|answer| answer.answer)
}

async fn status_of(provider: &dyn Provider) -> ProviderStatus {
    settle(provider.status(None)).await
}

/// Every frame the shell saw, with the one place the credential belongs blanked.
fn frames_without_the_mcp_credential(shell: &FakeShell) -> String {
    shell.seen(|seen| {
        seen.frames
            .iter()
            .map(|frame| {
                let mut frame = frame.clone();
                if let Some(mcp) = frame
                    .pointer_mut("/request/mcp")
                    .and_then(Value::as_object_mut)
                {
                    mcp.insert("credential".to_owned(), json!("<credential>"));
                }
                frame.to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    })
}

#[tokio::test(start_paused = true)]
async fn an_untrusted_pipe_server_gets_nothing() {
    let elsewhere = TempDir::new().unwrap();
    let rogue = elsewhere.path().join(SHELL_EXE);
    std::fs::write(&rogue, b"").unwrap();
    for server_exe in [
        Some(rogue),
        Some(elsewhere.path().join("simi-gcs.exe")),
        None,
    ] {
        let rig = fresh();
        *rig.shell.server_exe.lock().unwrap() = server_exe.clone();
        assert_eq!(
            status_of(&*rig.claude).await,
            ProviderStatus::Unreachable,
            "{server_exe:?}"
        );
        assert_eq!(status_of(&*rig.codex).await, ProviderStatus::Unreachable);
        assert_eq!(
            ask(&*rig.claude, lookup()).await,
            Err(ProviderFailure::Unreachable)
        );
        assert_eq!(
            ask(&*rig.codex, lookup()).await,
            Err(ProviderFailure::Unreachable)
        );
        assert!(rig.shell.seen(|seen| seen.dials) > 0, "{server_exe:?}");
        assert_eq!(
            rig.shell.seen(|seen| seen.frames.clone()),
            Vec::<Value>::new(),
            "closed before hello: {server_exe:?}"
        );
    }

    let rig = fresh();
    assert_eq!(
        rig.shell.server_exe.lock().unwrap().as_deref(),
        Some(rig.installed.as_path())
    );
    assert_eq!(
        status_of(&*rig.claude).await,
        ProviderStatus::Ready,
        "the installed shell is served"
    );
}

#[tokio::test(start_paused = true)]
async fn a_dropped_turn_kills_its_process() {
    let rig = fresh();
    rig.shell
        .script(|script| script.claude = OpScript::Emits(vec![claude_init()]));

    let timed_out = tokio::time::timeout(TURN_TIMEOUT, rig.claude.answer(lookup(), None)).await;
    assert!(timed_out.is_err(), "the CLI never answers");
    rig.shell.until(|seen| seen.kills.len() == 1).await;
    let streams = rig.shell.seen(|seen| seen.opens("claude_stream").len());
    assert_eq!(streams, 1);

    for dropped in 2..=MAX_LIVE_STREAMS + 1 {
        let claude = Arc::clone(&rig.claude);
        let turn = tokio::spawn(async move { claude.answer(lookup(), None).await });
        rig.shell
            .until(|seen| seen.opens("claude_stream").len() == dropped)
            .await;
        turn.abort();
        rig.shell.until(|seen| seen.kills.len() == dropped).await;
    }

    rig.shell.script(|script| script.claude = claude_answers());
    assert_eq!(
        ask(&*rig.claude, lookup()).await,
        Ok(raw_answer()),
        "every killed stream freed its slot"
    );
}

#[tokio::test(start_paused = true)]
async fn a_foreign_tool_call_discards_the_answer() {
    for name in [
        "Bash",
        "mcp__gcs__fleet_write_param",
        "mcp__other__ops_list_vehicles",
        "mcp__gcs__ops_list_vehicles_x",
    ] {
        let rig = fresh();
        rig.shell.script(|script| {
            script.claude = OpScript::Emits(vec![
                claude_init(),
                claude_tool_use(name),
                claude_result(Some(answer())),
            ]);
        });
        assert_eq!(
            ask(&*rig.claude, lookup()).await,
            Err(ProviderFailure::BadAnswer),
            "{name}"
        );
        rig.shell.until(|seen| !seen.kills.is_empty()).await;
    }

    let foreign = [
        json!({ "id": "i1", "type": "mcp_tool_call", "server": "other",
            "tool": "ops_list_vehicles", "status": "in_progress" }),
        json!({ "id": "i1", "type": "command_execution", "command": "calc.exe",
            "status": "in_progress" }),
    ];
    for item in foreign {
        let rig = fresh();
        rig.shell.script(|script| {
            script.codex_exec = OpScript::Emits(vec![
                line(&json!({ "type": "thread.started", "thread_id": "t1" })),
                codex_item("item.started", &item),
                codex_message(&answer().to_string()),
            ]);
        });
        assert_eq!(
            ask(&*rig.codex, lookup()).await,
            Err(ProviderFailure::BadAnswer),
            "{item}"
        );
        rig.shell.until(|seen| !seen.kills.is_empty()).await;
    }
}

#[tokio::test(start_paused = true)]
async fn codex_isolation_fails_closed() {
    let extra_gcs_tool =
        prompt_input(&["ops_list_vehicles", "ops_get_vehicle", "fleet_write_param"]);
    let mut builtin = prompt_input(&TOOLS);
    builtin[1]["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "type": "function", "name": "shell" }));
    let mut unknown_item = prompt_input(&TOOLS);
    unknown_item
        .as_array_mut()
        .unwrap()
        .push(json!({ "type": "reasoning_summary", "text": "" }));
    for input in [
        extra_gcs_tool,
        builtin,
        unknown_item,
        json!({ "items": [] }),
    ] {
        let rig = fresh();
        rig.shell
            .script(|script| script.codex_probe = probe_shows(&input));
        assert_eq!(
            ask(&*rig.codex, lookup()).await,
            Err(ProviderFailure::Unreachable),
            "{input}"
        );
        assert_eq!(
            rig.shell.seen(|seen| seen.opens("codex_exec").len()),
            0,
            "no turn runs past a failed check: {input}"
        );
        assert!(rig.shell.seen(|seen| seen.opens("codex_probe").len()) > 0);
    }
}

#[tokio::test(start_paused = true)]
async fn an_unknown_shell_is_unreachable() {
    let rig = fresh();
    rig.shell
        .script(|script| script.claude = OpScript::Vanishes);
    assert_eq!(
        ask(&*rig.claude, lookup()).await,
        Err(ProviderFailure::Unreachable),
        "the shell went away mid-turn"
    );

    let rig = fresh();
    rig.shell.exit();
    assert_eq!(status_of(&*rig.claude).await, ProviderStatus::Unreachable);
    assert_eq!(status_of(&*rig.codex).await, ProviderStatus::Unreachable);
    assert_eq!(
        ask(&*rig.claude, lookup()).await,
        Err(ProviderFailure::Unreachable),
        "no shell runs"
    );
    assert_eq!(
        ask(&*rig.codex, lookup()).await,
        Err(ProviderFailure::Unreachable)
    );

    let rig = fresh();
    rig.shell.script(|script| {
        script.claude_status = StatusScript::Busy;
        script.codex_status = StatusScript::Busy;
    });
    assert_eq!(status_of(&*rig.claude).await, ProviderStatus::Unreachable);
    assert_eq!(status_of(&*rig.codex).await, ProviderStatus::Unreachable);

    let rig = fresh();
    assert_eq!(status_of(&*rig.claude).await, ProviderStatus::Ready);
    let dials = rig.shell.seen(|seen| seen.dials);
    rig.shell.exit();
    assert_eq!(status_of(&*rig.claude).await, ProviderStatus::Unreachable);
    rig.shell.start();
    assert_eq!(
        status_of(&*rig.claude).await,
        ProviderStatus::Ready,
        "a restarted shell is dialed again"
    );
    assert!(rig.shell.seen(|seen| seen.dials) > dials);
}

/// `x-test-actor: <name>` is a logged-in operator; `admin` is the admin.
struct FakeAuth;

impl Authenticator for FakeAuth {
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> simi_http::BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let actor = headers
            .get("x-test-actor")
            .and_then(|value| value.to_str().ok())
            .map(|name| Actor::User {
                id: if name == "admin" { 1 } else { 2 },
                username: name.to_owned(),
                role: if name == "admin" {
                    Role::Admin
                } else {
                    Role::Operator
                },
            });
        Box::pin(async move { Ok(actor) })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> simi_http::BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

async fn call(
    router: &axum::Router,
    method: Method,
    path: &str,
    actor: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(format!("/api/assistant/v1{path}"))
        .header("x-test-actor", actor);
    let body = match body {
        Some(body) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let response = router
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, json)
}

#[tokio::test]
async fn a_status_past_its_timeout_leaves_no_provider() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, assistant::MIGRATIONS])
        .await
        .unwrap();
    let secrets = Secrets::open(dir.path().join("gcs-secrets.json")).unwrap();
    let rig = fresh();
    rig.shell.script(|script| {
        script.claude_status = StatusScript::Hangs;
        script.codex_status = StatusScript::Hangs;
    });
    let Rig { claude, codex, .. } = rig;
    let assistant = Assistant::new(
        store.clone(),
        secrets,
        Providers {
            claude_code: claude,
            codex,
        },
        Arc::new(SystemTime::now),
    );
    let (router, _) = Api::new(ApiContext::new(store, Arc::new(FakeAuth)))
        .nest("/api/assistant/v1", assistant.routes())
        .into_parts();
    let (_, mut settings) = call(&router, Method::GET, "/settings", "admin", None).await;
    settings["enabled"] = json!({ "claude_code": true, "codex": true });
    let (status, _) = call(&router, Method::PUT, "/settings", "admin", Some(settings)).await;
    assert_eq!(status, StatusCode::OK);
    tokio::time::pause();

    let (status, list) = call(&router, Method::GET, "/providers", "pilot", None).await;
    assert_eq!(status, StatusCode::OK);
    for provider in list["providers"].as_array().unwrap() {
        assert_eq!(
            provider["status"],
            json!({ "state": "unreachable" }),
            "{list}"
        );
    }
    let (status, error) = call(
        &router,
        Method::POST,
        "/turns",
        "pilot",
        Some(json!({
            "utterance": "지금 몇 시야?",
            "conversation_id": null,
            "utc_offset_minutes": 540,
            "context": { "route": "/gcs/ops", "sysid": null, "sortie": null },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{error}");
    assert_eq!(error["code"], "assistant_no_provider");
}

#[tokio::test(start_paused = true)]
async fn cli_output_becomes_a_raw_answer() {
    let rig = fresh();
    let answered = settle(rig.claude.answer(lookup(), None)).await.unwrap();
    assert_eq!(answered.model, "claude-sonnet-5-5");
    assert_eq!(answered.answer, raw_answer());
    let answered = settle(rig.codex.answer(lookup(), None)).await.unwrap();
    assert_eq!(answered.model, "gpt-5.6-terra");
    assert_eq!(answered.answer, raw_answer());

    for result in [
        claude_result(None),
        claude_result(Some(json!({ "reply": null, "facts": 5 }))),
        claude_result(Some(json!("기체가 없습니다."))),
    ] {
        let rig = fresh();
        rig.shell.script(|script| {
            script.claude = OpScript::Answers {
                lines: vec![claude_init(), result.clone()],
                code: 0,
            };
        });
        assert_eq!(
            ask(&*rig.claude, lookup()).await,
            Err(ProviderFailure::BadAnswer),
            "{result}"
        );
    }
    for message in ["기체가 없습니다.", "{\"reply\": null, \"facts\": 5}"] {
        let rig = fresh();
        rig.shell.script(|script| {
            script.codex_exec = OpScript::Answers {
                lines: vec![codex_message(message)],
                code: 0,
            };
        });
        assert_eq!(
            ask(&*rig.codex, lookup()).await,
            Err(ProviderFailure::BadAnswer),
            "{message}"
        );
    }

    let rig = fresh();
    rig.shell
        .script(|script| script.claude = OpScript::LongLine(16 * 1024 * 1024 + 1));
    assert_eq!(
        ask(&*rig.claude, lookup()).await,
        Err(ProviderFailure::BadAnswer),
        "a line over 16 MiB"
    );
    rig.shell.until(|seen| !seen.kills.is_empty()).await;
}

#[tokio::test(start_paused = true)]
async fn the_open_frame_carries_only_typed_slots() {
    for listen in [
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
    ] {
        let rig = rig_on(McpTarget {
            listen,
            http_port: 8000,
        });
        ask(&*rig.claude, lookup()).await.unwrap();
        ask(&*rig.codex, lookup()).await.unwrap();
        let mcp = json!({
            "url": "http://127.0.0.1:8000/api/assistant/v1/mcp",
            "credential": CREDENTIAL,
            "tool_names": TOOLS,
        });
        let claude = rig.shell.seen(|seen| seen.opens("claude_stream"));
        assert_eq!(claude.len(), 1);
        assert_eq!(claude[0]["model"], "claude-sonnet-5-5");
        assert_eq!(claude[0]["system"], INSTRUCTIONS);
        assert_eq!(claude[0]["schema"], ANSWER_SCHEMA);
        assert_eq!(claude[0]["mcp"], mcp, "{listen}");
        let exec = rig.shell.seen(|seen| seen.opens("codex_exec"));
        assert_eq!(exec.len(), 1);
        assert_eq!(exec[0]["model"], "gpt-5.6-terra");
        assert_eq!(exec[0]["mcp"], mcp);
        for probe in rig.shell.seen(|seen| seen.opens("codex_probe")) {
            assert_eq!(
                probe["model"], "gpt-5.6-terra",
                "the probe checks the model sent"
            );
            assert_eq!(probe["mcp"]["tool_names"], json!(TOOLS));
        }
        let rest = frames_without_the_mcp_credential(&rig.shell);
        assert!(
            !rest.contains(CREDENTIAL),
            "the credential is only in mcp.credential: {rest}"
        );
    }

    let rig = fresh();
    let mut image = request(TaskKind::Image, true);
    image.image = Some(TurnImage {
        media_type: ImageMediaType::Png,
        data: "iVBORw0KGgo=".to_owned(),
    });
    ask(&*rig.claude, image).await.unwrap();
    let claude = rig.shell.seen(|seen| seen.opens("claude_stream"));
    assert_eq!(
        claude[0]["model"], "claude-opus-5-5",
        "the image task's default"
    );

    let rig = fresh();
    rig.shell.script(|script| {
        script.codex_probe = probe_shows(&prompt_input(&[]));
        script.claude = OpScript::Answers {
            lines: vec![claude_init(), claude_result(Some(answer()))],
            code: 0,
        };
    });
    ask(&*rig.claude, request(TaskKind::Explain, false))
        .await
        .unwrap();
    ask(&*rig.codex, request(TaskKind::Explain, false))
        .await
        .unwrap();
    let claude = rig.shell.seen(|seen| seen.opens("claude_stream"));
    assert_eq!(claude[0]["mcp"], Value::Null, "a turn without tools");
    assert_eq!(claude[0]["model"], "claude-sonnet-5-5");
    let exec = rig.shell.seen(|seen| seen.opens("codex_exec"));
    assert_eq!(exec[0]["mcp"], Value::Null);
}

#[tokio::test(start_paused = true)]
async fn status_results_map_to_provider_states() {
    let valid = status_ready();
    let mut not_installed = test_vectors()["status_results"]["valid"][1].clone();
    assert_eq!(not_installed["installed"], false);
    let mut logged_out = valid.clone();
    logged_out["logged_in"] = json!(false);
    let mut cases = vec![
        (valid, ProviderStatus::Ready),
        (not_installed.take(), ProviderStatus::NotInstalled),
        (logged_out, ProviderStatus::NotLoggedIn),
    ];
    for invalid in test_vectors()["status_results"]["invalid"]
        .as_array()
        .unwrap()
    {
        cases.push((invalid.clone(), ProviderStatus::Unreachable));
    }
    for (data, expected) in cases {
        let rig = fresh();
        rig.shell.script(|script| {
            script.claude_status = StatusScript::Data(data.clone());
            script.codex_status = StatusScript::Data(data.clone());
        });
        assert_eq!(status_of(&*rig.claude).await, expected, "claude {data}");
        assert_eq!(status_of(&*rig.codex).await, expected, "codex {data}");
    }
}

fn codex_error(message: &Value) -> Vec<String> {
    vec![
        line(&json!({ "type": "thread.started", "thread_id": "t1" })),
        line(&json!({ "type": "error", "message": message.to_string() })),
        line(&json!({ "type": "turn.failed", "error": { "message": message.to_string() } })),
    ]
}

fn codex_text_error(text: &str) -> Vec<String> {
    vec![
        line(&json!({ "type": "error", "message": text })),
        line(&json!({ "type": "turn.failed", "error": { "message": text } })),
    ]
}

#[tokio::test(start_paused = true)]
async fn cli_errors_keep_their_meaning() {
    let limited = ProviderFailure::RateLimited;
    let unreachable = ProviderFailure::Unreachable;
    let claude_cases = [
        (
            vec![
                claude_init(),
                claude_error("Claude AI usage limit reached|1767225600"),
            ],
            1,
            limited,
        ),
        (
            vec![claude_error("Invalid API key · Please run /login")],
            1,
            unreachable,
        ),
        (
            vec![claude_error("OAuth token has expired; authenticate again")],
            1,
            unreachable,
        ),
        (vec![claude_error("No credentials found")], 1, unreachable),
        (vec![claude_error("Please sign in")], 1, unreachable),
        (
            vec![claude_error("Something else went wrong")],
            1,
            unreachable,
        ),
        (vec![claude_init()], 1, unreachable),
        (Vec::new(), 0, unreachable),
    ];
    for (lines, code, expected) in claude_cases {
        let rig = fresh();
        rig.shell.script(|script| {
            script.claude = OpScript::Answers {
                lines: lines.clone(),
                code,
            }
        });
        assert_eq!(
            ask(&*rig.claude, lookup()).await,
            Err(expected),
            "{lines:?}"
        );
    }

    let codex_cases = [
        (
            codex_error(&json!({ "status": 429, "error": { "message": "slow down" } })),
            limited,
        ),
        (
            codex_error(&json!({ "error": { "code": "rate_limit_exceeded", "message": "x" } })),
            limited,
        ),
        (
            codex_error(&json!({ "error": { "type": "usage_limit_reached", "message": "x" } })),
            limited,
        ),
        (
            codex_error(&json!({ "error": { "code": "insufficient_quota", "message": "x" } })),
            limited,
        ),
        (
            codex_text_error("You've hit your usage limit. Try again later."),
            limited,
        ),
        (codex_text_error("Rate limit reached for requests"), limited),
        (
            codex_error(&json!({ "status": 401, "error": { "message": "Unauthorized" } })),
            unreachable,
        ),
        (
            codex_text_error("Not logged in. Please sign in to Codex."),
            unreachable,
        ),
        (
            codex_text_error("stream disconnected before completion"),
            unreachable,
        ),
        (Vec::new(), unreachable),
    ];
    for (lines, expected) in codex_cases {
        let rig = fresh();
        rig.shell.script(|script| {
            script.codex_exec = OpScript::Answers {
                lines: lines.clone(),
                code: 1,
            };
        });
        assert_eq!(ask(&*rig.codex, lookup()).await, Err(expected), "{lines:?}");
    }

    for reason in [
        "not_installed",
        "model_unavailable",
        "timeout",
        "cli_error",
        "spawn_failed",
    ] {
        let rig = fresh();
        rig.shell.script(|script| {
            script.claude = OpScript::Refused(reason);
            script.codex_exec = OpScript::Refused(reason);
        });
        assert_eq!(
            ask(&*rig.claude, lookup()).await,
            Err(unreachable),
            "{reason}"
        );
        assert_eq!(
            ask(&*rig.codex, lookup()).await,
            Err(unreachable),
            "{reason}"
        );

        let rig = fresh();
        rig.shell
            .script(|script| script.codex_probe = OpScript::Refused(reason));
        assert_eq!(
            ask(&*rig.codex, lookup()).await,
            Err(unreachable),
            "probe {reason}"
        );
    }
}
