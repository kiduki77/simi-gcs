//! The agent's sortie listing `GET /api/v1/sorties` (`dxsky_agent/routes/artifacts.py`): the flights the
//! vehicle holds for the ground to fetch, and the files of each.
//!
//! Reading follows the old GCS (`backend/api/adapters/http_companion_retrieval.py`): listing schema 1 and
//! 2 are read and an absent version is 1; a malformed required field refuses the whole listing; optional
//! metadata of the wrong type reads as absent; a file entry that is not an object is skipped. The id and
//! file paths are checked here as well, because the GCS names archive directories and files after them.

use std::fmt;
use std::num::NonZeroU64;
use std::str::FromStr;

use serde::Deserialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::ParseDigestError;
use crate::collect::Stamp;
use crate::digest::{parse_hex, write_hex};

pub const LISTING_PATH: &str = "/api/v1/sorties";
/// One line per file, and a survey flight holds thousands of photos: about 60,000 files fit.
pub const MAX_LISTING_BYTES: usize = 16 * 1024 * 1024;
pub const OLDEST_SCHEMA_VERSION: u64 = 1;
pub const CURRENT_SCHEMA_VERSION: u64 = 2;
pub const FIRST_GENERATION: NonZeroU64 = NonZeroU64::MIN;

#[derive(Debug, Clone, PartialEq)]
pub struct SortieListing {
    pub schema_version: u64,
    pub sorties: Vec<SortieOffer>,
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
    pub bytes: u64,
    /// The fetch handle; the agent builds it, the ground never does.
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

/// A file path relative to the sortie directory, `/`-separated, with no empty, `.` or `..` part.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SortieFilePath(String);

impl SortieFilePath {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for SortieFilePath {
    type Err = ListingError;

    fn from_str(path: &str) -> Result<Self, ListingError> {
        let safe = !path.contains(['\\', '\0', ':'])
            && path
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != "..");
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
    /// Refused before parsing.
    TooLarge {
        len: usize,
    },
    Malformed(serde_json::Error),
    NotAnObject,
    /// A version this GCS does not read. `None` when it is not even an integer.
    SchemaUnsupported(Option<i64>),
    /// A required field is missing or has the wrong shape.
    Invalid(&'static str),
}

impl fmt::Display for ListingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { len } => {
                write!(f, "sortie listing is {len} bytes, over {MAX_LISTING_BYTES}")
            }
            Self::Malformed(error) => write!(f, "sortie listing is not JSON: {error}"),
            Self::NotAnObject => f.write_str("sortie listing is not an object"),
            Self::SchemaUnsupported(version) => write!(
                f,
                "sortie listing schema {version:?}, this GCS reads {OLDEST_SCHEMA_VERSION} to {CURRENT_SCHEMA_VERSION}"
            ),
            Self::Invalid(what) => write!(f, "sortie listing has an invalid {what}"),
        }
    }
}

impl std::error::Error for ListingError {}

/// A JSON integer, never `true`.
fn int(value: &Value) -> Option<i64> {
    value.as_i64()
}

fn uint(value: &Value) -> Option<u64> {
    value.as_u64()
}

fn text(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(str::to_owned)
}

fn object(value: Option<&Value>) -> Option<Map<String, Value>> {
    value.and_then(Value::as_object).cloned()
}

fn stamp(value: Option<&Value>) -> Option<Stamp> {
    value.and_then(|value| Stamp::deserialize(value).ok())
}

fn required<'a>(raw: &'a Map<String, Value>, key: &'static str) -> Result<&'a Value, ListingError> {
    raw.get(key).ok_or(ListingError::Invalid(key))
}

fn required_str<'a>(
    raw: &'a Map<String, Value>,
    key: &'static str,
) -> Result<&'a str, ListingError> {
    required(raw, key)?
        .as_str()
        .ok_or(ListingError::Invalid(key))
}

/// Reads one listing body. The transport must stop reading at [`MAX_LISTING_BYTES`]; this refuses a
/// longer body before parsing as well.
pub fn parse_listing(body: &[u8]) -> Result<SortieListing, ListingError> {
    if body.len() > MAX_LISTING_BYTES {
        return Err(ListingError::TooLarge { len: body.len() });
    }
    let document: Value = serde_json::from_slice(body).map_err(ListingError::Malformed)?;
    let document = document.as_object().ok_or(ListingError::NotAnObject)?;
    let schema_version = match document.get("schema_version") {
        None => OLDEST_SCHEMA_VERSION,
        Some(version) => uint(version)
            .filter(|version| (OLDEST_SCHEMA_VERSION..=CURRENT_SCHEMA_VERSION).contains(version))
            .ok_or_else(|| ListingError::SchemaUnsupported(int(version)))?,
    };
    let sorties = document
        .get("sorties")
        .and_then(Value::as_array)
        .ok_or(ListingError::Invalid("sorties"))?
        .iter()
        .map(offer)
        .collect::<Result<_, _>>()?;
    Ok(SortieListing {
        schema_version,
        sorties,
    })
}

fn offer(raw: &Value) -> Result<SortieOffer, ListingError> {
    let raw = raw.as_object().ok_or(ListingError::Invalid("sortie"))?;
    let files = required(raw, "files")?
        .as_array()
        .ok_or(ListingError::Invalid("files"))?
        .iter()
        .filter_map(Value::as_object)
        .map(file)
        .collect::<Result<_, _>>()?;
    let state = match raw.get("state").map(|state| state.as_str()) {
        None => SortieState::Complete,
        Some(Some("closed")) => SortieState::Closed,
        Some(Some("complete")) => SortieState::Complete,
        Some(Some("incomplete")) => SortieState::Incomplete,
        Some(_) => return Err(ListingError::Invalid("state")),
    };
    let generation = match raw.get("generation") {
        None => FIRST_GENERATION,
        Some(generation) => uint(generation)
            .and_then(NonZeroU64::new)
            .ok_or(ListingError::Invalid("generation"))?,
    };
    Ok(SortieOffer {
        sortie_id: required_str(raw, "sortie_id")?.parse()?,
        files,
        state,
        close_reason: text(raw.get("close_reason")),
        schema_version: raw
            .get("schema_version")
            .and_then(uint)
            .unwrap_or(OLDEST_SCHEMA_VERSION),
        generation,
        sysid: raw
            .get("sysid")
            .and_then(uint)
            .and_then(|id| u8::try_from(id).ok()),
        armed_at: stamp(raw.get("armed_at")),
        disarmed_at: stamp(raw.get("disarmed_at")),
        last_seen: stamp(raw.get("last_seen")),
        fc_boot_epoch: raw.get("fc_boot_epoch").and_then(uint),
        arm_sequence: raw.get("arm_sequence").and_then(uint),
        companion_boot_id: text(raw.get("companion_boot_id")),
        vehicle: object(raw.get("vehicle")),
        time: object(raw.get("time")),
    })
}

fn file(raw: &Map<String, Value>) -> Result<SortieFile, ListingError> {
    Ok(SortieFile {
        role: text(raw.get("role")).unwrap_or_default(),
        path: required_str(raw, "path")?.parse()?,
        sha256: required_str(raw, "sha256")?
            .parse()
            .map_err(|_| ListingError::Invalid("sha256"))?,
        bytes: uint(required(raw, "bytes")?).ok_or(ListingError::Invalid("bytes"))?,
        url: required_str(raw, "url")?.to_owned(),
        log_format: text(raw.get("log_format")),
    })
}
