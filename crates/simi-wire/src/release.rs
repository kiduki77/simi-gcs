//! Releases the GCS hands to drones, and the signatures that vouch for them.
//!
//! An AI model release (`dxsky_common/ai_store.py`, `dxsky_ai/package.py`, old GCS
//! `model_registry/release_bundle.py`) is a `.dxrelease` zip of `manifest.json`, `labels.txt`, optional
//! `test/` assets and `signature.json`. Its release digest is the canonical JSON hash of the document
//! [`ReleaseDocument`] describes, and a signature is Ed25519 over that digest's hex text.
//!
//! A drone software release (`dxsky_setup/release.py`) is a `.tar.xz` whose first two members are
//! `manifest.json` and `manifest.sig`. [`verify_release`] checks the signature over
//! `"dx-sky-drone release manifest v1\n" + manifest bytes` before anything reads the payload.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, Read};
use std::str::FromStr;

use base64::Engine as _;
use base64::alphabet::STANDARD;
use base64::engine::{GeneralPurpose, GeneralPurposeConfig};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Serialize, Serializer};
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};

use crate::canonical::{CanonicalError, ContentHash, canonical_json};
use crate::digest::{ParseDigestError, parse_hex, write_hex};
use crate::pystr::python_isspace;
use crate::strict_text;

pub const RELEASE_SCHEMA: &str = "dx-release/1";
pub const MANIFEST_FILE: &str = "manifest.json";
pub const LABELS_FILE: &str = "labels.txt";
pub const SIGNATURE_FILE: &str = "signature.json";
pub const MODEL_FILE: &str = "model.onnx";
pub const MAX_BUNDLE_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_RELEASE_CONTENT_BYTES: usize = MAX_BUNDLE_BYTES - 1024 * 1024;
pub const MAX_SIDECAR_BYTES: usize = 1024 * 1024;
pub const MAX_ENTRIES: usize = 64;
pub const MAX_NAME_LENGTH: usize = 255;
pub const MAX_LABEL_LENGTH: usize = 128;

pub const DRONE_SIGNING_CONTEXT: &[u8] = b"dx-sky-drone release manifest v1\n";
pub const DRONE_MANIFEST_NAME: &str = "manifest.json";
pub const DRONE_SIGNATURE_NAME: &str = "manifest.sig";
pub const MAX_DRONE_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_DRONE_SIGNATURE_BYTES: u64 = 16 * 1024;
/// What the xz decoder may allocate. `xz -9` streams need 65 MiB; the drone's bundle builder uses
/// Python's default preset 6, which needs 9 MiB. A header asking for more is refused before any
/// allocation.
pub const MAX_XZ_DECODER_BYTES: u64 = 128 * 1024 * 1024;

const UTF8_BOM: &[u8] = b"\xef\xbb\xbf";

/// sha256 of a file's bytes, written as lowercase hex wherever the contract carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileDigest([u8; 32]);

impl FileDigest {
    pub fn of(bytes: &[u8]) -> Self {
        Self(Sha256::digest(bytes).into())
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

impl Serialize for FileDigest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// What a model release digest covers. The model blob is named by its hash only, so the same blob
/// with new labels is a new release.
#[derive(Debug, Clone, PartialEq)]
pub struct ReleaseDocument {
    pub blob_sha256: FileDigest,
    pub manifest: Map<String, Value>,
    pub labels: Vec<String>,
    pub test_assets: BTreeMap<String, FileDigest>,
}

#[derive(Serialize)]
struct ReleaseView<'a> {
    schema: &'static str,
    blob_sha256: &'a FileDigest,
    manifest: &'a Map<String, Value>,
    labels: &'a [String],
    test_assets: &'a BTreeMap<String, FileDigest>,
}

impl ReleaseDocument {
    /// `release_digest`: sha256 of the canonical JSON of `{schema, blob_sha256, manifest, labels,
    /// test_assets}`.
    pub fn digest(&self) -> Result<ContentHash, CanonicalError> {
        ContentHash::of(&self.view())
    }

    /// The bytes [`Self::digest`] hashes.
    pub fn canonical_json(&self) -> Result<String, CanonicalError> {
        canonical_json(&self.view())
    }

