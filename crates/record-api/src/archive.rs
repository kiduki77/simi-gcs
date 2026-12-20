//! `simi-sortie-archive` v2 (`.simisortie`): held sorties exported by one GCS, signed with its key,
//! and read by any GCS and by Simi Studio. v2 adds each sortie's capture records and calibration
//! files; [`open`] still reads v1.
//!
//! A ZIP whose `manifest.json` lists every other entry with its sha256 and size, and whose
//! `signature.json` signs `manifest.json`. Names in the archive are never paths: a reader computes
//! each entry name from `(device, sortie, generation, path)` and refuses any other.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Seek, Write};
use std::rc::Rc;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rustls_pki_types::CertificateDer;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use simi_wire::sortie::{SortieFilePath, SortieId as WireSortieId};

use crate::capture::CaptureSet;
use zip::result::ZipError;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, System, ZipArchive, ZipWriter};

pub use crate::model_validation::CertificateFingerprint;

pub const FORMAT: &str = "simi-sortie-archive";
pub const SIGNATURE_FORMAT: &str = "simi-sortie-archive-signature";
/// The manifest version [`write`] writes. [`open`] reads every version from 1 up to it.
pub const VERSION: u32 = 2;
/// What the signature covers before `manifest.json`'s bytes. v2 keeps the v1 domain: the
/// manifest's own `version` is inside the signed bytes.
pub const DOMAIN: &[u8] = b"simi-sortie-archive-v1\0";
pub const MANIFEST_ENTRY: &str = "manifest.json";
pub const SIGNATURE_ENTRY: &str = "signature.json";
pub const MAX_ENTRIES: usize = 100_000;
pub const MAX_SORTIES: usize = 200;
/// `manifest.json` and each `sortie.json`.
pub const MAX_JSON_BYTES: u64 = 16 * 1024 * 1024;
/// Every entry's signed `bytes`, summed.
pub const MAX_TOTAL_BYTES: u64 = 512 * 1024 * 1024 * 1024;
/// The version `signature.json` carries, apart from the manifest's.
pub const SIGNATURE_VERSION: u32 = 1;
/// `captures.jsonl` of one sortie, and each of its lines.
pub const MAX_CAPTURES_BYTES: u64 = 128 * 1024 * 1024;
pub const MAX_CAPTURE_LINE_BYTES: u64 = 4 * 1024;
/// Each `calibration/<name>.json`.
pub const MAX_CALIBRATION_BYTES: u64 = 64 * 1024;
/// Calibration files of one sortie.
pub const MAX_CALIBRATIONS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveManifest {
    pub format: String,
    pub version: u32,
    /// 32 lowercase hex digits.
    pub export_id: String,
    pub created_at_ms: i64,
    pub exporter: Exporter,
    pub media: MediaChoice,
    pub sorties: Vec<ManifestSortie>,
    /// Every entry except `manifest.json` and `signature.json`, exactly once, in name order.
    pub entries: Vec<ManifestEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Exporter {
    pub gcs_id: String,
    pub software_version: String,
}

/// Which media the exporter chose. Every other file is always included.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaChoice {
    pub photos: bool,
    pub video: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestSortie {
    pub device_id: String,
    pub sortie_id: String,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestEntry {
    pub name: String,
    /// Lowercase hex of the entry's uncompressed bytes.
    pub sha256: String,
    pub bytes: u64,
}

/// `sorties/<device>/<sortie>/g<generation>/sortie.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SortieJson {
    pub device_id: String,
    pub sortie_id: String,
    pub generation: u64,
    pub origin: Origin,
    /// The exporter's index sysid for the sortie, `null` when it knew none.
    pub source_sysid: Option<u8>,
    pub armed_at_ms: Option<i64>,
    pub disarmed_at_ms: Option<i64>,
    pub end_reason: EndReason,
    pub holding_at_source: Holding,
    /// The files under `files/`, in path order.
    pub files: Vec<ArchiveFile>,
    /// Files the exporter holds or knows of that this archive leaves out, in path order.
    pub omitted: Vec<ArchiveFile>,
    pub context: SortieContext,
}

impl SortieJson {
    /// Parses `sortie.json` of an archive whose manifest has `version`. A v1 `sortie.json` has no
    /// `captures` part and reads with captures `unavailable`.
    pub fn from_slice(bytes: &[u8], version: u32) -> serde_json::Result<SortieJson> {
        if version == 1 {
            serde_json::from_slice::<SortieJsonV1>(bytes).map(SortieJson::from)
        } else {
            serde_json::from_slice(bytes)
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SortieJsonV1 {
    device_id: String,
    sortie_id: String,
    generation: u64,
    origin: Origin,
    source_sysid: Option<u8>,
    armed_at_ms: Option<i64>,
    disarmed_at_ms: Option<i64>,
    end_reason: EndReason,
    holding_at_source: Holding,
    files: Vec<ArchiveFile>,
    omitted: Vec<ArchiveFile>,
    context: SortieContextV1,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SortieContextV1 {
    gcs_events: ContextPart,
    cameras: ContextPart,
    flown_plan: ContextPart,
}

impl From<SortieJsonV1> for SortieJson {
    fn from(v1: SortieJsonV1) -> SortieJson {
        SortieJson {
            device_id: v1.device_id,
            sortie_id: v1.sortie_id,
            generation: v1.generation,
            origin: v1.origin,
            source_sysid: v1.source_sysid,
            armed_at_ms: v1.armed_at_ms,
            disarmed_at_ms: v1.disarmed_at_ms,
            end_reason: v1.end_reason,
            holding_at_source: v1.holding_at_source,
            files: v1.files,
            omitted: v1.omitted,
            context: SortieContext {
                gcs_events: v1.context.gcs_events,
                cameras: v1.context.cameras,
                flown_plan: v1.context.flown_plan,
                captures: CapturesPart {
                    status: ContextStatus::Unavailable,
                    calibrations: Vec::new(),
                },
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Real,
    Sim,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    Disarm,
    DisarmUnseen,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Holding {
    All,
    Some,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveFile {
    pub path: String,
    pub role: String,
    pub sha256: String,
    pub bytes: u64,
}

/// Whether each GCS-side context file is in the archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SortieContext {
    pub gcs_events: ContextPart,
    pub cameras: ContextPart,
    pub flown_plan: ContextPart,
    pub captures: CapturesPart,
}

/// Whether `captures.jsonl` is in the archive, and the names of the `calibration/<name>.json`
/// files beside it, each `<part_id>@<revision>`, in name order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapturesPart {
    pub status: ContextStatus,
    pub calibrations: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextPart {
    pub status: ContextStatus,
}

/// `included`: the entry is in the archive. `none`: there is nothing to include. `unavailable`:
/// the exporter could not know.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextStatus {
    Included,
    #[serde(rename = "none")]
    Absent,
    Unavailable,
}

/// One line of `gcs_events.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GcsEventLine {
    pub at_wall: i64,
    pub kind: String,
    pub origin: Origin,
    pub params: serde_json::Value,
}

/// `cameras.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CamerasJson {
    pub basis: CameraBasis,
    pub cameras: Vec<ArchivedCamera>,
}

/// What the camera list describes. No mount history exists, so only the mount at export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CameraBasis {
    MountedAtExport,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchivedCamera {
    pub station: String,
    pub component: u8,
    pub part_id: String,
    pub revision: u32,
    /// The catalog revision JSON verbatim.
    pub spec: serde_json::Value,
}

/// `flown_plan.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FlownPlan {
    pub firmware: Firmware,
    pub uploaded_at_ms: i64,
    pub source: Option<PlanSource>,
    pub items: Vec<MissionItem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Firmware {
    Ardupilot,
    Px4,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanSource {
    pub library_key: String,
    pub revision: u32,
}

/// The fields of `MISSION_ITEM_INT` as uploaded, floats as f64. A float that is not a number
/// ("leave as is") is written `null`, as JSON has no NaN, and read back as NaN.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MissionItem {
    pub seq: u16,
    pub frame: u8,
    pub command: u16,
    pub current: u8,
    pub autocontinue: u8,
    #[serde(deserialize_with = "null_as_nan")]
    pub param1: f64,
    #[serde(deserialize_with = "null_as_nan")]
    pub param2: f64,
    #[serde(deserialize_with = "null_as_nan")]
    pub param3: f64,
    #[serde(deserialize_with = "null_as_nan")]
    pub param4: f64,
    pub x: i32,
    pub y: i32,
    #[serde(deserialize_with = "null_as_nan")]
    pub z: f64,
    pub mission_type: u8,
}

fn null_as_nan<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    Ok(Option::<f64>::deserialize(deserializer)?.unwrap_or(f64::NAN))
}

/// Everything [`write`] puts in an archive except the vehicle files' bytes.
#[derive(Debug, Clone, PartialEq)]
pub struct ArchiveInputs {
    pub export_id: String,
    pub created_at_ms: i64,
    pub exporter: Exporter,
    pub media: MediaChoice,
    pub sorties: Vec<SortieInput>,
}

/// One sortie of an export. Each context value is `Some` exactly when its status is `included`.
#[derive(Debug, Clone, PartialEq)]
pub struct SortieInput {
    pub sortie: SortieJson,
    pub gcs_events: Option<Vec<GcsEventLine>>,
    pub cameras: Option<CamerasJson>,
    pub flown_plan: Option<FlownPlan>,
    pub captures: Option<CaptureSet>,
}

/// `sortie.json`, `gcs_events.jsonl`, `cameras.json` and `flown_plan.json` of a sortie.
pub const SORTIE_JSON: &str = "sortie.json";
pub const GCS_EVENTS: &str = "gcs_events.jsonl";
pub const CAMERAS: &str = "cameras.json";
pub const FLOWN_PLAN: &str = "flown_plan.json";
/// `captures.jsonl` of a sortie, and the directory of its calibration files.
pub const CAPTURES: &str = "captures.jsonl";
pub const CALIBRATION_DIR: &str = "calibration/";
/// The directory of a sortie's vehicle files, under its prefix.
const FILES_DIR: &str = "files/";
/// `signature.json` is small: a certificate and a signature.
const MAX_SIGNATURE_BYTES: u64 = 64 * 1024;
const MAX_CERTIFICATE_BYTES: usize = 16 * 1024;
const MAX_ROLE_BYTES: usize = 64;
/// Entries this close to 4 GiB get ZIP64 sizes, as deflate may grow them a little.
const LARGE_ENTRY_BYTES: u64 = (1 << 32) - (1 << 26);
const BUFFER_BYTES: usize = 64 * 1024;

/// `sorties/<device>/<sortie>/g<generation>/`, under which a sortie's entries sit.
pub fn sortie_prefix(device_id: &str, sortie_id: &str, generation: u64) -> String {
    format!("sorties/{device_id}/{sortie_id}/g{generation}/")
}

impl SortieJson {
    pub fn prefix(&self) -> String {
        sortie_prefix(&self.device_id, &self.sortie_id, self.generation)
    }

    /// The entry name of a vehicle file at `path`.
    pub fn file_entry(&self, path: &str) -> String {
        format!("{}{FILES_DIR}{path}", self.prefix())
    }

    /// The entry name of the calibration file `name`.
    pub fn calibration_entry(&self, name: &str) -> String {
        format!("{}{CALIBRATION_DIR}{name}.json", self.prefix())
    }
}

/// `<part_id>@<revision>`: a catalog part id (1 to 100 of `a-z`, `0-9`, `-`, `_`, starting with a
/// letter or digit) and a revision from 1 without leading zeros.
pub fn is_calibration_name(name: &str) -> bool {
    let Some((part_id, revision)) = name.split_once('@') else {
        return false;
    };
    let part = part_id.len() <= 100
        && part_id
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && part_id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    let revision = !revision.starts_with('0')
        && revision.bytes().all(|b| b.is_ascii_digit())
        && revision.parse::<u32>().is_ok_and(|revision| revision >= 1);
    part && revision
}

/// The calibration name of a camera: `<part_id>@<revision>`.
pub fn calibration_name(part_id: &str, revision: u32) -> String {
    format!("{part_id}@{revision}")
}

/// Why [`write`] stopped. The output then holds no central directory, so no reader accepts it.
#[derive(Debug)]
pub enum WriteError {
    /// Writing to the output failed.
    Io(io::Error),
    /// A file's bytes did not hash to the sha256 the manifest signed.
    FileChanged { name: String },
    /// A file could not be read.
    FileUnreadable { name: String, error: io::Error },
    /// The inputs would make an archive [`open`] refuses.
    Invalid { reason: InvalidReason },
}

/// Why [`open`] or [`VerifiedArchive::extract`] refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveError {
    Invalid {
        reason: InvalidReason,
    },
    NotThisFormat,
    UnsupportedVersion {
        version: u32,
        max: u32,
    },
    SignatureInvalid,
    /// The entry's bytes do not hash to what the manifest signed.
    EntryCorrupt {
        name: String,
    },
    /// [`VerifiedArchive::extract`] could not write to its output.
    Output {
        kind: io::ErrorKind,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidReason {
    /// An entry holds more or fewer bytes than the manifest signed.
    SizeMismatch,
    /// Over [`MAX_ENTRIES`], [`MAX_SORTIES`], [`MAX_JSON_BYTES`] or [`MAX_TOTAL_BYTES`].
    TooLarge,
    /// No ZIP directory could be read.
    NotZip,
    /// `manifest.json` is missing, not JSON, or breaks its rules.
    Manifest,
    /// `signature.json` is missing or not readable.
    Signature,
    /// An entry name that no sortie of the manifest computes.
    EntryName,
    /// A directory, a symlink, an encrypted entry, or a method other than Stored and Deflate.
    EntryKind,
    /// One entry name twice in the ZIP or in the manifest.
    DuplicateEntry,
    /// A ZIP entry the manifest does not list, or a sortie entry its `sortie.json` does not.
    UnlistedEntry,
    /// A listed entry the ZIP lacks, or an entry `sortie.json` lists that the manifest lacks.
    MissingEntry,
    /// A device id not in its one spelling, a sortie id that is not a vehicle's, generation 0, or
    /// one key twice.
    SortieKey,
    /// A `sortie.json` that does not parse or names another sortie.
    SortieJson,
    /// A file path that is not portable, a digest that is not hex, or two paths on one file.
    FilePath,
    /// A sortie entry whose digest or size is not what `sortie.json` lists, or inputs whose
    /// context values disagree with their statuses.
    Listing,
}

impl InvalidReason {
    pub fn as_str(self) -> &'static str {
        match self {
            InvalidReason::SizeMismatch => "size_mismatch",
            InvalidReason::TooLarge => "too_large",
            InvalidReason::NotZip => "not_zip",
            InvalidReason::Manifest => "manifest",
            InvalidReason::Signature => "signature",
            InvalidReason::EntryName => "entry_name",
            InvalidReason::EntryKind => "entry_kind",
            InvalidReason::DuplicateEntry => "duplicate_entry",
            InvalidReason::UnlistedEntry => "unlisted_entry",
            InvalidReason::MissingEntry => "missing_entry",
            InvalidReason::SortieKey => "sortie_key",
            InvalidReason::SortieJson => "sortie_json",
            InvalidReason::FilePath => "file_path",
            InvalidReason::Listing => "listing",
        }
    }
}

fn invalid(reason: InvalidReason) -> ArchiveError {
    ArchiveError::Invalid { reason }
}

/// An archive whose signature verified and whose names, sizes and sortie files all check. Entry
/// bytes are verified as [`VerifiedArchive::extract`] reads them.
pub struct VerifiedArchive<R> {
    /// sha256 of the signer's certificate DER. Whether to trust it is the caller's question.
    pub signer_fingerprint: CertificateFingerprint,
    pub manifest: ArchiveManifest,
    /// Each sortie's `sortie.json`, in manifest order.
    pub sorties: Vec<SortieJson>,
    zip: ZipArchive<R>,
    /// The signed sha256 and size of each listed entry.
    signed: HashMap<String, (String, u64)>,
}

impl<R: Read + Seek> VerifiedArchive<R> {
    /// Writes the entry's bytes to `out` while hashing them, and stops reading one byte past its
    /// signed size. Returns the bytes written.
    pub fn extract(&mut self, name: &str, out: &mut impl Write) -> Result<u64, ArchiveError> {
        let (sha256, bytes) = self
            .signed
            .get(name)
            .cloned()
            .ok_or(invalid(InvalidReason::UnlistedEntry))?;
        let index = self
            .zip
            .index_for_name_raw(name.as_bytes())
            .ok_or(invalid(InvalidReason::MissingEntry))?;
        let mut entry = self.zip.by_index(index).map_err(|_| corrupt(name))?;
        copy_verified(&mut entry, name, &sha256, bytes, out)
    }
}

fn corrupt(name: &str) -> ArchiveError {
    ArchiveError::EntryCorrupt {
        name: name.to_owned(),
    }
}

/// Copies exactly `bytes` bytes of `entry` to `out`, hashing them, and refuses an entry that holds
/// fewer, more, or other bytes. Nothing past the signed size reaches `out`.
fn copy_verified(
    entry: &mut impl Read,
    name: &str,
    sha256: &str,
    bytes: u64,
    out: &mut impl Write,
) -> Result<u64, ArchiveError> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; BUFFER_BYTES];
    let mut copied = 0u64;
    while copied < bytes {
        let want = chunk(bytes - copied, buffer.len());
        let read = entry.read(&mut buffer[..want]).map_err(|_| corrupt(name))?;
        if read == 0 {
            return Err(invalid(InvalidReason::SizeMismatch));
        }
        hasher.update(&buffer[..read]);
        out.write_all(&buffer[..read])
            .map_err(|error| ArchiveError::Output { kind: error.kind() })?;
        copied += read as u64;
    }
    let past = entry.read(&mut buffer[..1]).map_err(|_| corrupt(name))?;
    if past != 0 {
        return Err(invalid(InvalidReason::SizeMismatch));
    }
    if hex(&hasher.finalize()) != sha256 {
        return Err(corrupt(name));
    }
    Ok(copied)
}

/// How much of `left` fits a buffer of `len`.
fn chunk(left: u64, len: usize) -> usize {
    usize::try_from(left).map_or(len, |left| left.min(len))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_json(name: &str) -> bool {
    name.ends_with(".json") || name.ends_with(".jsonl")
}

/// The longest device directory name, and the Windows device names none may take.
const MAX_ID_BYTES: usize = 64;
const WINDOWS_DEVICE_NAMES: [&str; 22] = [
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// A device id in the registry's one spelling: lowercase through the first `-`, uppercase after
/// it, as in `dx-0123456789ABCDEF`, and one archive directory name.
fn is_device_spelling(id: &str) -> bool {
    let directory = !id.is_empty()
        && id.len() <= MAX_ID_BYTES
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && !WINDOWS_DEVICE_NAMES.contains(&id.to_ascii_lowercase().as_str());
    let split = id.find('-').map_or(0, |dash| dash + 1);
    let (prefix, digits) = id.split_at(split);
    directory && prefix.to_ascii_lowercase() + &digits.to_ascii_uppercase() == id
}

fn check_key(device_id: &str, sortie_id: &str, generation: u64) -> Result<(), InvalidReason> {
    let sortie = sortie_id.parse::<WireSortieId>().is_ok();
    if is_device_spelling(device_id) && sortie && generation >= 1 {
        Ok(())
    } else {
        Err(InvalidReason::SortieKey)
    }
}

/// A path as Windows compares it, as `simi_wire`'s listing check folds it.
fn fold_case(path: &str) -> String {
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

/// Each list in strict path order, every path portable, every digest hex and every role a short
/// printable word, and no two paths of both lists on one Windows file, none under another.
fn check_files(files: &[ArchiveFile], omitted: &[ArchiveFile]) -> Result<(), InvalidReason> {
    for list in [files, omitted] {
        if list.windows(2).any(|pair| pair[0].path >= pair[1].path) {
            return Err(InvalidReason::FilePath);
        }
    }
    let mut names = HashSet::new();
    let mut directories = HashSet::new();
    for file in files.iter().chain(omitted) {
        let role = !file.role.is_empty()
            && file.role.len() <= MAX_ROLE_BYTES
            && !file.role.chars().any(char::is_control);
        if file.path.parse::<SortieFilePath>().is_err() || !is_hex(&file.sha256, 64) || !role {
            return Err(InvalidReason::FilePath);
        }
        let name = fold_case(&file.path);
        directories.extend(
            name.match_indices('/')
                .map(|(end, _)| name[..end].to_owned()),
        );
        if !names.insert(name) {
            return Err(InvalidReason::FilePath);
        }
    }
    if files
        .iter()
        .chain(omitted)
        .any(|file| directories.contains(&fold_case(&file.path)))
    {
        return Err(InvalidReason::FilePath);
    }
    Ok(())
}

fn check_sortie(sortie: &SortieJson) -> Result<(), InvalidReason> {
    check_key(&sortie.device_id, &sortie.sortie_id, sortie.generation)?;
    check_files(&sortie.files, &sortie.omitted)?;
    check_captures_part(&sortie.context.captures)
}

/// Calibration names only beside included captures, each a calibration name, at most
/// [`MAX_CALIBRATIONS`], in strict name order.
fn check_captures_part(part: &CapturesPart) -> Result<(), InvalidReason> {
    let names = &part.calibrations;
    let listed = part.status == ContextStatus::Included || names.is_empty();
    let ordered = names.windows(2).all(|pair| pair[0] < pair[1]);
    if listed
        && ordered
        && names.len() <= MAX_CALIBRATIONS
        && names.iter().all(|name| is_calibration_name(name))
    {
        Ok(())
    } else {
        Err(InvalidReason::SortieJson)
    }
}

/// One entry the writer puts after `manifest.json` and `signature.json`.
struct Planned<'a> {
    name: String,
    sha256: String,
    bytes: u64,
    content: Content<'a>,
}

enum Content<'a> {
    Bytes(Vec<u8>),
    File {
        sortie: &'a SortieJson,
        file: &'a ArchiveFile,
    },
}

fn json_bytes<T: Serialize>(value: &T) -> Vec<u8> {
    serde_json::to_vec(value).expect("archive JSON always serializes")
}

fn jsonl_bytes<T: Serialize>(lines: &[T]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for line in lines {
        bytes.extend(json_bytes(line));
        bytes.push(b'\n');
    }
    bytes
}

fn planned_bytes(name: String, bytes: Vec<u8>) -> Planned<'static> {
    Planned {
        sha256: hex(&Sha256::digest(&bytes)),
        bytes: bytes.len() as u64,
        name,
        content: Content::Bytes(bytes),
    }
}

/// Every entry of the archive but the manifest and the signature, in name order, checked as
/// [`open`] checks them.
fn plan(inputs: &ArchiveInputs) -> Result<Vec<Planned<'_>>, InvalidReason> {
    if !is_hex(&inputs.export_id, 32) {
        return Err(InvalidReason::Manifest);
    }
    if inputs.sorties.len() > MAX_SORTIES {
        return Err(InvalidReason::TooLarge);
    }
    let mut keys = HashSet::new();
    let mut planned = Vec::new();
    for input in &inputs.sorties {
        let sortie = &input.sortie;
        check_sortie(sortie)?;
        if !keys.insert((&sortie.device_id, &sortie.sortie_id)) {
            return Err(InvalidReason::SortieKey);
        }
        let context = &sortie.context;
        let agrees =
            |part: ContextPart, present: bool| (part.status == ContextStatus::Included) == present;
        if !agrees(context.gcs_events, input.gcs_events.is_some())
            || !agrees(context.cameras, input.cameras.is_some())
            || !agrees(context.flown_plan, input.flown_plan.is_some())
            || !agrees(
                ContextPart {
                    status: context.captures.status,
                },
                input.captures.is_some(),
            )
        {
            return Err(InvalidReason::Listing);
        }
        let prefix = sortie.prefix();
        planned.push(planned_bytes(
            format!("{prefix}{SORTIE_JSON}"),
            json_bytes(sortie),
        ));
        if let Some(events) = &input.gcs_events {
            planned.push(planned_bytes(
                format!("{prefix}{GCS_EVENTS}"),
                jsonl_bytes(events),
            ));
        }
        if let Some(cameras) = &input.cameras {
            planned.push(planned_bytes(
                format!("{prefix}{CAMERAS}"),
                json_bytes(cameras),
            ));
        }
        if let Some(plan) = &input.flown_plan {
            planned.push(planned_bytes(
                format!("{prefix}{FLOWN_PLAN}"),
                json_bytes(plan),
            ));
        }
        if let Some(captures) = &input.captures {
            planned.extend(plan_captures(sortie, captures)?);
        }
        for file in &sortie.files {
            planned.push(Planned {
                name: sortie.file_entry(&file.path),
                sha256: file.sha256.clone(),
                bytes: file.bytes,
                content: Content::File { sortie, file },
            });
        }
    }
    planned.sort_by(|a, b| a.name.cmp(&b.name));
    let total = planned
        .iter()
        .try_fold(0u64, |total, entry| total.checked_add(entry.bytes));
    let json_too_large = planned
        .iter()
        .any(|entry| entry.name.ends_with(SORTIE_JSON) && entry.bytes > MAX_JSON_BYTES);
    if planned.len() > MAX_ENTRIES
        || total.is_none_or(|total| total > MAX_TOTAL_BYTES)
        || json_too_large
    {
        return Err(InvalidReason::TooLarge);
    }
    Ok(planned)
}

/// `captures.jsonl` and the calibration files of a sortie, each under its cap, the calibrations
/// exactly the ones `context.captures` names.
fn plan_captures(
    sortie: &SortieJson,
    captures: &CaptureSet,
) -> Result<Vec<Planned<'static>>, InvalidReason> {
    let names: Vec<&str> = captures
        .calibrations
        .iter()
        .map(|calibration| calibration.name.as_str())
        .collect();
    let named = captures.calibrations.iter().all(|calibration| {
        calibration.name == calibration_name(&calibration.part_id, calibration.revision)
    });
    if !named || names != sortie.context.captures.calibrations {
        return Err(InvalidReason::Listing);
    }
    let mut jsonl = Vec::new();
    for record in &captures.records {
        let line = json_bytes(record);
        if line.len() as u64 + 1 > MAX_CAPTURE_LINE_BYTES {
            return Err(InvalidReason::TooLarge);
        }
        jsonl.extend(line);
        jsonl.push(b'\n');
    }
    if jsonl.len() as u64 > MAX_CAPTURES_BYTES {
        return Err(InvalidReason::TooLarge);
    }
    let mut planned = vec![planned_bytes(
        format!("{}{CAPTURES}", sortie.prefix()),
        jsonl,
    )];
    for calibration in &captures.calibrations {
        let bytes = json_bytes(calibration);
        if bytes.len() as u64 > MAX_CALIBRATION_BYTES {
            return Err(InvalidReason::TooLarge);
        }
        planned.push(planned_bytes(
            sortie.calibration_entry(&calibration.name),
            bytes,
        ));
    }
    Ok(planned)
}

/// Why [`write`] would refuse these inputs, checked before any byte is written.
pub fn check(inputs: &ArchiveInputs) -> Result<(), InvalidReason> {
    plan(inputs).map(|_| ())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SignatureFile {
    format: String,
    version: u32,
    signer: SignatureSigner,
    signature: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SignatureSigner {
    certificate: String,
}

/// The output of a writer that stops: once closed, or once a write to it failed, it takes every
/// later byte and drops it, so the ZIP writer's own finish on drop reaches no reader.
struct Gate<W> {
    inner: W,
    open: Rc<Cell<bool>>,
}

impl<W: Write> Write for Gate<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if !self.open.get() {
            return Ok(bytes.len());
        }
        self.inner
            .write(bytes)
            .inspect_err(|_| self.open.set(false))
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.open.get() {
            return Ok(());
        }
        self.inner.flush().inspect_err(|_| self.open.set(false))
    }
}

fn zip_error(error: ZipError) -> WriteError {
    match error {
        ZipError::Io(error) => WriteError::Io(error),
        other => WriteError::Io(io::Error::other(other)),
    }
}

fn entry_options(name: &str, bytes: u64) -> SimpleFileOptions {
    let method = if is_json(name) {
        CompressionMethod::Deflated
    } else {
        CompressionMethod::Stored
    };
    SimpleFileOptions::default()
        .compression_method(method)
        .last_modified_time(DateTime::DEFAULT)
        .system(System::Unix)
        .unix_permissions(0o644)
        .large_file(bytes >= LARGE_ENTRY_BYTES)
}

/// Writes the archive to `out`, entries in name order. `sign` is called once with the bytes of
/// `manifest.json` and returns Ed25519 over [`DOMAIN`] ‖ those bytes. `files` opens a vehicle file
/// of a sortie; each is hashed as it streams, and a mismatch stops with
/// [`WriteError::FileChanged`].
pub fn write<W: Write>(
    inputs: &ArchiveInputs,
    files: impl FnMut(&SortieJson, &ArchiveFile) -> io::Result<Box<dyn Read + Send>>,
    certificate_der: &[u8],
    sign: impl FnOnce(&[u8]) -> [u8; 64],
    out: W,
) -> Result<W, WriteError> {
    write_observed(inputs, files, certificate_der, sign, |_| {}, out)
}

/// [`write`], calling `before_entry` with each entry's name before its bytes, `manifest.json`
/// first.
pub fn write_observed<W: Write>(
    inputs: &ArchiveInputs,
    mut files: impl FnMut(&SortieJson, &ArchiveFile) -> io::Result<Box<dyn Read + Send>>,
    certificate_der: &[u8],
    sign: impl FnOnce(&[u8]) -> [u8; 64],
    mut before_entry: impl FnMut(&str),
    out: W,
) -> Result<W, WriteError> {
    let planned = plan(inputs).map_err(|reason| WriteError::Invalid { reason })?;
    let manifest = ArchiveManifest {
        format: FORMAT.to_owned(),
        version: VERSION,
        export_id: inputs.export_id.clone(),
        created_at_ms: inputs.created_at_ms,
        exporter: inputs.exporter.clone(),
        media: inputs.media,
        sorties: inputs
            .sorties
            .iter()
            .map(|input| ManifestSortie {
                device_id: input.sortie.device_id.clone(),
                sortie_id: input.sortie.sortie_id.clone(),
                generation: input.sortie.generation,
            })
            .collect(),
        entries: planned
            .iter()
            .map(|entry| ManifestEntry {
                name: entry.name.clone(),
                sha256: entry.sha256.clone(),
                bytes: entry.bytes,
            })
            .collect(),
    };
    let manifest_bytes = json_bytes(&manifest);
    if manifest_bytes.len() as u64 > MAX_JSON_BYTES {
        return Err(WriteError::Invalid {
            reason: InvalidReason::TooLarge,
        });
    }
    let signature = sign(&manifest_bytes);
    let signature_bytes = json_bytes(&SignatureFile {
        format: SIGNATURE_FORMAT.to_owned(),
        version: SIGNATURE_VERSION,
        signer: SignatureSigner {
            certificate: URL_SAFE_NO_PAD.encode(certificate_der),
        },
        signature: URL_SAFE_NO_PAD.encode(signature),
    });

    let open = Rc::new(Cell::new(true));
    let mut zip = ZipWriter::new_stream(Gate {
        inner: out,
        open: Rc::clone(&open),
    });
    let written = (|| {
        for (name, bytes) in [
            (MANIFEST_ENTRY, &manifest_bytes),
            (SIGNATURE_ENTRY, &signature_bytes),
        ] {
            before_entry(name);
            put_bytes(&mut zip, name, bytes)?;
        }
        for entry in &planned {
            before_entry(&entry.name);
            match &entry.content {
                Content::Bytes(bytes) => put_bytes(&mut zip, &entry.name, bytes)?,
                Content::File { sortie, file } => {
                    let mut reader =
                        files(sortie, file).map_err(|error| WriteError::FileUnreadable {
                            name: entry.name.clone(),
                            error,
                        })?;
                    zip.start_file(entry.name.as_str(), entry_options(&entry.name, file.bytes))
                        .map_err(zip_error)?;
                    stream_file(&mut zip, &mut reader, &entry.name, file)?;
                }
            }
        }
        Ok(())
    })();
    match written {
        Ok(()) => match zip.finish() {
            Ok(stream) => Ok(stream.into_inner().inner),
            Err(error) => Err(zip_error(error)),
        },
        Err(error) => {
            open.set(false);
            drop(zip);
            Err(error)
        }
    }
}

fn put_bytes<W: Write + Seek>(
    zip: &mut ZipWriter<W>,
    name: &str,
    bytes: &[u8],
) -> Result<(), WriteError> {
    zip.start_file(name, entry_options(name, bytes.len() as u64))
        .map_err(zip_error)?;
    zip.write_all(bytes).map_err(WriteError::Io)
}

/// Copies one vehicle file into the open entry while hashing it. A file that holds other bytes
/// or another size than listed stops the archive.
fn stream_file(
    out: &mut impl Write,
    reader: &mut impl Read,
    name: &str,
    file: &ArchiveFile,
) -> Result<(), WriteError> {
    let changed = || WriteError::FileChanged {
        name: name.to_owned(),
    };
    let unreadable = |error| WriteError::FileUnreadable {
        name: name.to_owned(),
        error,
    };
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; BUFFER_BYTES];
    let mut copied = 0u64;
    while copied < file.bytes {
        let want = chunk(file.bytes - copied, buffer.len());
        let read = reader.read(&mut buffer[..want]).map_err(unreadable)?;
        if read == 0 {
            return Err(changed());
        }
        hasher.update(&buffer[..read]);
        out.write_all(&buffer[..read]).map_err(WriteError::Io)?;
        copied += read as u64;
    }
    if reader.read(&mut buffer[..1]).map_err(unreadable)? != 0
        || hex(&hasher.finalize()) != file.sha256
    {
        return Err(changed());
    }
    Ok(())
}

