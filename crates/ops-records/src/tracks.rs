//! Map tracks in the derived cache (spec REC-03): each held sortie's position channel thinned to at
//! most 1000 points ahead of time, so drawing 50 tracks only reads rows.

use std::path::Path;

use crate::cache::{CacheWrite, DeriveError, DerivedStep};
use crate::index::IndexedSortie;

/// The [`DerivedStep`] that writes `map_tracks`.
pub struct MapTrackStep;

impl DerivedStep for MapTrackStep {
    fn name(&self) -> &'static str {
        "map_track"
    }

    fn version(&self) -> u32 {
        1
    }

    fn schema(&self) -> &'static str {
        "CREATE TABLE map_tracks (
             device_id TEXT NOT NULL,
             sortie_id TEXT NOT NULL,
             generation INTEGER NOT NULL,
             position_sha256 TEXT,
             points_json TEXT NOT NULL,
             total INTEGER NOT NULL,
             stride INTEGER NOT NULL,
             arm_lat REAL,
             arm_lon REAL,
             end_kind TEXT,
             end_lat REAL,
             end_lon REAL,
             max_alt_rel_m REAL,
             south REAL,
             west REAL,
             north REAL,
             east REAL,
             PRIMARY KEY (device_id, sortie_id)
         ) WITHOUT ROWID;"
    }

    fn derive(&self, _sortie: &IndexedSortie, _dir: &Path) -> Result<CacheWrite, DeriveError> {
        todo!("G6-04 MapTrackStep::derive")
    }
}