    fn view(&self) -> ReleaseView<'_> {
        ReleaseView {
            schema: RELEASE_SCHEMA,
            blob_sha256: &self.blob_sha256,
            manifest: &self.manifest,
            labels: &self.labels,
            test_assets: &self.test_assets,
        }
    }
}

/// `parse_labels`: one class per line, Python's `str.splitlines` and `str.strip`, blank lines dropped.
pub fn parse_labels(text: &str) -> Vec<String> {
    const LINE_BREAKS: &[char] = &[
        '\n', '\r', '\u{0b}', '\u{0c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}',
        '\u{2029}',
    ];
    text.split(LINE_BREAKS)
        .map(|line| line.trim_matches(python_isspace))
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The entries of a `.dxrelease` bundle, checked against the drone's `check_entries(bundle=True)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelBundle {
    entries: BTreeMap<String, Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BundleError {
    /// Not a zip this reader takes: truncated, zip64, or a compressed entry. Simi writes stored zips.
    NotAZip(&'static str),
    /// An entry the drone's package reader refuses, or a required one is missing.
    Entry {
        name: String,
        problem: &'static str,
    },
    TooLarge,
    /// `manifest.json` is not a strict JSON object.
    Manifest,
    /// `labels.txt` is not UTF-8, names no class, or has a label over 128 characters.
    Labels,
}

impl fmt::Display for BundleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAZip(problem) => write!(f, "release bundle is not a stored zip: {problem}"),
            Self::Entry { name, problem } => write!(f, "release bundle entry {name:?}: {problem}"),
            Self::TooLarge => f.write_str("release bundle is larger than 32 MiB"),
            Self::Manifest => f.write_str("manifest.json is not a strict JSON object"),
            Self::Labels => f.write_str("labels.txt names no usable class"),
        }
    }
}

impl std::error::Error for BundleError {}

impl ModelBundle {
    /// The entries the GCS writes into a bundle. Same names the drone reads back.
    pub fn new(entries: BTreeMap<String, Vec<u8>>) -> Result<Self, BundleError> {
        if let Some(name) = entries.keys().find(|name| name.ends_with('/')) {
            return Err(BundleError::Entry {
                name: name.clone(),
                problem: "a written bundle holds files only",
            });
        }
        check_entries(
            entries
                .iter()
                .map(|(name, data)| (name.as_str(), data.len(), 0o100_644)),
        )?;
        Ok(Self { entries })
    }

    pub fn entries(&self) -> &BTreeMap<String, Vec<u8>> {
        &self.entries
    }

    pub fn signature(&self) -> Option<&[u8]> {
        self.entries.get(SIGNATURE_FILE).map(Vec::as_slice)
    }

