//! The `.dxmodel` package: a zip of `model.onnx`, `manifest.json`,
//! `labels.txt`, optional `signature.json`, and optional `test/` assets.
//!
//! Every entry's name, kind, and declared size is checked before anything is
//! read, the small entries are read before the model, and no entry yields
//! more bytes than its header declares. A zip bomb costs what its headers
//! admit to, at most [`MAX_UNPACKED_BYTES`]. Stored and deflated entries are
//! read; any other method is `corrupt_entry`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::alphabet::STANDARD;
use base64::engine::{GeneralPurpose, GeneralPurposeConfig};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use simi_wire::ContentHash;
use simi_wire::release::{
    FileDigest, ModelBundle, ReleaseDocument, SignatureRejected, TrustedKeys,
    verify_model_signature,
};

use crate::manifest::{self, MAX_NAME_LENGTH, ModelManifest, is_test_path};
use crate::{Rejected, Stage};

pub const MAX_UNPACKED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const MAX_ENTRIES: usize = 64;
pub const MAX_SIDECAR_BYTES: u64 = 1024 * 1024;
pub const MAX_RELEASE_CONTENT_BYTES: u64 = 31 * 1024 * 1024;
pub const MODEL_FILE: &str = "model.onnx";
pub const MANIFEST_FILE: &str = "manifest.json";
pub const LABELS_FILE: &str = "labels.txt";
pub const SIGNATURE_FILE: &str = "signature.json";
const REQUIRED_FILES: [&str; 3] = [MODEL_FILE, MANIFEST_FILE, LABELS_FILE];
const UTF8_BOM: &[u8] = b"\xef\xbb\xbf";

/// What [`read_package`] took out of a package. The model is on disk, the
/// rest in memory; sidecars have lost one leading UTF-8 BOM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedPackage {
    pub onnx_path: PathBuf,
    pub blob_sha256: FileDigest,
    pub blob_size: u64,
    pub manifest_bytes: Vec<u8>,
    pub labels_bytes: Vec<u8>,
    pub signature_bytes: Option<Vec<u8>>,
    pub test_files: BTreeMap<String, Vec<u8>>,
}

impl ExtractedPackage {
    /// The files a release bundle carries: everything but the model.
    pub fn release_files(&self) -> BTreeMap<String, Vec<u8>> {
        let mut files = self.test_files.clone();
        files.insert(MANIFEST_FILE.to_owned(), self.manifest_bytes.clone());
        files.insert(LABELS_FILE.to_owned(), self.labels_bytes.clone());
        if let Some(signature) = &self.signature_bytes {
            files.insert(SIGNATURE_FILE.to_owned(), signature.clone());
        }
        files
    }
}

/// Who vouches for a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignatureState {
    Unsigned,
    /// Signed by a key this installation does not trust, so not checked.
    UnknownKey(String),
    Verified(String),
}

/// A package every step accepted.
#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedPackage {
    pub extracted: ExtractedPackage,
    pub manifest: ModelManifest,
    pub labels: Vec<String>,
    pub release_digest: ContentHash,
    pub signature: SignatureState,
}

/// Reads `package`, unpacks its model to `staging_dir/model.onnx`, and runs
/// every check that does not need the model's contents: entries, manifest,
/// labels, bundle size, signature. [`crate::inspect_onnx`] is the next step.
pub fn verify_package(
    package: &Path,
    staging_dir: &Path,
    trusted: &TrustedKeys,
) -> Result<VerifiedPackage, Rejected> {
    let extracted = read_package(package, staging_dir)?;
    let (manifest, labels) = parse_metadata(&extracted)?;
    let release_digest = release_digest(&extracted, &manifest, &labels);
    check_bundle_size(&extracted.release_files())?;
    let signature = check_signature(
        extracted.signature_bytes.as_deref(),
        &release_digest,
        trusted,
    )?;
    Ok(VerifiedPackage {
        extracted,
        manifest,
        labels,
        release_digest,
        signature,
    })
}

fn reject(reason: &str) -> Rejected {
    Rejected::new(Stage::Package, reason)
}

fn strip_bom(data: &[u8]) -> &[u8] {
    data.strip_prefix(UTF8_BOM).unwrap_or(data)
}

fn is_sidecar(name: &str) -> bool {
    matches!(name, MANIFEST_FILE | LABELS_FILE | SIGNATURE_FILE)
        || name.starts_with("test/") && name.ends_with(".json")
}

fn check_name(name: &str) -> Result<(), Rejected> {
    if name.is_empty()
        || name.starts_with(['/', '\\'])
        || name.contains(['\\', ':', '\0'])
        || name
            .trim_end_matches('/')
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(reject("path_escape"));
    }
    if name.len() > MAX_NAME_LENGTH {
        return Err(reject("invalid_entry_name"));
    }
    Ok(())
}

