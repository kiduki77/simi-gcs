//! Terrain clearance of a flown sortie (spec REC-09): the ground under each track sample, the
//! height above it, and the terrain surface around the track for 3D.
//!
//! The opposite of planning: nothing is refused, so the answer goes as far as the data does and
//! says where it stops. The vehicle's altitude is relative to where it armed, so an unknown ground
//! height there fails the whole profile. A void sample stays `None` and is never filled from its
//! neighbours or read as 0 m. The least clearance counts only airborne samples. Coverage is
//! counted in time, not samples.
//!
//! The ground comes from the GCS terrain through [`SortieTerrain`]: imported world packages first,
//! then GLO-30. An answer that depends only on the data is kept in the derived cache with the
//! sources it was read from, and made again when they change. One that met an offline or
//! unreadable tile is never kept.

use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use simi_http::BoxFuture;
use simi_store::StoreError;
use simi_store::rusqlite::{Connection, OptionalExtension, Transaction, params};
use utoipa::ToSchema;

use crate::cache::{CacheWrite, DeriveError, DerivedStep};
use crate::index::{IndexedSortie, SortieKey, generation_column};

/// The old `flown_track_terrain` constants.
const M_PER_DEG_LAT: f64 = 111_320.0;
/// A box at least this wide (about 0.1 m), so a flight that took off and landed in place has one.
const MIN_SPAN_DEG: f64 = 1e-6;
const GRID_MARGIN_FRACTION: f64 = 0.6;
/// Without it a small flight's 3D ground ends tens of metres out and hides where it flew.
const GRID_MIN_MARGIN_M: f64 = 300.0;
/// Above the arm point; a barometer drifts 1 to 2 m on the ground. Only before the first climb and
/// after the last descent is the vehicle on the ground: a brief dip in flight is the riskiest
/// moment.
const AIRBORNE_ALT_M: f64 = 3.0;
/// Barometer drift. Half a cell when the terrain is coarser.
const MIN_UNCERTAINTY_M: f64 = 3.0;

/// One track sample. `lat` and `lon` are `None` where the vehicle had no position.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fix {
    pub at_ms: i64,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub alt_rel_m: Option<f64>,
}