/// The manifest fields the caps read before the signature is checked.
#[derive(Deserialize)]
struct Caps {
    #[serde(default)]
    sorties: Vec<serde::de::IgnoredAny>,
    #[serde(default)]
    entries: Vec<CapEntry>,
}

#[derive(Deserialize)]
struct CapEntry {
    #[serde(default)]
    name: String,
    #[serde(default)]
    bytes: u64,
}

/// The format and version fields, read before the manifest is parsed in full.
#[derive(Deserialize)]
struct Header {
    format: String,
    version: u64,
}

fn read_small<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    index: usize,
    max: u64,
    reason: InvalidReason,
) -> Result<Vec<u8>, ArchiveError> {
    let mut bytes = Vec::new();
    zip.by_index(index)
        .map_err(|_| invalid(reason))?
        .take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid(reason))?;
    if bytes.len() as u64 > max {
        return Err(invalid(reason));
    }
    Ok(bytes)
}

/// The entry's size from the ZIP directory, if it is a plain file entry, unencrypted, Stored or
/// Deflate.
fn plain_entry<R: Read + Seek>(zip: &ZipArchive<R>, index: usize) -> Result<u64, ArchiveError> {
    let entry = zip
        .by_index_data(index)
        .map_err(|_| invalid(InvalidReason::NotZip))?;
    let method = matches!(
        entry.compression(),
        CompressionMethod::Stored | CompressionMethod::Deflated
    );
    if entry.is_dir() || entry.is_symlink() || entry.encrypted() || !method {
        return Err(invalid(InvalidReason::EntryKind));
    }
    Ok(entry.size())
}