fn is_allowed(name: &str) -> bool {
    if name.ends_with('/') {
        return name.starts_with("test/") && is_test_path(name, true);
    }
    REQUIRED_FILES.contains(&name) || name == SIGNATURE_FILE || is_test_path(name, false)
}

struct Entry {
    index: usize,
    name: String,
    size: u64,
}

fn check_entries(archive: &mut zip::ZipArchive<File>) -> Result<Vec<Entry>, Rejected> {
    if archive.len() > MAX_ENTRIES {
        return Err(reject("too_many_entries"));
    }
    let mut entries = Vec::with_capacity(archive.len());
    let mut seen = BTreeSet::new();
    let mut folded = BTreeSet::new();
    let mut total = 0u64;
    let mut content = 0u64;
    for index in 0..archive.len() {
        let file = archive
            .by_index_raw(index)
            .map_err(|_| reject("corrupt_entry"))?;
        let name = file
            .name()
            .map_err(|_| reject("invalid_entry_name"))?
            .into_owned();
        check_name(&name)?;
        let key = name.trim_end_matches('/').to_lowercase();
        if !seen.insert(name.clone()) || !folded.insert(key) {
            return Err(reject("duplicate_entry"));
        }
        if file.encrypted() {
            return Err(reject("encrypted_entry"));
        }
        if file
            .unix_mode()
            .is_some_and(|mode| mode & 0o170_000 == 0o120_000)
        {
            return Err(reject("symlink_entry"));
        }
        if !is_allowed(&name) {
            return Err(reject(if name.starts_with("test/") {
                "invalid_entry_name"
            } else {
                "unexpected_entry"
            }));
        }
        let size = file.size();
        if is_sidecar(&name) && size > MAX_SIDECAR_BYTES {
            return Err(reject("entry_too_large"));
        }
        total = total.saturating_add(size);
        if total > MAX_UNPACKED_BYTES {
            return Err(reject("too_large"));
        }
        if name != MODEL_FILE {
            content = content.saturating_add(size);
            if content > MAX_RELEASE_CONTENT_BYTES {
                return Err(reject("release_too_large"));
            }
        }
        entries.push(Entry { index, name, size });
    }
    if REQUIRED_FILES
        .iter()
        .any(|required| !seen.contains(*required))
    {
        return Err(reject("missing_entry"));
    }
    Ok(entries)
}

/// Copies one entry to `out`, failing unless it yields exactly its declared
/// size. Reading to the end makes the zip reader check the CRC.
fn copy_entry(
    archive: &mut zip::ZipArchive<File>,
    entry: &Entry,
    out: &mut impl Write,
) -> Result<(), Rejected> {
    let file = archive
        .by_index(entry.index)
        .map_err(|_| reject("corrupt_entry"))?;
    let mut limited = file.take(entry.size + 1);
    let copied = io::copy(&mut limited, out).map_err(|_| reject("corrupt_entry"))?;
    if copied != entry.size {
        return Err(reject("corrupt_entry"));
    }
    Ok(())
}

fn read_small(archive: &mut zip::ZipArchive<File>, entry: &Entry) -> Result<Vec<u8>, Rejected> {
    let mut data = Vec::with_capacity(usize::try_from(entry.size).unwrap_or(0));
    copy_entry(archive, entry, &mut data)?;
    Ok(if is_sidecar(&entry.name) {
        strip_bom(&data).to_vec()
    } else {
        data
    })
}

fn check_test_references(
    manifest_bytes: &[u8],
    test_files: &BTreeMap<String, Vec<u8>>,
) -> Result<(), Rejected> {
    let manifest = manifest::parse_manifest(manifest::load_manifest_json(manifest_bytes)?)?;
    let (Some(input), Some(expected)) = (manifest.test_input, manifest.test_expected) else {
        return Ok(());
    };
    for path in [&input, &expected] {
        if !test_files.contains_key(path) {
            return Err(reject("test_asset_missing"));
        }
    }
    simi_wire::strict_text::parse(&test_files[&expected])
        .map_err(|_| reject("invalid_expected"))?;
    Ok(())
}

