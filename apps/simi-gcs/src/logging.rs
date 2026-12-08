use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::filter::{EnvFilter, LevelFilter};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
/// `gcs.jsonl` and `gcs.jsonl.1` through `gcs.jsonl.9`, at most 500 MiB.
const FILES: usize = 10;

/// JSON Lines to `<logs>/gcs.jsonl` and readable lines to stderr, at the
/// level `RUST_LOG` names (info by default). A thread writes the file, so a
/// task that logs never waits on the disk. Lines logged after the guard is
/// dropped are lost, so keep it until the process ends.
pub fn init(logs: &Path) -> io::Result<WorkerGuard> {
    fs::create_dir_all(logs)?;
    let file = RotatingFile::open(logs.join("gcs.jsonl"), MAX_FILE_BYTES, FILES)?;
    let (writer, guard) = tracing_appender::non_blocking(file);
    let filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env_lossy();
    tracing_subscriber::registry()
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .json()
                .flatten_event(true)
                .with_current_span(false)
                .with_span_list(false)
                .with_writer(writer),
        )
        .with(tracing_subscriber::fmt::layer().with_writer(io::stderr))
        .init();
    Ok(guard)
}

/// Appends to `path`. A write that would take the file past `max_bytes`
/// first shifts `path` to `path.1`, `path.1` to `path.2`, and so on,
/// dropping the oldest so that `files` files remain.
struct RotatingFile {
    path: PathBuf,
    max_bytes: u64,
    files: usize,
    /// `None` only while rotating.
    file: Option<File>,
    len: u64,
}

impl RotatingFile {
    fn open(path: PathBuf, max_bytes: u64, files: usize) -> io::Result<RotatingFile> {
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let len = file.metadata()?.len();
        Ok(RotatingFile {
            path,
            max_bytes,
            files,
            file: Some(file),
            len,
        })
    }

    fn numbered(&self, n: usize) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(format!(".{n}"));
        PathBuf::from(name)
    }

    /// Windows cannot rename an open file, so the handle closes first. When
    /// a rename fails, such as while another program holds the file open,
    /// writing goes on in the same file and the next write tries again.
    fn rotate(&mut self) -> io::Result<()> {
        drop(self.file.take());
        let shifted = (1..self.files).rev().try_for_each(|n| {
            let from = if n == 1 {
                self.path.clone()
            } else {
                self.numbered(n - 1)
            };
            match fs::rename(&from, self.numbered(n)) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            }
        });
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        self.len = file.metadata()?.len();
        self.file = Some(file);
        shifted
    }
}

impl Write for RotatingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.len > 0
            && self.len + buf.len() as u64 > self.max_bytes
            && let Err(error) = self.rotate()
        {
            eprintln!("{}: rotation failed: {error}", self.path.display());
        }
        let Some(file) = &mut self.file else {
            return Err(io::Error::other("log file not open"));
        };
        let written = file.write(buf)?;
        self.len += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.file {
            Some(file) => file.flush(),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_before_the_limit_and_keeps_the_newest_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gcs.jsonl");
        let mut file = RotatingFile::open(path.clone(), 10, 3).unwrap();
        for line in ["aaaaaaaa\n", "bbbbbbbb\n", "cccccccc\n", "dddddddd\n"] {
            file.write_all(line.as_bytes()).unwrap();
        }
        let read = |name: &str| fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!(read("gcs.jsonl"), "dddddddd\n");
        assert_eq!(read("gcs.jsonl.1"), "cccccccc\n");
        assert_eq!(read("gcs.jsonl.2"), "bbbbbbbb\n");
        assert!(!dir.path().join("gcs.jsonl.3").exists());
    }
}
