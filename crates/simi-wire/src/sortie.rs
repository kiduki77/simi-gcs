//! The agent's sortie listing `GET /api/v1/sorties` (`dxsky_agent/routes/artifacts.py`): the flights the
//! vehicle holds for the ground to fetch, and the files of each.
//!
//! Reading follows the old GCS (`backend/api/adapters/http_companion_retrieval.py`): listing schema 1 and
//! 2 are read and an absent version is 1; optional metadata of the wrong type reads as absent; a file
//! entry that is not an object is skipped. A malformed required field refuses its sortie, and the other
//! sorties still read. The id and file paths are checked here as well, because the GCS names archive
//! directories and files after them on Windows.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::Read;
use std::num::NonZeroU64;
use std::str::FromStr;

use serde::Deserialize;
use serde::de::{DeserializeOwned, Deserializer, IgnoredAny, SeqAccess, Visitor};
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::ParseDigestError;
use crate::collect::Stamp;
use crate::digest::{parse_hex, write_hex};
use crate::file_name::is_portable_component;

pub const LISTING_PATH: &str = "/api/v1/sorties";
/// One line per file, and a survey flight holds thousands of photos: about 60,000 files fit.
pub const MAX_LISTING_BYTES: usize = 16 * 1024 * 1024;
/// Files in one listing, every sortie together.
pub const MAX_LISTING_FILES: usize = 60_000;
/// Far more flights than a vehicle keeps between two collections.
pub const MAX_LISTING_SORTIES: usize = 4096;
/// Larger than any card a vehicle carries.
pub const MAX_FILE_BYTES: u64 = 1 << 40;
/// Each of the `vehicle` and `time` blocks, which are archived as is.
pub const MAX_METADATA_BYTES: usize = 64 * 1024;
/// The archive root and sortie directory come before it, inside Windows' 260.
pub const MAX_FILE_PATH_BYTES: usize = 240;
pub const MAX_FILE_PATH_DEPTH: usize = 8;
pub const OLDEST_SCHEMA_VERSION: u64 = 1;
pub const CURRENT_SCHEMA_VERSION: u64 = 2;
pub const FIRST_GENERATION: NonZeroU64 = NonZeroU64::MIN;

#[derive(Debug)]
pub struct SortieListing {
    pub schema_version: u64,
    pub sorties: Vec<SortieOffer>,
    /// Sorties refused one by one, in listing order. The GCS shows them; it never fetches them.
    pub rejected: Vec<RejectedSortie>,
}

#[derive(Debug)]
pub struct RejectedSortie {
    /// Position in the agent's `sorties` array.
    pub index: usize,
    pub error: ListingError,
}

/// `closed`: landed, but the vehicle is still pulling the FC log, so `generation` will rise. An open
/// sortie is never listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortieState {
    Closed,
    Complete,
    /// Closed without the FC log.
    Incomplete,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SortieOffer {
    pub sortie_id: SortieId,
    pub files: Vec<SortieFile>,
    pub state: SortieState,
    pub close_reason: Option<String>,
    /// The manifest's own version. A vehicle upgraded mid-life lists sorties of both versions.
    pub schema_version: u64,
    /// Rises with every manifest write that changes `files`. A release names the generation it verified.
    /// At most `i64::MAX`, the most an SQLite integer holds on either side.
    pub generation: NonZeroU64,
    pub sysid: Option<u8>,
    pub armed_at: Option<Stamp>,
    pub disarmed_at: Option<Stamp>,
    pub last_seen: Option<Stamp>,
    pub fc_boot_epoch: Option<u64>,
    pub arm_sequence: Option<u64>,
    pub companion_boot_id: Option<String>,
    /// `{device_id, sysid}` as the recorder saw them when the sortie opened.
    pub vehicle: Option<Map<String, Value>>,
    /// The manifest's `time` block (with `utc_fit`). Archived as is; capture checks move FC time to UTC
    /// with it.
    pub time: Option<Map<String, Value>>,
}