/// Checks, in order: the ZIP directory, caps, the signature, format and version, entry names and
/// kinds, then each `sortie.json` (hashed before it is parsed).
pub fn open<R: Read + Seek>(reader: R) -> Result<VerifiedArchive<R>, ArchiveError> {
    let mut zip = ZipArchive::new(reader).map_err(|_| invalid(InvalidReason::NotZip))?;
    if zip.has_duplicate_names() {
        return Err(invalid(InvalidReason::DuplicateEntry));
    }
    if zip.len() > MAX_ENTRIES + 2 {
        return Err(invalid(InvalidReason::TooLarge));
    }
    let mut names: HashMap<String, usize> = HashMap::with_capacity(zip.len());
    for index in 0..zip.len() {
        let entry = zip
            .by_index_data(index)
            .map_err(|_| invalid(InvalidReason::NotZip))?;
        let name = std::str::from_utf8(entry.name_raw())
            .map_err(|_| invalid(InvalidReason::EntryName))?
            .to_owned();
        names.insert(name, index);
    }

    let manifest_at = *names
        .get(MANIFEST_ENTRY)
        .ok_or(invalid(InvalidReason::Manifest))?;
    if plain_entry(&zip, manifest_at)? > MAX_JSON_BYTES {
        return Err(invalid(InvalidReason::TooLarge));
    }
    let manifest_bytes = read_small(
        &mut zip,
        manifest_at,
        MAX_JSON_BYTES,
        InvalidReason::TooLarge,
    )?;
    check_caps(&manifest_bytes)?;

    let certificate = verify_signature(&mut zip, &names, &manifest_bytes)?;

    let header: Header =
        serde_json::from_slice(&manifest_bytes).map_err(|_| invalid(InvalidReason::Manifest))?;
    if header.format != FORMAT {
        return Err(ArchiveError::NotThisFormat);
    }
    if !(1..=u64::from(VERSION)).contains(&header.version) {
        return Err(ArchiveError::UnsupportedVersion {
            version: u32::try_from(header.version).unwrap_or(u32::MAX),
            max: VERSION,
        });
    }
    let manifest: ArchiveManifest =
        serde_json::from_slice(&manifest_bytes).map_err(|_| invalid(InvalidReason::Manifest))?;
    let signed = check_manifest(&manifest)?;

    // Entry names and kinds: every ZIP entry listed once, each a name a sortie computes.
    let mut prefixes: HashMap<String, usize> = HashMap::new();
    for (at, sortie) in manifest.sorties.iter().enumerate() {
        check_key(&sortie.device_id, &sortie.sortie_id, sortie.generation).map_err(invalid)?;
        let key_taken = manifest.sorties[..at]
            .iter()
            .any(|seen| seen.device_id == sortie.device_id && seen.sortie_id == sortie.sortie_id);
        if key_taken {
            return Err(invalid(InvalidReason::SortieKey));
        }
        prefixes.insert(
            sortie_prefix(&sortie.device_id, &sortie.sortie_id, sortie.generation),
            at,
        );
    }
    for name in names.keys() {
        let ours = name == MANIFEST_ENTRY || name == SIGNATURE_ENTRY;
        if !ours && !signed.contains_key(name) {
            return Err(invalid(InvalidReason::UnlistedEntry));
        }
    }
    let mut per_sortie: Vec<Vec<&ManifestEntry>> = vec![Vec::new(); manifest.sorties.len()];
    for entry in &manifest.entries {
        let index = *names
            .get(&entry.name)
            .ok_or(invalid(InvalidReason::MissingEntry))?;
        let (at, rest) =
            split_entry(&entry.name, &prefixes).ok_or(invalid(InvalidReason::EntryName))?;
        let v2 = manifest.version >= 2;
        let calibration = rest
            .strip_prefix(CALIBRATION_DIR)
            .and_then(|file| file.strip_suffix(".json"))
            .filter(|name| v2 && is_calibration_name(name));
        let known = [SORTIE_JSON, GCS_EVENTS, CAMERAS, FLOWN_PLAN].contains(&rest)
            || (v2 && rest == CAPTURES)
            || calibration.is_some()
            || rest
                .strip_prefix(FILES_DIR)
                .is_some_and(|path| path.parse::<SortieFilePath>().is_ok());
        if !known {
            return Err(invalid(InvalidReason::EntryName));
        }
        let over_cap = (rest == CAPTURES && entry.bytes > MAX_CAPTURES_BYTES)
            || (calibration.is_some() && entry.bytes > MAX_CALIBRATION_BYTES);
        if over_cap {
            return Err(invalid(InvalidReason::TooLarge));
        }
        if plain_entry(&zip, index)? != entry.bytes {
            return Err(invalid(InvalidReason::SizeMismatch));
        }
        per_sortie[at].push(entry);
    }

    let mut sorties = Vec::with_capacity(manifest.sorties.len());
    for (at, listed) in manifest.sorties.iter().enumerate() {
        let prefix = sortie_prefix(&listed.device_id, &listed.sortie_id, listed.generation);
        let name = format!("{prefix}{SORTIE_JSON}");
        let (sha256, bytes) = signed
            .get(&name)
            .cloned()
            .ok_or(invalid(InvalidReason::MissingEntry))?;
        let mut out = Vec::new();
        {
            let mut entry = zip.by_index(names[&name]).map_err(|_| corrupt(&name))?;
            copy_verified(&mut entry, &name, &sha256, bytes, &mut out)?;
        }
        let sortie = SortieJson::from_slice(&out, manifest.version)
            .map_err(|_| invalid(InvalidReason::SortieJson))?;
        if sortie.device_id != listed.device_id
            || sortie.sortie_id != listed.sortie_id
            || sortie.generation != listed.generation
        {
            return Err(invalid(InvalidReason::SortieJson));
        }
        check_sortie(&sortie).map_err(invalid)?;
        check_listing(&sortie, &prefix, &per_sortie[at])?;
        sorties.push(sortie);
    }
    Ok(VerifiedArchive {
        signer_fingerprint: CertificateFingerprint(Sha256::digest(&certificate).into()),
        manifest,
        sorties,
        zip,
        signed,
    })
}

