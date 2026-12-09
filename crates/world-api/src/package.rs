//! The `.simiworld` archive: an uncompressed tar whose first member is `manifest.json`, followed
//! by one `blobs/sha256/<hex>` member per distinct embedded artifact.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};

use sha2::Digest as _;

use crate::manifest::{
    BLOB_PREFIX, ManifestError, Sha256, Storage, WorldPackageId, WorldPackageManifest,
    read_manifest,
};

pub const MANIFEST_NAME: &str = "manifest.json";
pub const MAX_MANIFEST_BYTES: u64 = 8 << 20;

/// A package whose every embedded artifact matched its size and sha256.
#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedPackage {
    pub id: WorldPackageId,
    pub manifest: WorldPackageManifest,
    /// `manifest.json` as it was in the archive.
    pub manifest_json: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PackageError {
    #[error("not a tar archive, or a damaged one")]
    NotArchive,
    #[error("the first member is not a regular manifest.json of at most 8 MiB")]
    NoManifest,
    #[error(transparent)]
    Manifest(#[from] ManifestError),
    #[error("member {0:?} is not a blob the manifest lists")]
    UnexpectedMember(String),
    #[error("artifact {artifact_id:?} is not the size the manifest says")]
    SizeMismatch { artifact_id: String },
    #[error("artifact {artifact_id:?} does not match its sha256")]
    ChecksumMismatch { artifact_id: String },
    #[error("artifact {artifact_id:?} is embedded but not in the archive")]
    MissingBlob { artifact_id: String },
    #[error("the blob store failed: {0:?}")]
    Sink(io::ErrorKind),
}

impl PackageError {
    /// A stable name for an API to report.
    pub fn reason(&self) -> &'static str {
        match self {
            PackageError::NotArchive => "not_archive",
            PackageError::NoManifest => "no_manifest",
            PackageError::Manifest(error) => error.reason(),
            PackageError::UnexpectedMember(_) => "unexpected_member",
            PackageError::SizeMismatch { .. } => "size_mismatch",
            PackageError::ChecksumMismatch { .. } => "checksum_mismatch",
            PackageError::MissingBlob { .. } => "missing_blob",
            PackageError::Sink(_) => "blob_store_failed",
        }
    }
}

/// Where [`verify`] puts each blob while it checks it. A blob is only good once `verify` returns
/// `Ok`; until then the sink must keep what it was given apart, so a failed package leaves
/// nothing behind.
pub trait BlobSink {
    /// `blob` yields the member's bytes. Whatever the sink does not read, `verify` still reads
    /// and hashes.
    fn put(&mut self, sha256: &Sha256, blob: &mut dyn Read) -> io::Result<()>;
}

/// Hashes blobs without keeping them.
pub struct Discard;

impl BlobSink for Discard {
    fn put(&mut self, _: &Sha256, blob: &mut dyn Read) -> io::Result<()> {
        io::copy(blob, &mut io::sink()).map(drop)
    }
}