impl SortieOffer {
    /// The ground's identity of an offer: its file list only. Other fields may change and it is still
    /// the same record.
    pub fn files_digest(&self) -> FileDigest {
        let material = self
            .files
            .iter()
            .map(|file| format!("{}\0{}\0{}", file.path.as_str(), file.bytes, file.sha256))
            .collect::<Vec<_>>()
            .join("\n");
        FileDigest(Sha256::digest(material).into())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SortieFile {
    pub role: String,
    pub path: SortieFilePath,
    pub sha256: FileDigest,
    /// At most [`MAX_FILE_BYTES`].
    pub bytes: u64,
    /// The fetch handle, always `/api/v1/sorties/{sortie_id}/files/{path}` as the agent builds it.
    pub url: String,
    pub log_format: Option<String>,
}

/// A sortie id: the legacy `<sysid>-<yyyymmdd>T<hhmmss>Z` or a lowercase UUID, as the agent's
/// `SORTIE_ID_RE`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SortieId(String);

impl SortieId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The sysid a legacy id starts with. A UUID id names none.
    pub fn legacy_sysid(&self) -> Option<u16> {
        let (sysid, _) = self.0.split_once('-')?;
        if sysid.len() > 3 {
            return None;
        }
        sysid.parse().ok()
    }
}

fn is_legacy_id(id: &[u8]) -> bool {
    let Some(dash) = id.iter().position(|&b| b == b'-') else {
        return false;
    };
    let (sysid, rest) = id.split_at(dash);
    let digits = |bytes: &[u8]| bytes.iter().all(u8::is_ascii_digit);
    (1..=3).contains(&sysid.len())
        && digits(sysid)
        && rest.len() == 17
        && digits(&rest[1..9])
        && rest[9] == b'T'
        && digits(&rest[10..16])
        && rest[16] == b'Z'
}

fn is_uuid_id(id: &[u8]) -> bool {
    id.len() == 36
        && id.iter().enumerate().all(|(index, &b)| match index {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
        })
}

impl FromStr for SortieId {
    type Err = ListingError;

    fn from_str(id: &str) -> Result<Self, ListingError> {
        if is_legacy_id(id.as_bytes()) || is_uuid_id(id.as_bytes()) {
            Ok(Self(id.to_owned()))
        } else {
            Err(ListingError::Invalid("sortie_id"))
        }
    }
}

impl fmt::Display for SortieId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A file path relative to the sortie directory, `/`-separated, that names the same file on Windows
/// as on the vehicle: every part a portable name (no device name, no trailing dot or space, no
/// reserved or control character), at most 8 parts and 240 bytes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SortieFilePath(String);

impl SortieFilePath {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The name as Windows compares it: each character upper-cased when that gives one character,
    /// as NTFS's upcase table does, so `ς` and `σ` are one name.
    fn fold(&self) -> String {
        self.0
            .chars()
            .map(|c| {
                let mut upper = c.to_uppercase();
                match (upper.next(), upper.next()) {
                    (Some(one), None) => one,
                    _ => c,
                }
            })
            .collect()
    }
}

impl FromStr for SortieFilePath {
    type Err = ListingError;

    fn from_str(path: &str) -> Result<Self, ListingError> {
        let safe = path.len() <= MAX_FILE_PATH_BYTES
            && path.split('/').count() <= MAX_FILE_PATH_DEPTH
            && path.split('/').all(is_portable_component);
        if safe {
            Ok(Self(path.to_owned()))
        } else {
            Err(ListingError::Invalid("file path"))
        }
    }
}

/// sha256 of file bytes, lowercase hex on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileDigest([u8; 32]);

impl FileDigest {
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for FileDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(f, &self.0)
    }
}

impl FromStr for FileDigest {
    type Err = ParseDigestError;

    fn from_str(text: &str) -> Result<Self, ParseDigestError> {
        parse_hex(text).map(Self)
    }
}

