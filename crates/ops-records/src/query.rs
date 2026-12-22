//! The held sorties as an operator reads them (spec REC-01..REC-05): the list by local date range,
//! vehicles and origin with its `total` and cursor, the month calendar, the map tracks of up to 50
//! sorties, and one sortie with its compare group. Every route only reads the index and the cache.
//!
//! The list pages by key, never by offset: `(armed_at_ms DESC, undated last, device_id, sortie_id)`.
//! A page starts after the last key of the one before, so a sortie indexed meanwhile never shifts
//! what the next page holds.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};

use axum::Json;
use axum::extract::{Path, Query, State};
use serde::{Deserialize, Serialize};
use simi_store::{Store, StoreError};
use utoipa::{IntoParams, ToSchema};

use crate::cache::SortieCache;
use crate::index::{
    self, ArchiveState, DeviceId, EndReason, Holding, IndexedSortie, SortieId, SortieIndexRow,
    SortieKey,
};
use crate::review::{HeldFile, SortieFacts, SortieGcsEvents, detail_parts};
use crate::tracks::{self, MapTrack};
use crate::{RecordOrigin, RecordsError, page_limit};

/// Spec REC-03: the most tracks one request draws.
const MAX_TRACKS: usize = 50;
/// The most sorties compared with one, so a group holds 12 (old `MAX_GROUP_SORTIES`).
const MAX_WITH: usize = 11;
/// Two flights compare when their boxes come this close (old `COMPARE_REACH_M`).
const COMPARE_REACH_M: f64 = 500.0;
const METERS_PER_DEGREE_LAT: f64 = 111_320.0;
/// The real UTC offsets, in minutes east of UTC.
const OFFSETS: std::ops::RangeInclusive<i16> = -720..=840;
const DAY_MS: i64 = 86_400_000;

#[derive(Clone)]
pub(crate) struct Queries {
    pub(crate) index: Store,
    pub(crate) cache: SortieCache,
}

impl Queries {
    pub(crate) fn new(index: Store, cache: SortieCache) -> Self {
        Self { index, cache }
    }
}

/// A held sortie in a list.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct SortieSummary {
    pub device_id: String,
    pub sortie_id: String,
    pub sysid: Option<u8>,
    pub origin: RecordOrigin,
    pub generation: u64,
    /// UTC milliseconds, only when the vehicle stamped it on GPS UTC.
    pub armed_at_ms: Option<i64>,
    pub disarmed_at_ms: Option<i64>,
    /// Whole seconds from arm to disarm, when both are stamped and the disarm is not earlier.
    pub flight_s: Option<u64>,
    pub end_reason: EndReason,
    pub holding: Holding,
    pub archive_state: ArchiveState,
}

impl SortieSummary {
    fn of(row: &SortieIndexRow) -> Self {
        Self {
            device_id: row.key.device.as_str().to_owned(),
            sortie_id: row.key.sortie.as_str().to_owned(),
            sysid: row.sysid.map(ops_api::Sysid::get),
            origin: row.origin,
            generation: row.generation.get(),
            armed_at_ms: row.armed_at_ms,
            disarmed_at_ms: row.disarmed_at_ms,
            flight_s: flight_ms(row).map(rounded_seconds),
            end_reason: row.end,
            holding: row.holding,
            archive_state: row.archive,
        }
    }
}

fn flight_ms(row: &SortieIndexRow) -> Option<u64> {
    let (armed, disarmed) = (row.armed_at_ms?, row.disarmed_at_ms?);
    u64::try_from(disarmed.checked_sub(armed)?).ok()
}

fn rounded_seconds(ms: u64) -> u64 {
    ms.saturating_add(500) / 1000
}