/// Reads a whole `.simiworld` archive. Every embedded artifact must be there once, at its size,
/// with its sha256; anything else in the archive refuses the package. External artifacts are
/// only listed.
pub fn verify<R: Read>(
    archive: R,
    sink: &mut dyn BlobSink,
) -> Result<VerifiedPackage, PackageError> {
    let mut archive = tar::Archive::new(archive);
    let mut members = archive.entries().map_err(|_| PackageError::NotArchive)?;
    let manifest_json = {
        let mut entry = members
            .next()
            .ok_or(PackageError::NoManifest)?
            .map_err(|_| PackageError::NotArchive)?;
        if entry.path_bytes().as_ref() != MANIFEST_NAME.as_bytes()
            || !entry.header().entry_type().is_file()
            || entry.size() > MAX_MANIFEST_BYTES
        {
            return Err(PackageError::NoManifest);
        }
        read_exact_member(&mut entry)?
    };
    let (id, manifest) = read_manifest(&manifest_json)?;
    // The first artifact that names each blob, which is the one an error reports.
    let mut expected: BTreeMap<Sha256, (&str, u64)> = BTreeMap::new();
    for artifact in &manifest.artifacts {
        if matches!(artifact.storage, Storage::Embedded { .. }) {
            expected
                .entry(artifact.sha256)
                .or_insert((artifact.id.as_str(), artifact.size));
        }
    }
    let mut seen = BTreeMap::new();
    for entry in members {
        let mut entry = entry.map_err(|_| PackageError::NotArchive)?;
        let path = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        let kind = entry.header().entry_type();
        if kind.is_dir() && matches!(path.as_str(), "blobs/" | "blobs/sha256/") {
            continue;
        }
        let sha256 = path
            .strip_prefix(BLOB_PREFIX)
            .and_then(|hex| hex.parse::<Sha256>().ok())
            .filter(|sha256| kind.is_file() && !seen.contains_key(sha256))
            .ok_or_else(|| PackageError::UnexpectedMember(path.clone()))?;
        let &(artifact_id, size) = expected
            .get(&sha256)
            .ok_or_else(|| PackageError::UnexpectedMember(path.clone()))?;
        let mismatch = |kind: fn(String) -> PackageError| kind(artifact_id.to_owned());
        if entry.size() != size {
            return Err(mismatch(|artifact_id| PackageError::SizeMismatch {
                artifact_id,
            }));
        }
        let mut hashing = Hashing {
            inner: (&mut entry).take(size),
            sha256: sha2::Sha256::new(),
            read: 0,
        };
        sink.put(&sha256, &mut hashing)
            .and_then(|()| io::copy(&mut hashing, &mut io::sink()).map(drop))
            .map_err(|error| match error.kind() {
                io::ErrorKind::UnexpectedEof => PackageError::NotArchive,
                kind => PackageError::Sink(kind),
            })?;
        if hashing.read != size {
            return Err(PackageError::NotArchive);
        }
        if Sha256::from_bytes(hashing.sha256.finalize().into()) != sha256 {
            return Err(mismatch(|artifact_id| PackageError::ChecksumMismatch {
                artifact_id,
            }));
        }
        seen.insert(sha256, ());
    }
    if let Some((_, &(artifact_id, _))) = expected
        .iter()
        .find(|(sha256, _)| !seen.contains_key(*sha256))
    {
        return Err(PackageError::MissingBlob {
            artifact_id: artifact_id.to_owned(),
        });
    }
    Ok(VerifiedPackage {
        id,
        manifest,
        manifest_json,
    })
}

fn read_exact_member<R: Read>(entry: &mut tar::Entry<'_, R>) -> Result<Vec<u8>, PackageError> {
    let size = entry.size();
    let mut data = Vec::new();
    entry
        .take(size)
        .read_to_end(&mut data)
        .map_err(|_| PackageError::NotArchive)?;
    if data.len() as u64 != size {
        return Err(PackageError::NotArchive);
    }
    Ok(data)
}

struct Hashing<R> {
    inner: R,
    sha256: sha2::Sha256,
    read: u64,
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.sha256.update(&buf[..read]);
        self.read += read as u64;
        Ok(read)
    }
}

/// Writes a `.simiworld` archive: `manifest_json`, then each blob once under its sha256, in the
/// order given. Headers carry no time, owner or mode of the writing machine, so the same input
/// always gives the same bytes. The caller keeps the manifest and the blobs in agreement.
pub fn write<W: Write>(out: W, manifest_json: &[u8], blobs: &[&[u8]]) -> io::Result<W> {
    let mut builder = tar::Builder::new(out);
    append(&mut builder, MANIFEST_NAME, manifest_json)?;
    let mut written = std::collections::BTreeSet::new();
    for blob in blobs {
        let sha256 = Sha256::of(blob);
        if written.insert(sha256) {
            append(&mut builder, &sha256.blob_path(), blob)?;
        }
    }
    builder.into_inner()
}

fn append<W: Write>(builder: &mut tar::Builder<W>, path: &str, data: &[u8]) -> io::Result<()> {
    let mut header = tar::Header::new_ustar();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(data.len() as u64);
    header.set_mode(0o644);
    header.set_mtime(0);
    header.set_uid(0);
    header.set_gid(0);
    builder.append_data(&mut header, path, data)
}