#[derive(Debug)]
pub enum ListingError {
    /// Refused before parsing. `len` is what was read, at most one byte over.
    TooLarge {
        len: usize,
    },
    Io(std::io::Error),
    Malformed(serde_json::Error),
    NotAnObject,
    /// A version this GCS does not read. `None` when it is not even an integer.
    SchemaUnsupported(Option<i64>),
    TooManySorties {
        len: usize,
    },
    TooManyFiles {
        len: usize,
    },
    /// A required field is missing or has the wrong shape.
    Invalid(&'static str),
    /// Two sorties carry this id; neither can be told to be the one the vehicle holds.
    DuplicateSortieId(SortieId),
    /// Two files land on the same archive file on Windows.
    DuplicateFile(SortieFilePath),
    /// A file sits where another file needs a directory.
    FileUnderFile(SortieFilePath),
}

impl fmt::Display for ListingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { len } => {
                write!(f, "sortie listing is {len} bytes, over {MAX_LISTING_BYTES}")
            }
            Self::Io(error) => write!(f, "sortie listing could not be read: {error}"),
            Self::Malformed(error) => write!(f, "sortie listing is not JSON: {error}"),
            Self::NotAnObject => f.write_str("sortie listing is not an object"),
            Self::SchemaUnsupported(version) => write!(
                f,
                "sortie listing schema {version:?}, this GCS reads {OLDEST_SCHEMA_VERSION} to {CURRENT_SCHEMA_VERSION}"
            ),
            Self::TooManySorties { len } => {
                write!(f, "{len} sorties listed, over {MAX_LISTING_SORTIES}")
            }
            Self::TooManyFiles { len } => {
                write!(f, "{len} files listed, over {MAX_LISTING_FILES}")
            }
            Self::Invalid(what) => write!(f, "sortie listing has an invalid {what}"),
            Self::DuplicateSortieId(id) => write!(f, "sortie {id} is listed more than once"),
            Self::DuplicateFile(path) => {
                write!(f, "file {} is listed more than once", path.as_str())
            }
            Self::FileUnderFile(path) => {
                write!(f, "file {} is also a directory", path.as_str())
            }
        }
    }
}

impl std::error::Error for ListingError {}

/// A key that is on the wire, `null` included. Its value is parsed later, field by field, so one bad
/// value names its field and nothing is copied out of the body before then.
fn raw<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<&'de RawValue>, D::Error> {
    <&RawValue>::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
struct RawListing<'a> {
    #[serde(borrow, default, deserialize_with = "raw")]
    schema_version: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "raw")]
    sorties: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct RawSortie<'a> {
    #[serde(borrow, default, deserialize_with = "raw")]
    sortie_id: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "raw")]
    files: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "raw")]
    state: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "raw")]
    close_reason: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "raw")]
    schema_version: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "raw")]
    generation: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "raw")]
    sysid: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "raw")]
    armed_at: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "raw")]
    disarmed_at: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "raw")]
    last_seen: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "raw")]
    fc_boot_epoch: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "raw")]
    arm_sequence: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "raw")]
    companion_boot_id: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "raw")]
    vehicle: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "raw")]
    time: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct RawFile<'a> {
    #[serde(borrow, default, deserialize_with = "raw")]
    role: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "raw")]
    path: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "raw")]
    sha256: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "raw")]
    bytes: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "raw")]
    url: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "raw")]
    log_format: Option<&'a RawValue>,
}

/// Optional metadata: a value of the wrong type reads as absent.
fn lenient<T: DeserializeOwned>(value: Option<&RawValue>) -> Option<T> {
    value.and_then(|value| serde_json::from_str(value.get()).ok())
}

fn required<T: DeserializeOwned>(
    value: Option<&RawValue>,
    key: &'static str,
) -> Result<T, ListingError> {
    lenient(value).ok_or(ListingError::Invalid(key))
}

fn metadata(
    value: Option<&RawValue>,
    key: &'static str,
) -> Result<Option<Map<String, Value>>, ListingError> {
    match value {
        Some(value) if value.get().len() > MAX_METADATA_BYTES => Err(ListingError::Invalid(key)),
        value => Ok(lenient(value)),
    }
}

fn is_object(value: &RawValue) -> bool {
    value.get().trim_start().starts_with('{')
}

enum ArrayError {
    NotAnArray,
    TooLong { len: usize },
}

