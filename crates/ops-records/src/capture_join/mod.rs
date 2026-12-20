//! Per-photo capture records (REC-28): the join of a held sortie's shutter log, channels and
//! photos with the GCS's cameras and clock anchors, and the log that keeps one clock anchor per
//! vehicle and minute.

use std::path::PathBuf;
use std::time::Instant;

use ops_api::{AnchorFeed, ClockAnchor};
use record_api::archive::ArchivedCamera;
use record_api::capture::CaptureSet;

use crate::index::IndexedSortie;

/// What [`join`] reads.
#[derive(Debug, Clone)]
pub struct JoinInput {
    pub sortie: IndexedSortie,
    /// The sortie's generation directory.
    pub dir: PathBuf,
    /// The cameras mounted on the vehicle at export.
    pub cameras: Vec<ArchivedCamera>,
    /// The `clock_anchor` events of the sortie's sysid.
    pub anchors: Vec<Anchor>,
    /// The upload record of the plan the sortie flew.
    pub flown_upload_id: Option<i64>,
}

/// One `clock_anchor` event's params.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Anchor {
    pub fc_boot_ns: u64,
    pub utc_ns: i64,
    pub sigma_ns: u64,
}

/// Why [`join`] made no records. The export then marks captures `unavailable`.
#[derive(Debug)]
pub enum JoinError {
    /// A sortie file could not be read.
    Unreadable { path: String, error: std::io::Error },
    /// The records would pass `captures.jsonl`'s caps.
    TooLarge,
}

/// One record per `capture` file of the sortie, and the calibration of each camera they name.
/// Blocking; run it on a blocking thread.
pub fn join(input: &JoinInput) -> Result<CaptureSet, JoinError> {
    let _ = input;
    todo!("G6-18: capture join")
}

/// EGM2008 geoid undulation N in metres at the point, `None` outside the Korea grid.
pub fn geoid_undulation_m(lat_deg: f64, lon_deg: f64) -> Option<f64> {
    let _ = (lat_deg, lon_deg);
    todo!("G6-18: EGM2008 Korea grid")
}

/// Keeps, per sysid, the lowest-sigma anchor of each 60 s window, and hands it over when the
/// window closes: 60 s after it opened, or early when the FC's implied epoch jumps.
#[derive(Debug, Default)]
pub struct AnchorLog {}

impl AnchorLog {
    pub fn new() -> AnchorLog {
        AnchorLog::default()
    }

    /// Takes one item of the feed. Returns the anchors of the windows it closed, each to be
    /// recorded as a `clock_anchor` event at its `received` stamp.
    pub fn push(&mut self, feed: AnchorFeed) -> Vec<ClockAnchor> {
        let _ = feed;
        todo!("G6-18: anchor log")
    }

    /// Closes every window that ended by `now`, as [`AnchorLog::push`] does.
    pub fn close_due(&mut self, now: Instant) -> Vec<ClockAnchor> {
        let _ = now;
        todo!("G6-18: anchor log")
    }
}