/// `read_dxmodel`: checks the entries, reads the small ones, then streams
/// the model to `staging_dir/model.onnx` while hashing it.
pub fn read_package(package: &Path, staging_dir: &Path) -> Result<ExtractedPackage, Rejected> {
    let file = File::open(package).map_err(|_| reject("not_a_zip"))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|_| reject("not_a_zip"))?;
    let entries = check_entries(&mut archive)?;
    let by_name = |name: &str| {
        entries
            .iter()
            .find(|entry| entry.name == name)
            .expect("required entries were checked")
    };
    let mut test_files = BTreeMap::new();
    for entry in &entries {
        if entry.name.starts_with("test/") && !entry.name.ends_with('/') {
            test_files.insert(entry.name.clone(), read_small(&mut archive, entry)?);
        }
    }
    let manifest_bytes = read_small(&mut archive, by_name(MANIFEST_FILE))?;
    let labels_bytes = read_small(&mut archive, by_name(LABELS_FILE))?;
    let signature_bytes = match entries.iter().find(|entry| entry.name == SIGNATURE_FILE) {
        Some(entry) => Some(read_small(&mut archive, entry)?),
        None => None,
    };
    check_test_references(&manifest_bytes, &test_files)?;

    let model = by_name(MODEL_FILE);
    let io_error = |_| reject("corrupt_entry");
    std::fs::create_dir_all(staging_dir).map_err(io_error)?;
    let onnx_path = staging_dir.join(MODEL_FILE);
    let mut writer = HashingWriter {
        inner: File::create(&onnx_path).map_err(io_error)?,
        sha256: Sha256::new(),
    };
    copy_entry(&mut archive, model, &mut writer)?;
    writer.inner.sync_all().map_err(io_error)?;
    let blob_sha256: FileDigest = hex(&writer.sha256.finalize())
        .parse()
        .expect("sha256 hex parses");
    Ok(ExtractedPackage {
        onnx_path,
        blob_sha256,
        blob_size: model.size,
        manifest_bytes,
        labels_bytes,
        signature_bytes,
        test_files,
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

struct HashingWriter {
    inner: File,
    sha256: Sha256,
}

impl Write for HashingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.sha256.update(&buf[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// The manifest and labels, as the registry reads them after unpacking.
pub fn parse_metadata(
    extracted: &ExtractedPackage,
) -> Result<(ModelManifest, Vec<String>), Rejected> {
    let manifest =
        manifest::parse_manifest(manifest::load_manifest_json(&extracted.manifest_bytes)?)?;
    let labels = manifest::parse_labels(&extracted.labels_bytes)?;
    Ok((manifest, labels))
}

/// The release digest of this model, manifest, labels, and test assets.
pub fn release_digest(
    extracted: &ExtractedPackage,
    manifest: &ModelManifest,
    labels: &[String],
) -> ContentHash {
    ReleaseDocument {
        blob_sha256: extracted.blob_sha256,
        manifest: manifest.raw.clone(),
        labels: labels.to_vec(),
        test_assets: extracted
            .test_files
            .iter()
            .map(|(name, data)| (name.clone(), FileDigest::of(data)))
            .collect(),
    }
    .digest()
    .expect("a strict JSON manifest canonicalizes")
}

/// A release must fit the 32 MiB bundle the drone accepts.
pub fn check_bundle_size(release_files: &BTreeMap<String, Vec<u8>>) -> Result<(), Rejected> {
    ModelBundle::new(release_files.clone())
        .and_then(|bundle| bundle.to_bytes())
        .map(drop)
        .map_err(|_| reject("bundle_too_large"))
}

/// Python's `base64.b64decode(validate=True)`.
const PYTHON_B64: GeneralPurpose = GeneralPurpose::new(
    &STANDARD,
    GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true),
);

/// `check_signature`: no signature and an unknown key are accepted as
/// unverified; a malformed signature, or a trusted key that did not sign
/// these bytes, is `invalid_signature`.
pub fn check_signature(
    signature_json: Option<&[u8]>,
    release_digest: &ContentHash,
    trusted: &TrustedKeys,
) -> Result<SignatureState, Rejected> {
    let invalid = || Rejected::new(Stage::Signature, "invalid_signature");
    let Some(signature_json) = signature_json else {
        return Ok(SignatureState::Unsigned);
    };
    let document: Value = std::str::from_utf8(strip_bom(signature_json))
        .ok()
        .and_then(|text| serde_json::from_str(text).ok())
        .ok_or_else(invalid)?;
    let field = |name| document.get(name).and_then(Value::as_str);
    let (Some(key_id), Some("ed25519"), Some(sig)) = (field("key_id"), field("alg"), field("sig"))
    else {
        return Err(invalid());
    };
    if key_id.is_empty() || PYTHON_B64.decode(sig).is_err() {
        return Err(invalid());
    }
    match verify_model_signature(signature_json, release_digest, trusted) {
        Ok(key_id) => Ok(SignatureState::Verified(key_id)),
        Err(SignatureRejected::UnknownKey(_) | SignatureRejected::NoTrustedKeys) => {
            Ok(SignatureState::UnknownKey(key_id.to_owned()))
        }
        Err(_) => Err(invalid()),
    }
}