/// The items of a JSON array, borrowed from the body, at most `max`. Past `max` the rest is only
/// counted, so an array of millions of `0` costs nothing.
fn array(value: &RawValue, max: usize) -> Result<Vec<&RawValue>, ArrayError> {
    struct Items {
        max: usize,
    }

    impl<'de> Visitor<'de> for Items {
        type Value = Result<Vec<&'de RawValue>, usize>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an array")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut items = Vec::new();
            while items.len() < self.max {
                match seq.next_element()? {
                    Some(item) => items.push(item),
                    None => return Ok(Ok(items)),
                }
            }
            let mut len = items.len();
            while seq.next_element::<IgnoredAny>()?.is_some() {
                len += 1;
            }
            Ok(if len > self.max { Err(len) } else { Ok(items) })
        }
    }

    let mut deserializer = serde_json::Deserializer::from_str(value.get());
    match deserializer.deserialize_seq(Items { max }) {
        Ok(Ok(items)) => Ok(items),
        Ok(Err(len)) => Err(ArrayError::TooLong { len }),
        Err(_) => Err(ArrayError::NotAnArray),
    }
}

/// Reads a listing response body, refusing it past [`MAX_LISTING_BYTES`] without reading further.
pub fn read_listing<R: Read>(reader: R) -> Result<SortieListing, ListingError> {
    let mut body = Vec::new();
    reader
        .take(MAX_LISTING_BYTES as u64 + 1)
        .read_to_end(&mut body)
        .map_err(ListingError::Io)?;
    parse_listing(&body)
}

/// Reads one listing body. Size, version and JSON errors refuse the whole listing; anything wrong
/// inside one sortie refuses that sortie only.
pub fn parse_listing(body: &[u8]) -> Result<SortieListing, ListingError> {
    if body.len() > MAX_LISTING_BYTES {
        return Err(ListingError::TooLarge { len: body.len() });
    }
    let document: &RawValue = serde_json::from_slice(body).map_err(ListingError::Malformed)?;
    if !is_object(document) {
        return Err(ListingError::NotAnObject);
    }
    let raw: RawListing<'_> =
        serde_json::from_str(document.get()).map_err(ListingError::Malformed)?;
    let schema_version = match raw.schema_version {
        None => OLDEST_SCHEMA_VERSION,
        Some(version) => lenient::<u64>(Some(version))
            .filter(|version| (OLDEST_SCHEMA_VERSION..=CURRENT_SCHEMA_VERSION).contains(version))
            .ok_or_else(|| ListingError::SchemaUnsupported(lenient(Some(version))))?,
    };
    let items = raw
        .sorties
        .ok_or(ArrayError::NotAnArray)
        .and_then(|sorties| array(sorties, MAX_LISTING_SORTIES))
        .map_err(|error| match error {
            ArrayError::NotAnArray => ListingError::Invalid("sorties"),
            ArrayError::TooLong { len } => ListingError::TooManySorties { len },
        })?;

    let mut sorties = Vec::new();
    let mut rejected = Vec::new();
    let mut files = 0;
    for (index, item) in items.into_iter().enumerate() {
        match offer(item) {
            Ok(offer) => {
                files += offer.files.len();
                if files > MAX_LISTING_FILES {
                    return Err(ListingError::TooManyFiles { len: files });
                }
                sorties.push((index, offer));
            }
            Err(error) => rejected.push(RejectedSortie { index, error }),
        }
    }

    let mut listed = HashMap::<_, usize>::new();
    for (_, offer) in &sorties {
        *listed.entry(offer.sortie_id.clone()).or_default() += 1;
    }
    let (sorties, repeated): (Vec<_>, Vec<_>) = sorties
        .into_iter()
        .partition(|(_, offer)| listed[&offer.sortie_id] == 1);
    rejected.extend(repeated.into_iter().map(|(index, offer)| RejectedSortie {
        index,
        error: ListingError::DuplicateSortieId(offer.sortie_id),
    }));
    rejected.sort_by_key(|rejected| rejected.index);
    Ok(SortieListing {
        schema_version,
        sorties: sorties.into_iter().map(|(_, offer)| offer).collect(),
        rejected,
    })
}

