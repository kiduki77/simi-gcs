//! Child processes the GCS starts: only commands on an allowlist, with exactly the arguments the
//! list names, under memory and wall-time limits.
//!
//! On Windows every child runs in its own Job Object that kills it when the job's last handle
//! closes, so a child never outlives the GCS, even when the GCS is killed. Memory is the child's
//! private bytes, checked every [`MEMORY_CHECK_EVERY`]; a child over its limit is killed. On
//! Linux memory is `RLIMIT_AS`, set right after the child starts. Elsewhere a memory limit cannot
//! be applied, so a command that asks for one is refused.
//!
//! The child gets no inherited environment beyond [`KEPT_ENV`], so a variable set for the GCS
//! (such as MediaMTX's `MTX_*` overrides) never changes what the child does. Its standard streams
//! are closed.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::process::{Child, Command};
use tokio::time::Instant;

pub mod bridge;
#[cfg(windows)]
mod windows;

/// How often a Windows child's memory is read.
pub const MEMORY_CHECK_EVERY: Duration = Duration::from_millis(500);

/// The nice value of a [`Priority::BelowNormal`] child on Linux.
#[cfg(target_os = "linux")]
const LINUX_BELOW_NORMAL_NICE: i32 = 10;

/// The only variables a child inherits, when the GCS has them.
pub const KEPT_ENV: &[&str] = &[
    "PATH",
    "SYSTEMROOT",
    "WINDIR",
    "TEMP",
    "TMP",
    "HOME",
    "LANG",
];

/// One argument a command may take, in its place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Arg {
    /// Exactly this text.
    Literal(String),
    /// The path of a file that exists when the command starts.
    ExistingFile,
}

/// The full path of a program. A bare or relative name is not one, so neither `PATH` nor the
/// current directory is ever searched for what the GCS runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Executable(PathBuf);

impl Executable {
    /// `None` unless `path` is absolute.
    pub fn new(path: PathBuf) -> Option<Executable> {
        path.is_absolute().then_some(Executable(path))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

/// A command the GCS may run: one executable and the arguments it takes, each in its place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowedCommand {
    pub name: &'static str,
    pub executable: Executable,
    pub args: Vec<Arg>,
}

impl AllowedCommand {
    fn admits(&self, args: &[OsString]) -> bool {
        self.args.len() == args.len()
            && self.args.iter().zip(args).all(|(rule, arg)| match rule {
                Arg::Literal(text) => arg.as_os_str() == OsStr::new(text),
                Arg::ExistingFile => Path::new(arg).is_file(),
            })
    }
}

/// What a child may use. `None` is no limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Limits {
    pub memory_bytes: Option<u64>,
    pub wall_time: Option<Duration>,
}

/// The scheduling priority a child runs at. `BelowNormal` is Windows `BELOW_NORMAL_PRIORITY_CLASS`
/// and a Linux nice of +10.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Priority {
    #[default]
    Normal,
    BelowNormal,
}

/// Every command the GCS may run.
#[derive(Debug, Clone, Default)]
pub struct Allowlist {
    commands: Vec<AllowedCommand>,
}

#[derive(Debug)]
pub enum SpawnError {
    /// No command on the list has this name.
    UnknownCommand,
    /// The command is on the list, but not with these arguments.
    ArgumentsNotAllowed,
    /// A limit cannot be applied on this platform, so the command does not run.
    LimitUnsupported,
    /// The executable did not start.
    Start(io::Error),
    /// The child started, but its limits or its job could not be set; it was killed.
    Confine(io::Error),
}

impl fmt::Display for SpawnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SpawnError::UnknownCommand => f.write_str("command not on the allowlist"),
            SpawnError::ArgumentsNotAllowed => f.write_str("arguments not on the allowlist"),
            SpawnError::LimitUnsupported => f.write_str("memory limit unsupported here"),
            SpawnError::Start(error) => write!(f, "did not start: {error}"),
            SpawnError::Confine(error) => write!(f, "could not be confined: {error}"),
        }
    }
}

impl std::error::Error for SpawnError {}

/// How a child ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Exited(ExitStatus),
    /// Killed at its wall-time limit.
    TimedOut,
    /// Killed over its memory limit (Windows; a Linux child fails its own allocation instead).
    OverMemory,
}

impl Allowlist {
    pub fn new(commands: Vec<AllowedCommand>) -> Allowlist {
        Allowlist { commands }
    }

    /// Starts `name` with `args` under `limits`.
    pub fn spawn(
        &self,
        name: &str,
        args: &[OsString],
        limits: Limits,
    ) -> Result<Sandboxed, SpawnError> {
        self.spawn_at(name, args, limits, Priority::Normal)
    }