    /// The bundle bytes, the same for the same entries so a retried build keeps its `release_sha256`:
    /// names sorted, stored, timestamp 1980-01-01 00:00:00, Unix mode 0644, no comment. These are the
    /// bytes Python's `zipfile` writes for that `ZipInfo`.
    pub fn to_bytes(&self) -> Result<Vec<u8>, BundleError> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in &self.entries {
            let offset = u32::try_from(out.len()).map_err(|_| BundleError::TooLarge)?;
            let size = u32::try_from(data.len()).map_err(|_| BundleError::TooLarge)?;
            let crc = crc32fast::hash(data);
            let flags: u16 = if name.is_ascii() { 0 } else { 0x800 };
            let name_len = u16::try_from(name.len()).map_err(|_| BundleError::TooLarge)?;

            out.extend_from_slice(b"PK\x03\x04");
            put16(&mut out, 20);
            put16(&mut out, flags);
            put16(&mut out, 0); // stored
            put16(&mut out, 0); // 00:00:00
            put16(&mut out, DOS_DATE_1980_01_01);
            put32(&mut out, crc);
            put32(&mut out, size);
            put32(&mut out, size);
            put16(&mut out, name_len);
            put16(&mut out, 0);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(data);

            central.extend_from_slice(b"PK\x01\x02");
            central.extend_from_slice(&[20, 3]); // made by zip 2.0 on Unix
            put16(&mut central, 20);
            put16(&mut central, flags);
            put16(&mut central, 0);
            put16(&mut central, 0);
            put16(&mut central, DOS_DATE_1980_01_01);
            put32(&mut central, crc);
            put32(&mut central, size);
            put32(&mut central, size);
            put16(&mut central, name_len);
            put16(&mut central, 0); // extra
            put16(&mut central, 0); // comment
            put16(&mut central, 0); // disk
            put16(&mut central, 0); // internal attributes
            put32(&mut central, 0o100_644 << 16);
            put32(&mut central, offset);
            central.extend_from_slice(name.as_bytes());
        }
        let count = u16::try_from(self.entries.len()).map_err(|_| BundleError::TooLarge)?;
        let central_offset = u32::try_from(out.len()).map_err(|_| BundleError::TooLarge)?;
        let central_size = u32::try_from(central.len()).map_err(|_| BundleError::TooLarge)?;
        out.extend_from_slice(&central);
        out.extend_from_slice(b"PK\x05\x06");
        put16(&mut out, 0);
        put16(&mut out, 0);
        put16(&mut out, count);
        put16(&mut out, count);
        put32(&mut out, central_size);
        put32(&mut out, central_offset);
        put16(&mut out, 0);
        if out.len() > MAX_BUNDLE_BYTES {
            return Err(BundleError::TooLarge);
        }
        Ok(out)
    }

    /// Reads a stored-zip bundle and checks every entry as the drone's installer does.
    pub fn read(bytes: &[u8]) -> Result<Self, BundleError> {
        if bytes.len() > MAX_BUNDLE_BYTES {
            return Err(BundleError::TooLarge);
        }
        let zip = read_stored_zip(bytes)?;
        check_entries(
            zip.iter()
                .map(|entry| (entry.name.as_str(), entry.data.len(), entry.mode)),
        )?;
        let mut entries = BTreeMap::new();
        for entry in zip {
            if !entry.name.ends_with('/') {
                entries.insert(entry.name, entry.data.to_vec());
            }
        }
        Ok(Self { entries })
    }

    /// The document whose digest the drone recomputes from this bundle and the blob it was paired with
    /// (`bundle_release_digest`). Sidecars lose one leading UTF-8 BOM before they are hashed or read.
    pub fn release_document(
        &self,
        blob_sha256: FileDigest,
    ) -> Result<ReleaseDocument, BundleError> {
        let sidecar = |name: &str| self.entries.get(name).map(|data| strip_bom(data));
        let manifest = sidecar(MANIFEST_FILE)
            .and_then(|text| strict_text::parse_object(text).ok())
            .ok_or(BundleError::Manifest)?;
        let labels_text = sidecar(LABELS_FILE).ok_or(BundleError::Labels)?;
        let labels =
            parse_labels(std::str::from_utf8(labels_text).map_err(|_| BundleError::Labels)?);
        if labels.is_empty()
            || labels
                .iter()
                .any(|label| label.chars().count() > MAX_LABEL_LENGTH)
        {
            return Err(BundleError::Labels);
        }
        let test_assets = self
            .entries
            .iter()
            .filter(|(name, _)| name.starts_with("test/"))
            .map(|(name, data)| {
                let hashed = if is_sidecar(name) {
                    strip_bom(data)
                } else {
                    data
                };
                (name.clone(), FileDigest::of(hashed))
            })
            .collect();
        Ok(ReleaseDocument {
            blob_sha256,
            manifest,
            labels,
            test_assets,
        })
    }
}

/// `(1980 - 1980) << 9 | 1 << 5 | 1`
const DOS_DATE_1980_01_01: u16 = 0x21;

fn put16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn strip_bom(data: &[u8]) -> &[u8] {
    data.strip_prefix(UTF8_BOM).unwrap_or(data)
}

fn is_sidecar(name: &str) -> bool {
    matches!(name, MANIFEST_FILE | LABELS_FILE | SIGNATURE_FILE)
        || name.starts_with("test/") && name.ends_with(".json")
}

/// `dxsky_ai.manifest.is_test_path`.
fn is_test_path(path: &str, directory: bool) -> bool {
    if path.len() > MAX_NAME_LENGTH {
        return false;
    }
    let body = if directory {
        path.strip_suffix('/').unwrap_or(path)
    } else {
        path
    };
    let mut parts = body.split('/');
    if parts.next() != Some("test") {
        return false;
    }
    let rest: Vec<&str> = parts.collect();
    if rest.is_empty() {
        return directory;
    }
    rest.iter().all(|segment| is_test_segment(segment))
}