/// A page of held sorties, or `unavailable` when the index could not be read.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "storage", rename_all = "snake_case")]
pub enum SortiePage {
    Ok {
        items: Vec<SortieSummary>,
        /// Every match, not only this page.
        total: u64,
        /// Pass as `cursor` for the next page. `None` when this page is the last.
        next_cursor: Option<String>,
    },
    Unavailable,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct SortieQuery {
    /// First local day, `YYYY-MM-DD`. Needs `tz_offset_minutes`.
    from: Option<String>,
    /// Last local day, `YYYY-MM-DD`, inclusive. Needs `tz_offset_minutes`.
    to: Option<String>,
    /// Minutes east of UTC of the local days, -720 to 840.
    tz_offset_minutes: Option<i16>,
    /// Comma-separated sysids, 1 to 250.
    sysid: Option<String>,
    #[param(inline)]
    origin: Option<RecordOrigin>,
    /// The `next_cursor` of the page before.
    cursor: Option<String>,
    /// 1 to 500. Default 50.
    limit: Option<u32>,
}

/// Held sorties, newest first, then those without a time.
#[utoipa::path(get, path = "/sorties", params(SortieQuery),
    responses(
        (status = 200, body = SortiePage),
        (status = 400, description = "invalid_query or bad_request"),
    ))]
pub(crate) async fn list_sorties(
    State(queries): State<Queries>,
    Query(query): Query<SortieQuery>,
) -> Result<Json<SortiePage>, RecordsError> {
    let filter = Filter {
        window: match (&query.from, &query.to) {
            (None, None) => Window::ALL,
            (from, to) => {
                let offset = offset(query.tz_offset_minutes)?;
                let from = from.as_deref().map(Day::parse).transpose()?;
                let to = to.as_deref().map(Day::parse).transpose()?;
                if let (Some(from), Some(to)) = (from, to)
                    && from > to
                {
                    return Err(RecordsError::InvalidQuery);
                }
                utc_window(from, to, offset)
            }
        },
        sysids: sysids(query.sysid.as_deref())?,
        origin: query.origin,
    };
    let after = query.cursor.as_deref().map(SortKey::parse).transpose()?;
    let limit = page_limit(query.limit) as usize;
    let Some(rows) = held_rows(&queries.index).await else {
        return Ok(Json(SortiePage::Unavailable));
    };
    let mut matches: Vec<(SortKey, &SortieIndexRow)> = rows
        .iter()
        .filter(|row| filter.matches(row))
        .map(|row| (SortKey::of(row), row))
        .collect();
    matches.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let total = matches.len() as u64;
    let rest = match &after {
        Some(after) => &matches[matches.partition_point(|(key, _)| key <= after)..],
        None => &matches[..],
    };
    let page = &rest[..rest.len().min(limit)];
    let next_cursor = (rest.len() > limit)
        .then(|| page.last().map(|(key, _)| key.to_cursor()))
        .flatten();
    Ok(Json(SortiePage::Ok {
        items: page.iter().map(|(_, row)| SortieSummary::of(row)).collect(),
        total,
        next_cursor,
    }))
}

/// Every index row, or `None` when the index or any row in it cannot be read.
async fn held_rows(index: &Store) -> Option<Vec<SortieIndexRow>> {
    index
        .read(index::rows)
        .await
        .inspect_err(|error| tracing::warn!(%error, "sortie index unreadable"))
        .ok()
}

/// One month's sorties by local start day, or `unavailable` when the index could not be read.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "storage", rename_all = "snake_case")]
pub enum SortieCalendar {
    Ok {
        /// `YYYY-MM`.
        month: String,
        /// Only days with a sortie, in order.
        days: Vec<CalendarDay>,
        /// Matching sorties without an arm time, which no day can hold.
        undated: u64,
    },
    Unavailable,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CalendarDay {
    /// `YYYY-MM-DD`, local.
    pub day: String,
    pub count: u64,
    /// The day's summed arm-to-disarm milliseconds, rounded to whole seconds.
    pub flight_s: u64,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct CalendarQuery {
    /// `YYYY-MM`.
    month: String,
    /// Minutes east of UTC of the local days, -720 to 840.
    tz_offset_minutes: Option<i16>,
    /// Comma-separated sysids, 1 to 250.
    sysid: Option<String>,
    #[param(inline)]
    origin: Option<RecordOrigin>,
}

/// Sortie counts and flight seconds per local day of a month.
#[utoipa::path(get, path = "/sorties/calendar", params(CalendarQuery),
    responses(
        (status = 200, body = SortieCalendar),
        (status = 400, description = "invalid_query or bad_request"),
    ))]
