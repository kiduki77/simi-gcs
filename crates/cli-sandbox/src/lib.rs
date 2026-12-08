//! Runs one of this program's own subcommands as a child process held to a
//! memory cap and a time limit, and killed with its parent.
//!
//! The parent spawns the child, applies the limits, then writes `go` on the
//! child's stdin. The child calls [`child::wait_for_go`] before it touches
//! any input, so no untrusted byte is read before the limits hold.
//!
//! - Windows: a Job Object (`processkit`) created before the child runs. Its
//!   memory cap counts committed memory, and `KILL_ON_JOB_CLOSE` ends the
//!   child when the parent's handle closes, crash included.
//! - Linux: `prlimit` on the child's pid sets `RLIMIT_AS`, `RLIMIT_CPU`, and
//!   `RLIMIT_CORE`. The child exits when its stdin reaches end of file, which
//!   happens when the parent dies.
//! - Both: the parent kills the child at the wall-clock limit.

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

pub mod child;

/// What the child may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Committed memory on Windows, address space on Linux.
    pub memory_bytes: u64,
    /// Wall-clock time from spawn to exit. On Linux it also caps CPU time.
    pub wall_time: Duration,
    /// Bytes of stdout the parent keeps. More is a failure.
    pub stdout_bytes: usize,
}

/// Why a child run produced no output.
#[derive(Debug)]
pub enum Failure {
    /// The subcommand is not on the allowlist. Nothing was spawned.
    NotAllowed(String),
    /// The child could not be started or limited. Nothing ran.
    Spawn(io::Error),
    Timeout,
    MemoryLimit,
    StdoutTooLarge,
    /// The child exited non-zero or died, for a reason other than a limit.
    Crashed {
        code: Option<i32>,
        stderr_tail: String,
    },
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::NotAllowed(subcommand) => {
                write!(f, "subcommand {subcommand:?} is not allowed")
            }
            Failure::Spawn(error) => write!(f, "could not start the child: {error}"),
            Failure::Timeout => f.write_str("the child ran out of time"),
            Failure::MemoryLimit => f.write_str("the child ran out of memory"),
            Failure::StdoutTooLarge => f.write_str("the child wrote too much output"),
            Failure::Crashed { code, stderr_tail } => {
                write!(f, "the child failed (exit code {code:?}): {stderr_tail}")
            }
        }
    }
}

impl std::error::Error for Failure {}

/// Rust's default allocation error handler prints this before it aborts.
const ALLOCATION_FAILED: &str = "memory allocation of ";
const STDERR_BYTES: usize = 16 * 1024;

/// A program and the subcommands of it a caller may run. Only this program
/// with one of these first arguments is ever spawned.
#[derive(Debug, Clone)]
pub struct Sandbox {
    program: PathBuf,
    allowed: &'static [&'static str],
}

impl Sandbox {
    pub fn new(program: PathBuf, allowed: &'static [&'static str]) -> Sandbox {
        Sandbox { program, allowed }
    }

    /// The running executable itself.
    pub fn current_exe(allowed: &'static [&'static str]) -> io::Result<Sandbox> {
        Ok(Sandbox::new(std::env::current_exe()?, allowed))
    }

    /// Runs `program subcommand args..` under `limits` and returns its stdout
    /// when it exits with status 0.
    pub async fn run(
        &self,
        subcommand: &str,
        args: &[OsString],
        limits: Limits,
    ) -> Result<Vec<u8>, Failure> {
        if !self.allowed.contains(&subcommand) {
            return Err(Failure::NotAllowed(subcommand.to_owned()));
        }
        let mut command = Command::new(&self.program);
        command
            .arg(subcommand)
            .args(args)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        if let Some(root) = std::env::var_os("SystemRoot") {
            command.env("SystemRoot", root);
        }
        let (mut child, _guard) = platform::spawn(command, limits).map_err(Failure::Spawn)?;
        let mut stdin = child.stdin.take().expect("stdin is piped");
        if let Err(error) = stdin.write_all(b"go\n").await {
            let _ = child.kill().await;
            return Err(Failure::Spawn(error));
        }
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        let finished = tokio::time::timeout(limits.wall_time, async {
            let (stdout, stderr, status) = tokio::join!(
                read_capped(stdout, limits.stdout_bytes),
                read_capped(stderr, STDERR_BYTES),
                child.wait()
            );
            (stdout, stderr, status)
        })
        .await;
        // Held open until here: the child exits when its stdin closes.
        drop(stdin);
        let Ok((stdout, stderr, status)) = finished else {
            let _ = child.kill().await;
            return Err(Failure::Timeout);
        };
        let status = status.map_err(Failure::Spawn)?;
        let (stdout, stdout_overflow) = stdout.map_err(Failure::Spawn)?;
        let (stderr, _) = stderr.map_err(Failure::Spawn)?;
        judge(status, stdout, stdout_overflow, &stderr)
    }
}