/// Refuses a manifest whose entry count, sortie count, summed sizes or any `sortie.json` size is
/// over its cap. A manifest that does not parse is left for the full parse after the signature.
fn check_caps(manifest_bytes: &[u8]) -> Result<(), ArchiveError> {
    let Ok(caps) = serde_json::from_slice::<Caps>(manifest_bytes) else {
        return Ok(());
    };
    let total = caps
        .entries
        .iter()
        .try_fold(0u64, |total, entry| total.checked_add(entry.bytes));
    let json_too_large = caps
        .entries
        .iter()
        .any(|entry| entry.name.ends_with(SORTIE_JSON) && entry.bytes > MAX_JSON_BYTES);
    if caps.entries.len() > MAX_ENTRIES
        || caps.sorties.len() > MAX_SORTIES
        || total.is_none_or(|total| total > MAX_TOTAL_BYTES)
        || json_too_large
    {
        return Err(invalid(InvalidReason::TooLarge));
    }
    Ok(())
}

/// Verifies `signature.json` over [`DOMAIN`] ‖ the manifest bytes, and returns the signer's
/// certificate DER.
fn verify_signature<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    names: &HashMap<String, usize>,
    manifest_bytes: &[u8],
) -> Result<Vec<u8>, ArchiveError> {
    let at = *names
        .get(SIGNATURE_ENTRY)
        .ok_or(invalid(InvalidReason::Signature))?;
    plain_entry(zip, at)?;
    let bytes = read_small(zip, at, MAX_SIGNATURE_BYTES, InvalidReason::Signature)?;
    let signature: SignatureFile =
        serde_json::from_slice(&bytes).map_err(|_| invalid(InvalidReason::Signature))?;
    if signature.format != SIGNATURE_FORMAT {
        return Err(ArchiveError::NotThisFormat);
    }
    if signature.version != SIGNATURE_VERSION {
        return Err(ArchiveError::UnsupportedVersion {
            version: signature.version,
            max: SIGNATURE_VERSION,
        });
    }
    let certificate = URL_SAFE_NO_PAD
        .decode(&signature.signer.certificate)
        .map_err(|_| invalid(InvalidReason::Signature))?;
    let signed = URL_SAFE_NO_PAD
        .decode(&signature.signature)
        .map_err(|_| invalid(InvalidReason::Signature))?;
    if certificate.len() > MAX_CERTIFICATE_BYTES || signed.len() != 64 {
        return Err(invalid(InvalidReason::Signature));
    }
    let der = CertificateDer::from(certificate.as_slice());
    let end_entity =
        webpki::EndEntityCert::try_from(&der).map_err(|_| ArchiveError::SignatureInvalid)?;
    end_entity
        .verify_signature(
            webpki::aws_lc_rs::ED25519,
            &[DOMAIN, manifest_bytes].concat(),
            &signed,
        )
        .map_err(|_| ArchiveError::SignatureInvalid)?;
    Ok(certificate)
}