pub(crate) async fn sortie_calendar(
    State(queries): State<Queries>,
    Query(query): Query<CalendarQuery>,
) -> Result<Json<SortieCalendar>, RecordsError> {
    let offset = offset(query.tz_offset_minutes)?;
    let (first, last) = Day::parse_month(&query.month)?;
    let window = utc_window(Some(first), Some(last), offset);
    let sysids = sysids(query.sysid.as_deref())?;
    let Some(rows) = held_rows(&queries.index).await else {
        return Ok(Json(SortieCalendar::Unavailable));
    };
    let vehicle = Filter {
        window: Window::ALL,
        sysids,
        origin: query.origin,
    };
    let mut days: BTreeMap<Day, (u64, u64)> = BTreeMap::new();
    let mut undated = 0;
    for row in rows.iter().filter(|row| vehicle.matches(row)) {
        match row.armed_at_ms {
            None => undated += 1,
            Some(armed) if window.contains(armed) => {
                let day = days.entry(local_day(armed, offset)).or_default();
                day.0 += 1;
                day.1 += flight_ms(row).unwrap_or(0);
            }
            Some(_) => {}
        }
    }
    Ok(Json(SortieCalendar::Ok {
        month: format!("{:04}-{:02}", first.year, first.month),
        days: days
            .into_iter()
            .map(|(day, (count, ms))| CalendarDay {
                day: day.to_string(),
                count,
                flight_s: rounded_seconds(ms),
            })
            .collect(),
        undated,
    }))
}

/// The tracks of the named sorties, or `unavailable` when the index or the cache could not be read.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "storage", rename_all = "snake_case")]
pub enum SortieTracks {
    Ok {
        /// One per distinct key, in request order.
        tracks: Vec<TrackEntry>,
    },
    Unavailable,
}

/// One sortie's track. `key` is `device_id/sortie_id` in its one spelling.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TrackEntry {
    Ready {
        key: String,
        track: MapTrack,
    },
    /// Held, but its track for the held generation is not built yet.
    NotReady {
        key: String,
    },
    /// The archive holds no sortie under the key.
    Missing {
        key: String,
    },
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct TracksQuery {
    /// Comma-separated `device_id/sortie_id`, at most 50 distinct.
    keys: Option<String>,
}

/// The precomputed map tracks of up to 50 sorties.
#[utoipa::path(get, path = "/sorties/tracks", params(TracksQuery),
    responses(
        (status = 200, body = SortieTracks),
        (status = 422, description = "sortie_keys_empty, sortie_keys_too_many or invalid_sortie_key"),
    ))]
pub(crate) async fn sortie_tracks(
    State(queries): State<Queries>,
    Query(query): Query<TracksQuery>,
) -> Result<Json<SortieTracks>, RecordsError> {
    let keys = match query.keys.as_deref() {
        None | Some("") => return Err(RecordsError::SortieKeysEmpty),
        Some(text) => distinct_keys(text, None, MAX_TRACKS)?,
    };
    let Ok(held) = held_sorties(&queries.index, keys.clone()).await else {
        return Ok(Json(SortieTracks::Unavailable));
    };
    let Ok(mut found) = read_tracks(&queries.cache, held.values().cloned().collect()).await else {
        return Ok(Json(SortieTracks::Unavailable));
    };
    let tracks = keys
        .into_iter()
        .map(|key| {
            let text = key_text(&key);
            match (held.contains_key(&key), found.remove(&key)) {
                (false, _) => TrackEntry::Missing { key: text },
                (true, None) => TrackEntry::NotReady { key: text },
                (true, Some(track)) => TrackEntry::Ready { key: text, track },
            }
        })
        .collect();
    Ok(Json(SortieTracks::Ok { tracks }))
}

/// The held sorties among `keys`.
async fn held_sorties(
    index: &Store,
    keys: Vec<SortieKey>,
) -> Result<HashMap<SortieKey, IndexedSortie>, StoreError> {
    index
        .read(move |conn| {
            let mut held = HashMap::new();
            for key in keys {
                if let Some(sortie) = index::get(conn, &key)? {
                    held.insert(key, sortie);
                }
            }
            Ok(held)
        })
        .await
        .inspect_err(|error| tracing::warn!(%error, "sortie index unreadable"))
}

