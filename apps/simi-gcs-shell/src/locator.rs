//! Finds the operator's `claude` and `codex` executables. Only an `.exe` is ever returned: a
//! `.cmd` or `.bat` shim would let `cmd.exe` parse the arguments again.

use std::path::{Path, PathBuf};

use cli_sandbox::bridge::Cli;

/// Where npm puts the Codex executable beside its `codex.cmd` shim.
const CODEX_VENDOR_EXE: &str = r"node_modules\@openai\codex\node_modules\@openai\codex-win32-x64\vendor\x86_64-pc-windows-msvc\bin\codex.exe";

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
        std::env::var_os("PATH")
            .map(|path| std::env::split_paths(&path).collect())
            .unwrap_or_default()
    }

    fn home(&self) -> Option<PathBuf> {
        std::env::var_os("USERPROFILE").map(PathBuf::from)
    }

    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }
}

/// The executable of `cli`, or `None` when it is not installed. Claude is looked for on `PATH`,
/// then in its native install folder; Codex on `PATH`, then beside an npm shim.
pub fn locate(cli: Cli, env: &dyn LocateEnv) -> Option<PathBuf> {
    let dirs = env.path_dirs();
    let (exe, fallbacks): (&str, Vec<PathBuf>) = match cli {
        Cli::Claude => (
            "claude.exe",
            env.home()
                .map(|home| home.join(".local").join("bin").join("claude.exe"))
                .into_iter()
                .collect(),
        ),
        Cli::Codex => (
            "codex.exe",
            dirs.iter()
                .filter(|dir| env.is_file(&dir.join("codex.cmd")))
                .map(|dir| dir.join(CODEX_VENDOR_EXE))
                .collect(),
        ),
    };
    dirs.iter()
        .map(|dir| dir.join(exe))
        .chain(fallbacks)
        .find(|candidate| env.is_file(candidate))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeEnv {
        dirs: Vec<&'static str>,
        files: Vec<PathBuf>,
    }

    impl LocateEnv for FakeEnv {
        fn path_dirs(&self) -> Vec<PathBuf> {
            self.dirs.iter().map(PathBuf::from).collect()
        }

        fn home(&self) -> Option<PathBuf> {
            Some(PathBuf::from("pilot"))
        }

        fn is_file(&self, path: &Path) -> bool {
            self.files.iter().any(|file| file == path)
        }
    }

    #[test]
    fn claude_is_found_on_the_path_first_then_in_its_install_folder() {
        let native = Path::new("pilot")
            .join(".local")
            .join("bin")
            .join("claude.exe");
        let on_path = Path::new("b").join("claude.exe");
        let env = FakeEnv {
            dirs: vec!["a", "b"],
            files: vec![on_path.clone(), native.clone()],
        };
        assert_eq!(locate(Cli::Claude, &env), Some(on_path));
        let env = FakeEnv {
            dirs: vec!["a"],
            files: vec![native.clone()],
        };
        assert_eq!(locate(Cli::Claude, &env), Some(native));
    }

    #[test]
    fn a_codex_exe_on_the_path_wins_over_the_npm_one() {
        let vendor = Path::new("npm").join(CODEX_VENDOR_EXE);
        let direct = Path::new("bin").join("codex.exe");
        let env = FakeEnv {
            dirs: vec!["npm", "bin"],
            files: vec![Path::new("npm").join("codex.cmd"), vendor, direct.clone()],
        };
        assert_eq!(locate(Cli::Codex, &env), Some(direct));
    }
}