fn judge(
    status: ExitStatus,
    stdout: Vec<u8>,
    stdout_overflow: bool,
    stderr: &[u8],
) -> Result<Vec<u8>, Failure> {
    let stderr = String::from_utf8_lossy(stderr);
    if status.success() {
        return if stdout_overflow {
            Err(Failure::StdoutTooLarge)
        } else {
            Ok(stdout)
        };
    }
    if stderr.contains(ALLOCATION_FAILED)
        || status.code() == Some(i32::from(child::EXIT_OUT_OF_MEMORY))
    {
        return Err(Failure::MemoryLimit);
    }
    if platform::hit_cpu_limit(status) {
        return Err(Failure::Timeout);
    }
    let tail_start = stderr.len().saturating_sub(1000);
    let tail_start = (tail_start..stderr.len())
        .find(|&i| stderr.is_char_boundary(i))
        .unwrap_or(stderr.len());
    Err(Failure::Crashed {
        code: status.code(),
        stderr_tail: stderr[tail_start..].to_owned(),
    })
}

/// Reads to end of file, keeping at most `cap` bytes. The flag says whether
/// more came.
async fn read_capped<R: AsyncRead + Unpin>(
    mut reader: R,
    cap: usize,
) -> io::Result<(Vec<u8>, bool)> {
    let mut kept = Vec::new();
    let mut buffer = [0u8; 8192];
    let mut overflow = false;
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            return Ok((kept, overflow));
        }
        let room = cap.saturating_sub(kept.len());
        kept.extend_from_slice(&buffer[..read.min(room)]);
        overflow |= read > room;
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use processkit::{ProcessGroup, ProcessGroupOptions};

    /// The job object. Dropping it kills the child.
    pub(crate) struct Guard(#[allow(dead_code)] ProcessGroup);

    pub(crate) fn spawn(command: Command, limits: Limits) -> io::Result<(Child, Guard)> {
        let group = ProcessGroup::with_options(
            ProcessGroupOptions::default()
                .max_memory(limits.memory_bytes)
                .max_processes(1),
        )
        .map_err(io::Error::other)?;
        let child = group.spawn(command).map_err(io::Error::other)?;
        Ok((child, Guard(group)))
    }

    pub(crate) fn hit_cpu_limit(_status: ExitStatus) -> bool {
        false
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use rlimit::Resource;
    use std::os::unix::process::ExitStatusExt;

    pub(crate) struct Guard;

    pub(crate) fn spawn(mut command: Command, limits: Limits) -> io::Result<(Child, Guard)> {
        let mut child = command.spawn()?;
        let limited = child
            .id()
            .ok_or_else(|| io::Error::other("the child exited before it was limited"))
            .and_then(|pid| apply(pid, limits));
        if let Err(error) = limited {
            let _ = child.start_kill();
            return Err(error);
        }
        Ok((child, Guard))
    }

    fn apply(pid: u32, limits: Limits) -> io::Result<()> {
        let pid = rlimit::pid_t::try_from(pid).map_err(io::Error::other)?;
        let seconds = limits.wall_time.as_secs().max(1);
        rlimit::prlimit(
            pid,
            Resource::AS,
            Some((limits.memory_bytes, limits.memory_bytes)),
            None,
        )?;
        rlimit::prlimit(pid, Resource::CPU, Some((seconds, seconds)), None)?;
        rlimit::prlimit(pid, Resource::CORE, Some((0, 0)), None)?;
        Ok(())
    }

    const SIGXCPU: i32 = 24;

    pub(crate) fn hit_cpu_limit(status: ExitStatus) -> bool {
        status.signal() == Some(SIGXCPU)
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod platform {
    use super::*;

    pub(crate) struct Guard;

    pub(crate) fn spawn(_command: Command, _limits: Limits) -> io::Result<(Child, Guard)> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "cli-sandbox limits children only on Windows and Linux",
        ))
    }

    pub(crate) fn hit_cpu_limit(_status: ExitStatus) -> bool {
        false
    }
}