impl Fix {
    fn position(&self) -> Option<(f64, f64)> {
        self.lat.zip(self.lon)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProfileSample {
    pub at_ms: i64,
    /// `None` where the ground is void or uncovered.
    pub ground_m: Option<f64>,
    /// `None` where the ground or the vehicle's altitude is unknown.
    pub clearance_m: Option<f64>,
    /// `false` before the first climb and after the last descent.
    pub airborne: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UncoveredSpan {
    pub from_ms: i64,
    pub to_ms: i64,
    pub seconds: f64,
}

/// The least clearance comes with its coverage, so nobody reads one without the other.
#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    pub arm_elevation_m: f64,
    pub samples: Vec<ProfileSample>,
    /// Share of the flight's time whose clearance is known.
    pub covered_ratio: f64,
    pub uncovered_spans: Vec<UncoveredSpan>,
    pub min_clearance_m: Option<f64>,
    pub clearance_uncertainty_m: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileFailure {
    /// No sample has a position.
    TrackNoPosition,
    /// The ground where the vehicle armed is unknown, and every altitude is relative to it.
    ArmElevationUnknown,
}

/// The profile of `fixes`. `ground` holds the ground height under each fix, `None` for a fix
/// without a position. `resolution_m` is the coarsest terrain spacing read, `None` when no source
/// says.
pub fn profile(
    fixes: &[Fix],
    ground: &[Option<f64>],
    arm_elevation_m: Option<f64>,
    resolution_m: Option<f64>,
) -> Result<Profile, ProfileFailure> {
    if !fixes.iter().any(|fix| fix.position().is_some()) {
        return Err(ProfileFailure::TrackNoPosition);
    }
    let arm = arm_elevation_m.ok_or(ProfileFailure::ArmElevationUnknown)?;
    let airborne = airborne_flags(fixes);
    let samples: Vec<ProfileSample> = fixes
        .iter()
        .zip(ground.iter().copied().chain(std::iter::repeat(None)))
        .zip(airborne)
        .map(|((fix, under), airborne)| {
            let under = fix.position().and(under);
            ProfileSample {
                at_ms: fix.at_ms,
                ground_m: under,
                clearance_m: under
                    .zip(fix.alt_rel_m)
                    .map(|(under, alt)| arm + alt - under),
                airborne,
            }
        })
        .collect();
    let (covered_ratio, uncovered_spans) = coverage(&samples);
    let min_clearance_m = samples
        .iter()
        .filter(|sample| sample.airborne)
        .filter_map(|sample| sample.clearance_m)
        .reduce(f64::min);
    Ok(Profile {
        arm_elevation_m: arm,
        samples,
        covered_ratio,
        uncovered_spans,
        min_clearance_m,
        clearance_uncertainty_m: resolution_m.map_or(MIN_UNCERTAINTY_M, |resolution| {
            (resolution * 0.5).max(MIN_UNCERTAINTY_M)
        }),
    })
}

fn airborne_flags(fixes: &[Fix]) -> Vec<bool> {
    let lifted = |fix: &Fix| fix.alt_rel_m.is_some_and(|alt| alt >= AIRBORNE_ALT_M);
    match (
        fixes.iter().position(lifted),
        fixes.iter().rposition(lifted),
    ) {
        (Some(first), Some(last)) => (0..fixes.len())
            .map(|i| (first..=last).contains(&i))
            .collect(),
        _ => vec![false; fixes.len()],
    }
}

fn seconds(ms: i64) -> f64 {
    (ms * 1000) as f64 / 1e6
}

/// Covered counts `clearance_m`, which is what the least clearance stands on.
fn coverage(samples: &[ProfileSample]) -> (f64, Vec<UncoveredSpan>) {
    let count = samples.len();
    if count == 0 {
        return (0.0, Vec::new());
    }
    let spans: Vec<f64> = samples
        .windows(2)
        .map(|pair| seconds(pair[1].at_ms - pair[0].at_ms))
        .chain(std::iter::once(0.0))
        .collect();
    let total: f64 = spans.iter().fold(0.0, |sum, s| sum + s);
    let covered = samples
        .iter()
        .zip(&spans)
        .filter(|(sample, _)| sample.clearance_m.is_some())
        .fold(0.0, |sum, (_, s)| sum + s);
    let ratio = if total > 0.0 {
        covered / total
    } else {
        samples.iter().filter(|s| s.clearance_m.is_some()).count() as f64 / count as f64
    };
    let mut uncovered = Vec::new();
    let mut start = 0;
    while start < count {
        if samples[start].clearance_m.is_some() {
            start += 1;
            continue;
        }
        let mut end = start;
        while end + 1 < count && samples[end + 1].clearance_m.is_none() {
            end += 1;
        }
        let finished = if end + 1 < count {
            samples[end + 1].at_ms
        } else {
            samples[end].at_ms
        };
        uncovered.push(UncoveredSpan {
            from_ms: samples[start].at_ms,
            to_ms: finished,
            seconds: seconds(finished - samples[start].at_ms),
        });
        start = end + 1;
    }
    (ratio, uncovered)
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct TrackBox {
    pub west: f64,
    pub south: f64,
    pub east: f64,
    pub north: f64,
}

/// How far a [`TrackBox`] reaches past the track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxMargin {
    /// Only the minimum span.
    None,
    /// The 3D surface's: 60% of the diagonal, at least 300 m.
    Grid,
}

/// The box around the located fixes. `None` when no fix has a position.
pub fn track_box(fixes: &[Fix], margin: BoxMargin) -> Option<TrackBox> {
    let (fraction, min_margin_m) = match margin {
        BoxMargin::None => (0.0, 0.0),
        BoxMargin::Grid => (GRID_MARGIN_FRACTION, GRID_MIN_MARGIN_M),
    };
    let mut located = fixes.iter().filter_map(Fix::position);
    let (lat, lon) = located.next()?;
    let (mut south, mut north, mut west, mut east) = (lat, lat, lon, lon);
    for (lat, lon) in located {
        south = south.min(lat);
        north = north.max(lat);
        west = west.min(lon);
        east = east.max(lon);
    }
    let margin = fraction * (north - south).hypot(east - west);
    let cos_lat = ((south + north) / 2.0).to_radians().cos().max(1e-6);
    let pad_lat = margin.max(min_margin_m / M_PER_DEG_LAT).max(MIN_SPAN_DEG);
    let pad_lon = margin
        .max(min_margin_m / (M_PER_DEG_LAT * cos_lat))
        .max(MIN_SPAN_DEG);
    Some(TrackBox {
        west: west - pad_lon,
        south: south - pad_lat,
        east: east + pad_lon,
        north: north + pad_lat,
    })
}

/// Where a ground height came from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct GroundSource {
    pub id: String,
    pub name: String,
    /// North-south post spacing. `None` when the source has no one spacing, as a world package.
    pub resolution_m: Option<f64>,
    /// Shown wherever the heights are shown.
    pub attribution: String,
}

/// A ground height in metres above the EGM2008 geoid, or why there is none.
#[derive(Debug, Clone, PartialEq)]
pub enum Ground {
    Known {
        amsl_m: f64,
        source: Arc<GroundSource>,
    },
    /// No source covers the place, or the data there is void.
    Missing,
    /// The data is not on this PC and could not be fetched now.
    Offline,
    /// The data on this PC could not be read.
    Unreadable,
}

impl Ground {
    fn amsl_m(&self) -> Option<f64> {
        match self {
            Ground::Known { amsl_m, .. } => Some(*amsl_m),
            _ => None,
        }
    }

    /// Whether the answer may change while the sources stay the same.
    pub(crate) fn transient(&self) -> bool {
        matches!(self, Ground::Offline | Ground::Unreadable)
    }
}

/// Heights on a grid, row-major from the southern row.
#[derive(Debug, Clone, PartialEq)]
pub struct GroundGrid {
    pub bounds: TrackBox,
    pub cols: u32,
    pub rows: u32,
    pub heights: Vec<Ground>,
}

/// The terrain cannot answer a request this large.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerrainTooLarge;

/// The GCS terrain as the clearance reads it. The product wires `ops_mission::terrain::Terrain`.
pub trait SortieTerrain: Send + Sync + 'static {
    /// Names the sources that answer now. A kept answer read under another key is read again.
    fn sources_key(&self) -> BoxFuture<'_, String>;
    /// The surface flown over at each `(lat, lon)`, in order.
    fn surface(
        &self,
        points: Vec<(f64, f64)>,
    ) -> BoxFuture<'_, Result<Vec<Ground>, TerrainTooLarge>>;
    /// The ground a vehicle stands on at `(lat, lon)`: the datum its relative altitude counts from.
    fn standing(&self, point: (f64, f64)) -> BoxFuture<'_, Result<Ground, TerrainTooLarge>>;
    /// The surface over `bounds`, at most `cells` points a side.
    fn grid(
        &self,
        bounds: TrackBox,
        cells: u32,
    ) -> BoxFuture<'_, Result<GroundGrid, TerrainTooLarge>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum VerticalDatum {
    /// Orthometric height over the EGM2008 geoid, what MAVLink calls AMSL.
    Egm2008,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ClearanceSample {
    /// UTC milliseconds.
    pub at_ms: i64,
    /// `null` where the ground is void or uncovered. Never filled from the neighbours.
    pub ground_m: Option<f64>,
    /// `null` where the ground or the vehicle's altitude is unknown. Never 0.
    pub clearance_m: Option<f64>,
    /// `false` before the first climb and after the last descent; those are not in
    /// `min_clearance_m`.
    pub airborne: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Uncovered {
    pub from_ms: i64,
    pub to_ms: i64,
    pub seconds: f64,
}

/// The terrain surface around the track for 3D.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SurfaceGrid {
    Ok {
        bounds: TrackBox,
        cols: u32,
        rows: u32,
        /// Row-major from the southern row. `null` is unknown ground, never 0, which would be a
        /// pit at sea level.
        elevations: Vec<Option<f64>>,
    },
    /// The terrain refuses an area this large.
    TooLarge,
}

/// A sortie's terrain clearance. Only `ok` carries heights; every other state says why not.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TerrainClearance {
    Ok {
        /// Every source a height was read from, in id order.
        sources: Vec<GroundSource>,
        vertical_datum: VerticalDatum,
        /// The coarsest spacing among `sources`, `null` when none states one.
        resolution_m: Option<f64>,
        arm_elevation_m: f64,
        samples: Vec<ClearanceSample>,
        /// Share of the flight's time whose clearance is known.
        covered_ratio: f64,
        uncovered_spans: Vec<Uncovered>,
        /// Over airborne samples only. Read it with `uncovered_spans` and the uncertainty.
        min_clearance_m: Option<f64>,
        clearance_uncertainty_m: f64,
        grid: SurfaceGrid,
    },
    /// No track sample has a position.
    TrackNoPosition,
    /// The ground where the vehicle armed is unknown; every altitude is relative to it.
    ArmElevationUnknown,
    /// No source covers any located sample.
    TerrainNoCoverage,
    /// No located sample has a height, and some tile could not be fetched now.
    TerrainOffline,
    /// No located sample has a height, and some data on this PC could not be read.
    TerrainUnreadable,
    /// The track spans more terrain than one request may read.
    AreaTooLarge,
    /// The sortie's channel copy is not in the cache yet.
    NotReady,
}

/// The clearance of `fixes`, and whether it depends only on the data and its sources.
pub(crate) async fn clearance(
    terrain: &dyn SortieTerrain,
    fixes: &[Fix],
    cells: u32,
) -> (TerrainClearance, bool) {
    let located: Vec<(f64, f64)> = fixes.iter().filter_map(Fix::position).collect();
    let Some(&arm_point) = located.first() else {
        return (TerrainClearance::TrackNoPosition, true);
    };
    let Ok(surface) = terrain.surface(located).await else {
        return (TerrainClearance::AreaTooLarge, true);
    };
    let mut settled = !surface.iter().any(Ground::transient);
    if surface.iter().all(|ground| ground.amsl_m().is_none()) {
        return if surface.contains(&Ground::Unreadable) {
            (TerrainClearance::TerrainUnreadable, false)
        } else if surface.contains(&Ground::Offline) {
            (TerrainClearance::TerrainOffline, false)
        } else {
            (TerrainClearance::TerrainNoCoverage, true)
        };
    }
    let arm = terrain.standing(arm_point).await.unwrap_or(Ground::Missing);
    settled &= !arm.transient();
    let mut heights = surface.iter();
    let ground: Vec<Option<f64>> = fixes
        .iter()
        .map(|fix| {
            fix.position()
                .and_then(|_| heights.next())
                .and_then(Ground::amsl_m)
        })
        .collect();
    let mut sources: Vec<GroundSource> = Vec::new();
    for ground in surface.iter().chain(std::iter::once(&arm)) {
        if let Ground::Known { source, .. } = ground
            && !sources.iter().any(|known| known.id == source.id)
        {
            sources.push(GroundSource::clone(source));
        }
    }
    let resolution_m = sources
        .iter()
        .filter_map(|source| source.resolution_m)
        .reduce(f64::max);
    let profile = match profile(fixes, &ground, arm.amsl_m(), resolution_m) {
        Ok(profile) => profile,
        Err(ProfileFailure::TrackNoPosition) => return (TerrainClearance::TrackNoPosition, true),
        Err(ProfileFailure::ArmElevationUnknown) => {
            return (TerrainClearance::ArmElevationUnknown, settled);
        }
    };
    let bounds = track_box(fixes, BoxMargin::Grid).expect("the track has a located fix");
    let grid = match terrain.grid(bounds, cells).await {
        Ok(grid) => {
            settled &= !grid.heights.iter().any(Ground::transient);
            for ground in &grid.heights {
                if let Ground::Known { source, .. } = ground
                    && !sources.iter().any(|known| known.id == source.id)
                {
                    sources.push(GroundSource::clone(source));
                }
            }
            SurfaceGrid::Ok {
                bounds: grid.bounds,
                cols: grid.cols,
                rows: grid.rows,
                elevations: grid.heights.iter().map(Ground::amsl_m).collect(),
            }
        }
        Err(TerrainTooLarge) => SurfaceGrid::TooLarge,
    };
    sources.sort_by(|a, b| a.id.cmp(&b.id));
    (
        TerrainClearance::Ok {
            sources,
            vertical_datum: VerticalDatum::Egm2008,
            resolution_m,
            arm_elevation_m: profile.arm_elevation_m,
            samples: profile
                .samples
                .iter()
                .map(|sample| ClearanceSample {
                    at_ms: sample.at_ms,
                    ground_m: sample.ground_m,
                    clearance_m: sample.clearance_m,
                    airborne: sample.airborne,
                })
                .collect(),
            covered_ratio: profile.covered_ratio,
            uncovered_spans: profile
                .uncovered_spans
                .iter()
                .map(|span| Uncovered {
                    from_ms: span.from_ms,
                    to_ms: span.to_ms,
                    seconds: span.seconds,
                })
                .collect(),
            min_clearance_m: profile.min_clearance_m,
            clearance_uncertainty_m: profile.clearance_uncertainty_m,
            grid,
        },
        settled,
    )
}

/// The [`DerivedStep`] that owns `terrain_clearances`. Requests fill it; the filler only drops the
/// rows of a generation no longer held.
pub struct ClearanceStep;

impl DerivedStep for ClearanceStep {
    fn name(&self) -> &'static str {
        "terrain_clearance"
    }