/// The ready tracks of `sorties`.
async fn read_tracks(
    cache: &SortieCache,
    sorties: Vec<IndexedSortie>,
) -> Result<HashMap<SortieKey, MapTrack>, StoreError> {
    cache
        .store()
        .read(move |conn| {
            let mut found = HashMap::new();
            for sortie in sorties {
                if let Some(track) = tracks::read_track(conn, &sortie)? {
                    found.insert(sortie.row.key, track);
                }
            }
            Ok(found)
        })
        .await
        .inspect_err(|error| tracing::warn!(%error, "sortie cache unreadable"))
}

/// One held sortie in detail and the sorties compared with it.
#[derive(Debug, Serialize, ToSchema)]
pub struct SortieView {
    pub sortie: SortieSummary,
    /// One per distinct `with` key other than the sortie itself, in request order.
    pub with: Vec<CompareEntry>,
    /// The files the archive holds, in path order.
    pub files: Vec<HeldFile>,
    pub facts: SortieFacts,
    pub gcs_events: SortieGcsEvents,
}

/// A sortie named in `with`. `key` is `device_id/sortie_id` in its one spelling.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CompareEntry {
    Missing {
        key: String,
    },
    Held {
        key: String,
        sortie: SortieSummary,
        reach: Reach,
    },
}

/// Whether a compared sortie stays in the group: it must chain within 500 m of the first placed
/// sortie of the group, the viewed one first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Reach {
    Chosen,
    TooFar,
    /// Its track has no located sample, or its position channel is not held.
    NoPosition,
    NotReady,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct ViewQuery {
    /// Comma-separated `device_id/sortie_id` to compare with, at most 11 distinct.
    with: Option<String>,
}

/// One held sortie in detail, and the sorties it is compared with.
#[utoipa::path(get, path = "/sorties/{device_id}/{sortie_id}",
    params(("device_id" = String, Path), ("sortie_id" = String, Path), ViewQuery),
    responses(
        (status = 200, body = SortieView),
        (status = 404, description = "sortie_not_held"),
        (status = 422, description = "sortie_keys_too_many or invalid_sortie_key"),
        (status = 503, description = "records_unavailable"),
    ))]
pub(crate) async fn sortie_view(
    State(queries): State<Queries>,
    Path((device_id, sortie_id)): Path<(String, String)>,
    Query(query): Query<ViewQuery>,
) -> Result<Json<SortieView>, RecordsError> {
    let primary = DeviceId::parse(&device_id)
        .zip(SortieId::parse(&sortie_id))
        .map(|(device, sortie)| SortieKey { device, sortie })
        .ok_or(RecordsError::SortieNotHeld)?;
    let with = match query.with.as_deref() {
        None | Some("") => Vec::new(),
        Some(text) => distinct_keys(text, Some(&primary), MAX_WITH)?,
    };
    let mut wanted = with.clone();
    wanted.push(primary.clone());
    let held = held_sorties(&queries.index, wanted)
        .await
        .map_err(|_| RecordsError::RecordsUnavailable)?;
    let main = held.get(&primary).ok_or(RecordsError::SortieNotHeld)?;
    let tracks = read_tracks(&queries.cache, held.values().cloned().collect())
        .await
        .map_err(|_| RecordsError::RecordsUnavailable)?;
    let bounds = |key: &SortieKey| tracks.get(key).and_then(|track| track.bounds);
    let group: Vec<SortieKey> = std::iter::once(primary.clone())
        .chain(with.iter().cloned())
        .filter(|key| held.contains_key(key))
        .collect();
    let kept = keep_reachable(&group, &bounds);
    let entries = with
        .into_iter()
        .map(|key| match held.get(&key) {
            None => CompareEntry::Missing {
                key: key_text(&key),
            },
            Some(sortie) => CompareEntry::Held {
                key: key_text(&key),
                sortie: SortieSummary::of(&sortie.row),
                reach: match (tracks.get(&key), bounds(&key)) {
                    (None, _) => Reach::NotReady,
                    (Some(_), None) => Reach::NoPosition,
                    (Some(_), Some(_)) if kept.contains(&key) => Reach::Chosen,
                    (Some(_), Some(_)) => Reach::TooFar,
                },
            },
        })
        .collect();
    let detail = detail_parts(&queries.index, &queries.cache, main).await?;
    Ok(Json(SortieView {
        sortie: SortieSummary::of(&main.row),
        with: entries,
        files: detail.files,
        facts: detail.facts,
        gcs_events: detail.gcs_events,
    }))
}

