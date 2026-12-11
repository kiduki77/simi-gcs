//! Map tracks in the derived cache (spec REC-03): each held sortie's position channel thinned to at
//! most 1000 points ahead of time, so drawing 50 tracks only reads rows.

use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::num::NonZeroU64;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;
use simi_store::StoreError;
use simi_store::rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use utoipa::ToSchema;

use crate::cache::{CacheWrite, DeriveError, DerivedStep};
use crate::index::{EndReason, IndexedSortie, SortieKey, generation_column};

/// The position channel the drone writes, already cut to the arm window.
pub const POSITION_FILE: &str = "channels/vehicle.position.jsonl";
/// The most points a track keeps.
pub const MAX_POINTS: usize = 1000;
/// A position line is about 150 bytes. A longer line is skipped, so a file with no newlines cannot
/// fill memory.
const MAX_LINE_BYTES: u64 = 64 * 1024;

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

    fn derive(&self, sortie: &IndexedSortie, dir: &Path) -> Result<CacheWrite, DeriveError> {
        let position = sortie.files.iter().find(|file| file.path == POSITION_FILE);
        let summary = match position {
            Some(_) => {
                let path = dir.join(POSITION_FILE);
                let file = File::open(&path)
                    .map_err(|error| DeriveError(format!("{}: {error}", path.display())))?;
                summarize(BufReader::new(file))
                    .map_err(|error| DeriveError(format!("{}: {error}", path.display())))?
            }
            None => Summary::default(),
        };
        let row = TrackRow::new(sortie, position.map(|file| file.sha256.clone()), &summary)?;
        Ok(Box::new(move |tx| {
            tx.execute(
                "INSERT OR REPLACE INTO map_tracks (device_id, sortie_id, generation,
                     position_sha256, points_json, total, stride, arm_lat, arm_lon, end_kind,
                     end_lat, end_lon, max_alt_rel_m, south, west, north, east)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                params![
                    row.device_id,
                    row.sortie_id,
                    row.generation,
                    row.position_sha256,
                    row.points_json,
                    row.total,
                    row.stride,
                    row.arm.map(|p| p[0]),
                    row.arm.map(|p| p[1]),
                    row.end.map(|end| end.kind.as_str()),
                    row.end.map(|end| end.point[0]),
                    row.end.map(|end| end.point[1]),
                    row.max_alt_rel_m,
                    row.bounds.map(|b| b.south),
                    row.bounds.map(|b| b.west),
                    row.bounds.map(|b| b.north),
                    row.bounds.map(|b| b.east),
                ],
            )?;
            Ok(())
        }))
    }

    fn forget(&self, tx: &Transaction<'_>, key: &SortieKey) -> Result<(), StoreError> {
        tx.execute(
            "DELETE FROM map_tracks WHERE device_id = ?1 AND sortie_id = ?2",
            params![key.device.as_str(), key.sortie.as_str()],
        )?;
        Ok(())
    }
}

/// `[lat, lon]`, rounded to 7 decimals (about 1.1 cm).
type Point = [f64; 2];

/// What a position file says once read: every located sample in order, and the highest relative
/// altitude of any sample, located or not.
#[derive(Default)]
struct Summary {
    located: Vec<Point>,
    max_alt_rel_m: Option<f64>,
}

#[derive(Deserialize)]
struct Line {
    v: Value,
}

fn summarize(mut reader: impl BufRead) -> std::io::Result<Summary> {
    let mut summary = Summary::default();
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = (&mut reader)
            .take(MAX_LINE_BYTES + 1)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            return Ok(summary);
        }
        if line.last() != Some(&b'\n') && read as u64 > MAX_LINE_BYTES {
            reader.skip_until(b'\n')?;
            continue;
        }
        let Ok(Line {
            v: Value::Object(sample),
        }) = serde_json::from_slice(&line)
        else {
            continue;
        };
        let number = |name: &str| {
            sample
                .get(name)
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite())
        };
        if let Some(alt) = number("alt_rel_m") {
            summary.max_alt_rel_m = Some(summary.max_alt_rel_m.map_or(alt, |max| max.max(alt)));
        }
        if let (Some(lat), Some(lon)) = (number("lat"), number("lon"))
            && (-90.0..=90.0).contains(&lat)
            && (-180.0..=180.0).contains(&lon)
            && (lat, lon) != (0.0, 0.0)
        {
            summary.located.push([round7(lat), round7(lon)]);
        }
    }
}

