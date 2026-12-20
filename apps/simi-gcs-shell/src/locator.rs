//! Finds the operator's `claude` and `codex` executables. Only an `.exe` is ever returned: a
//! `.cmd` or `.bat` shim would let `cmd.exe` parse the arguments again.

use std::path::{Path, PathBuf};

use cli_sandbox::bridge::Cli;

/// What the locator reads of the operator's environment.
pub trait LocateEnv: Send + Sync {
    fn path_dirs(&self) -> Vec<PathBuf>;
    fn home(&self) -> Option<PathBuf>;
    fn is_file(&self, path: &Path) -> bool;
}

/// The shell's own environment.
pub struct UserEnv;

impl LocateEnv for UserEnv {
    fn path_dirs(&self) -> Vec<PathBuf> {
        todo!()
    }

    fn home(&self) -> Option<PathBuf> {
        todo!()
    }

    fn is_file(&self, _path: &Path) -> bool {
        todo!()
    }
}

/// The executable of `cli`, or `None` when it is not installed.
pub fn locate(_cli: Cli, _env: &dyn LocateEnv) -> Option<PathBuf> {
    todo!()
}