fn is_test_segment(segment: &str) -> bool {
    const RESERVED: [&str; 4] = ["con", "prn", "aux", "nul"];
    let stem = segment
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let numbered = ["com", "lpt"].iter().any(|prefix| {
        stem.strip_prefix(prefix)
            .is_some_and(|digit| digit.len() == 1 && matches!(digit.as_bytes()[0], b'1'..=b'9'))
    });
    !segment.is_empty()
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        && segment != "."
        && segment != ".."
        && !segment.ends_with('.')
        && !RESERVED.contains(&stem.as_str())
        && !numbered
}

/// `check_entries(archive, bundle=True)` over `(name, size, unix mode)`.
fn check_entries<'a>(
    entries: impl Iterator<Item = (&'a str, usize, u32)>,
) -> Result<(), BundleError> {
    let refuse = |name: &str, problem| {
        Err(BundleError::Entry {
            name: name.to_owned(),
            problem,
        })
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut files = std::collections::BTreeSet::new();
    let mut content = 0usize;
    let mut count = 0usize;
    for (name, size, mode) in entries {
        count += 1;
        if count > MAX_ENTRIES {
            return refuse(name, "more than 64 entries");
        }
        if !seen.insert(name.trim_end_matches('/').to_lowercase()) {
            return refuse(name, "duplicate entry (names compare ignoring case)");
        }
        if mode & 0o170_000 == 0o120_000 {
            return refuse(name, "a symbolic link");
        }
        if name.is_empty() || name.contains(['\\', '\0', ':']) || name.starts_with('/') {
            return refuse(name, "not a plain relative path");
        }
        if name
            .trim_end_matches('/')
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
        {
            return refuse(name, "leaves the package");
        }
        if name.len() > MAX_NAME_LENGTH {
            return refuse(name, "name longer than 255 bytes");
        }
        if name.ends_with('/') {
            if !is_test_path(name, true) {
                return refuse(name, "unexpected directory");
            }
            continue;
        }
        if name == MODEL_FILE {
            return refuse(name, "a release bundle does not carry model.onnx");
        }
        let top_level = matches!(name, MANIFEST_FILE | LABELS_FILE | SIGNATURE_FILE);
        if !top_level && !name.starts_with("test/") {
            return refuse(name, "not something a package may contain");
        }
        if name.starts_with("test/") && !is_test_path(name, false) {
            return refuse(name, "not a plain test/ name");
        }
        if is_sidecar(name) && size > MAX_SIDECAR_BYTES {
            return refuse(name, "sidecar larger than 1 MiB");
        }
        content += size;
        if content > MAX_RELEASE_CONTENT_BYTES {
            return refuse(name, "more than 31 MiB of content");
        }
        files.insert(name);
    }
    for required in [MANIFEST_FILE, LABELS_FILE] {
        if !files.contains(required) {
            return refuse(required, "missing");
        }
    }
    Ok(())
}

struct ZipEntry<'a> {
    name: String,
    mode: u32,
    /// Offsets of the local header and of the byte after the data.
    local: usize,
    end: usize,
    data: &'a [u8],
}

