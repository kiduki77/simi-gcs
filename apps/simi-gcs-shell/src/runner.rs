//! One process op of the bridge: its run dir, its CLI under a kill-on-close Job, and the pump
//! between the CLI's standard streams and the op's stream frames.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use cli_sandbox::bridge::{
    Allowed, BridgeRequest, CATALOG_FILE, CHUNK_BYTES, Cli, FixedCommand, Launch, PROBE_HOME_DIR,
    Plan, ServerFrame, Spawned, plan, spawn,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until};

use crate::account::version_of;
use crate::codex_catalog::{catalog_sha, pin_catalog};
use crate::locator::{LocateEnv, locate};

/// Every op's run dir under the run root starts with this.
pub const RUN_DIR_PREFIX: &str = "run-";
/// The CLI's working directory inside its run dir. It is empty, so a CLI finds no project there.
const WORK_DIR: &str = "work";
/// How long a setup command (version, catalog) may take.
const SETUP_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a grandchild may keep the CLI's output open after the CLI exited.
const EXIT_GRACE: Duration = Duration::from_secs(2);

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

impl RunContext {
    pub(crate) fn locate(&self, cli: Cli) -> Option<PathBuf> {
        locate(cli, &*self.locate)
    }

    /// The only way the shell starts a process.
    pub(crate) fn spawn(
        &self,
        exe: &Path,
        launch: Launch<'_>,
        cwd: Option<&Path>,
    ) -> io::Result<Spawned> {
        if let Some(hook) = &self.on_spawn {
            hook(exe);
        }
        spawn(exe, launch, cwd)
    }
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

impl StreamIo {
    async fn emit(&self, frame: ServerFrame) -> bool {
        self.frames.send(frame).await.is_ok()
    }

