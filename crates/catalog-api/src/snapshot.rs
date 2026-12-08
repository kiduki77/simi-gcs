//! `.simicatalog`, the catalog snapshot file Studio exports and the GCS
//! imports. `FORMAT.md` in this crate is the format's reference.
//!
//! The file is one JSON object: `format`, `version`, `parts` (each a
//! [`PartEntry`]), `photos` (each `{ sha256, base64 }`), and `digest`, the
//! [`ContentHash`] of the object without `digest`. [`CatalogSnapshot::read`]
//! checks everything a file can get wrong before the catalog sees it.

use std::collections::{BTreeMap, BTreeSet};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use simi_wire::{ContentHash, StrictJsonError, canonical_json, strict_text};

use crate::PartId;
use crate::entry::{PartEntry, PartPhoto, PartProblem, PhotoSha256};

pub const SNAPSHOT_FORMAT: &str = "simi-catalog-snapshot";
pub const SNAPSHOT_VERSION: u64 = 1;
/// The whole file. The reader holds it, its parsed form, its canonical
/// text, and the decoded photos at once.
pub const MAX_SNAPSHOT_BYTES: usize = 64 * 1024 * 1024;
/// JSON values in the file, counting every scalar, array, and object. A
/// parsed value costs tens of bytes beyond its text, so 64 MiB of `0,` would
/// otherwise take gigabytes. The shipped catalog averages 145 values a part
/// (its motors' thrust tables reach 1 048), so `MAX_PARTS` parts at that
/// average take 1.45 million.
pub const MAX_SNAPSHOT_VALUES: usize = 2_000_000;
/// One decoded photo, the same cap as a Studio part photo.
pub const MAX_PHOTO_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_PARTS: usize = 10_000;

/// A snapshot whose digest, photos, and parts all checked out.
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogSnapshot {
    digest: ContentHash,
    /// Ordered by id.
    parts: Vec<PartEntry>,
    photos: BTreeMap<PhotoSha256, PartPhoto>,
}

/// The object a file holds, `digest` aside.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    format: String,
    version: u64,
    parts: Vec<PartEntry>,
    photos: Vec<FilePhoto>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FilePhoto {
    sha256: PhotoSha256,
    /// RFC 4648 standard alphabet with padding, no line breaks.
    base64: String,
}

impl CatalogSnapshot {
    /// The snapshot a writer such as Studio means to export. Each photo is
    /// named by the `photo_sha256` of the parts that show it.
    pub fn new(
        mut parts: Vec<PartEntry>,
        photos: Vec<Vec<u8>>,
    ) -> Result<CatalogSnapshot, SnapshotError> {
        parts.sort_by(|a, b| a.id.cmp(&b.id));
        let mut checked = BTreeMap::new();
        for bytes in photos {
            let sha256 = PhotoSha256::of(&bytes);
            let photo = check_photo(sha256, bytes)?;
            if checked.insert(sha256, photo).is_some() {
                return Err(photo_error(sha256, PhotoProblem::Duplicate));
            }
        }
        check_parts(&parts, &checked)?;
        let digest = ContentHash::of(&body_value(&parts, &checked))
            .expect("a snapshot body has a canonical form");
        Ok(CatalogSnapshot {
            digest,
            parts,
            photos: checked,
        })
    }