fn read_stored_zip(bytes: &[u8]) -> Result<Vec<ZipEntry<'_>>, BundleError> {
    const EOCD: usize = 22;
    let short = BundleError::NotAZip("truncated");
    let field16 = |at: usize| -> Result<u16, BundleError> {
        bytes
            .get(at..at + 2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .ok_or(BundleError::NotAZip("truncated"))
    };
    let field32 = |at: usize| -> Result<u32, BundleError> {
        bytes
            .get(at..at + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .ok_or(BundleError::NotAZip("truncated"))
    };
    let lowest = bytes.len().saturating_sub(EOCD + usize::from(u16::MAX));
    let end = (lowest..=bytes.len().saturating_sub(EOCD))
        .rev()
        .find(|&at| bytes[at..].starts_with(b"PK\x05\x06"))
        .ok_or(BundleError::NotAZip("no end of central directory"))?;
    let count = usize::from(field16(end + 10)?);
    let central = field32(end + 16)? as usize;
    let mut at = central;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        if bytes.get(at..at + 4) != Some(b"PK\x01\x02") {
            return Err(short);
        }
        let flags = field16(at + 8)?;
        let method = field16(at + 10)?;
        let crc = field32(at + 16)?;
        let compressed = field32(at + 20)?;
        let size = field32(at + 24)?;
        let name_len = usize::from(field16(at + 28)?);
        let extra_len = usize::from(field16(at + 30)?);
        let comment_len = usize::from(field16(at + 32)?);
        let mode = field32(at + 38)? >> 16;
        let local = field32(at + 42)? as usize;
        let name_bytes = bytes
            .get(at + 46..at + 46 + name_len)
            .ok_or(BundleError::NotAZip("truncated"))?;
        at += 46 + name_len + extra_len + comment_len;

        if flags & 0x1 != 0 {
            return Err(BundleError::NotAZip("encrypted entry"));
        }
        if method != 0 || compressed != size {
            return Err(BundleError::NotAZip("compressed entry"));
        }
        if size == u32::MAX || local == u32::MAX as usize {
            return Err(BundleError::NotAZip("zip64"));
        }
        let name = if flags & 0x800 != 0 || name_bytes.is_ascii() {
            String::from_utf8(name_bytes.to_vec())
                .map_err(|_| BundleError::NotAZip("entry name"))?
        } else {
            return Err(BundleError::NotAZip(
                "entry name neither ASCII nor flagged UTF-8",
            ));
        };
        if bytes.get(local..local + 4) != Some(b"PK\x03\x04") {
            return Err(BundleError::NotAZip("local header"));
        }
        let local_name_len = usize::from(field16(local + 26)?);
        // Python's zipfile refuses a member whose two headers disagree on its name; an extractor that
        // trusts the local one would write a file the checks never saw.
        if bytes.get(local + 30..local + 30 + local_name_len) != Some(name_bytes) {
            return Err(BundleError::NotAZip("local and central names differ"));
        }
        let start = local + 30 + local_name_len + usize::from(field16(local + 28)?);
        let data = bytes
            .get(start..start + size as usize)
            .ok_or(BundleError::NotAZip("truncated"))?;
        if crc32fast::hash(data) != crc {
            return Err(BundleError::NotAZip("CRC mismatch"));
        }
        entries.push(ZipEntry {
            name,
            mode,
            local,
            end: start + data.len(),
            data,
        });
    }
    // Each member must end before the next local header, and the last before the central directory,
    // as Python's zipfile requires. Overlapping members are how a small zip claims many large files.
    let mut by_offset: Vec<&ZipEntry<'_>> = entries.iter().collect();
    by_offset.sort_by_key(|entry| entry.local);
    let next_starts = by_offset
        .iter()
        .skip(1)
        .map(|entry| entry.local)
        .chain([central]);
    if by_offset
        .iter()
        .zip(next_starts)
        .any(|(entry, next)| entry.end > next)
    {
        return Err(BundleError::NotAZip("overlapping entries"));
    }
    Ok(entries)
}

/// Ed25519 keys by id, the `{key_id: base64}` file both the model and drone software trust stores use.
/// The two stores are separate files: a model publisher must not be able to sign vehicle software.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrustedKeys(BTreeMap<String, VerifyingKey>);

/// Python's `base64.b64decode(validate=True)`: standard alphabet, padding required, spare bits ignored.
const PYTHON_B64: GeneralPurpose = GeneralPurpose::new(
    &STANDARD,
    GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true),
);

impl TrustedKeys {
    pub fn parse(document: &[u8]) -> Result<Self, SignatureRejected> {
        use SignatureRejected::BadTrustStore;
        let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(strip_bom(document)) else {
            return Err(BadTrustStore);
        };
        let mut keys = BTreeMap::new();
        for (key_id, value) in map {
            let raw: [u8; 32] = value
                .as_str()
                .and_then(|text| PYTHON_B64.decode(text).ok())
                .and_then(|raw| raw.try_into().ok())
                .ok_or(BadTrustStore)?;
            if key_id.is_empty() {
                return Err(BadTrustStore);
            }
            keys.insert(
                key_id,
                VerifyingKey::from_bytes(&raw).map_err(|_| BadTrustStore)?,
            );
        }
        Ok(Self(keys))
    }

