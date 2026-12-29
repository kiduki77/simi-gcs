//! Test seams. Production opens with `Seams::default()`, which changes nothing.
//!
//! A `Point` is a named moment on an async task: the future the seam returns is awaited there,
//! so a test can hold the moment. An `FsEvent` is a filesystem step on the thread that runs it:
//! the seam may block that thread, panic, or answer `Err` to fail the step with that error
//! instead of running it.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use simi_http::BoxFuture;

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Point {
    /// Download step 2 is done (revocation and stop signals subscribed); the lifecycle read is
    /// next.
    DownloadSubscribed { sha256: String },
    /// Download steps 3 and 4 are done (lifecycle read, store state, known-corrupt set); the
    /// slot and the open are next.
    DownloadChecked { sha256: String },
    /// The producer holds a chunk the client has not made room for; waiting for the client or
    /// the stall deadline is next.
    DownloadWaiting { sha256: String },
    /// The producer has read exactly `size` bytes, seen end of file and matched the digest; the
    /// final revocation read is next and the last chunk is still held.
    DownloadFinalCheck { sha256: String },
    /// Inside the revoke's spawned task: the write committed; the signal bump is next.
    RevokeCommitted { sha256: String },
    /// Inside the threshold PUT's spawned task: the write committed as `version`; the publish
    /// is next.
    ThresholdsCommitted { version: i64 },
    /// An upload placed its blob (renamed or reused); the `models` row write is next.
    UploadPlaced { sha256: String },
    /// Adopt listed `blobs/` and found every entry known; the marker rewrite and the
    /// recorded-names sweep are next.
    AdoptListed,
    /// A marker re-check for the location of `generation` returned; applying its result is next.
    RecheckChecked { generation: u64 },
    /// The move's Critical switch write committed; the in-memory switch is next.
    MoveSwitchWritten,
    /// A delete's row transaction committed while it holds its `store_use` read guard; its file
    /// remove is next.
    DeleteCommitted { sha256: String },
    /// A model file restore staged every file and holds its store hold and its slot; the commit
    /// under the `blobs` lock is next.
    RestoreBeforeCommit,
    /// A restore's commit placed the blob of `sha256` in `blobs/`; the next blob is next.
    RestorePlaced { sha256: String },
}

#[derive(Debug)]
#[non_exhaustive]
pub enum FsEvent<'a> {
    /// A marker check of the store at `root` is about to read anything (open, re-check, adopt).
    MarkerCheck { root: &'a Path },
    /// A free-space read of `path`. Setting `free` replaces the value the volume reports.
    FreeSpace {
        path: &'a Path,
        free: &'a mut Option<u64>,
    },
    /// A move target inspection (canonicalize, alias probe, reads, writable probe, free space)
    /// is about to start.
    TargetInspect { target: &'a Path },
    /// The move target inspection is about to create a probe file at `path`: the alias probe in
    /// the current store's `tmp/`, or the writable probe in or above the target. `Err` means the
    /// probe could not be written.
    Probe { path: &'a Path },
    /// Path identity is about to canonicalize `path`. Setting `canonical` replaces the result.
    Canonicalize {
        path: &'a Path,
        canonical: &'a mut Option<PathBuf>,
    },
    /// The download producer is about to read up to `len` bytes of the blob of `sha256`.
    BlobRead { sha256: &'a str, len: usize },
    /// The move is about to write one buffer of `len` bytes of `sha256` to its `.partial`.
    MoveWrite { sha256: &'a str, len: usize },
    /// The move is about to `sync_all` the file at `path` (a `.partial` or the marker temp).
    MoveSyncFile { path: &'a Path },
    /// The move is about to flush the folder at `path`.
    MoveSyncDir { path: &'a Path },
    /// The move is about to run its Critical switch write. Called on the move task; must not
    /// block.
    MoveSwitch,
    /// A re-upload is about to rename its temp `from` over the bad blob `to`.
    RestoreRename { from: &'a Path, to: &'a Path },
}

pub type PointSeam = Arc<dyn Fn(Point) -> BoxFuture<'static, ()> + Send + Sync>;
pub type FsSeam = Arc<dyn Fn(FsEvent<'_>) -> io::Result<()> + Send + Sync>;

#[derive(Clone, Default)]
pub struct Seams {
    pub point: Option<PointSeam>,
    pub fs: Option<FsSeam>,
}