/// The placed sorties of `group` that chain within [`COMPARE_REACH_M`] of its first placed one
/// (old `keepReachable`).
fn keep_reachable(
    group: &[SortieKey],
    bounds: &impl Fn(&SortieKey) -> Option<tracks::TrackBounds>,
) -> Vec<SortieKey> {
    let placed: Vec<(&SortieKey, tracks::TrackBounds)> = group
        .iter()
        .filter_map(|key| bounds(key).map(|b| (key, b)))
        .collect();
    let Some(&(first, first_bounds)) = placed.first() else {
        return Vec::new();
    };
    let mut kept = vec![(first, first_bounds)];
    let mut grew = true;
    while grew {
        grew = false;
        for &(key, b) in &placed {
            if kept.iter().any(|(k, _)| *k == key) {
                continue;
            }
            if kept
                .iter()
                .any(|(_, other)| bounds_gap_m(&b, other) <= COMPARE_REACH_M)
            {
                kept.push((key, b));
                grew = true;
            }
        }
    }
    kept.into_iter().map(|(key, _)| key.clone()).collect()
}

/// The shortest gap between two boxes in meters, 0 when they overlap. Flat-earth, which is close
/// enough over hundreds of meters.
fn bounds_gap_m(a: &tracks::TrackBounds, b: &tracks::TrackBounds) -> f64 {
    let lat_gap = 0f64.max(a.south - b.north).max(b.south - a.north);
    let lon_gap = 0f64.max(a.west - b.east).max(b.west - a.east);
    let mid_lat = ((a.south.max(b.south) + a.north.min(b.north)) / 2.0).to_radians();
    (lat_gap * METERS_PER_DEGREE_LAT).hypot(lon_gap * METERS_PER_DEGREE_LAT * mid_lat.cos())
}

/// `text`'s comma-separated keys in their one spelling, first-seen order, without repeats or
/// `skip`, refused when more than `limit` remain.
fn distinct_keys(
    text: &str,
    skip: Option<&SortieKey>,
    limit: usize,
) -> Result<Vec<SortieKey>, RecordsError> {
    let mut keys: Vec<SortieKey> = Vec::new();
    for part in text.split(',') {
        let key = part
            .split_once('/')
            .and_then(|(device, sortie)| DeviceId::parse(device).zip(SortieId::parse(sortie)))
            .map(|(device, sortie)| SortieKey { device, sortie })
            .ok_or_else(|| RecordsError::InvalidSortieKey {
                value: part.to_owned(),
            })?;
        if Some(&key) != skip && !keys.contains(&key) {
            keys.push(key);
        }
    }
    if keys.len() > limit {
        return Err(RecordsError::SortieKeysTooMany {
            limit,
            count: keys.len(),
        });
    }
    Ok(keys)
}

fn key_text(key: &SortieKey) -> String {
    format!("{}/{}", key.device, key.sortie)
}

/// What a list or calendar keeps.
struct Filter {
    window: Window,
    sysids: Option<Vec<u8>>,
    origin: Option<RecordOrigin>,
}

impl Filter {
    fn matches(&self, row: &SortieIndexRow) -> bool {
        let vehicle = self
            .sysids
            .as_ref()
            .is_none_or(|sysids| row.sysid.is_some_and(|sysid| sysids.contains(&sysid.get())));
        let window = self.window == Window::ALL
            || row
                .armed_at_ms
                .is_some_and(|armed| self.window.contains(armed));
        vehicle && window && self.origin.is_none_or(|origin| row.origin == origin)
    }
}

fn sysids(text: Option<&str>) -> Result<Option<Vec<u8>>, RecordsError> {
    text.map(|text| {
        text.split(',')
            .map(|part| {
                part.parse::<u8>()
                    .ok()
                    .and_then(ops_api::Sysid::new)
                    .map(ops_api::Sysid::get)
                    .ok_or(RecordsError::InvalidQuery)
            })
            .collect()
    })
    .transpose()
}