    fn version(&self) -> u32 {
        1
    }

    fn schema(&self) -> &'static str {
        "CREATE TABLE terrain_clearances (
             device_id TEXT NOT NULL,
             sortie_id TEXT NOT NULL,
             generation INTEGER NOT NULL,
             cells INTEGER NOT NULL,
             sources_key TEXT NOT NULL,
             answer_json TEXT NOT NULL,
             PRIMARY KEY (device_id, sortie_id, cells)
         ) WITHOUT ROWID;"
    }

    fn derive(&self, sortie: &IndexedSortie, _: &Path) -> Result<CacheWrite, DeriveError> {
        let generation = generation_column(sortie.row.generation)
            .map_err(|error| DeriveError(error.to_string()))?;
        let device = sortie.row.key.device.as_str().to_owned();
        let id = sortie.row.key.sortie.as_str().to_owned();
        Ok(Box::new(move |tx| {
            tx.execute(
                "DELETE FROM terrain_clearances
                 WHERE device_id = ?1 AND sortie_id = ?2 AND generation <> ?3",
                params![device, id, generation],
            )?;
            Ok(())
        }))
    }

    fn forget(&self, tx: &Transaction<'_>, key: &SortieKey) -> Result<(), StoreError> {
        tx.execute(
            "DELETE FROM terrain_clearances WHERE device_id = ?1 AND sortie_id = ?2",
            params![key.device.as_str(), key.sortie.as_str()],
        )?;
        Ok(())
    }
}