fn round7(value: f64) -> f64 {
    (value * 1e7).round() / 1e7
}

/// One `map_tracks` row, as written.
struct TrackRow {
    device_id: String,
    sortie_id: String,
    generation: i64,
    position_sha256: Option<String>,
    points_json: String,
    total: i64,
    stride: i64,
    arm: Option<Point>,
    end: Option<TrackEnd>,
    max_alt_rel_m: Option<f64>,
    bounds: Option<TrackBounds>,
}

impl TrackRow {
    fn new(
        sortie: &IndexedSortie,
        position_sha256: Option<String>,
        summary: &Summary,
    ) -> Result<Self, DeriveError> {
        let located = &summary.located;
        let stride = located.len().div_ceil(MAX_POINTS).max(1);
        let points: Vec<Point> = located.iter().copied().step_by(stride).collect();
        let kind = match sortie.row.end {
            EndReason::Disarm => TrackEndKind::Disarm,
            EndReason::DisarmUnseen | EndReason::Unknown => TrackEndKind::LastSample,
        };
        Ok(Self {
            device_id: sortie.row.key.device.as_str().to_owned(),
            sortie_id: sortie.row.key.sortie.as_str().to_owned(),
            generation: generation_column(sortie.row.generation)
                .map_err(|error| DeriveError(error.to_string()))?,
            position_sha256,
            points_json: serde_json::to_string(&points)
                .map_err(|error| DeriveError(error.to_string()))?,
            total: i64::try_from(located.len()).unwrap_or(i64::MAX),
            stride: i64::try_from(stride).unwrap_or(i64::MAX),
            arm: located.first().copied(),
            end: located.last().map(|&point| TrackEnd { kind, point }),
            max_alt_rel_m: summary.max_alt_rel_m,
            bounds: TrackBounds::of(located),
        })
    }
}

/// Whether the sortie's position channel is in the archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TrackPosition {
    Held,
    NotHeld,
}

/// How the track ends. Only a disarm the vehicle saw is a landing; any other end is the last
/// sample, which may be where the link was lost (spec REC-03).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TrackEndKind {
    Disarm,
    LastSample,
}

impl TrackEndKind {
    fn as_str(self) -> &'static str {
        match self {
            TrackEndKind::Disarm => "disarm",
            TrackEndKind::LastSample => "last_sample",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        [TrackEndKind::Disarm, TrackEndKind::LastSample]
            .into_iter()
            .find(|kind| kind.as_str() == text)
    }
}

/// The last located sample, unthinned.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct TrackEnd {
    pub kind: TrackEndKind,
    /// `[lat, lon]`.
    #[schema(value_type = Vec<f64>)]
    pub point: [f64; 2],
}

/// The box around every located sample, including those the thinning dropped.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct TrackBounds {
    pub south: f64,
    pub west: f64,
    pub north: f64,
    pub east: f64,
}

impl TrackBounds {
    fn of(points: &[Point]) -> Option<Self> {
        let (&[lat, lon], rest) = points.split_first()?;
        Some(rest.iter().fold(
            TrackBounds {
                south: lat,
                west: lon,
                north: lat,
                east: lon,
            },
            |b, &[lat, lon]| TrackBounds {
                south: b.south.min(lat),
                west: b.west.min(lon),
                north: b.north.max(lat),
                east: b.east.max(lon),
            },
        ))
    }
}

