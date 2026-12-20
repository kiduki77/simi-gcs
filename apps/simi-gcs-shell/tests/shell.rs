//! The shell's side of the bridge: its pipe, its CLI locator, and the processes and run dirs of
//! its ops. Windows-only unless a test says otherwise.

use std::path::{Path, PathBuf};

use cli_sandbox::bridge::Cli;
use simi_gcs_shell::locator::{LocateEnv, locate};
use simi_gcs_shell::pipe::{debug_sddl, pipe_sddl, service_sid};

/// A PATH and a home whose files are exactly `files`.
struct FakeEnv {
    dirs: Vec<PathBuf>,
    files: Vec<PathBuf>,
}

impl LocateEnv for FakeEnv {
    fn path_dirs(&self) -> Vec<PathBuf> {
        self.dirs.clone()
    }

    fn home(&self) -> Option<PathBuf> {
        Some(PathBuf::from(r"C:\Users\pilot"))
    }

    fn is_file(&self, path: &Path) -> bool {
        self.files.iter().any(|file| file == path)
    }
}

const CODEX_VENDOR_EXE: &str = r"node_modules\@openai\codex\node_modules\@openai\codex-win32-x64\vendor\x86_64-pc-windows-msvc\bin\codex.exe";

#[test]
fn a_script_shim_is_never_run() {
    let npm = PathBuf::from(r"C:\npm");
    let env = FakeEnv {
        dirs: vec![npm.clone()],
        files: vec![npm.join("claude.cmd"), npm.join("claude.bat")],
    };
    assert_eq!(
        locate(Cli::Claude, &env),
        None,
        "a shim alone is not installed"
    );

    let vendor = npm.join(CODEX_VENDOR_EXE);
    let env = FakeEnv {
        dirs: vec![npm.clone()],
        files: vec![npm.join("codex.cmd")],
    };
    assert_eq!(locate(Cli::Codex, &env), None);
    let env = FakeEnv {
        dirs: vec![npm.clone()],
        files: vec![npm.join("codex.cmd"), vendor.clone()],
    };
    assert_eq!(
        locate(Cli::Codex, &env),
        Some(vendor),
        "the vendor exe beside the shim, never the shim"
    );
}

const TRUSTED_INSTALLER_SID: &str =
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";
/// `sc.exe showsid SimiGCS`, run once on Windows 11.
const SIMI_GCS_SID: &str = "S-1-5-80-4150614476-1324284405-4281217620-287472893-98211012";