/// The export id, each entry's digest, and the strict name order of the entries. Returns each
/// entry's signed digest and size by name.
fn check_manifest(
    manifest: &ArchiveManifest,
) -> Result<HashMap<String, (String, u64)>, ArchiveError> {
    if !is_hex(&manifest.export_id, 32) {
        return Err(invalid(InvalidReason::Manifest));
    }
    if manifest
        .entries
        .windows(2)
        .any(|pair| pair[0].name >= pair[1].name)
    {
        return Err(invalid(InvalidReason::DuplicateEntry));
    }
    let mut signed = HashMap::with_capacity(manifest.entries.len());
    for entry in &manifest.entries {
        let ours = entry.name == MANIFEST_ENTRY || entry.name == SIGNATURE_ENTRY;
        if !is_hex(&entry.sha256, 64) || ours {
            return Err(invalid(InvalidReason::Manifest));
        }
        signed.insert(entry.name.clone(), (entry.sha256.clone(), entry.bytes));
    }
    Ok(signed)
}

/// The sortie an entry name sits under and the rest of the name after its prefix.
fn split_entry<'a>(name: &'a str, prefixes: &HashMap<String, usize>) -> Option<(usize, &'a str)> {
    let rest = name.strip_prefix("sorties/")?;
    let mut parts = rest.splitn(4, '/');
    let (device, sortie, generation) = (parts.next()?, parts.next()?, parts.next()?);
    let tail = parts.next()?;
    let prefix = &name[..name.len() - tail.len()];
    debug_assert_eq!(
        prefix.len(),
        "sorties/".len() + device.len() + sortie.len() + generation.len() + 3
    );
    Some((*prefixes.get(prefix)?, tail))
}

