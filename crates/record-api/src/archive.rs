//! `simi-sortie-archive` v1 (`.simisortie`): held sorties exported by one GCS, signed with its key,
//! and read by any GCS and by Simi Studio.
//!
//! A ZIP whose `manifest.json` lists every other entry with its sha256 and size, and whose
//! `signature.json` signs `manifest.json`. Names in the archive are never paths: a reader computes
//! each entry name from `(device, sortie, generation, path)` and refuses any other.

use std::io::{self, Read, Seek, Write};

use serde::{Deserialize, Serialize};

pub use crate::model_validation::CertificateFingerprint;

pub const FORMAT: &str = "simi-sortie-archive";
pub const SIGNATURE_FORMAT: &str = "simi-sortie-archive-signature";
pub const VERSION: u32 = 1;
/// What the signature covers before `manifest.json`'s bytes.
pub const DOMAIN: &[u8] = b"simi-sortie-archive-v1\0";
pub const MANIFEST_ENTRY: &str = "manifest.json";
pub const SIGNATURE_ENTRY: &str = "signature.json";
pub const MAX_ENTRIES: usize = 100_000;
pub const MAX_SORTIES: usize = 200;
/// `manifest.json` and each `sortie.json`.
pub const MAX_JSON_BYTES: u64 = 16 * 1024 * 1024;
/// Every entry's signed `bytes`, summed.
pub const MAX_TOTAL_BYTES: u64 = 512 * 1024 * 1024 * 1024;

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SortieContext {
    pub gcs_events: ContextPart,
    pub cameras: ContextPart,
    pub flown_plan: ContextPart,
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

/// The fields of `MISSION_ITEM_INT` as uploaded, floats as f64.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MissionItem {
    pub seq: u16,
    pub frame: u8,
    pub command: u16,
    pub current: u8,
    pub autocontinue: u8,
    pub param1: f64,
    pub param2: f64,
    pub param3: f64,
    pub param4: f64,
    pub x: i32,
    pub y: i32,
    pub z: f64,
    pub mission_type: u8,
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
}

/// Why [`write`] stopped. The output then holds no central directory, so no reader accepts it.
#[derive(Debug)]
pub enum WriteError {
    Io(io::Error),
    /// A file's bytes did not hash to the sha256 the manifest signed.
    FileChanged {
        name: String,
    },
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidReason {
    /// An entry holds more or fewer bytes than the manifest signed.
    SizeMismatch,
    /// Over [`MAX_ENTRIES`], [`MAX_SORTIES`], [`MAX_JSON_BYTES`] or [`MAX_TOTAL_BYTES`].
    TooLarge,
}

/// An archive whose signature verified and whose names, sizes and sortie files all check. Entry
/// bytes are verified as [`VerifiedArchive::extract`] reads them.
pub struct VerifiedArchive<R> {
    /// sha256 of the signer's certificate DER. Whether to trust it is the caller's question.
    pub signer_fingerprint: CertificateFingerprint,
    pub manifest: ArchiveManifest,
    /// Each sortie's `sortie.json`, in manifest order.
    pub sorties: Vec<SortieJson>,
    reader: R,
}

impl<R: Read + Seek> VerifiedArchive<R> {
    /// Writes the entry's bytes to `out` while hashing them, and stops reading one byte past its
    /// signed size. Returns the bytes written.
    pub fn extract(&mut self, name: &str, out: &mut impl Write) -> Result<u64, ArchiveError> {
        let _ = (&mut self.reader, name, out);
        todo!("G6-11: extract with hashing, cut at the signed size")
    }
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
    let _ = (inputs, files, certificate_der, sign, out);
    todo!("G6-11: write the signed archive")
}

/// Checks, in order: the ZIP directory, caps, the signature, format and version, entry names and
/// kinds, then each `sortie.json` (hashed before it is parsed).
pub fn open<R: Read + Seek>(reader: R) -> Result<VerifiedArchive<R>, ArchiveError> {
    drop(reader);
    todo!("G6-11: open and verify an archive")
}