    pub fn insert(
        &mut self,
        key_id: String,
        public_key: &[u8; 32],
    ) -> Result<(), SignatureRejected> {
        let key =
            VerifyingKey::from_bytes(public_key).map_err(|_| SignatureRejected::BadTrustStore)?;
        self.0.insert(key_id, key);
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// `{key_id, alg: "ed25519", sig: base64}` checked over `message`. Returns the key id that signed.
    fn verify(&self, document: &Value, message: &[u8]) -> Result<String, SignatureRejected> {
        let field = |name| document.get(name).and_then(Value::as_str);
        let (Some(key_id), Some("ed25519"), Some(sig)) =
            (field("key_id"), field("alg"), field("sig"))
        else {
            return Err(SignatureRejected::BadSignatureDocument);
        };
        if key_id.is_empty() {
            return Err(SignatureRejected::BadSignatureDocument);
        }
        if self.0.is_empty() {
            return Err(SignatureRejected::NoTrustedKeys);
        }
        let key = self
            .0
            .get(key_id)
            .ok_or_else(|| SignatureRejected::UnknownKey(key_id.to_owned()))?;
        let bad = || SignatureRejected::BadSignature(key_id.to_owned());
        let signature: [u8; 64] = PYTHON_B64
            .decode(sig)
            .ok()
            .and_then(|raw| raw.try_into().ok())
            .ok_or_else(bad)?;
        key.verify_strict(message, &Signature::from_bytes(&signature))
            .map_err(|_| bad())?;
        Ok(key_id.to_owned())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignatureRejected {
    /// The trust store is not a `{key_id: base64 Ed25519 key}` object.
    BadTrustStore,
    /// The signature document is not `{key_id, alg: "ed25519", sig}`.
    BadSignatureDocument,
    NoTrustedKeys,
    /// Signed by a key id the store does not hold.
    UnknownKey(String),
    /// The named key did not sign these bytes: the release changed after signing.
    BadSignature(String),
}

impl fmt::Display for SignatureRejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadTrustStore => {
                f.write_str("the trust store is not {key_id: base64 Ed25519 key}")
            }
            Self::BadSignatureDocument => {
                f.write_str("the signature is not {key_id, alg: \"ed25519\", sig}")
            }
            Self::NoTrustedKeys => f.write_str("no trusted release keys are registered"),
            Self::UnknownKey(key_id) => write!(f, "signed by an untrusted key ({key_id})"),
            Self::BadSignature(key_id) => write!(f, "the signature does not match (key {key_id})"),
        }
    }
}

impl std::error::Error for SignatureRejected {}

/// `model_signature.check_signature`: `signature.json` signs the release digest's hex text. The drone
/// reads it with plain `json.loads` after dropping one UTF-8 BOM, so this does too.
pub fn verify_model_signature(
    signature_json: &[u8],
    release_digest: &ContentHash,
    trusted: &TrustedKeys,
) -> Result<String, SignatureRejected> {
    let document: Value = serde_json::from_slice(strip_bom(signature_json))
        .map_err(|_| SignatureRejected::BadSignatureDocument)?;
    trusted.verify(&document, release_digest.to_string().as_bytes())
}

/// A drone software bundle whose manifest a trusted key signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedRelease {
    pub key_id: String,
    /// The signed `manifest.json` bytes. Its file list carries the sha256 of every payload file, which
    /// the drone checks while it extracts.
    pub manifest: Vec<u8>,
    /// sha256 of the whole compressed bundle as read. A caller that hands the bundle on checks the bytes
    /// it sends against this, so what leaves is what was verified.
    pub bundle_sha256: FileDigest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseRejected {
    /// Not a `.tar.xz` starting with `manifest.json` and `manifest.sig` as small regular files.
    BadBundle(&'static str),
    Signature(SignatureRejected),
    /// Reading the bundle failed after the signature checked out, so its digest is unknown.
    Read(io::ErrorKind),
}

impl fmt::Display for ReleaseRejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadBundle(problem) => write!(f, "not a drone release bundle: {problem}"),
            Self::Signature(rejected) => rejected.fmt(f),
            Self::Read(kind) => write!(f, "the release bundle could not be read: {kind}"),
        }
    }
}

impl std::error::Error for ReleaseRejected {}