#[test]
fn service_sid_is_computed_from_the_name() {
    assert_eq!(service_sid("TrustedInstaller"), TRUSTED_INSTALLER_SID);
    assert_eq!(service_sid("SimiGCS"), SIMI_GCS_SID);
    assert_eq!(
        service_sid(simi_gcs_shell::pipe::SERVICE_NAME),
        SIMI_GCS_SID
    );

    if cfg!(windows) {
        let output = std::process::Command::new("sc.exe")
            .args(["showsid", "TrustedInstaller"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        let shown = text
            .split_whitespace()
            .find(|word| word.starts_with("S-1-5-80-"))
            .unwrap_or_else(|| panic!("sc.exe showsid printed no SID: {text}"));
        assert_eq!(service_sid("TrustedInstaller"), shown);
    }
}

#[test]
fn the_pipe_dacl_is_exact() {
    assert_eq!(
        pipe_sddl(SIMI_GCS_SID),
        format!("D:P(A;;0x12019f;;;{SIMI_GCS_SID})(A;;0x12019f;;;OW)"),
        "release: protected; read and write for the service and the shell's own account only"
    );
    assert_eq!(
        pipe_sddl(TRUSTED_INSTALLER_SID),
        format!("D:P(A;;0x12019f;;;{TRUSTED_INSTALLER_SID})(A;;0x12019f;;;OW)")
    );
    assert_eq!(debug_sddl(), "D:P(A;;0x12019f;;;OW)");
}

#[cfg(windows)]
mod windows {
    use std::collections::BTreeSet;
    use std::ffi::OsStr;
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use cli_sandbox::bridge::{
        Allowed, BridgeRequest, ClientFrame, McpRequest, PROTOCOL_VERSION, ServerFrame,
        decode_server_frame, encode_client_frame, read_frame,
    };
    use serde_json::{Value, json};
    use simi_gcs_shell::pipe::{BridgeContext, create_listener, serve};
    use simi_gcs_shell::runner::{
        Control, RUN_DIR_PREFIX, RunContext, StreamIo, run_process_op, sweep_run_dirs,
    };
    use sysinfo::{Pid, ProcessesToUpdate, System};
    use tempfile::TempDir;
    use tokio::io::AsyncWriteExt;
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, ServerOptions};
    use tokio::sync::mpsc;

    use super::*;

    /// How often a wait for an outside condition looks again. A wait has no deadline.
    const LOOK_AGAIN: Duration = Duration::from_millis(20);
    const ERROR_PIPE_BUSY: i32 = 231;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const WRITE_DAC: u32 = 0x0004_0000;

    fn pipe_name(test: &str) -> String {
        format!(
            r"\\.\pipe\simi-gcs-shell-test-{test}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
    }

    /// A PATH holding only `dir`.
    struct PathEnv(PathBuf);

    impl LocateEnv for PathEnv {
        fn path_dirs(&self) -> Vec<PathBuf> {
            vec![self.0.clone()]
        }

        fn home(&self) -> Option<PathBuf> {
            None
        }

        fn is_file(&self, path: &Path) -> bool {
            path.is_file()
        }
    }

    /// A folder whose `claude.exe` and `codex.exe` are copies of `cmd.exe`. Started with a CLI's
    /// argv, `cmd.exe` ignores it and runs what its stdin says.
    fn fake_clis() -> TempDir {
        let dir = TempDir::new().unwrap();
        let cmd = PathBuf::from(std::env::var("SystemRoot").unwrap())
            .join("System32")
            .join("cmd.exe");
        for name in ["claude.exe", "codex.exe"] {
            std::fs::copy(&cmd, dir.path().join(name)).unwrap();
        }
        dir
    }

    fn run_context(bin: &Path, run_root: &Path) -> RunContext {
        RunContext {
            allowed: Allowed { gcs_port: 8000 },
            run_root: run_root.to_owned(),
            locate: Arc::new(PathEnv(bin.to_owned())),
            on_spawn: None,
        }
    }

    const CREDENTIAL: &str = "cccccccccccccccccccccccccccccccc";

    fn claude_stream(mcp: bool) -> BridgeRequest {
        BridgeRequest::ClaudeStream {
            model: "claude-sonnet-5-5".into(),
            system: "You answer in JSON.".into(),
            schema: "{\"type\": \"object\"}".into(),
            mcp: mcp.then(|| McpRequest {
                url: "http://127.0.0.1:8000/api/assistant/v1/mcp".into(),
                credential: CREDENTIAL.into(),
                tool_names: vec!["ops_list_vehicles".into()],
            }),
        }
    }

    struct Op {
        frames: mpsc::Receiver<ServerFrame>,
        control: mpsc::UnboundedSender<Control>,
        task: tokio::task::JoinHandle<()>,
    }

    fn start_op(request: BridgeRequest, context: RunContext) -> Op {
        let (frames_tx, frames) = mpsc::channel(64);
        let (control, control_rx) = mpsc::unbounded_channel();
        let io = StreamIo {
            s: 7,
            frames: frames_tx,
            control: control_rx,
        };
        let task = tokio::spawn(async move { run_process_op(request, &context, io).await });
        Op {
            frames,
            control,
            task,
        }
    }

    impl Op {
        async fn next(&mut self) -> ServerFrame {
            self.frames.recv().await.expect("the op ended its stream")
        }

        async fn started(&mut self) {
            let frame = self.next().await;
            assert!(
                matches!(frame, ServerFrame::Started { s: 7, .. }),
                "{frame:?}"
            );
        }

        /// Every frame up to and including the stream's `exit`.
        async fn until_exit(&mut self) -> ServerFrame {
            loop {
                match self.next().await {
                    frame @ ServerFrame::Exit { .. } => return frame,
                    ServerFrame::Out { .. } | ServerFrame::Err { .. } => {}
                    frame => panic!("unexpected {frame:?}"),
                }
            }
        }

        fn send(&self, line: &str) {
            self.control.send(Control::Stdin(line.into())).unwrap();
        }
    }

    /// A process, told apart from a later one with the same id.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Proc {
        pid: Pid,
        started: u64,
    }

    fn processes() -> System {
        let mut system = System::new();
        system.refresh_processes(ProcessesToUpdate::All, true);
        system
    }

    fn alive(process: Proc) -> bool {
        processes()
            .process(process.pid)
            .is_some_and(|found| found.start_time() == process.started)
    }

    async fn gone(process: Proc) {
        while alive(process) {
            tokio::time::sleep(LOOK_AGAIN).await;
        }
    }

    /// The `PING.EXE` the fake CLI in `bin` started, once it runs.
    async fn ping_of(bin: &Path) -> Proc {
        let folder = bin.file_name().unwrap();
        let is_fake_cli = |exe: &Path| {
            exe.file_name() == Some(OsStr::new("claude.exe"))
                && exe.parent().and_then(Path::file_name) == Some(folder)
        };
        loop {
            let system = processes();
            let parents: BTreeSet<Pid> = system
                .processes()
                .iter()
                .filter(|(_, process)| process.exe().is_some_and(is_fake_cli))
                .map(|(pid, _)| *pid)
                .collect();
            let ping = system.processes().iter().find(|(_, process)| {
                process.name().eq_ignore_ascii_case(OsStr::new("PING.EXE"))
                    && process
                        .parent()
                        .is_some_and(|parent| parents.contains(&parent))
            });
            if let Some((pid, process)) = ping {
                return Proc {
                    pid: *pid,
                    started: process.start_time(),
                };
            }
            tokio::time::sleep(LOOK_AGAIN).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn kill_or_lost_connection_ends_the_tree() {
        let bin = fake_clis();
        let runs = TempDir::new().unwrap();

        let mut op = start_op(claude_stream(false), run_context(bin.path(), runs.path()));
        op.started().await;
        op.send("ping -t 127.0.0.1\r\n");
        let ping = ping_of(bin.path()).await;
        op.control.send(Control::Kill).unwrap();
        let exit = op.until_exit().await;
        assert!(
            matches!(
                exit,
                ServerFrame::Exit {
                    s: 7,
                    killed: true,
                    ..
                }
            ),
            "{exit:?}"
        );
        op.task.await.unwrap();
        gone(ping).await;

        let mut op = start_op(claude_stream(false), run_context(bin.path(), runs.path()));
        op.started().await;
        op.send("ping -t 127.0.0.1\r\n");
        let ping = ping_of(bin.path()).await;
        let Op {
            frames,
            control,
            task,
        } = op;
        drop(frames);
        drop(control);
        task.await.unwrap();
        gone(ping).await;

        let mut op = start_op(claude_stream(false), run_context(bin.path(), runs.path()));
        op.started().await;
        op.send("start /b ping -t 127.0.0.1\r\n");
        let ping = ping_of(bin.path()).await;
        op.send("exit 3\r\n");
        let exit = op.until_exit().await;
        assert!(
            matches!(
                exit,
                ServerFrame::Exit {
                    s: 7,
                    code: Some(3),
                    ..
                }
            ),
            "the CLI exited and the grandchild holding its output ran out of grace: {exit:?}"
        );
        op.task.await.unwrap();
        gone(ping).await;
    }

    fn run_dirs(root: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(RUN_DIR_PREFIX)
            })
            .map(|entry| entry.path())
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_dirs_never_outlive_their_op() {
        let bin = fake_clis();
        let runs = TempDir::new().unwrap();

        let mut op = start_op(claude_stream(true), run_context(bin.path(), runs.path()));
        op.started().await;
        let made = run_dirs(runs.path());
        assert_eq!(made.len(), 1, "{made:?}");
        let mcp = std::fs::read_to_string(made[0].join("mcp.json")).unwrap();
        assert!(mcp.contains(CREDENTIAL), "the run dir holds the bearer");
        op.send("exit 0\r\n");
        op.control.send(Control::CloseStdin).unwrap();
        op.until_exit().await;
        op.task.await.unwrap();
        assert_eq!(
            run_dirs(runs.path()),
            Vec::<PathBuf>::new(),
            "an op that ends"
        );

        let mut op = start_op(claude_stream(true), run_context(bin.path(), runs.path()));
        op.started().await;
        assert_eq!(run_dirs(runs.path()).len(), 1);
        op.control.send(Control::Kill).unwrap();
        op.until_exit().await;
        op.task.await.unwrap();
        assert_eq!(run_dirs(runs.path()), Vec::<PathBuf>::new(), "a killed op");

        let broken = TempDir::new().unwrap();
        std::fs::write(broken.path().join("claude.exe"), "not a program").unwrap();
        let mut op = start_op(claude_stream(true), run_context(broken.path(), runs.path()));
        let refused = op.next().await;
        assert!(
            matches!(refused, ServerFrame::Refused { s: 7, .. }),
            "{refused:?}"
        );
        op.task.await.unwrap();
        assert_eq!(run_dirs(runs.path()), Vec::<PathBuf>::new(), "a refused op");

        let left = runs.path().join("run-1234-0-99");
        std::fs::create_dir_all(left.join("work")).unwrap();
        std::fs::write(left.join("mcp.json"), CREDENTIAL).unwrap();
        let other = runs.path().join("keep");
        std::fs::create_dir_all(&other).unwrap();
        sweep_run_dirs(runs.path());
        assert!(!left.exists(), "a run dir a crashed shell left");
        assert!(other.exists(), "only run dirs are swept");
    }

    async fn connect(name: &str) -> NamedPipeClient {
        loop {
            match ClientOptions::new().open(name) {
                Ok(client) => return client,
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    tokio::time::sleep(LOOK_AGAIN).await;
                }
                Err(error) => panic!("{name}: {error}"),
            }
        }
    }

    async fn send(client: &mut NamedPipeClient, frame: ClientFrame) {
        client
            .write_all(&encode_client_frame(&frame).unwrap())
            .await
            .unwrap();
    }

    async fn receive(client: &mut NamedPipeClient) -> ServerFrame {
        let body = read_frame(client)
            .await
            .unwrap()
            .expect("the shell closed the connection");
        decode_server_frame(&body).unwrap()
    }

    fn served(run: RunContext) -> Arc<BridgeContext> {
        Arc::new(BridgeContext {
            shell_version: "0.1.0".into(),
            user: "pilot".into(),
            run,
        })
    }

    async fn greet(client: &mut NamedPipeClient) {
        send(
            client,
            ClientFrame::Hello {
                v: PROTOCOL_VERSION,
            },
        )
        .await;
        assert_eq!(
            receive(client).await,
            ServerFrame::Hello {
                v: PROTOCOL_VERSION,
                shell: "0.1.0".into(),
                user: "pilot".into(),
            }
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cli_allowlist_rejects_unlisted() {
        let bin = fake_clis();
        let runs = TempDir::new().unwrap();
        let spawns = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&spawns);
        let mut run = run_context(bin.path(), runs.path());
        run.on_spawn = Some(Arc::new(move |_: &Path| {
            counted.fetch_add(1, Ordering::SeqCst);
        }));
        let name = pipe_name("allowlist");
        let listener = create_listener(&name, &debug_sddl()).unwrap();
        tokio::spawn(serve(listener, served(run)));

        let mut client = connect(&name).await;
        greet(&mut client).await;
        send(
            &mut client,
            ClientFrame::Open {
                s: 1,
                request: json!({ "op": "run", "argv": ["calc.exe"] }),
            },
        )
        .await;
        assert_eq!(
            receive(&mut client).await,
            ServerFrame::Refused {
                s: 1,
                reason: "unknown_request".into(),
            }
        );
        send(
            &mut client,
            ClientFrame::Open {
                s: 2,
                request: json!({ "op": "codex_exec", "model": "--settings", "mcp": null }),
            },
        )
        .await;
        assert_eq!(
            receive(&mut client).await,
            ServerFrame::Refused {
                s: 2,
                reason: "invalid_argument:model".into(),
            }
        );
        assert_eq!(spawns.load(Ordering::SeqCst), 0, "nothing started");

        send(
            &mut client,
            ClientFrame::Open {
                s: 3,
                request: json!({ "op": "status", "cli": "claude" }),
            },
        )
        .await;
        let status = receive(&mut client).await;
        assert!(
            matches!(&status, ServerFrame::Result { s: 3, data } if data.get("installed") == Some(&Value::Bool(true))),
            "the connection still serves: {status:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_instance_cannot_be_made() {
        let name = pipe_name("second");
        let _first = create_listener(&name, &debug_sddl()).unwrap();
        assert!(
            create_listener(&name, &debug_sddl()).is_err(),
            "a second shell gets no bridge"
        );

        let squatted = pipe_name("squatter");
        let _squatter = ServerOptions::new().create(&squatted).unwrap();
        assert!(
            create_listener(&squatted, &debug_sddl()).is_err(),
            "a name another process made first is never shared"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_reconnecting_client_is_served() {
        let bin = fake_clis();
        let runs = TempDir::new().unwrap();
        let name = pipe_name("reconnect");
        let listener = create_listener(&name, &debug_sddl()).unwrap();
        tokio::spawn(serve(
            listener,
            served(run_context(bin.path(), runs.path())),
        ));

        let mut first = connect(&name).await;
        greet(&mut first).await;
        drop(first);

        let _silent = connect(&name).await;
        let mut next = connect(&name).await;
        greet(&mut next).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_operator_cannot_rewrite_the_pipe_dacl() {
        let name = pipe_name("dacl");
        let _listener = create_listener(&name, &pipe_sddl(TRUSTED_INSTALLER_SID))
            .expect("the release DACL makes a pipe");
        let error = OpenOptions::new()
            .access_mode(WRITE_DAC)
            .open(&name)
            .expect_err("OWNER RIGHTS takes the owner's implicit WRITE_DAC away");
        assert_eq!(error.raw_os_error(), Some(ERROR_ACCESS_DENIED));
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(&name)
            .expect("the shell's own account reads and writes the pipe");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_listener_keeps_accepting_under_the_service_dacl() {
        let bin = fake_clis();
        let runs = TempDir::new().unwrap();
        let name = pipe_name("release-dacl");
        let listener = create_listener(&name, &pipe_sddl(TRUSTED_INSTALLER_SID)).unwrap();
        tokio::spawn(serve(
            listener,
            served(run_context(bin.path(), runs.path())),
        ));

        let mut first = connect(&name).await;
        greet(&mut first).await;
        drop(first);

        let mut second = connect(&name).await;
        greet(&mut second).await;
        let mut third = connect(&name).await;
        greet(&mut third).await;
    }
}