    async fn refuse(&self, reason: &str) {
        self.emit(ServerFrame::Refused {
            s: self.s,
            reason: reason.to_owned(),
        })
        .await;
    }
}

/// The output and exit code of a short fixed command.
pub struct Short {
    pub stdout: String,
    pub code: Option<i32>,
}

/// Runs a fixed command to its end with its stdin closed. Past `timeout` its tree is killed.
pub async fn run_short(
    context: &RunContext,
    exe: &Path,
    command: FixedCommand,
    cwd: Option<&Path>,
    timeout: Duration,
) -> io::Result<Short> {
    let mut spawned = context.spawn(exe, Launch::Fixed(command), cwd)?;
    drop(spawned.child.stdin.take());
    let mut stdout = spawned.child.stdout.take();
    let mut stderr = spawned.child.stderr.take();
    let child = &mut spawned.child;
    let finished = tokio::time::timeout(timeout, async move {
        let mut out = Vec::new();
        let read_out = async {
            if let Some(pipe) = stdout.as_mut() {
                let _ = pipe.read_to_end(&mut out).await;
            }
        };
        let read_err = async {
            if let Some(pipe) = stderr.as_mut() {
                let _ = tokio::io::copy(pipe, &mut tokio::io::sink()).await;
            }
        };
        let ((), (), status) = tokio::join!(read_out, read_err, child.wait());
        status.map(|status| (out, status.code()))
    })
    .await;
    match finished {
        Ok(Ok((out, code))) => Ok(Short {
            stdout: String::from_utf8_lossy(&out).into_owned(),
            code,
        }),
        Ok(Err(error)) => Err(error),
        Err(_) => {
            spawned.tree.terminate();
            let _ = spawned.child.start_kill();
            Err(io::ErrorKind::TimedOut.into())
        }
    }
}

static RUN_COUNTER: AtomicU64 = AtomicU64::new(0);

fn new_run_dir(root: &Path) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    root.join(format!(
        "{RUN_DIR_PREFIX}{}-{}-{stamp}",
        std::process::id(),
        RUN_COUNTER.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Deletes every run dir an earlier shell left under `root`. One may hold an MCP bearer.
pub fn sweep_run_dirs(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(RUN_DIR_PREFIX)
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Runs a `claude_stream`, `codex_exec` or `codex_probe` op to its end, then deletes its run dir.
pub async fn run_process_op(request: BridgeRequest, context: &RunContext, mut io: StreamIo) {
    let run_dir = new_run_dir(&context.run_root);
    let plan = match plan(&request, &context.allowed, &run_dir) {
        Ok(plan) => plan,
        Err(reason) => return io.refuse(&reason).await,
    };
    let Some(exe) = context.locate(plan.cli()) else {
        return io.refuse("not_installed").await;
    };
    if let Err(reason) = run_in(&exe, &plan, &run_dir, context, &mut io).await {
        io.refuse(reason).await;
    }
    let _ = std::fs::remove_dir_all(&run_dir);
}

fn prepare_dirs(run_dir: &Path, plan: &Plan) -> io::Result<()> {
    std::fs::create_dir_all(run_dir.join(WORK_DIR))?;
    if plan.env().iter().any(|(key, _)| key == "CODEX_HOME") {
        std::fs::create_dir_all(run_dir.join(PROBE_HOME_DIR))?;
    }
    for file in plan.files() {
        std::fs::write(run_dir.join(file.name), &file.content)?;
    }
    Ok(())
}

/// Codex's version, and the digest of its catalog pinned to `model`, written into the run dir.
/// The catalog is read fresh each time, so a changed CLI is seen at once.
async fn prepare_codex(
    exe: &Path,
    model: &str,
    run_dir: &Path,
    context: &RunContext,
) -> Result<(Option<String>, String), &'static str> {
    let work = run_dir.join(WORK_DIR);
    let failed = |error: io::Error| {
        if error.kind() == io::ErrorKind::TimedOut {
            "timeout"
        } else {
            "cli_error"
        }
    };
    let version = run_short(
        context,
        exe,
        FixedCommand::Version,
        Some(&work),
        SETUP_TIMEOUT,
    )
    .await
    .map_err(failed)?;
    let models = run_short(
        context,
        exe,
        FixedCommand::CodexDebugModels,
        Some(&work),
        SETUP_TIMEOUT,
    )
    .await
    .map_err(failed)?;
    if models.code != Some(0) {
        return Err("cli_error");
    }
    let catalog = pin_catalog(&models.stdout, model).ok_or("model_unavailable")?;
    std::fs::write(run_dir.join(CATALOG_FILE), &catalog).map_err(|_| "cli_error")?;
    let version = version_of(Cli::Codex, &version.stdout, version.code);
    Ok((version, catalog_sha(&catalog)))
}

async fn run_in(
    exe: &Path,
    plan: &Plan,
    run_dir: &Path,
    context: &RunContext,
    io: &mut StreamIo,
) -> Result<(), &'static str> {
    prepare_dirs(run_dir, plan).map_err(|_| "spawn_failed")?;
    let (cli_version, catalog_sha) = match plan.pin_catalog_for() {
        Some(model) => {
            let (version, sha) = prepare_codex(exe, model, run_dir, context).await?;
            (version, Some(sha))
        }
        None => (None, None),
    };
    let mut spawned = context
        .spawn(exe, Launch::Planned(plan), Some(&run_dir.join(WORK_DIR)))
        .map_err(|_| "spawn_failed")?;
    let started = ServerFrame::Started {
        s: io.s,
        cli_version,
        catalog_sha,
    };
    if !io.emit(started).await {
        spawned.tree.terminate();
    }
    pump(spawned, io).await;
    Ok(())
}

/// The first `max` bytes of `bytes`, or fewer so a UTF-8 character is not cut.
fn utf8_cut(bytes: &[u8], max: usize) -> usize {
    if bytes.len() <= max {
        return bytes.len();
    }
    let mut cut = max;
    while cut > 0 && (bytes[cut] & 0xC0) == 0x80 {
        cut -= 1;
    }
    cut
}

/// Splits stdout into lines. A whole line comes out with `eol`; text past [`CHUNK_BYTES`] with no
/// line end comes out on a UTF-8 boundary without it.
pub fn split_lines(pending: &mut Vec<u8>, chunk: &[u8]) -> Vec<(String, bool)> {
    pending.extend_from_slice(chunk);
    let mut out = Vec::new();
    while let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
        let mut line: Vec<u8> = pending.drain(..=end).collect();
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        let mut rest = &line[..];
        while rest.len() > CHUNK_BYTES {
            let cut = utf8_cut(rest, CHUNK_BYTES);
            out.push((String::from_utf8_lossy(&rest[..cut]).into_owned(), false));
            rest = &rest[cut..];
        }
        out.push((String::from_utf8_lossy(rest).into_owned(), true));
    }
    while pending.len() > CHUNK_BYTES {
        let cut = utf8_cut(pending, CHUNK_BYTES);
        let head: Vec<u8> = pending.drain(..cut).collect();
        out.push((String::from_utf8_lossy(&head).into_owned(), false));
    }
    out
}

async fn read_some<R: AsyncRead + Unpin>(pipe: &mut Option<R>, buffer: &mut [u8]) -> usize {
    match pipe {
        Some(pipe) => pipe.read(buffer).await.unwrap_or(0),
        None => 0,
    }
}

/// Moves the CLI's output into frames and the connection's stdin into the CLI, until the CLI and
/// everything holding its output are gone. A kill, a closed control channel or a lost connection
/// ends the whole tree.
async fn pump(spawned: Spawned, io: &mut StreamIo) {
    let Spawned {
        mut child,
        mut tree,
    } = spawned;
    let s = io.s;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let mut stdin = child.stdin.take();
    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<Option<String>>();
    // A CLI that does not read its stdin must not stop its output from being read.
    let writer = tokio::spawn(async move {
        while let Some(Some(data)) = stdin_rx.recv().await {
            let Some(pipe) = stdin.as_mut() else {
                break;
            };
            if pipe.write_all(data.as_bytes()).await.is_err() {
                break;
            }
        }
        drop(stdin.take());
    });
    let mut out_buffer = vec![0u8; 64 * 1024];
    let mut err_buffer = vec![0u8; 16 * 1024];
    let mut pending = Vec::new();
    let mut out_done = stdout.is_none();
    let mut err_done = stderr.is_none();
    let mut control_open = true;
    let mut killed = false;
    let mut gone = false;
    let mut status: Option<Option<i32>> = None;
    let mut grace: Option<Instant> = None;
    while !(out_done && err_done && status.is_some()) {
        let mut frames = Vec::new();
        let mut kill = false;
        tokio::select! {
            read = read_some(&mut stdout, &mut out_buffer), if !out_done => {
                if read > 0 {
                    frames.extend(
                        split_lines(&mut pending, &out_buffer[..read])
                            .into_iter()
                            .map(|(data, eol)| ServerFrame::Out { s, data, eol }),
                    );
                } else {
                    out_done = true;
                    if !pending.is_empty() {
                        let data = String::from_utf8_lossy(&std::mem::take(&mut pending)).into_owned();
                        frames.push(ServerFrame::Out { s, data, eol: true });
                    }
                }
            }
            read = read_some(&mut stderr, &mut err_buffer), if !err_done => {
                if read > 0 {
                    let data = String::from_utf8_lossy(&err_buffer[..read]).into_owned();
                    frames.push(ServerFrame::Err { s, data });
                } else {
                    err_done = true;
                }
            }
            exited = child.wait(), if status.is_none() => {
                status = Some(exited.ok().and_then(|exit| exit.code()));
                grace = Some(Instant::now() + EXIT_GRACE);
            }
            () = sleep_until(grace.unwrap_or_else(Instant::now)), if grace.is_some() => {
                grace = None;
                tree.terminate();
            }
            control = io.control.recv(), if control_open => match control {
                Some(Control::Stdin(data)) => {
                    let _ = stdin_tx.send(Some(data));
                }
                Some(Control::CloseStdin) => {
                    let _ = stdin_tx.send(None);
                }
                Some(Control::Kill) => kill = true,
                None => {
                    control_open = false;
                    kill = true;
                }
            },
        }
        for frame in frames {
            if !gone && !io.emit(frame).await {
                gone = true;
                kill = true;
            }
        }
        if kill {
            killed = true;
            tree.terminate();
            let _ = child.start_kill();
        }
    }
    drop(stdin_tx);
    let _ = writer.await;
    tree.terminate();
    if !gone {
        io.emit(ServerFrame::Exit {
            s,
            code: status.flatten(),
            killed,
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_lines_come_out_with_their_end_and_a_partial_line_waits() {
        let mut pending = Vec::new();
        assert_eq!(
            split_lines(&mut pending, b"one\r\ntwo\nthr"),
            vec![("one".to_owned(), true), ("two".to_owned(), true)]
        );
        assert_eq!(pending, b"thr");
        assert_eq!(
            split_lines(&mut pending, b"ee\n"),
            vec![("three".to_owned(), true)]
        );
        assert!(pending.is_empty());
    }

    #[test]
    fn a_long_line_is_cut_on_a_utf8_boundary_below_the_chunk_size() {
        let mut pending = Vec::new();
        let line = "가".repeat(CHUNK_BYTES / 3 + 10);
        let pieces = split_lines(&mut pending, format!("{line}\n").as_bytes());
        assert!(pieces.iter().all(|(piece, _)| piece.len() <= CHUNK_BYTES));
        assert_eq!(
            pieces
                .iter()
                .map(|(piece, _)| piece.as_str())
                .collect::<String>(),
            line
        );
        assert_eq!(
            pieces.iter().map(|(_, eol)| *eol).collect::<Vec<_>>(),
            vec![false, true]
        );
        let open = split_lines(&mut pending, "나".repeat(CHUNK_BYTES / 3 + 10).as_bytes());
        assert_eq!(open.len(), 1);
        assert!(!open[0].1 && open[0].0.len() <= CHUNK_BYTES);
    }
}