/// The kept answer for `sortie` at its held generation, read under `sources_key`.
pub(crate) fn kept(
    conn: &Connection,
    sortie: &IndexedSortie,
    cells: u32,
    sources_key: &str,
) -> Result<Option<TerrainClearance>, StoreError> {
    let text: Option<String> = conn
        .query_row(
            "SELECT answer_json FROM terrain_clearances
             WHERE device_id = ?1 AND sortie_id = ?2 AND generation = ?3 AND cells = ?4
               AND sources_key = ?5",
            params![
                sortie.row.key.device.as_str(),
                sortie.row.key.sortie.as_str(),
                generation_column(sortie.row.generation)?,
                cells,
                sources_key
            ],
            |row| row.get(0),
        )
        .optional()?;
    Ok(text.and_then(|text| serde_json::from_str(&text).ok()))
}

pub(crate) fn keep(
    tx: &Transaction<'_>,
    sortie: &IndexedSortie,
    cells: u32,
    sources_key: &str,
    answer: &TerrainClearance,
) -> Result<(), StoreError> {
    let json = serde_json::to_string(answer).map_err(|error| {
        StoreError::from(simi_store::rusqlite::Error::ToSqlConversionFailure(
            Box::new(error),
        ))
    })?;
    tx.execute(
        "INSERT OR REPLACE INTO terrain_clearances (device_id, sortie_id, generation, cells,
             sources_key, answer_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            sortie.row.key.device.as_str(),
            sortie.row.key.sortie.as_str(),
            generation_column(sortie.row.generation)?,
            cells,
            sources_key,
            json
        ],
    )?;
    Ok(())
}
