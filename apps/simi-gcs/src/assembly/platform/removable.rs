//! Removable drives: where a backup export writes and a model file restore reads.
//!
//! Removable means what the OS reports as removable, as the old GCS did with `DRIVE_REMOVABLE`.
//! A request names a drive by its mount. Windows trims it, strips trailing `\` and `/` and
//! upper-cases it; Unix strips trailing `/`. Exports go to `<drive>/Simi GCS Backups/`, and a
//! restore reads only from there. A link where that folder should be is not a drive's folder.
#![expect(
    dead_code,
    reason = "G8-02 acceptance-test scaffolding; the implementation wires the port and removes this"
)]

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

/// The folder on a drive that exports go to.
pub const BACKUP_FOLDER: &str = "Simi GCS Backups";

/// A drive the OS reports as removable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovableDrive {
    /// How the OS names the drive and a request names it: `E:` on Windows, the mount point on
    /// Unix.
    pub mount: String,
    /// Where its files are. The mount itself in the product.
    pub root: PathBuf,
    /// As the OS reports it, such as `NTFS`, `exFAT`, `FAT32`, `vfat` or `msdos`.
    pub file_system: String,
    pub free_bytes: u64,
}

/// The removable drives now.
pub type DrivesPort = Arc<dyn Fn() -> Vec<RemovableDrive> + Send + Sync>;

/// Called on the file thread before each write to, or read from, a drive file with the bytes done
/// so far. `Err` fails that step with the error. `None` in the product.
pub type ByteSeam = Arc<dyn Fn(u64) -> io::Result<()> + Send + Sync>;

/// The drives the OS reports as removable, with their file systems and free space.
pub fn product() -> DrivesPort {
    todo!("G8-02")
}