fn offset(minutes: Option<i16>) -> Result<i16, RecordsError> {
    minutes
        .filter(|minutes| OFFSETS.contains(minutes))
        .ok_or(RecordsError::InvalidQuery)
}

/// A half-open range of UTC milliseconds. A missing end is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Window {
    from: Option<i64>,
    until: Option<i64>,
}

impl Window {
    const ALL: Window = Window {
        from: None,
        until: None,
    };

    fn contains(&self, at_ms: i64) -> bool {
        self.from.is_none_or(|from| at_ms >= from) && self.until.is_none_or(|until| at_ms < until)
    }
}

/// The UTC window of local days `[from 00:00, to + 1 00:00)` at `offset` minutes east of UTC.
/// The list and the calendar both select with it, so a day holds the same sorties in each.
fn utc_window(from: Option<Day>, to: Option<Day>, offset: i16) -> Window {
    let start = |days: i64| days * DAY_MS - i64::from(offset) * 60_000;
    Window {
        from: from.map(|day| start(day.days())),
        until: to.map(|day| start(day.days() + 1)),
    }
}

/// The local day of `at_ms` at `offset` minutes east of UTC.
fn local_day(at_ms: i64, offset: i16) -> Day {
    Day::from_days((at_ms + i64::from(offset) * 60_000).div_euclid(DAY_MS))
}

/// A civil date.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Day {
    year: i64,
    month: i64,
    day: i64,
}

impl Day {
    /// `YYYY-MM-DD`.
    fn parse(text: &str) -> Result<Day, RecordsError> {
        let (month, day) = text
            .get(..7)
            .zip(text.get(7..))
            .ok_or(RecordsError::InvalidQuery)?;
        let (first, _) = Day::parse_month(month)?;
        let day = day
            .strip_prefix('-')
            .filter(|d| d.len() == 2)
            .and_then(digits)
            .filter(|d| (1..=days_in_month(first.year, first.month)).contains(d))
            .ok_or(RecordsError::InvalidQuery)?;
        Ok(Day { day, ..first })
    }

    /// `YYYY-MM`: its first and last day.
    fn parse_month(text: &str) -> Result<(Day, Day), RecordsError> {
        let (year, month) = text
            .split_once('-')
            .filter(|(y, m)| y.len() == 4 && m.len() == 2)
            .and_then(|(y, m)| digits(y).zip(digits(m)))
            .filter(|(y, m)| *y >= 1 && (1..=12).contains(m))
            .ok_or(RecordsError::InvalidQuery)?;
        let first = Day {
            year,
            month,
            day: 1,
        };
        Ok((
            first,
            Day {
                day: days_in_month(year, month),
                ..first
            },
        ))
    }