fn offer(item: &RawValue) -> Result<SortieOffer, ListingError> {
    let raw: RawSortie<'_> =
        serde_json::from_str(item.get()).map_err(|_| ListingError::Invalid("sortie"))?;
    let sortie_id: SortieId = required::<String>(raw.sortie_id, "sortie_id")?.parse()?;
    let entries = raw
        .files
        .ok_or(ArrayError::NotAnArray)
        .and_then(|files| array(files, MAX_LISTING_FILES))
        .map_err(|error| match error {
            ArrayError::NotAnArray => ListingError::Invalid("files"),
            ArrayError::TooLong { len } => ListingError::TooManyFiles { len },
        })?;
    let files = entries
        .into_iter()
        .filter(|entry| is_object(entry))
        .map(|entry| file(entry, &sortie_id))
        .collect::<Result<Vec<_>, _>>()?;
    check_archive_names(&files)?;
    let state = match raw.state.map(|state| lenient::<String>(Some(state))) {
        None => SortieState::Complete,
        Some(Some(state)) => match state.as_str() {
            "closed" => SortieState::Closed,
            "complete" => SortieState::Complete,
            "incomplete" => SortieState::Incomplete,
            _ => return Err(ListingError::Invalid("state")),
        },
        Some(None) => return Err(ListingError::Invalid("state")),
    };
    let generation = match raw.generation {
        None => FIRST_GENERATION,
        Some(generation) => required::<NonZeroU64>(Some(generation), "generation")?,
    };
    if i64::try_from(generation.get()).is_err() {
        return Err(ListingError::Invalid("generation"));
    }
    let sysid = lenient::<u8>(raw.sysid);
    if let (Some(sysid), Some(named)) = (sysid, sortie_id.legacy_sysid())
        && u16::from(sysid) != named
    {
        return Err(ListingError::Invalid("sysid"));
    }
    Ok(SortieOffer {
        files,
        state,
        close_reason: lenient(raw.close_reason),
        schema_version: lenient(raw.schema_version).unwrap_or(OLDEST_SCHEMA_VERSION),
        generation,
        sysid,
        armed_at: lenient(raw.armed_at),
        disarmed_at: lenient(raw.disarmed_at),
        last_seen: lenient(raw.last_seen),
        fc_boot_epoch: lenient(raw.fc_boot_epoch),
        arm_sequence: lenient(raw.arm_sequence),
        companion_boot_id: lenient(raw.companion_boot_id),
        vehicle: metadata(raw.vehicle, "vehicle")?,
        time: metadata(raw.time, "time")?,
        sortie_id,
    })
}

fn file(entry: &RawValue, sortie_id: &SortieId) -> Result<SortieFile, ListingError> {
    let raw: RawFile<'_> =
        serde_json::from_str(entry.get()).map_err(|_| ListingError::Invalid("file"))?;
    let path: SortieFilePath = required::<String>(raw.path, "path")?.parse()?;
    let bytes = required::<u64>(raw.bytes, "bytes")?;
    if bytes > MAX_FILE_BYTES {
        return Err(ListingError::Invalid("bytes"));
    }
    let url = required::<String>(raw.url, "url")?;
    if url != format!("/api/v1/sorties/{sortie_id}/files/{}", path.as_str()) {
        return Err(ListingError::Invalid("url"));
    }
    Ok(SortieFile {
        role: lenient(raw.role).unwrap_or_default(),
        sha256: required::<String>(raw.sha256, "sha256")?
            .parse()
            .map_err(|_| ListingError::Invalid("sha256"))?,
        bytes,
        url,
        log_format: lenient(raw.log_format),
        path,
    })
}

/// `DELETE /api/v1/sorties/{id}?generation={generation}`. The generation always goes: without it the
/// agent releases whatever generation it holds then.
pub fn release_path(id: &SortieId, generation: NonZeroU64) -> String {
    format!("{LISTING_PATH}/{id}?generation={generation}")
}

/// What the agent answered to a release, when it is one of the answers the contract names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseAnswer {
    /// 200: the sortie is released. `already` when the agent answered from the tombstone of an
    /// earlier release. `sortie_id` is the one the answer names, for the caller to compare.
    Released {
        sortie_id: String,
        generation: Option<NonZeroU64>,
        already: bool,
        reason: ReleaseReason,
    },
    /// 409 `generation_mismatch`: the agent holds this generation and deleted nothing.
    GenerationMismatch { generation: NonZeroU64 },
    /// 409 `sortie_log_pending`: the vehicle still pulls the FC log into it; nothing deleted.
    LogPending,
    /// 404 `sortie_not_found`: neither the sortie nor a tombstone of it.
    NotFound,
}

/// The tombstone's `release_reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseReason {
    ReleasedByGcs,
    DiskFloor,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseAnswerError {
    /// A 200 that names no sortie or no tombstone, or does not parse.
    Invalid,
    /// Any status or refusal the contract does not name for a release.
    Status(u16),
}

