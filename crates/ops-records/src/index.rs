//! The sortie index in `gcs.db` (spec REC-16, REC-24): which sorties this GCS holds in its archive,
//! at which generation, and the files of each with their sha256.
//!
//! A sortie is named by the vehicle, `device_id/sortie_id`, never by the GCS. The archive keeps its
//! files under `<root>/<device_id>/<sortie_id>/g<generation>/` exactly as the vehicle listed them,
//! so a new generation is written beside the held one and never over a file the index names. The
//! index is the record that must not be lost; everything derived from the files lives in the cache.
//!
//! Writers take a [`Transaction`] so the step that fetched or imported the files indexes them in
//! the same transaction as its own record.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};

use ops_api::Sysid;
use serde::{Deserialize, Serialize};
use simi_store::StoreError;
use simi_store::rusqlite::{Connection, Transaction, params, params_from_iter};
use utoipa::ToSchema;

use crate::RecordOrigin;

/// The archive's directory under `var/`.
pub const ARCHIVE_DIR: &str = "sorties";
/// The file under the archive root that a restore leaves (G8-03). While it exists, no automatic
/// path removes a generation directory.
pub const RESTORED_MARKER: &str = ".restored";

/// The longest device or sortie id. Real ones are 19 (`dx-` and 16 digits) and 36 (a UUID).
const MAX_ID_BYTES: usize = 64;
const WINDOWS_DEVICE_NAMES: [&str; 22] = [
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// One archive directory name: ASCII letters, digits, `-` and `_`, at most 64 bytes, and not a
/// Windows device name.
fn is_directory_name(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_BYTES
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && !WINDOWS_DEVICE_NAMES.contains(&id.to_ascii_lowercase().as_str())
}

/// The companion device a sortie came from, as the registry names it. One spelling only, the
/// registry's and the drone's: lowercase through the first `-`, uppercase after it, as in
/// `dx-0123456789ABCDEF`. Windows folds case in paths, so two spellings would share a directory.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DeviceId(String);

impl DeviceId {
    /// The id in its one spelling.
    pub fn parse(id: &str) -> Option<Self> {
        if !is_directory_name(id) {
            return None;
        }
        let split = id.find('-').map_or(0, |dash| dash + 1);
        let (prefix, digits) = id.split_at(split);
        Some(Self(
            prefix.to_ascii_lowercase() + &digits.to_ascii_uppercase(),
        ))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A sortie id as the vehicle gave it. The wire contract checks its exact form; this checks only
/// that it names one archive directory.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SortieId(String);

impl SortieId {
    pub fn parse(id: &str) -> Option<Self> {
        is_directory_name(id).then(|| Self(id.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SortieId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SortieKey {
    pub device: DeviceId,
    pub sortie: SortieId,
}

impl SortieKey {
    /// Whether `other` names the same sortie directory on a volume that folds ASCII case, as
    /// Windows does.
    pub fn shares_directory(&self, other: &SortieKey) -> bool {
        self.device
            .as_str()
            .eq_ignore_ascii_case(other.device.as_str())
            && self
                .sortie
                .as_str()
                .eq_ignore_ascii_case(other.sortie.as_str())
    }
}

/// How the vehicle closed the sortie. `Unknown` is a reason this GCS does not know, or none given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    Disarm,
    /// The vehicle never saw the disarm, and closed the sortie later.
    DisarmUnseen,
    Unknown,
}

impl EndReason {
    /// The vehicle's `close_reason`.
    pub fn from_close_reason(reason: Option<&str>) -> Self {
        match reason {
            Some("disarm") => EndReason::Disarm,
            Some("disarm_unseen") => EndReason::DisarmUnseen,
            _ => EndReason::Unknown,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            EndReason::Disarm => "disarm",
            EndReason::DisarmUnseen => "disarm_unseen",
            EndReason::Unknown => "unknown",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        [
            EndReason::Disarm,
            EndReason::DisarmUnseen,
            EndReason::Unknown,
        ]
        .into_iter()
        .find(|reason| reason.as_str() == text)
    }
}

/// Whether the GCS took every file the vehicle offered at the held generation, or chose some.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Holding {
    All,
    Some,
}

impl Holding {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Holding::All => "all",
            Holding::Some => "some",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        [Holding::All, Holding::Some]
            .into_iter()
            .find(|holding| holding.as_str() == text)
    }
}

/// What the last archive check found on disk for the sortie.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveState {
    Ok,
    FilesMissing,
    HashMismatch,
}

impl ArchiveState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ArchiveState::Ok => "ok",
            ArchiveState::FilesMissing => "files_missing",
            ArchiveState::HashMismatch => "hash_mismatch",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        [
            ArchiveState::Ok,
            ArchiveState::FilesMissing,
            ArchiveState::HashMismatch,
        ]
        .into_iter()
        .find(|state| state.as_str() == text)
    }
}

/// A file of a sortie: its path under the sortie directory, the vehicle's role for it, its sha256
/// in lowercase hex, and its size.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
pub struct SortieFile {
    pub path: String,
    pub role: String,
    pub sha256: String,
    pub bytes: u64,
}

/// A held sortie. Times are UTC milliseconds, present only when the vehicle stamped them on GPS
/// UTC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortieIndexRow {
    pub key: SortieKey,
    pub generation: NonZeroU64,
    pub origin: RecordOrigin,
    pub sysid: Option<Sysid>,
    pub armed_at_ms: Option<i64>,
    pub disarmed_at_ms: Option<i64>,
    pub end: EndReason,
    pub holding: Holding,
    pub archive: ArchiveState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedSortie {
    pub row: SortieIndexRow,
    /// In path order.
    pub files: Vec<SortieFile>,
}

/// A sortie key as a request names it. It may not parse.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SortieKeyRef {
    pub device_id: String,
    pub sortie_id: String,
}

/// Where the archive keeps sortie files.
#[derive(Debug, Clone)]
pub struct Archive {
    root: PathBuf,
}

impl Archive {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The directory of one sortie, holding one directory per generation.
    pub fn sortie_dir(&self, key: &SortieKey) -> PathBuf {
        self.root
            .join(key.device.as_str())
            .join(key.sortie.as_str())
    }

    /// The directory of one generation of a sortie. Its files sit under it at their listed paths.
    pub fn generation_dir(&self, key: &SortieKey, generation: NonZeroU64) -> PathBuf {
        self.sortie_dir(key).join(generation_dir_name(generation))
    }

    /// Whether the restore marker is present, or its metadata cannot be read for a reason other
    /// than its absence.
    pub fn restored(&self) -> bool {
        match std::fs::symlink_metadata(self.root.join(RESTORED_MARKER)) {
            Ok(_) => true,
            Err(error) => error.kind() != std::io::ErrorKind::NotFound,
        }
    }
}

/// A generation as SQLite stores it. The listing boundary refuses one above `i64::MAX`, so this
/// refuses only what skipped it.
pub(crate) fn generation_column(generation: NonZeroU64) -> Result<i64, StoreError> {
    i64::try_from(generation.get()).map_err(|error| {
        StoreError::from(simi_store::rusqlite::Error::ToSqlConversionFailure(
            Box::new(error),
        ))
    })
}

/// `g` and the generation, the name of a generation's directory.
pub fn generation_dir_name(generation: NonZeroU64) -> String {
    format!("g{generation}")
}

/// The generation a directory named by [`generation_dir_name`] holds.
pub fn parse_generation_dir(name: &str) -> Option<NonZeroU64> {
    let digits = name.strip_prefix('g')?;
    if digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Why [`put`] wrote nothing.
#[derive(Debug)]
pub enum PutError {
    /// A file path that would leave the sortie directory, is no portable name on Windows, lands on
    /// the same archive file as another, or sits where another file needs a directory. Or a sha256
    /// that is not 64 lowercase hex digits.
    InvalidFile(String),
    Store(StoreError),
}

impl From<StoreError> for PutError {
    fn from(error: StoreError) -> Self {
        PutError::Store(error)
    }
}

impl From<simi_store::rusqlite::Error> for PutError {
    fn from(error: simi_store::rusqlite::Error) -> Self {
        PutError::Store(error.into())
    }
}

impl fmt::Display for PutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PutError::InvalidFile(path) => write!(f, "sortie file {path:?} is not archivable"),
            PutError::Store(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for PutError {}

/// The longest file path, and the most parts it may have, as the sortie wire contract allows.
const MAX_FILE_PATH_BYTES: usize = 240;
const MAX_FILE_PATH_DEPTH: usize = 8;
const MAX_PART_BYTES: usize = 255;

/// A `/`-separated path under the sortie directory whose every part is a plain name on Windows: no
/// `.` or `..`, no device name, no 8.3 alias, no trailing dot or space, no reserved or control
/// character.
pub fn is_file_path(path: &str) -> bool {
    path.len() <= MAX_FILE_PATH_BYTES
        && path.split('/').count() <= MAX_FILE_PATH_DEPTH
        && path.split('/').all(is_portable_part)
}

fn is_portable_part(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or(part).trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    let numbered_device = ["COM", "LPT"].iter().any(|prefix| {
        upper.strip_prefix(prefix).is_some_and(|rest| {
            let mut chars = rest.chars();
            matches!(
                (chars.next(), chars.next()),
                (Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'), None)
            )
        })
    });
    let short_alias = stem.rsplit_once('~').is_some_and(|(_, number)| {
        !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())
    });
    !part.is_empty()
        && part.len() <= MAX_PART_BYTES
        && !part.ends_with(['.', ' '])
        && !part.chars().any(is_forbidden)
        && !matches!(
            upper.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
        && !numbered_device
        && !short_alias
}

/// The bidi controls a name or a reason must not hold.
pub(crate) fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Control characters, Windows' reserved punctuation, and the bidi controls.
fn is_forbidden(c: char) -> bool {
    matches!(
        c,
        '\0'..='\u{1f}' | '\u{7f}' | '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*'
    ) || is_bidi_control(c)
}

fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A path as Windows compares it: each character upper-cased when that gives one character, as
/// NTFS's upcase table does, so `ς` and `σ` are one name.
pub fn fold_case(path: &str) -> String {
    path.chars()
        .map(|c| {
            let mut upper = c.to_uppercase();
            match (upper.next(), upper.next()) {
                (Some(one), None) => one,
                _ => c,
            }
        })
        .collect()
}

/// Every path archivable, no two the same file on Windows, none under another, every digest hex.
pub fn check_files(files: &[SortieFile]) -> Result<(), PutError> {
    let mut names = HashSet::new();
    let mut directories = HashSet::new();
    for file in files {
        if !is_file_path(&file.path) || !is_sha256_hex(&file.sha256) {
            return Err(PutError::InvalidFile(file.path.clone()));
        }
        let name = fold_case(&file.path);
        directories.extend(
            name.match_indices('/')
                .map(|(end, _)| name[..end].to_owned()),
        );
        if !names.insert(name) {
            return Err(PutError::InvalidFile(file.path.clone()));
        }
    }
    match files
        .iter()
        .find(|file| directories.contains(&fold_case(&file.path)))
    {
        Some(file) => Err(PutError::InvalidFile(file.path.clone())),
        None => Ok(()),
    }
}

/// Indexes `sortie`, replacing what was held for its key: a new generation replaces the old one and
/// its file list. The origin stays the one the key was first indexed with (REC-05). Write it in the
/// transaction that placed the files. A file list the archive could not hold under the sortie
/// directory is refused before anything is written. Call it only while holding the sortie's slot,
/// so no other writer replaces the row between its read and this write.
pub fn put(tx: &Transaction<'_>, sortie: &IndexedSortie, now_ms: i64) -> Result<(), PutError> {
    check_files(&sortie.files)?;
    let row = &sortie.row;
    let (device, id) = (row.key.device.as_str(), row.key.sortie.as_str());
    tx.execute(
        "DELETE FROM sortie_files WHERE device_id = ?1 AND sortie_id = ?2",
        params![device, id],
    )?;
    tx.execute(
        "INSERT INTO sorties (device_id, sortie_id, generation, origin, sysid, armed_at_ms,
             disarmed_at_ms, end_reason, holding, archive_state, indexed_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT (device_id, sortie_id) DO UPDATE SET
             generation = excluded.generation, sysid = excluded.sysid,
             armed_at_ms = excluded.armed_at_ms, disarmed_at_ms = excluded.disarmed_at_ms,
             end_reason = excluded.end_reason, holding = excluded.holding,
             archive_state = excluded.archive_state, indexed_at_ms = excluded.indexed_at_ms",
        params![
            device,
            id,
            generation_column(row.generation)?,
            row.origin.as_str(),
            row.sysid.map(Sysid::get),
            row.armed_at_ms,
            row.disarmed_at_ms,
            row.end.as_str(),
            row.holding.as_str(),
            row.archive.as_str(),
            now_ms,
        ],
    )?;
    // An imported sortie's context belongs to its generation; the UPSERT above cascades nothing.
    tx.execute(
        "DELETE FROM sortie_context WHERE device_id = ?1 AND sortie_id = ?2 AND generation != ?3",
        params![device, id, generation_column(row.generation)?],
    )?;
    let mut insert = tx.prepare(
        "INSERT INTO sortie_files (device_id, sortie_id, path, role, sha256, bytes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    for file in &sortie.files {
        insert.execute(params![
            device,
            id,
            file.path,
            file.role,
            file.sha256,
            i64::try_from(file.bytes).unwrap_or(i64::MAX),
        ])?;
    }
    Ok(())
}

/// Sets the sortie's `archive_state`, only where the row still holds `generation`. Call it while
/// holding the sortie's slot.
pub fn mark_archive(
    tx: &Transaction<'_>,
    key: &SortieKey,
    generation: NonZeroU64,
    state: ArchiveState,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE sorties SET archive_state = ?4
             WHERE device_id = ?1 AND sortie_id = ?2 AND generation = ?3",
        params![
            key.device.as_str(),
            key.sortie.as_str(),
            generation_column(generation)?,
            state.as_str(),
        ],
    )?;
    Ok(())
}

/// The `indexed_at_ms` of every held sortie.
pub fn stamps(conn: &Connection) -> Result<HashMap<SortieKey, i64>, StoreError> {
    let mut statement = conn.prepare("SELECT device_id, sortie_id, indexed_at_ms FROM sorties")?;
    let mut found = statement.query([])?;
    let mut stamps = HashMap::new();
    while let Some(raw) = found.next()? {
        let key = key(&raw.get::<_, String>(0)?, &raw.get::<_, String>(1)?)?;
        stamps.insert(key, raw.get(2)?);
    }
    Ok(stamps)
}

/// One held sortie with its files and its `indexed_at_ms`.
pub fn get_stamped(
    conn: &Connection,
    key: &SortieKey,
) -> Result<Option<(IndexedSortie, i64)>, StoreError> {
    let Some(held) = get(conn, key)? else {
        return Ok(None);
    };
    let stamp = conn.query_row(
        "SELECT indexed_at_ms FROM sorties WHERE device_id = ?1 AND sortie_id = ?2",
        params![key.device.as_str(), key.sortie.as_str()],
        |row| row.get(0),
    )?;
    Ok(Some((held, stamp)))
}

/// Writes `state` for the sortie only when its row still equals `seen` (generation, files,
/// `archive_state` and `indexed_at_ms`). `true` when it wrote.
pub fn mark_checked(
    tx: &Transaction<'_>,
    seen: &(IndexedSortie, i64),
    state: ArchiveState,
) -> Result<bool, StoreError> {
    let (sortie, stamp) = seen;
    let unchanged = get_stamped(tx, &sortie.row.key)?
        .is_some_and(|(now, now_stamp)| now == *sortie && now_stamp == *stamp);
    if unchanged {
        mark_archive(tx, &sortie.row.key, sortie.row.generation, state)?;
    }
    Ok(unchanged)
}

/// Removes the sortie's index row and its file rows. `true` when a row was there.
pub fn remove(tx: &Transaction<'_>, key: &SortieKey) -> Result<bool, StoreError> {
    let (device, id) = (key.device.as_str(), key.sortie.as_str());
    tx.execute(
        "DELETE FROM sortie_files WHERE device_id = ?1 AND sortie_id = ?2",
        params![device, id],
    )?;
    let removed = tx.execute(
        "DELETE FROM sorties WHERE device_id = ?1 AND sortie_id = ?2",
        params![device, id],
    )?;
    Ok(removed > 0)
}

/// The bytes of every held file, summed.
pub fn held_bytes(conn: &Connection) -> Result<u64, StoreError> {
    let total: i64 = conn.query_row(
        "SELECT COALESCE(SUM(bytes), 0) FROM sortie_files",
        [],
        |row| row.get(0),
    )?;
    Ok(u64::try_from(total).unwrap_or(0))
}

/// Every held sortie of `device` with its files, in sortie id order.
pub fn of_device(conn: &Connection, device: &DeviceId) -> Result<Vec<IndexedSortie>, StoreError> {
    read(conn, Some(device.as_str()), None)
}

/// One held sortie with its files.
pub fn get(conn: &Connection, key: &SortieKey) -> Result<Option<IndexedSortie>, StoreError> {
    let found = read(conn, Some(key.device.as_str()), Some(key.sortie.as_str()))?;
    Ok(found.into_iter().next())
}

/// Every held sortie with its files, in key order.
pub fn all(conn: &Connection) -> Result<Vec<IndexedSortie>, StoreError> {
    read(conn, None, None)
}

/// Every held sortie without its files, in key order.
pub fn rows(conn: &Connection) -> Result<Vec<SortieIndexRow>, StoreError> {
    let mut rows = conn.prepare(&format!("{SELECT_ROWS} ORDER BY device_id, sortie_id"))?;
    let mut found = rows.query([])?;
    let mut held = Vec::new();
    while let Some(raw) = found.next()? {
        held.push(index_row(raw)?);
    }
    Ok(held)
}

const SELECT_ROWS: &str = "SELECT device_id, sortie_id, generation, origin, sysid, armed_at_ms,
    disarmed_at_ms, end_reason, holding, archive_state FROM sorties";

/// The held sorties of one device, of one sortie, or all. Each given column narrows by equality,
/// so both queries use the `(device_id, sortie_id)` primary keys instead of scanning every held
/// file.
fn read(
    conn: &Connection,
    device: Option<&str>,
    sortie: Option<&str>,
) -> Result<Vec<IndexedSortie>, StoreError> {
    let (narrowed, args): (&str, Vec<&str>) = match (device, sortie) {
        (Some(device), Some(sortie)) => (
            "WHERE device_id = ?1 AND sortie_id = ?2",
            vec![device, sortie],
        ),
        (Some(device), None) => ("WHERE device_id = ?1", vec![device]),
        (None, Some(sortie)) => ("WHERE sortie_id = ?1", vec![sortie]),
        (None, None) => ("", Vec::new()),
    };
    let mut rows = conn.prepare(&format!(
        "{SELECT_ROWS} {narrowed} ORDER BY device_id, sortie_id"
    ))?;
    let mut held = BTreeMap::new();
    let mut found = rows.query(params_from_iter(&args))?;
    while let Some(raw) = found.next()? {
        let row = index_row(raw)?;
        held.insert(row.key.clone(), (row, Vec::new()));
    }
    let mut files = conn.prepare(&format!(
        "SELECT device_id, sortie_id, path, role, sha256, bytes FROM sortie_files
         {narrowed} ORDER BY device_id, sortie_id, path"
    ))?;
    let mut found = files.query(params_from_iter(&args))?;
    while let Some(raw) = found.next()? {
        let key = key(&raw.get::<_, String>(0)?, &raw.get::<_, String>(1)?)?;
        let file = SortieFile {
            path: raw.get(2)?,
            role: raw.get(3)?,
            sha256: raw.get(4)?,
            bytes: u64::try_from(raw.get::<_, i64>(5)?).map_err(|_| corrupt("bytes"))?,
        };
        if let Some((_, files)) = held.get_mut(&key) {
            files.push(file);
        }
    }
    Ok(held
        .into_values()
        .map(|(row, files)| IndexedSortie { row, files })
        .collect())
}

fn index_row(raw: &simi_store::rusqlite::Row<'_>) -> Result<SortieIndexRow, StoreError> {
    let text = |index: usize| raw.get::<_, String>(index);
    let generation = u64::try_from(raw.get::<_, i64>(2)?)
        .ok()
        .and_then(NonZeroU64::new)
        .ok_or_else(|| corrupt("generation"))?;
    let sysid = match raw.get::<_, Option<u8>>(4)? {
        Some(sysid) => Some(Sysid::new(sysid).ok_or_else(|| corrupt("sysid"))?),
        None => None,
    };
    Ok(SortieIndexRow {
        key: key(&text(0)?, &text(1)?)?,
        generation,
        origin: RecordOrigin::parse(&text(3)?).ok_or_else(|| corrupt("origin"))?,
        sysid,
        armed_at_ms: raw.get(5)?,
        disarmed_at_ms: raw.get(6)?,
        end: EndReason::parse(&text(7)?).ok_or_else(|| corrupt("end_reason"))?,
        holding: Holding::parse(&text(8)?).ok_or_else(|| corrupt("holding"))?,
        archive: ArchiveState::parse(&text(9)?).ok_or_else(|| corrupt("archive_state"))?,
    })
}

fn key(device: &str, sortie: &str) -> Result<SortieKey, StoreError> {
    Ok(SortieKey {
        device: DeviceId::parse(device).ok_or_else(|| corrupt("device_id"))?,
        sortie: SortieId::parse(sortie).ok_or_else(|| corrupt("sortie_id"))?,
    })
}

fn corrupt(column: &'static str) -> StoreError {
    StoreError::from(simi_store::rusqlite::Error::FromSqlConversionFailure(
        0,
        simi_store::rusqlite::types::Type::Text,
        format!("sorties.{column} holds a value this build does not read").into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unreadable_marker_counts_as_present() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join(ARCHIVE_DIR);
        std::fs::create_dir_all(&root).unwrap();
        let archive = Archive::new(&root);
        assert!(!archive.restored(), "no marker");
        std::fs::write(root.join(RESTORED_MARKER), b"").unwrap();
        assert!(archive.restored(), "a marker");

        let unreadable = Archive::new(dir.path().join("bad\0root"));
        assert!(
            unreadable.restored(),
            "metadata that fails for a reason other than absence counts as present"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = dir.path().join("locked");
            std::fs::create_dir_all(&locked).unwrap();
            std::fs::write(locked.join(RESTORED_MARKER), b"").unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            let denied = std::fs::symlink_metadata(locked.join(RESTORED_MARKER)).is_err();
            if denied {
                assert!(
                    Archive::new(&locked).restored(),
                    "permission denied counts as present"
                );
            }
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
}
