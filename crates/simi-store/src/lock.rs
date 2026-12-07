use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use crate::StoreError;

/// Exclusive OS lock on `<db>.lock`, held for the life of the writer.
///
/// The holder's pid goes in a separate `<db>.pid` file because Windows
/// refuses reads of a file another process has locked.
pub(crate) struct InstanceLock {
    _file: File,
    pid_path: PathBuf,
}

impl InstanceLock {
    pub(crate) fn acquire(db_path: &Path) -> Result<InstanceLock, StoreError> {
        let pid_path = db_path.with_extension("pid");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(db_path.with_extension("lock"))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                let pid = fs::read_to_string(&pid_path)
                    .ok()
                    .and_then(|text| text.trim().parse().ok());
                return Err(StoreError::AlreadyRunning { pid });
            }
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
        fs::write(&pid_path, std::process::id().to_string())?;
        Ok(InstanceLock {
            _file: file,
            pid_path,
        })
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.pid_path);
    }
}