    /// [`Allowlist::spawn`] at `priority`. On Linux the nice value is set right after the child
    /// starts, as its memory limit is.
    pub fn spawn_at(
        &self,
        name: &str,
        args: &[OsString],
        limits: Limits,
        priority: Priority,
    ) -> Result<Sandboxed, SpawnError> {
        let command = self
            .commands
            .iter()
            .find(|command| command.name == name)
            .ok_or(SpawnError::UnknownCommand)?;
        if !command.admits(args) {
            return Err(SpawnError::ArgumentsNotAllowed);
        }
        if limits.memory_bytes.is_some() && !cfg!(any(windows, target_os = "linux")) {
            return Err(SpawnError::LimitUnsupported);
        }
        let mut process = Command::new(command.executable.path());
        process
            .args(args)
            .env_clear()
            .envs(
                KEPT_ENV
                    .iter()
                    .filter_map(|key| Some((key, std::env::var_os(key)?))),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        process.creation_flags(match priority {
            Priority::Normal => windows::CREATE_NO_WINDOW,
            Priority::BelowNormal => {
                windows::CREATE_NO_WINDOW | windows::BELOW_NORMAL_PRIORITY_CLASS
            }
        });
        let child = process.spawn().map_err(SpawnError::Start)?;
        Sandboxed::confine(child, limits, priority)
    }
}

/// A running child. Dropping it kills the child.
#[derive(Debug)]
pub struct Sandboxed {
    child: Child,
    #[cfg(windows)]
    _job: win32job::Job,
    #[cfg(windows)]
    memory_bytes: Option<u64>,
    deadline: Option<Instant>,
}

impl Sandboxed {
    fn confine(
        mut child: Child,
        limits: Limits,
        priority: Priority,
    ) -> Result<Sandboxed, SpawnError> {
        let deadline = limits.wall_time.map(|wall| Instant::now() + wall);
        #[cfg(windows)]
        let job = match windows::confine(&child) {
            Ok(job) => job,
            Err(error) => {
                let _ = child.start_kill();
                return Err(SpawnError::Confine(error));
            }
        };
        #[cfg(target_os = "linux")]
        if let Some(bytes) = limits.memory_bytes {
            let applied = child
                .id()
                .ok_or_else(|| io::Error::other("child already exited"))
                .and_then(|pid| {
                    let pid = i32::try_from(pid).map_err(io::Error::other)?;
                    rlimit::prlimit(pid, rlimit::Resource::AS, Some((bytes, bytes)), None)
                });
            if let Err(error) = applied {
                let _ = child.start_kill();
                return Err(SpawnError::Confine(error));
            }
        }
        #[cfg(target_os = "linux")]
        if priority == Priority::BelowNormal {
            let applied = child
                .id()
                .and_then(|pid| rustix::process::Pid::from_raw(i32::try_from(pid).ok()?))
                .ok_or_else(|| io::Error::other("child already exited"))
                .and_then(|pid| {
                    rustix::process::setpriority_process(Some(pid), LINUX_BELOW_NORMAL_NICE)
                        .map_err(io::Error::from)
                });
            if let Err(error) = applied {
                let _ = child.start_kill();
                return Err(SpawnError::Confine(error));
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = priority;
        Ok(Sandboxed {
            child,
            #[cfg(windows)]
            _job: job,
            #[cfg(windows)]
            memory_bytes: limits.memory_bytes,
            deadline,
        })
    }

    /// The child's process id, while it runs.
    pub fn id(&self) -> Option<u32> {
        self.child.id()
    }

    /// Waits for the child to end, killing it at its wall-time or memory limit.
    pub async fn wait(&mut self) -> io::Result<Exit> {
        let deadline = async {
            match self.deadline {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        #[cfg(windows)]
        let over_memory = over_memory(
            self.child.raw_handle().map(|handle| handle as isize),
            self.memory_bytes,
        );
        #[cfg(not(windows))]
        let over_memory = std::future::pending::<()>();
        let ended = tokio::select! {
            biased;
            status = self.child.wait() => return status.map(Exit::Exited),
            () = deadline => Exit::TimedOut,
            () = over_memory => Exit::OverMemory,
        };
        self.child.kill().await?;
        Ok(ended)
    }

    /// Kills the child and waits until it is gone.
    pub async fn kill(&mut self) -> io::Result<()> {
        self.child.kill().await
    }
}

/// Resolves once the child is over `limit`, or its memory can no longer be read.
#[cfg(windows)]
async fn over_memory(handle: Option<isize>, limit: Option<u64>) {
    let (Some(handle), Some(limit)) = (handle, limit) else {
        return std::future::pending().await;
    };
    let mut ticks = tokio::time::interval(MEMORY_CHECK_EVERY);
    loop {
        ticks.tick().await;
        // An unreadable count is not under the limit.
        match windows::private_bytes(handle) {
            Some(bytes) if bytes <= limit => {}
            _ => return,
        }
    }
}
