//! Removable drives: where a backup export writes and a model file restore reads.
//!
//! Removable means what the OS reports as removable, as the old GCS did with `DRIVE_REMOVABLE`.
//! A request names a drive by its mount. Windows trims it, strips trailing `\` and `/` and
//! upper-cases it; Unix strips trailing `/`. Exports go to `<drive>/Simi GCS Backups/`, and a
//! restore reads only from there. A link where that folder should be is not a drive's folder.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The folder on a drive that exports go to.
pub const BACKUP_FOLDER: &str = "Simi GCS Backups";

/// Drive reads and writes go in pieces of at most this, so a seam sees the progress.
const PIECE_BYTES: usize = 64 * 1024;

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

impl RemovableDrive {
    /// A FAT file system, whose files stop at 4 GiB − 1.
    pub fn is_fat(&self) -> bool {
        ["fat", "fat12", "fat16", "fat32", "vfat", "msdos"]
            .iter()
            .any(|fat| self.file_system.eq_ignore_ascii_case(fat))
    }

    /// `<root>/Simi GCS Backups`, unless something other than a plain folder is there. A
    /// folder that does not exist yet is fine.
    pub fn backup_folder(&self) -> Option<PathBuf> {
        let folder = self.root.join(BACKUP_FOLDER);
        match fs::symlink_metadata(&folder) {
            Ok(meta) if meta.is_dir() && !is_link(&meta) => Some(folder),
            Ok(_) => None,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Some(folder),
            Err(_) => None,
        }
    }
}

/// The removable drives now.
pub type DrivesPort = Arc<dyn Fn() -> Vec<RemovableDrive> + Send + Sync>;

/// Called on the file thread before each write to, or read from, a drive file with the bytes done
/// so far. `Err` fails that step with the error. `None` in the product.
pub type ByteSeam = Arc<dyn Fn(u64) -> io::Result<()> + Send + Sync>;

/// A mount as a request or the OS spells it, in the form two spellings of one drive share.
fn normalize(mount: &str) -> String {
    if cfg!(windows) {
        mount.trim().trim_end_matches(['\\', '/']).to_uppercase()
    } else {
        let trimmed = mount.trim_end_matches('/');
        if trimmed.is_empty() && !mount.is_empty() {
            "/".to_owned()
        } else {
            trimmed.to_owned()
        }
    }
}

/// The listed drive `requested` names.
pub fn find(drives: &DrivesPort, requested: &str) -> Option<RemovableDrive> {
    let requested = normalize(requested);
    drives()
        .into_iter()
        .find(|drive| normalize(&drive.mount) == requested)
}

/// The drives an export accepts now, as [`find`] sees the port: one per mount under its first
/// spelling, and only those whose backup folder is a plain folder or not there yet. By mount.
pub fn listed(drives: &DrivesPort) -> Vec<RemovableDrive> {
    let mut seen = HashSet::new();
    let mut listed: Vec<(String, RemovableDrive)> = drives()
        .into_iter()
        .filter_map(|drive| {
            let mount = normalize(&drive.mount);
            seen.insert(mount.clone()).then_some((mount, drive))
        })
        .filter(|(_, drive)| drive.backup_folder().is_some())
        .collect();
    listed.sort_by(|a, b| a.0.cmp(&b.0));
    listed.into_iter().map(|(_, drive)| drive).collect()
}

/// A symlink, or on Windows any reparse point such as a junction.
pub fn is_link(meta: &fs::Metadata) -> bool {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    #[cfg(windows)]
    let reparse = {
        use std::os::windows::fs::MetadataExt as _;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    };
    #[cfg(not(windows))]
    let reparse = {
        let _ = FILE_ATTRIBUTE_REPARSE_POINT;
        false
    };
    meta.file_type().is_symlink() || reparse
}

/// A drive file written in pieces, each after the seam.
pub struct SeamedWriter {
    pub file: fs::File,
    seam: Option<ByteSeam>,
    done: u64,
}

impl SeamedWriter {
    pub fn new(file: fs::File, seam: Option<ByteSeam>) -> SeamedWriter {
        SeamedWriter {
            file,
            seam,
            done: 0,
        }
    }
}

impl Write for SeamedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(seam) = &self.seam {
            seam(self.done)?;
        }
        let written = self.file.write(&buf[..buf.len().min(PIECE_BYTES)])?;
        self.done += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// A drive file read in pieces, each after the seam.
pub struct SeamedReader {
    file: fs::File,
    seam: Option<ByteSeam>,
    done: u64,
}

impl SeamedReader {
    pub fn new(file: fs::File, seam: Option<ByteSeam>) -> SeamedReader {
        SeamedReader {
            file,
            seam,
            done: 0,
        }
    }
}

impl Read for SeamedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(seam) = &self.seam {
            seam(self.done)?;
        }
        let len = buf.len().min(PIECE_BYTES);
        let read = self.file.read(&mut buf[..len])?;
        self.done += read as u64;
        Ok(read)
    }
}

/// Makes `path`'s folder entry durable after a rename into it. A no-op on Windows, where a
/// folder cannot be opened as a file.
pub fn sync_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    fs::File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// The drives the OS reports as removable, with their file systems and free space.
pub fn product() -> DrivesPort {
    Arc::new(|| {
        sysinfo::Disks::new_with_refreshed_list()
            .list()
            .iter()
            .filter(|disk| disk.is_removable())
            .filter_map(|disk| {
                let root = disk.mount_point().to_path_buf();
                Some(RemovableDrive {
                    mount: normalize(root.to_str()?),
                    root,
                    file_system: disk.file_system().to_string_lossy().into_owned(),
                    free_bytes: disk.available_space(),
                })
            })
            .collect()
    })
}

#[cfg(test)]
mod own_tests {
    use super::*;

    fn drive(mount: &str, file_system: &str) -> RemovableDrive {
        RemovableDrive {
            mount: mount.into(),
            root: PathBuf::from(mount),
            file_system: file_system.into(),
            free_bytes: 0,
        }
    }

    #[test]
    fn fat_is_named_exactly() {
        for fat in ["FAT32", "fat32", "vfat", "msdos", "FAT", "FAT16"] {
            assert!(drive("E:", fat).is_fat(), "{fat}");
        }
        for other in ["exFAT", "exfat", "NTFS", "ext4", "fat32x", ""] {
            assert!(!drive("E:", other).is_fat(), "{other}");
        }
    }

    #[test]
    fn spellings_of_one_mount_meet() {
        let listed: DrivesPort = Arc::new(|| {
            vec![drive(
                if cfg!(windows) { "E:" } else { "/media/u" },
                "exFAT",
            )]
        });
        let spellings: &[&str] = if cfg!(windows) {
            &["e:", "E:\\", "E:/", " e:\\\\ "]
        } else {
            &["/media/u", "/media/u/", "/media/u//"]
        };
        for spelling in spellings {
            assert!(find(&listed, spelling).is_some(), "{spelling:?}");
        }
        for other in ["", "E:\\..\\C:\\", "/media/u/../x", "/media", "F:"] {
            assert!(find(&listed, other).is_none(), "{other:?}");
        }
    }
}