    /// Checks, in this order, the size, strict JSON, `format` and
    /// `version`, the digest, the shape, each photo against its sha256 and
    /// type, and each part. Nothing is trusted before the digest matches.
    pub fn read(bytes: &[u8]) -> Result<CatalogSnapshot, SnapshotError> {
        if bytes.len() > MAX_SNAPSHOT_BYTES {
            return Err(SnapshotError::TooLarge);
        }
        let mut object =
            strict_text::parse_object_capped(bytes, MAX_SNAPSHOT_VALUES).map_err(|error| {
                match error {
                    StrictJsonError::TooManyValues(_) => SnapshotError::TooManyValues,
                    error => SnapshotError::Unreadable(error.to_string()),
                }
            })?;
        if object.get("format").and_then(Value::as_str) != Some(SNAPSHOT_FORMAT) {
            return Err(SnapshotError::NotASnapshot);
        }
        match object.get("version").and_then(Value::as_u64) {
            Some(SNAPSHOT_VERSION) => {}
            Some(version) => return Err(SnapshotError::UnsupportedVersion(version)),
            None => {
                return Err(SnapshotError::Unreadable(
                    "version is not an integer".to_owned(),
                ));
            }
        }
        let digest = match object.remove("digest") {
            Some(Value::String(text)) => text.parse::<ContentHash>().map_err(|_| {
                SnapshotError::Unreadable("digest is not 64 lowercase hex digits".to_owned())
            })?,
            _ => return Err(SnapshotError::Unreadable("digest is missing".to_owned())),
        };
        let body = Value::Object(object);
        let computed = ContentHash::of_value(&body)
            .map_err(|error| SnapshotError::Unreadable(error.to_string()))?;
        if computed != digest {
            return Err(SnapshotError::DigestMismatch);
        }
        let body: Body = serde_json::from_value(body)
            .map_err(|error| SnapshotError::Unreadable(error.to_string()))?;
        if body.parts.len() > MAX_PARTS {
            return Err(SnapshotError::TooManyParts);
        }
        let mut photos = BTreeMap::new();
        for photo in body.photos {
            let sha256 = photo.sha256;
            if photos.contains_key(&sha256) {
                return Err(photo_error(sha256, PhotoProblem::Duplicate));
            }
            let bytes = decode(&photo.base64).map_err(|problem| photo_error(sha256, problem))?;
            photos.insert(sha256, check_photo(sha256, bytes)?);
        }
        let mut parts = body.parts;
        check_parts(&parts, &photos)?;
        parts.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(CatalogSnapshot {
            digest,
            parts,
            photos,
        })
    }

    /// The file: canonical JSON, so the same snapshot always writes the
    /// same bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut body = body_value(&self.parts, &self.photos);
        body.insert("digest".to_owned(), Value::String(self.digest.to_string()));
        canonical_json(&body)
            .expect("a snapshot body has a canonical form")
            .into_bytes()
    }

    pub fn digest(&self) -> ContentHash {
        self.digest
    }

    /// Ordered by id, each id once.
    pub fn parts(&self) -> &[PartEntry] {
        &self.parts
    }

    /// The photo a part's `photo_sha256` names. Every name a part carries
    /// has one.
    pub fn photo(&self, sha256: &PhotoSha256) -> Option<&PartPhoto> {
        self.photos.get(sha256)
    }

    pub fn photo_count(&self) -> usize {
        self.photos.len()
    }
}

fn body_value(
    parts: &[PartEntry],
    photos: &BTreeMap<PhotoSha256, PartPhoto>,
) -> Map<String, Value> {
    let body = Body {
        format: SNAPSHOT_FORMAT.to_owned(),
        version: SNAPSHOT_VERSION,
        parts: parts.to_vec(),
        photos: photos
            .values()
            .map(|photo| FilePhoto {
                sha256: photo.sha256,
                base64: STANDARD.encode(&photo.bytes),
            })
            .collect(),
    };
    match serde_json::to_value(body).expect("a snapshot body serializes") {
        Value::Object(map) => map,
        _ => unreachable!("a struct serializes to an object"),
    }
}

/// Refuses text over the photo cap before decoding it. `STANDARD` refuses
/// any text it would not write back the same: other letters, whitespace,
/// missing or extra padding, and nonzero bits after the last byte.
fn decode(text: &str) -> Result<Vec<u8>, PhotoProblem> {
    if text.len() > MAX_PHOTO_BYTES.div_ceil(3) * 4 {
        return Err(PhotoProblem::TooLarge);
    }
    STANDARD.decode(text).map_err(|_| PhotoProblem::NotBase64)
}

fn check_photo(sha256: PhotoSha256, bytes: Vec<u8>) -> Result<PartPhoto, SnapshotError> {
    if bytes.len() > MAX_PHOTO_BYTES {
        return Err(photo_error(sha256, PhotoProblem::TooLarge));
    }
    if PhotoSha256::of(&bytes) != sha256 {
        return Err(photo_error(sha256, PhotoProblem::Sha256Mismatch));
    }
    PartPhoto::new(bytes).ok_or(photo_error(sha256, PhotoProblem::NotAnImage))
}