/// A sortie's map track at its held generation.
#[derive(Debug, Serialize, ToSchema)]
pub struct MapTrack {
    pub generation: u64,
    pub position: TrackPosition,
    /// `[lat, lon]` of every `stride`-th located sample, at most 1000.
    #[schema(value_type = Vec<Vec<f64>>)]
    pub points: Box<RawValue>,
    /// Located samples before thinning.
    pub total: u64,
    pub stride: u32,
    /// `[lat, lon]` of the first located sample.
    #[schema(value_type = Option<Vec<f64>>)]
    pub arm: Option<[f64; 2]>,
    pub end: Option<TrackEnd>,
    pub max_alt_rel_m: Option<f64>,
    pub bounds: Option<TrackBounds>,
}

/// The cache's track for `sortie` as the index holds it now, or `None` when no track was derived
/// from that generation and position file. `Err` when the row cannot be read.
pub fn read_track(
    conn: &Connection,
    sortie: &IndexedSortie,
) -> Result<Option<MapTrack>, StoreError> {
    let SortieKey { device, sortie: id } = &sortie.row.key;
    let stored = conn
        .prepare_cached(
            "SELECT generation, position_sha256, points_json, total, stride, arm_lat, arm_lon,
                 end_kind, end_lat, end_lon, max_alt_rel_m, south, west, north, east
             FROM map_tracks WHERE device_id = ?1 AND sortie_id = ?2",
        )?
        .query_row(params![device.as_str(), id.as_str()], |row| {
            Ok(stored_track(row))
        })
        .optional()?
        .transpose()?;
    let position = sortie
        .files
        .iter()
        .find(|file| file.path == POSITION_FILE)
        .map(|file| file.sha256.as_str());
    Ok(stored.and_then(|(sha256, track)| {
        (track.generation == sortie.row.generation.get() && sha256.as_deref() == position)
            .then_some(track)
    }))
}

fn stored_track(row: &Row<'_>) -> Result<(Option<String>, MapTrack), StoreError> {
    let generation = u64::try_from(row.get::<_, i64>(0)?)
        .ok()
        .and_then(NonZeroU64::new)
        .ok_or_else(|| corrupt("generation"))?;
    let sha256: Option<String> = row.get(1)?;
    let points = RawValue::from_string(row.get(2)?).map_err(|_| corrupt("points_json"))?;
    let total = u64::try_from(row.get::<_, i64>(3)?).map_err(|_| corrupt("total"))?;
    let stride = u32::try_from(row.get::<_, i64>(4)?).map_err(|_| corrupt("stride"))?;
    let pair =
        |lat: usize, lon: usize, column: &'static str| -> Result<Option<Point>, StoreError> {
            match (
                row.get::<_, Option<f64>>(lat)?,
                row.get::<_, Option<f64>>(lon)?,
            ) {
                (Some(lat), Some(lon)) => Ok(Some([lat, lon])),
                (None, None) => Ok(None),
                _ => Err(corrupt(column)),
            }
        };
    let arm = pair(5, 6, "arm")?;
    let end = match (row.get::<_, Option<String>>(7)?, pair(8, 9, "end")?) {
        (Some(kind), Some(point)) => Some(TrackEnd {
            kind: TrackEndKind::parse(&kind).ok_or_else(|| corrupt("end_kind"))?,
            point,
        }),
        (None, None) => None,
        _ => return Err(corrupt("end")),
    };
    let bounds = match (pair(11, 12, "bounds")?, pair(13, 14, "bounds")?) {
        (Some([south, west]), Some([north, east])) => Some(TrackBounds {
            south,
            west,
            north,
            east,
        }),
        (None, None) => None,
        _ => return Err(corrupt("bounds")),
    };
    let track = MapTrack {
        generation: generation.get(),
        position: if sha256.is_some() {
            TrackPosition::Held
        } else {
            TrackPosition::NotHeld
        },
        points,
        total,
        stride,
        arm,
        end,
        max_alt_rel_m: row.get(10)?,
        bounds,
    };
    Ok((sha256, track))
}

fn corrupt(column: &'static str) -> StoreError {
    StoreError::from(simi_store::rusqlite::Error::FromSqlConversionFailure(
        0,
        simi_store::rusqlite::types::Type::Text,
        format!("map_tracks.{column} holds a value this build does not read").into(),
    ))
}
