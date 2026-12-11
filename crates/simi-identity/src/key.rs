//! The GCS's one Ed25519 identity. Every paired drone stores its public key, so a regenerated key
//! unpairs the whole fleet: the file is created once and afterwards only read.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

use ed25519_dalek::{Signature, Signer as _, SigningKey};
use simi_wire::signing::{
    KEY_BYTES, RequestToSign, SignedRequest, UnsignableField, b64url_decode, b64url_encode,
    gcs_id_for,
};
use zeroize::Zeroizing;

/// 43 base64url characters and a newline.
const KEY_FILE_BYTES: usize = 44;
/// A temporary key file older than this belongs to a writer that died before linking it.
const STALE_TEMPORARY: Duration = Duration::from_secs(10 * 60);

/// The GCS signing key with the id and base64url public key derived from it. `Debug` prints only the
/// public half.
pub struct GcsIdentity {
    key: SigningKey,
    gcs_id: String,
    public_key: String,
}

/// Whether [`GcsIdentity::load_or_create`] wrote the key file or found one already there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyOrigin {
    Created,
    Loaded,
}

impl GcsIdentity {
    /// Reads the key file at `path`, creating it first when there is none.
    ///
    /// The file holds the 32-byte Ed25519 seed in base64url and a newline. A new key is written to a
    /// private temporary file in the same directory and hard-linked into place. Linking fails when
    /// `path` exists, exactly as `O_CREAT | O_EXCL` does, so of any number of concurrent callers, in
    /// one process or many, one key wins and every caller reads that key. Unlike creating `path`
    /// directly, no caller ever reads a half-written file.
    ///
    /// A file that exists but does not hold a key is an error, never a reason to make a new key.
    ///
    /// On Unix the file is created with mode 0600. On Windows it gets a protected DACL granting the
    /// account running the GCS, SYSTEM, and Administrators, set before the seed is written. A key
    /// whose DACL lets Everyone, Authenticated Users, or Users read it is refused on Windows.
    ///
    /// Temporary files that a writer which died before linking left behind are deleted once they are
    /// ten minutes old.
    pub fn load_or_create(path: &Path) -> Result<(Self, KeyOrigin), IdentityError> {
        remove_stale_temporaries(path);
        match Self::load(path) {
            Ok(identity) => return Ok((identity, KeyOrigin::Loaded)),
            Err(IdentityError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut seed = Zeroizing::new([0u8; KEY_BYTES]);
        getrandom::fill(seed.as_mut()).map_err(|error| IdentityError::Io {
            path: path.to_owned(),
            source: io::Error::other(error),
        })?;
        if create_once(path, &seed).map_err(|source| IdentityError::Io {
            path: path.to_owned(),
            source,
        })? {
            Ok((Self::from_seed(&seed), KeyOrigin::Created))
        } else {
            Ok((Self::load(path)?, KeyOrigin::Loaded))
        }
    }

    fn load(path: &Path) -> Result<Self, IdentityError> {
        let text = Zeroizing::new(fs::read(path).map_err(|source| IdentityError::Io {
            path: path.to_owned(),
            source,
        })?);
        let malformed = || IdentityError::Malformed {
            path: path.to_owned(),
        };
        #[cfg(windows)]
        if let Some(group) =
            crate::acl::readable_by_everyone(path).map_err(|source| IdentityError::Io {
                path: path.to_owned(),
                source,
            })?
        {
            return Err(IdentityError::Exposed {
                path: path.to_owned(),
                group,
            });
        }
        let encoded = std::str::from_utf8(&text).map_err(|_| malformed())?;
        let seed = Zeroizing::new(
            b64url_decode::<KEY_BYTES>(encoded.trim_end()).map_err(|_| malformed())?,
        );
        Ok(Self::from_seed(&seed))
    }

    fn from_seed(seed: &[u8; KEY_BYTES]) -> Self {
        let key = SigningKey::from_bytes(seed);
        let public = key.verifying_key().to_bytes();
        Self {
            gcs_id: gcs_id_for(&public),
            public_key: b64url_encode(&public),
            key,
        }
    }

    /// `gcs-` and 16 Crockford base32 digits derived from the public key.
    pub fn gcs_id(&self) -> &str {
        &self.gcs_id
    }

    /// The public key in padding-free base64url, as drones store it.
    pub fn public_key(&self) -> &str {
        &self.public_key
    }

    /// Signs one request to a paired drone.
    pub fn sign_request(
        &self,
        request: &RequestToSign<'_>,
    ) -> Result<SignedRequest, UnsignableField> {
        request.sign(&self.key)
    }

    /// Signs a record file's payload under `domain`: Ed25519 over the domain's prefix and then
    /// `payload`, so a signature made for one record kind never verifies as another.
    pub fn sign_record(&self, domain: RecordDomain, payload: &[u8]) -> [u8; 64] {
        let _ = (domain, payload);
        todo!("G6-11: Ed25519 over domain.prefix() ‖ payload")
    }

    pub(crate) fn sign(&self, message: &[u8]) -> Signature {
        self.key.sign(message)
    }

    pub(crate) fn signing_key(&self) -> &SigningKey {
        &self.key
    }
}

/// The record kinds the GCS key signs. Each is one domain prefix, closed so no caller can sign
/// under a prefix it makes up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordDomain {
    /// `simi-sortie-archive` v1: the signature covers `manifest.json`.
    SortieArchiveV1,
}

impl RecordDomain {
    pub fn prefix(self) -> &'static [u8] {
        match self {
            RecordDomain::SortieArchiveV1 => b"simi-sortie-archive-v1\0",
        }
    }
}