fn check_parts(
    parts: &[PartEntry],
    photos: &BTreeMap<PhotoSha256, PartPhoto>,
) -> Result<(), SnapshotError> {
    let mut ids = BTreeSet::new();
    let mut shown = BTreeSet::new();
    for part in parts {
        let fail = |problem| SnapshotError::Part {
            id: part.id.clone(),
            problem,
        };
        if !ids.insert(&part.id) {
            return Err(fail(SnapshotPartProblem::Duplicate));
        }
        part.check()
            .map_err(|problem| fail(SnapshotPartProblem::Invalid(problem)))?;
        if let Some(sha256) = part.photo_sha256 {
            if !photos.contains_key(&sha256) {
                return Err(fail(SnapshotPartProblem::PhotoMissing));
            }
            shown.insert(sha256);
        }
    }
    match photos.keys().find(|sha256| !shown.contains(sha256)) {
        Some(&unused) => Err(photo_error(unused, PhotoProblem::Unused)),
        None => Ok(()),
    }
}

fn photo_error(sha256: PhotoSha256, problem: PhotoProblem) -> SnapshotError {
    SnapshotError::Photo { sha256, problem }
}

/// Why a snapshot file is refused. Nothing of a refused file is imported.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SnapshotError {
    #[error("snapshot file is over {MAX_SNAPSHOT_BYTES} bytes")]
    TooLarge,
    #[error("not a {SNAPSHOT_FORMAT} file")]
    NotASnapshot,
    #[error("snapshot version {0} is not {SNAPSHOT_VERSION}")]
    UnsupportedVersion(u64),
    /// Not strict JSON, or a field missing, unknown, or of the wrong type.
    #[error("snapshot file is unreadable: {0}")]
    Unreadable(String),
    #[error("snapshot digest does not match its content")]
    DigestMismatch,
    #[error("snapshot has over {MAX_PARTS} parts")]
    TooManyParts,
    #[error("snapshot has over {MAX_SNAPSHOT_VALUES} JSON values")]
    TooManyValues,
    #[error("snapshot photo {sha256}: {problem}")]
    Photo {
        sha256: PhotoSha256,
        problem: PhotoProblem,
    },
    #[error("snapshot part {id}: {problem}")]
    Part {
        id: PartId,
        problem: SnapshotPartProblem,
    },
}

impl SnapshotError {
    /// The snake case name an error envelope carries.
    pub fn code(&self) -> &'static str {
        match self {
            SnapshotError::TooLarge => "too_large",
            SnapshotError::NotASnapshot => "not_a_snapshot",
            SnapshotError::UnsupportedVersion(_) => "unsupported_version",
            SnapshotError::Unreadable(_) => "unreadable",
            SnapshotError::DigestMismatch => "digest_mismatch",
            SnapshotError::TooManyParts => "too_many_parts",
            SnapshotError::TooManyValues => "too_many_values",
            SnapshotError::Photo { problem, .. } => problem.code(),
            SnapshotError::Part { problem, .. } => problem.code(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PhotoProblem {
    #[error("not padded standard base64 on one line")]
    NotBase64,
    #[error("over {MAX_PHOTO_BYTES} bytes")]
    TooLarge,
    #[error("bytes do not hash to the sha256 given")]
    Sha256Mismatch,
    #[error("not webp, png, or jpeg")]
    NotAnImage,
    #[error("given twice")]
    Duplicate,
    #[error("no part shows it")]
    Unused,
}

impl PhotoProblem {
    pub fn code(self) -> &'static str {
        match self {
            PhotoProblem::NotBase64 => "photo_not_base64",
            PhotoProblem::TooLarge => "photo_too_large",
            PhotoProblem::Sha256Mismatch => "photo_sha256_mismatch",
            PhotoProblem::NotAnImage => "photo_not_an_image",
            PhotoProblem::Duplicate => "photo_duplicate",
            PhotoProblem::Unused => "photo_unused",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SnapshotPartProblem {
    #[error("appears twice")]
    Duplicate,
    #[error("{0}")]
    Invalid(PartProblem),
    #[error("its photo_sha256 names no photo in the file")]
    PhotoMissing,
}

impl SnapshotPartProblem {
    pub fn code(&self) -> &'static str {
        match self {
            SnapshotPartProblem::Duplicate => "part_duplicate",
            SnapshotPartProblem::Invalid(_) => "part_invalid",
            SnapshotPartProblem::PhotoMissing => "part_photo_missing",
        }
    }
}
