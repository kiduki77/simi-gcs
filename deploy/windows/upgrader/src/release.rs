//! A release folder (`simi-gcs-<version>-x64/`: the MSI, its cabs and `release_manifest.json`)
//! and the install tree its manifest describes.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use sha2::{Digest, Sha256};

pub const MANIFEST: &str = "release_manifest.json";

#[derive(Debug, Clone, Deserialize)]
pub struct Entry {
    pub sha256: String,
    pub size: u64,
}

/// `release_manifest.json` in the G8-04 format, with the bytes it was read from.
#[derive(Debug, Clone)]
pub struct Manifest {
    pub bytes: Vec<u8>,
    pub version: String,
    /// Every installed file but the manifest, by `/`-separated path.
    pub files: BTreeMap<String, Entry>,
}

#[derive(Deserialize)]
struct Shape {
    version: String,
    files: BTreeMap<String, Entry>,
}

impl Manifest {
    pub fn read(path: &Path) -> Result<Manifest, String> {
        let bytes = fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
        let shape: Shape = serde_json::from_slice(&bytes)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        if version_number(&shape.version).is_none() {
            return Err(format!("{}: version {:?}", path.display(), shape.version));
        }
        if let Some(bad) = shape.files.keys().find(|path| relative(path).is_none()) {
            return Err(format!("{}: file path {bad:?}", path.display()));
        }
        Ok(Manifest {
            bytes,
            version: shape.version,
            files: shape.files,
        })
    }

    pub fn total_bytes(&self) -> u64 {
        self.files.values().map(|entry| entry.size).sum()
    }
}

/// `X.Y.Z` as numbers, so that `1.10.0` is newer than `1.9.0`.
fn version_number(version: &str) -> Option<Vec<u64>> {
    version
        .split('.')
        .map(|part| {
            (!part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| part.parse().ok())
                .flatten()
        })
        .collect()
}

pub fn newer(offered: &str, installed: &str) -> bool {
    matches!(
        (version_number(offered), version_number(installed)),
        (Some(offered), Some(installed)) if offered > installed
    )
}

/// A manifest path as a relative path, or `None` when it could leave the tree.
fn relative(path: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for segment in path.split('/') {
        let plain = !segment.is_empty()
            && segment != "."
            && segment != ".."
            && !segment.contains(['\\', ':', '\0']);
        if !plain {
            return None;
        }
        out.push(segment);
    }
    Some(out)
}

pub fn sha256_file(path: &Path) -> io::Result<(String, u64)> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 1 << 20];
    let mut size = 0;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size += read as u64;
    }
    Ok((hex::encode(hasher.finalize()), size))
}

fn matches(path: &Path, entry: &Entry) -> bool {
    sha256_file(path).is_ok_and(|(sha256, size)| size == entry.size && sha256 == entry.sha256)
}

/// The paths under `tree` that differ from `manifest`, its own copy included, in path order.
/// With `exact`, a file the manifest does not list is off too.
pub fn off_paths(tree: &Path, manifest: &Manifest, exact: bool) -> Vec<String> {
    let mut off = Vec::new();
    if fs::read(tree.join(MANIFEST)).ok().as_deref() != Some(&manifest.bytes[..]) {
        off.push(MANIFEST.to_owned());
    }
    for (path, entry) in &manifest.files {
        let on_disk = relative(path).map(|relative| tree.join(relative));
        if !on_disk.is_some_and(|on_disk| matches(&on_disk, entry)) {
            off.push(path.clone());
        }
    }
    if exact {
        match walk(tree) {
            Ok(files) => off.extend(
                files
                    .into_iter()
                    .filter(|path| path != MANIFEST && !manifest.files.contains_key(path)),
            ),
            Err(_) => off.push(String::new()),
        }
    }
    off.sort();
    off
}

/// Whether `path` under `tree` holds the bytes `manifest` names for it.
pub fn holds(tree: &Path, manifest: &Manifest, path: &str) -> bool {
    match (manifest.files.get(path), relative(path)) {
        (Some(entry), Some(relative)) => matches(&tree.join(relative), entry),
        _ => false,
    }
}

/// Every file under `dir`, as `/`-separated paths relative to it.
fn walk(dir: &Path) -> io::Result<Vec<String>> {
    let mut files = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), String::new())];
    while let Some((at, prefix)) = stack.pop() {
        for entry in fs::read_dir(&at)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = format!("{prefix}{name}");
            if entry.file_type()?.is_dir() {
                stack.push((entry.path(), format!("{path}/")));
            } else {
                files.push(path);
            }
        }
    }
    Ok(files)
}

/// Copies `from` into the new directory `to`, recursively.
pub fn copy_dir(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
            sync_file(&target)?;
        }
    }
    Ok(())
}

/// Flushes a written file to disk. Windows flushes only through a handle that may write.
pub fn sync_file(path: &Path) -> io::Result<()> {
    OpenOptions::new().write(true).open(path)?.sync_all()
}

pub fn dir_bytes(dir: &Path) -> io::Result<u64> {
    let mut total = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        total += if entry.file_type()?.is_dir() {
            dir_bytes(&entry.path())?
        } else {
            entry.metadata()?.len()
        };
    }
    Ok(total)
}

/// The one `.msi` in a release folder.
pub fn find_msi(dir: &Path) -> io::Result<PathBuf> {
    let msis: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("msi"))
        })
        .collect();
    match <[PathBuf; 1]>::try_from(msis) {
        Ok([msi]) => Ok(msi),
        Err(msis) => Err(io::Error::other(format!(
            "{} holds {} MSIs, not one",
            dir.display(),
            msis.len()
        ))),
    }
}
