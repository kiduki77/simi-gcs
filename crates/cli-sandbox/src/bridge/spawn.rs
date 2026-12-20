//! Starting a bridged CLI. The shell starts only a [`Plan`] or a [`FixedCommand`], with piped
//! standard streams, and on Windows inside a Job Object that kills the whole tree when it closes.

use std::io;
use std::path::Path;
use std::process::Stdio;

use tokio::process::{Child, Command};

use super::plan::{FixedCommand, Plan, fixed_args};

/// What the shell may start.
#[derive(Debug, Clone, Copy)]
pub enum Launch<'a> {
    Planned(&'a Plan),
    Fixed(FixedCommand),
}

/// A started CLI. Dropping it ends the CLI and everything it started.
#[derive(Debug)]
pub struct Spawned {
    pub child: Child,
    pub tree: Tree,
}

/// The processes a CLI started. Dropping it ends them.
#[derive(Debug)]
pub struct Tree {
    #[cfg(windows)]
    job: Option<win32job::Job>,
}

impl Tree {
    /// Ends every process of the tree, on Windows the CLI too. Elsewhere the caller kills the
    /// CLI itself.
    pub fn terminate(&mut self) {
        #[cfg(windows)]
        drop(self.job.take());
    }
}

/// Starts `exe` as `launch` says, in `cwd`. It inherits the operator's environment, plus the
/// plan's variables.
pub fn spawn(exe: &Path, launch: Launch<'_>, cwd: Option<&Path>) -> io::Result<Spawned> {
    let mut command = Command::new(exe);
    match launch {
        Launch::Planned(plan) => {
            command
                .args(plan.args())
                .envs(plan.env().iter().map(|(key, value)| (key, value)));
        }
        Launch::Fixed(fixed) => {
            command.args(fixed_args(fixed));
        }
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    #[cfg(windows)]
    command.creation_flags(crate::windows::CREATE_NO_WINDOW);
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut child = command.spawn()?;
    #[cfg(windows)]
    let job = match crate::windows::confine(&child) {
        Ok(job) => Some(job),
        Err(error) => {
            let _ = child.start_kill();
            return Err(error);
        }
    };
    Ok(Spawned {
        child,
        tree: Tree {
            #[cfg(windows)]
            job,
        },
    })
}
