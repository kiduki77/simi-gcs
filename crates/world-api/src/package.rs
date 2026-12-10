//! The `.simiworld` archive: an uncompressed ustar whose first member is `manifest.json`, followed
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
    let mut members = Members::new(archive);
    let manifest_json = {
        let first = members.next()?.ok_or(PackageError::NoManifest)?;
        if first.path != MANIFEST_NAME.as_bytes() || first.dir || first.size > MAX_MANIFEST_BYTES {
            return Err(PackageError::NoManifest);
        }
        let mut data = Vec::new();
        members
            .read_to_end(&mut data)
            .map_err(|_| PackageError::NotArchive)?;
        if data.len() as u64 != first.size {
            return Err(PackageError::NotArchive);
        }
        data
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
    while let Some(member) = members.next()? {
        let path = String::from_utf8_lossy(&member.path).into_owned();
        if member.dir && matches!(path.as_str(), "blobs/" | "blobs/sha256/") {
            continue;
        }
        let sha256 = path
            .strip_prefix(BLOB_PREFIX)
            .and_then(|hex| hex.parse::<Sha256>().ok())
            .filter(|sha256| !member.dir && !seen.contains_key(sha256))
            .ok_or_else(|| PackageError::UnexpectedMember(path.clone()))?;
        let &(artifact_id, size) = expected
            .get(&sha256)
            .ok_or_else(|| PackageError::UnexpectedMember(path.clone()))?;
        let mismatch = |kind: fn(String) -> PackageError| kind(artifact_id.to_owned());
        if member.size != size {
            return Err(mismatch(|artifact_id| PackageError::SizeMismatch {
                artifact_id,
            }));
        }
        let mut hashing = Hashing {
            inner: &mut members,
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

const BLOCK: u64 = 512;

/// A member header the archive may hold: a regular file or a directory.
struct Member {
    path: Vec<u8>,
    dir: bool,
    size: u64,
}

/// The members of a ustar archive, read one 512-byte header at a time. Any member type other
/// than a regular file or a directory refuses the archive from its header alone. GNU long
/// names and links, pax headers and sparse files carry data a general tar reader buffers whole
/// before the next header, so they are never read. Reading `Members` reads the current member's
/// data.
struct Members<R> {
    inner: R,
    /// Data of the current member not yet read.
    data: u64,
    /// Zero bytes after the current member's data, up to the next header.
    padding: u64,
}

impl<R: Read> Members<R> {
    fn new(inner: R) -> Members<R> {
        Members {
            inner,
            data: 0,
            padding: 0,
        }
    }

    /// Skips what is left of the current member and reads the next header. `None` at the
    /// archive's end, an all-zero block.
    fn next(&mut self) -> Result<Option<Member>, PackageError> {
        for left in [
            std::mem::take(&mut self.data),
            std::mem::take(&mut self.padding),
        ] {
            let skipped = io::copy(&mut (&mut self.inner).take(left), &mut io::sink())
                .map_err(|_| PackageError::NotArchive)?;
            if skipped != left {
                return Err(PackageError::NotArchive);
            }
        }
        let mut block = [0u8; BLOCK as usize];
        self.inner
            .read_exact(&mut block)
            .map_err(|_| PackageError::NotArchive)?;
        if block.iter().all(|&byte| byte == 0) {
            return Ok(None);
        }
        let member = header(&block)?;
        self.data = member.size;
        self.padding = (BLOCK - member.size % BLOCK) % BLOCK;
        Ok(Some(member))
    }
}

impl<R: Read> Read for Members<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let most = buf
            .len()
            .min(usize::try_from(self.data).unwrap_or(usize::MAX));
        let read = self.inner.read(&mut buf[..most])?;
        self.data -= read as u64;
        Ok(read)
    }
}

fn header(block: &[u8; BLOCK as usize]) -> Result<Member, PackageError> {
    const CHECKSUM: std::ops::Range<usize> = 148..156;
    let sum: u64 = block
        .iter()
        .enumerate()
        .map(|(at, &byte)| u64::from(if CHECKSUM.contains(&at) { b' ' } else { byte }))
        .sum();
    if octal(&block[CHECKSUM]) != Some(sum) {
        return Err(PackageError::NotArchive);
    }
    // POSIX ustar keeps a path prefix at 345; GNU keeps other fields there.
    let posix = match &block[257..265] {
        b"ustar\x0000" => true,
        b"ustar  \x00" => false,
        _ => return Err(PackageError::NotArchive),
    };
    let mut path = until_nul(&block[..100]).to_vec();
    let prefix = until_nul(&block[345..500]);
    if posix && !prefix.is_empty() {
        path = [prefix, b"/", &path].concat();
    }
    let dir = match block[156] {
        b'0' | 0 => false,
        b'5' => true,
        _ => {
            return Err(PackageError::UnexpectedMember(
                String::from_utf8_lossy(&path).into_owned(),
            ));
        }
    };
    let size = number(&block[124..136]).ok_or(PackageError::NotArchive)?;
    Ok(Member { path, dir, size })
}

fn until_nul(field: &[u8]) -> &[u8] {
    field.split(|&byte| byte == 0).next().unwrap_or_default()
}

/// A numeric header field: octal, or base-256 when its high bit is set, as tar writes sizes of
/// 8 GiB and more.
fn number(field: &[u8]) -> Option<u64> {
    match field.split_first() {
        Some((&first, rest)) if first & 0x80 != 0 => rest
            .iter()
            .try_fold(u64::from(first & 0x7f), |value, &byte| {
                value.checked_mul(256)?.checked_add(u64::from(byte))
            }),
        _ => octal(field),
    }
}

fn octal(field: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(field).ok()?;
    let digits = text.trim_matches(|c: char| c == '\0' || c == ' ');
    if !digits.bytes().all(|byte| (b'0'..=b'7').contains(&byte)) {
        return None;
    }
    u64::from_str_radix(digits, 8).ok()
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