/// Checks a drone software bundle's signature as the drone's installer does (`read_signed_manifest`,
/// `TrustedReleaseKeys.verify`). Only the two leading members are decompressed, by a streaming decoder
/// held to [`MAX_XZ_DECODER_BYTES`] and to the bytes those members can occupy, so a small bundle that
/// inflates to gigabytes costs no more than an honest one. Once the signature checks out, the rest of
/// the stream is read without decompressing it, to hash it.
pub fn verify_release<R: Read>(
    bundle: R,
    trusted: &TrustedKeys,
) -> Result<SignedRelease, ReleaseRejected> {
    // Both members, their tar headers, PAX records, and padding fit well inside this.
    const PREFIX: u64 = MAX_DRONE_MANIFEST_BYTES + MAX_DRONE_SIGNATURE_BYTES + 64 * 1024;
    let mut source = Hashing {
        inner: bundle,
        sha256: Sha256::new(),
    };
    let stream = liblzma::stream::Stream::new_stream_decoder(
        MAX_XZ_DECODER_BYTES,
        liblzma::stream::CONCATENATED,
    )
    .map_err(|_| ReleaseRejected::BadBundle("the xz decoder could not start"))?;
    // Where the stream breaks or the limit cuts it, the members decide: like the drone's streaming
    // `tarfile`, damage past them is found at install.
    let decoded = liblzma::read::XzDecoder::new_stream(&mut source, stream).take(PREFIX);
    let mut archive = tar::Archive::new(decoded);
    let (manifest, signature) = signed_members(&mut archive)?;
    drop(archive);
    if trusted.is_empty() {
        return Err(ReleaseRejected::Signature(SignatureRejected::NoTrustedKeys));
    }
    // `release.py` `_strict_json`: no BOM, no repeated key.
    let document = strict_text::parse(&signature)
        .map_err(|_| ReleaseRejected::Signature(SignatureRejected::BadSignatureDocument))?;
    let mut message = DRONE_SIGNING_CONTEXT.to_vec();
    message.extend_from_slice(&manifest);
    let key_id = trusted
        .verify(&document, &message)
        .map_err(ReleaseRejected::Signature)?;
    io::copy(&mut source, &mut io::sink()).map_err(|error| ReleaseRejected::Read(error.kind()))?;
    Ok(SignedRelease {
        key_id,
        manifest,
        bundle_sha256: FileDigest(source.sha256.finalize().into()),
    })
}

/// Hashes every byte read through it.
struct Hashing<R> {
    inner: R,
    sha256: Sha256,
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.sha256.update(&buf[..read]);
        Ok(read)
    }
}

/// `manifest.json` then `manifest.sig`, the first two members.
fn signed_members<R: Read>(
    archive: &mut tar::Archive<R>,
) -> Result<(Vec<u8>, Vec<u8>), ReleaseRejected> {
    let mut members = archive
        .entries()
        .map_err(|_| ReleaseRejected::BadBundle("not a tar archive"))?;
    let mut member = |name: &str, limit: u64| -> Result<Vec<u8>, ReleaseRejected> {
        let mut entry = members
            .next()
            .ok_or(ReleaseRejected::BadBundle("fewer than two members"))?
            .map_err(|_| ReleaseRejected::BadBundle("unreadable tar header"))?;
        if entry.path_bytes().as_ref() != name.as_bytes() {
            return Err(ReleaseRejected::BadBundle(
                "the first two members are not manifest.json and manifest.sig",
            ));
        }
        if !entry.header().entry_type().is_file() || entry.size() > limit {
            return Err(ReleaseRejected::BadBundle(
                "manifest member is not a small regular file",
            ));
        }
        let mut data = Vec::new();
        entry
            .read_to_end(&mut data)
            .map_err(|_| ReleaseRejected::BadBundle("truncated member"))?;
        if data.len() as u64 != entry.size() {
            return Err(ReleaseRejected::BadBundle("truncated member"));
        }
        Ok(data)
    };
    let manifest = member(DRONE_MANIFEST_NAME, MAX_DRONE_MANIFEST_BYTES)?;
    let signature = member(DRONE_SIGNATURE_NAME, MAX_DRONE_SIGNATURE_BYTES)?;
    Ok((manifest, signature))
}