    /// Days since 1970-01-01.
    fn days(self) -> i64 {
        let y = if self.month <= 2 {
            self.year - 1
        } else {
            self.year
        };
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let doy = (153 * ((self.month + 9) % 12) + 2) / 5 + self.day - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    fn from_days(days: i64) -> Day {
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + i64::from(month <= 2);
        Day { year, month, day }
    }
}

impl std::fmt::Display for Day {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

fn digits(text: &str) -> Option<i64> {
    text.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| text.parse().ok())
        .flatten()
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Where a sortie sits in the list: newest arm first, undated last, then by key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SortKey {
    armed: Armed,
    key: SortieKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Armed {
    At(Reverse<i64>),
    Undated,
}

impl SortKey {
    pub(crate) fn of(row: &SortieIndexRow) -> Self {
        Self {
            armed: row
                .armed_at_ms
                .map_or(Armed::Undated, |at| Armed::At(Reverse(at))),
            key: row.key.clone(),
        }
    }

    /// `t<armed_ms>.<device>.<sortie>` or `u.<device>.<sortie>`. Ids never hold a `.`.
    pub(crate) fn to_cursor(&self) -> String {
        let SortieKey { device, sortie } = &self.key;
        match self.armed {
            Armed::At(Reverse(at)) => format!("t{at}.{device}.{sortie}"),
            Armed::Undated => format!("u.{device}.{sortie}"),
        }
    }

    pub(crate) fn parse(cursor: &str) -> Result<Self, RecordsError> {
        let mut parts = cursor.split('.');
        let (Some(armed), Some(device), Some(sortie), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(RecordsError::InvalidQuery);
        };
        let armed = match armed {
            "u" => Armed::Undated,
            at => Armed::At(Reverse(
                at.strip_prefix('t')
                    .and_then(|ms| ms.parse().ok())
                    .ok_or(RecordsError::InvalidQuery)?,
            )),
        };
        let key = DeviceId::parse(device)
            .zip(SortieId::parse(sortie))
            .map(|(device, sortie)| SortieKey { device, sortie })
            .ok_or(RecordsError::InvalidQuery)?;
        Ok(Self { armed, key })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(year: i64, month: i64, day: i64) -> Day {
        Day { year, month, day }
    }

    #[test]
    fn days_round_trip_through_the_civil_calendar() {
        for days in [-800_000, -1, 0, 1, 10_957, 20_795, 2_932_896] {
            assert_eq!(Day::from_days(days).days(), days);
        }
        assert_eq!(day(1970, 1, 1).days(), 0);
        assert_eq!(Day::from_days(day(2024, 2, 29).days()), day(2024, 2, 29));
    }

    #[test]
    fn malformed_dates_and_months_are_invalid_queries() {
        assert_eq!(Day::parse("2026-12-08").unwrap(), day(2026, 12, 8));
        assert_eq!(Day::parse("2024-02-29").unwrap(), day(2024, 2, 29));
        for bad in [
            "",
            "2026-12",
            "2026-12-8",
            "2026-13-01",
            "2026-00-10",
            "2025-02-29",
            "2026-04-31",
            "2026-12-08x",
            "+026-12-08",
            "2026/12/08",
            "0000-01-01",
        ] {
            assert!(Day::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(
            Day::parse_month("2026-02").unwrap(),
            (day(2026, 2, 1), day(2026, 2, 28))
        );
        for bad in ["2026-2", "2026-13", "26-12", "2026-12-01", "2026"] {
            assert!(Day::parse_month(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_local_day_is_inside_its_own_window() {
        for offset in [-720, -1, 0, 540, 840] {
            let today = day(2026, 12, 10);
            let window = utc_window(Some(today), Some(today), offset);
            let (from, until) = (window.from.unwrap(), window.until.unwrap());
            assert_eq!(until - from, DAY_MS);
            assert_eq!(local_day(from, offset), today, "offset {offset}");
            assert_eq!(local_day(until - 1, offset), today, "offset {offset}");
            assert_eq!(
                local_day(until, offset),
                day(2026, 12, 11),
                "offset {offset}"
            );
        }
    }

    #[test]
    fn cursors_round_trip_and_refuse_what_they_do_not_name() {
        let key = SortieKey {
            device: DeviceId::parse("dx-000000000000000A").unwrap(),
            sortie: SortieId::parse("s-1").unwrap(),
        };
        for armed in [
            Armed::At(Reverse(-5)),
            Armed::At(Reverse(1_765_000_000_000)),
            Armed::Undated,
        ] {
            let sort = SortKey {
                armed,
                key: key.clone(),
            };
            assert_eq!(SortKey::parse(&sort.to_cursor()).unwrap(), sort);
        }
        for bad in [
            "",
            "u",
            "x.dx-000000000000000A.s-1",
            "t.dx-000000000000000A.s-1",
            "t1.dx-000000000000000A",
            "t1.dx-000000000000000A.s-1.extra",
            "t1.bad id.s-1",
        ] {
            assert!(SortKey::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn query_values_outside_their_ranges_are_invalid() {
        assert!(offset(None).is_err());
        assert!(offset(Some(-721)).is_err());
        assert!(offset(Some(841)).is_err());
        assert_eq!(offset(Some(-720)).unwrap(), -720);
        assert_eq!(sysids(Some("1,250")).unwrap(), Some(vec![1, 250]));
        for bad in ["", "0", "251", "1,,2", "x", "1;2", "-1"] {
            assert!(sysids(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn flight_seconds_round_half_up_and_need_an_ordered_pair() {
        assert_eq!(rounded_seconds(754_600), 755);
        assert_eq!(rounded_seconds(754_499), 754);
        assert_eq!(rounded_seconds(500), 1);
        assert_eq!(rounded_seconds(0), 0);
    }
}