/// The sortie's entries are exactly its `sortie.json`, one entry per listed file with the listed
/// digest and size, one per context file whose status is `included`, and one per calibration
/// file `context.captures` names.
fn check_listing(
    sortie: &SortieJson,
    prefix: &str,
    entries: &[&ManifestEntry],
) -> Result<(), ArchiveError> {
    let mut expected: HashMap<String, Option<(&str, u64)>> = HashMap::new();
    expected.insert(format!("{prefix}{SORTIE_JSON}"), None);
    for (part, name) in [
        (sortie.context.gcs_events, GCS_EVENTS),
        (sortie.context.cameras, CAMERAS),
        (sortie.context.flown_plan, FLOWN_PLAN),
    ] {
        if part.status == ContextStatus::Included {
            expected.insert(format!("{prefix}{name}"), None);
        }
    }
    if sortie.context.captures.status == ContextStatus::Included {
        expected.insert(format!("{prefix}{CAPTURES}"), None);
    }
    for name in &sortie.context.captures.calibrations {
        expected.insert(sortie.calibration_entry(name), None);
    }
    for file in &sortie.files {
        expected.insert(
            sortie.file_entry(&file.path),
            Some((file.sha256.as_str(), file.bytes)),
        );
    }
    for entry in entries {
        match expected.get(&entry.name) {
            None => return Err(invalid(InvalidReason::UnlistedEntry)),
            Some(Some((sha256, bytes))) if *sha256 != entry.sha256 || *bytes != entry.bytes => {
                return Err(invalid(InvalidReason::Listing));
            }
            Some(_) => {}
        }
    }
    if expected.len() != entries.len() {
        return Err(invalid(InvalidReason::MissingEntry));
    }
    Ok(())
}
