//! The files under `var/` an upgrade copies before the newer release runs and puts back when
//! it rolls back.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use simi_store::{Store, StoreError};

use crate::journal;
use crate::release;

const DATABASE_SET: [&str; 3] = ["gcs.db", "gcs.db-wal", "gcs.db-shm"];
/// Copied byte for byte beside the database.
const KEPT_FILES: [&str; 2] = ["gcs-secrets.json", "gcs-config.json"];

/// `var/gcs.lock`, held with the lock `simi-store` takes, while `var/` is changed.
struct GcsLock {
    _file: File,
    pid: PathBuf,
}

impl GcsLock {
    fn take(var: &Path) -> Option<GcsLock> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(var.join("gcs.lock"))
            .ok()?;
        file.try_lock().ok()?;
        let pid = var.join("gcs.pid");
        fs::write(&pid, std::process::id().to_string()).ok()?;
        Some(GcsLock { _file: file, pid })
    }
}

impl Drop for GcsLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.pid);
    }
}

pub fn gcs_lock_held(var: &Path) -> bool {
    let Ok(file) = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(var.join("gcs.lock"))
    else {
        return true;
    };
    file.try_lock().is_err()
}

pub enum CopyError {
    LockHeld,
    Failed(String),
}

/// `VACUUM INTO` the database through `simi-store`, closed before it returns, then the secrets
/// and the config byte for byte.
pub fn copy_database(var: &Path, copy: &Path) -> Result<(), CopyError> {
    let failed = |error: io::Error| CopyError::Failed(error.to_string());
    if copy.exists() {
        fs::remove_dir_all(copy).map_err(failed)?;
    }
    fs::create_dir_all(copy).map_err(failed)?;
    let database = copy.join("gcs.db");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .map_err(failed)?;
    runtime
        .block_on(async {
            let store = Store::open(&var.join("gcs.db"))?;
            let copied = store.vacuum_into(&database).await;
            let closed = store.close().await;
            copied.and(closed)
        })
        .map_err(|error| match error {
            StoreError::AlreadyRunning { .. } => CopyError::LockHeld,
            error => CopyError::Failed(error.to_string()),
        })?;
    release::sync_file(&database).map_err(failed)?;
    for name in KEPT_FILES {
        let from = var.join(name);
        if from.exists() {
            fs::copy(&from, copy.join(name)).map_err(failed)?;
            release::sync_file(&copy.join(name)).map_err(failed)?;
        }
    }
    Ok(())
}

/// Moves the newer release's database set into `failed/` and keeps its secrets and config.
pub fn move_failed(var: &Path, failed: &Path) -> io::Result<()> {
    fs::create_dir_all(failed)?;
    for name in DATABASE_SET {
        let from = var.join(name);
        if from.exists() {
            fs::rename(&from, failed.join(name))?;
        }
    }
    for name in KEPT_FILES {
        let from = var.join(name);
        if from.exists() && !failed.join(name).exists() {
            fs::copy(&from, failed.join(name))?;
        }
    }
    Ok(())
}

/// Puts the copy back under `var/gcs.lock`.
pub fn restore_copy(var: &Path, copy: &Path) -> Result<(), String> {
    let _lock = GcsLock::take(var).ok_or_else(|| "gcs_lock_held".to_owned())?;
    let text = |error: io::Error| error.to_string();
    for name in &DATABASE_SET[1..] {
        match fs::remove_file(var.join(name)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(text(error)),
            _ => {}
        }
    }
    let database = fs::read(copy.join("gcs.db")).map_err(text)?;
    journal::write_atomic(&var.join("gcs.db"), &database).map_err(text)?;
    for name in KEPT_FILES {
        match fs::read(copy.join(name)) {
            Ok(bytes) => journal::write_atomic(&var.join(name), &bytes).map_err(text)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match fs::remove_file(var.join(name)) {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => {
                        return Err(text(error));
                    }
                    _ => {}
                }
            }
            Err(error) => return Err(text(error)),
        }
    }
    Ok(())
}