/// Reads a release answer the agent signed.
pub fn parse_release_answer(status: u16, body: &[u8]) -> Result<ReleaseAnswer, ReleaseAnswerError> {
    let document = serde_json::from_slice::<Value>(body).ok();
    let code = || {
        document
            .as_ref()?
            .get("detail")?
            .get("code")?
            .as_str()
            .map(str::to_owned)
    };
    match (status, code().as_deref()) {
        (200, _) => document
            .as_ref()
            .and_then(released)
            .ok_or(ReleaseAnswerError::Invalid),
        (404, Some("sortie_not_found")) => Ok(ReleaseAnswer::NotFound),
        (409, Some("sortie_log_pending")) => Ok(ReleaseAnswer::LogPending),
        (409, Some("generation_mismatch")) => document
            .as_ref()
            .and_then(|document| document["detail"]["generation"].as_u64())
            .and_then(NonZeroU64::new)
            .map(|generation| ReleaseAnswer::GenerationMismatch { generation })
            .ok_or(ReleaseAnswerError::Status(status)),
        _ => Err(ReleaseAnswerError::Status(status)),
    }
}

/// A 200 that names its sortie and its tombstone. An absent `already_released` reads false and a
/// `generation` that is not a positive integer reads as none, which the caller treats as another
/// edition.
fn released(document: &Value) -> Option<ReleaseAnswer> {
    let object = document.as_object()?;
    object.get("tombstone")?.as_str()?;
    let already = match object.get("already_released") {
        None | Some(Value::Null) => false,
        Some(already) => already.as_bool()?,
    };
    let reason = match object.get("release_reason").and_then(Value::as_str) {
        Some("released_by_gcs") => ReleaseReason::ReleasedByGcs,
        Some("disk_floor") => ReleaseReason::DiskFloor,
        _ => ReleaseReason::Unknown,
    };
    Some(ReleaseAnswer::Released {
        sortie_id: object.get("sortie_id")?.as_str()?.to_owned(),
        generation: object
            .get("generation")
            .and_then(Value::as_u64)
            .and_then(NonZeroU64::new),
        already,
        reason,
    })
}

/// `POST`, no body. Asks the companion to stop a running FC log pull before an ArduPilot arm.
pub const YIELD_PATH: &str = "/api/v1/flight-log/yield";

/// The agent's 200 to [`YIELD_PATH`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YieldAnswer {
    /// Whether the recorder answered within the agent's wait. False: the request stays filed and
    /// may be honoured late.
    pub answered: bool,
    pub was_pulling: bool,
    pub sortie_id: Option<String>,
    pub attempts: Option<u32>,
}

/// A 200 without `answered` and `was_pulling` as booleans, or not JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct YieldAnswerInvalid;

pub fn parse_yield_answer(body: &[u8]) -> Result<YieldAnswer, YieldAnswerInvalid> {
    let document: Value = serde_json::from_slice(body).map_err(|_| YieldAnswerInvalid)?;
    let flag = |key: &str| {
        document
            .get(key)
            .and_then(Value::as_bool)
            .ok_or(YieldAnswerInvalid)
    };
    Ok(YieldAnswer {
        answered: flag("answered")?,
        was_pulling: flag("was_pulling")?,
        sortie_id: document
            .get("sortie_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        attempts: document
            .get("attempts")
            .and_then(Value::as_u64)
            .and_then(|attempts| u32::try_from(attempts).ok()),
    })
}

/// Every file gets its own archive file on Windows: no two paths equal without case, and no path is
/// both a file and a directory (`a` and `a/b`).
fn check_archive_names(files: &[SortieFile]) -> Result<(), ListingError> {
    let mut names = HashSet::new();
    let mut directories = HashSet::new();
    for file in files {
        let name = file.path.fold();
        directories.extend(
            name.match_indices('/')
                .map(|(end, _)| name[..end].to_owned()),
        );
        if !names.insert(name) {
            return Err(ListingError::DuplicateFile(file.path.clone()));
        }
    }
    match files
        .iter()
        .find(|file| directories.contains(&file.path.fold()))
    {
        Some(file) => Err(ListingError::FileUnderFile(file.path.clone())),
        None => Ok(()),
    }
}
