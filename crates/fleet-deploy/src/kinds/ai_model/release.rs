//! The `.dxrelease` bundle and `model.onnx` blob a vehicle downloads,
//! derived once per model from its `.dxmodel` under
//! `<releases>/<model_sha256>/`.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use simi_wire::release::{FileDigest, ModelBundle};

/// The blob's name inside a `.dxmodel` and under `<releases>/<model_sha256>/`.
const MODEL_FILE: &str = "model.onnx";
/// The manifest field naming the workload the model runs as.
const WORKLOAD_FIELD: &str = "capability";
/// Any other entry larger than this cannot fit a release bundle (32 MiB in all).
const MAX_SIDE_ENTRY_BYTES: u64 = 32 * 1024 * 1024;
/// Where temporary files go, under `<releases>`. Emptied when the routes open.
pub(crate) const TMP_DIR: &str = "tmp";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivedRelease {
    /// The manifest's `capability`, the workload the agent installs into.
    pub workload: String,
    pub release_digest: String,
    pub release_sha256: String,
    pub release_size: u64,
    /// `<releases>/<model_sha256>/<release_digest>.dxrelease`.
    pub release_path: PathBuf,
    pub blob_sha256: String,
    pub blob_size: u64,
    /// `<releases>/<model_sha256>/model.onnx`.
    pub blob_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeriveError {
    /// The package is not a `.dxmodel` a release can be made from.
    Package {
        problem: String,
    },
    /// A file already at `path` holds other bytes. Nothing was replaced.
    Conflict {
        path: PathBuf,
    },
    Io(String),
}

impl From<io::Error> for DeriveError {
    fn from(error: io::Error) -> Self {
        DeriveError::Io(error.to_string())
    }
}

fn package_problem(problem: impl std::fmt::Display) -> DeriveError {
    DeriveError::Package {
        problem: problem.to_string(),
    }
}

/// A file under `tmp/`, removed unless it was linked into place.
struct Temp(PathBuf);

impl Temp {
    fn create(tmp: &Path) -> io::Result<(Temp, File)> {
        let mut name = [0u8; 16];
        getrandom::fill(&mut name).map_err(io::Error::other)?;
        let path = tmp.join(hex::encode(name));
        let file = File::options().write(true).create_new(true).open(&path)?;
        Ok((Temp(path), file))
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Copies `from` into a new temp file, answering its sha256 and size.
fn stage(tmp: &Path, from: &mut impl Read) -> io::Result<(Temp, String, u64)> {
    let (temp, mut file) = Temp::create(tmp)?;
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = from.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        file.write_all(&buffer[..read])?;
        size += read as u64;
    }
    file.sync_all()?;
    Ok((temp, hex::encode(hasher.finalize()), size))
}

fn sha256_of_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(hex::encode(hasher.finalize()));
        }
        hasher.update(&buffer[..read]);
    }
}

/// Puts `temp` at `target`, or keeps the file already there when it holds the same bytes. A
/// hard link never replaces an existing file, as a rename on Windows would, and it never
/// touches a file a download holds open.
fn place(temp: &Temp, target: &Path, sha256: &str) -> Result<(), DeriveError> {
    match fs::hard_link(&temp.0, target) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if sha256_of_file(target)? == sha256 {
                Ok(())
            } else {
                Err(DeriveError::Conflict {
                    path: target.to_owned(),
                })
            }
        }
        Err(error) => Err(error.into()),
    }
}

/// Derives the release of the `.dxmodel` at `package`, or reuses the one
/// already derived. Blocking; reads the whole package.
pub fn derive_release(
    releases: &Path,
    model_sha256: &str,
    package: &Path,
) -> Result<DerivedRelease, DeriveError> {
    let tmp = releases.join(TMP_DIR);
    fs::create_dir_all(&tmp)?;
    let mut archive = zip::ZipArchive::new(File::open(package)?).map_err(package_problem)?;
    let mut entries = BTreeMap::new();
    let mut blob = None;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(package_problem)?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().map_err(package_problem)?.into_owned();
        if name == MODEL_FILE {
            blob = Some(stage(&tmp, &mut entry)?);
            continue;
        }
        let mut data = Vec::new();
        (&mut entry)
            .take(MAX_SIDE_ENTRY_BYTES + 1)
            .read_to_end(&mut data)?;
        if data.len() as u64 > MAX_SIDE_ENTRY_BYTES {
            return Err(package_problem(format!("{name} is larger than 32 MiB")));
        }
        entries.insert(name, data);
    }
    let Some((blob, blob_sha256, blob_size)) = blob else {
        return Err(package_problem("the package holds no model.onnx"));
    };
    let bundle = ModelBundle::new(entries).map_err(package_problem)?;
    let blob_digest: FileDigest = blob_sha256
        .parse()
        .map_err(|_| DeriveError::Io("a sha256 this function computed did not parse".to_owned()))?;
    let document = bundle
        .release_document(blob_digest)
        .map_err(package_problem)?;
    let workload = document
        .manifest
        .get(WORKLOAD_FIELD)
        .and_then(serde_json::Value::as_str)
        .filter(|workload| !workload.is_empty())
        .ok_or_else(|| package_problem("manifest.json names no capability"))?
        .to_owned();
    let release_digest = document.digest().map_err(package_problem)?.to_string();
    let bytes = bundle.to_bytes().map_err(package_problem)?;
    let release_sha256 = hex::encode(Sha256::digest(&bytes));

    let home = releases.join(model_sha256);
    fs::create_dir_all(&home)?;
    let blob_path = home.join(MODEL_FILE);
    place(&blob, &blob_path, &blob_sha256)?;
    let (bundle_temp, _, release_size) = stage(&tmp, &mut bytes.as_slice())?;
    let release_path = home.join(format!("{release_digest}.dxrelease"));
    place(&bundle_temp, &release_path, &release_sha256)?;
    Ok(DerivedRelease {
        workload,
        release_digest,
        release_sha256,
        release_size,
        release_path,
        blob_sha256,
        blob_size,
        blob_path,
    })
}