impl fmt::Debug for GcsIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GcsIdentity")
            .field("gcs_id", &self.gcs_id)
            .field("public_key", &self.public_key)
            .finish_non_exhaustive()
    }
}

/// Writes `seed` to `path` unless a file is already there. `Ok(false)` means another caller's key won.
fn create_once(path: &Path, seed: &[u8; KEY_BYTES]) -> io::Result<bool> {
    let directory = directory_of(path);
    fs::create_dir_all(directory)?;
    let temporary = temporary_path(path)?;
    let written = write_private(&temporary, seed).and_then(|()| fs::hard_link(&temporary, path));
    let removed = fs::remove_file(&temporary);
    match written {
        Ok(()) => {
            if let Err(error) = removed {
                tracing::warn!(
                    temporary = %temporary.display(),
                    %error,
                    "the GCS identity key is in place but its temporary copy was not removed"
                );
            }
            sync_directory(directory)?;
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

fn directory_of(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// `.<name>.<16 lowercase hex digits>.tmp` beside `path`.
fn temporary_path(path: &Path) -> io::Result<PathBuf> {
    let mut tag = [0u8; 8];
    getrandom::fill(&mut tag).map_err(io::Error::other)?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
    let mut temporary = std::ffi::OsString::from(".");
    temporary.push(name);
    temporary.push(format!(".{:016x}.tmp", u64::from_le_bytes(tag)));
    Ok(path.with_file_name(temporary))
}

fn is_temporary_of(candidate: &str, name: &str) -> bool {
    candidate
        .strip_prefix('.')
        .and_then(|rest| rest.strip_prefix(name))
        .and_then(|rest| rest.strip_prefix('.'))
        .and_then(|rest| rest.strip_suffix(".tmp"))
        .is_some_and(|tag| {
            tag.len() == 16 && tag.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
}

/// Best effort: a temporary that cannot be listed or deleted only wastes a few bytes.
fn remove_stale_temporaries(path: &Path) {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let Ok(entries) = fs::read_dir(directory_of(path)) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let named = entry
            .file_name()
            .to_str()
            .is_some_and(|candidate| is_temporary_of(candidate, name));
        let old = || {
            entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|modified| {
                    now.duration_since(modified)
                        .is_ok_and(|age| age > STALE_TEMPORARY)
                })
        };
        if named
            && old()
            && let Err(error) = fs::remove_file(entry.path())
        {
            tracing::warn!(
                temporary = %entry.path().display(),
                %error,
                "could not remove a stale temporary GCS identity key"
            );
        }
    }
}

fn write_private(path: &Path, seed: &[u8; KEY_BYTES]) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    #[cfg(windows)]
    crate::acl::restrict_to_owner(path)?;
    let mut line = Zeroizing::new([0u8; KEY_FILE_BYTES]);
    URL_SAFE_NO_PAD
        .encode_slice(seed, &mut line[..KEY_FILE_BYTES - 1])
        .map_err(io::Error::other)?;
    line[KEY_FILE_BYTES - 1] = b'\n';
    file.write_all(line.as_ref())?;
    file.sync_all()
}

#[cfg(unix)]
fn sync_directory(directory: &Path) -> io::Result<()> {
    fs::File::open(directory)?.sync_all()
}

#[cfg(not(unix))]
fn sync_directory(_directory: &Path) -> io::Result<()> {
    Ok(())
}

#[derive(Debug)]
pub enum IdentityError {
    Io {
        path: PathBuf,
        source: io::Error,
    },
    /// The file exists but is not one base64url Ed25519 seed. It is left alone: replacing it would
    /// unpair every drone.
    Malformed {
        path: PathBuf,
    },
    /// The file's Windows DACL lets every local account in `group` read it.
    Exposed {
        path: PathBuf,
        group: &'static str,
    },
}

impl fmt::Display for IdentityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(f, "GCS identity key {}: {source}", path.display())
            }
            Self::Malformed { path } => write!(
                f,
                "GCS identity key {} does not hold a key; it was left unchanged",
                path.display()
            ),
            Self::Exposed { path, group } => write!(
                f,
                "GCS identity key {} is readable by {group}; allow only the GCS account, SYSTEM, \
                 and Administrators",
                path.display()
            ),
        }
    }
}

impl std::error::Error for IdentityError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Malformed { .. } | Self::Exposed { .. } => None,
        }
    }
}
