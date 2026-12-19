//! Model files to and from a backup drive (spec PLT-21, PLT-22).
//!
//! An export writes the plaintext tar of a `.dxsmodels` archive: every live model's blob as
//! `models/<sha256>`, then `models-manifest.json` last. A live model is a row with no
//! revocation, archived ones included.
//!
//! A restore reads that tar: regular files `models/<sha256>`, then `models-manifest.json` last.
//! Blobs stage into the store's `tmp/`. Nothing enters `blobs/` before the whole archive was read
//! to its end, its manifest lists exactly what was read, its store id is this database's, and
//! each blob hashes to its name. The commit re-reads every row and revocation under the `blobs`
//! lock: a restore adds no row, revives no revoked model and replaces no good blob.

use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use simi_store::StoreError;
use tokio::sync::OwnedRwLockReadGuard;
use utoipa::ToSchema;

use crate::download::{BlobRefusal, open_blob};
use crate::seams::Point;
use crate::settings::{CHECK_BOUND, Located, read_free_space};
use crate::{FleetModels, Model, ModelsError, Stored, now_ms, read_model, revoked_at};

/// The last member of a model archive.
pub const MODELS_MANIFEST: &str = "models-manifest.json";
const MODELS_FORMAT: &str = "simi-models";
const MODELS_VERSION: u32 = 1;
const MODELS_DIR: &str = "models/";
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
const MAX_MEMBERS: usize = 10_000;
const GIB: u64 = 1 << 30;
/// The export re-checks its caller this often within one blob.
const CHECK_EVERY_BYTES: u64 = GIB;
const COPY_BYTES: usize = 64 * 1024;
const TAR_BLOCK: u64 = 512;

/// What a restore did with each file of the archive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelFilesRestored {
    /// Placed for a live model whose blob was missing or damaged.
    pub restored: u32,
    /// The store already held a good blob.
    pub already_present: u32,
    /// No model row names it. Not placed: a restore adds no row.
    pub unknown_to_database: u32,
    /// The model is revoked. Not placed.
    pub revoked: u32,
    /// The file does not hash to its name. Not placed.
    pub corrupt: u32,
}

/// Why staging stopped. Every staged file is removed when the restore drops.
#[derive(Debug)]
pub enum StageError {
    /// A member other than a regular `models/<sha256>` file, a duplicate, a member after the
    /// manifest, no manifest, or a manifest whose files are not the members read:
    /// `bundle_invalid`.
    Invalid,
    /// The manifest's store id is not this database's: `model_archive_of_another_db`.
    OtherDatabase,
    /// The reader failed. Its error as it came, so the caller can tell a bad seal from a bad
    /// drive.
    Read(io::Error),
    /// The stop flag was set.
    Stopped,
    /// Writing into the store's `tmp/` failed.
    Storage,
}

/// One file as the manifest lists it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct ListedFile {
    path: String,
    bytes: u64,
    sha256: String,
}

#[derive(Serialize, Deserialize)]
struct ModelsManifest {
    format: String,
    version: u32,
    store_id: String,
    created_at_ms: i64,
    files: Vec<ListedFile>,
}

/// What a member's name says it is.
enum Member {
    Blob(String),
    Manifest,
}

impl Member {
    fn parse(path: &[u8]) -> Option<Member> {
        if path == MODELS_MANIFEST.as_bytes() {
            return Some(Member::Manifest);
        }
        let name = path.strip_prefix(MODELS_DIR.as_bytes())?;
        let lower_hex = |byte: &u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte);
        (name.len() == 64 && name.iter().all(lower_hex))
            .then(|| Member::Blob(String::from_utf8(name.to_vec()).expect("hex is ASCII")))
    }
}

/// Bytes a tar member of `bytes` takes after its header: its data padded to a block.
fn padded(bytes: u64) -> u64 {
    bytes.div_ceil(TAR_BLOCK) * TAR_BLOCK
}

fn tar_header(bytes: u64) -> tar::Header {
    let mut header = tar::Header::new_ustar();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(bytes);
    header.set_mode(0o600);
    header.set_mtime(u64::try_from(now_ms() / 1000).unwrap_or(0));
    header.set_uid(0);
    header.set_gid(0);
    header
}

/// The live models' files, ready to write as one tar while the store hold is kept.
pub struct ModelFilesExport {
    root: PathBuf,
    files: Vec<ListedFile>,
    manifest: Vec<u8>,
    _hold: OwnedRwLockReadGuard<()>,
}

/// Why writing a model archive stopped.
#[derive(Debug)]
pub enum ModelTarError<E> {
    /// A live model's blob is not in the store: `model_file_missing`.
    Missing,
    /// A live model's blob does not hash to its name or changed size: `model_file_corrupt`.
    Corrupt,
    /// A live model's blob could not be read: `model_file_unreadable`.
    Unreadable(io::Error),
    /// The caller's check refused to go on.
    Checked(E),
    /// The sink failed.
    Write(io::Error),
}

impl<E> ModelTarError<E> {
    /// The API code of a store-side failure. `None` for [`ModelTarError::Checked`] and
    /// [`ModelTarError::Write`], which the caller names.
    pub fn store_code(&self) -> Option<&'static str> {
        match self {
            ModelTarError::Missing => Some("model_file_missing"),
            ModelTarError::Corrupt => Some("model_file_corrupt"),
            ModelTarError::Unreadable(_) => Some("model_file_unreadable"),
            ModelTarError::Checked(_) | ModelTarError::Write(_) => None,
        }
    }
}

/// Reads exactly one blob, hashes it, and asks `check` every [`CHECK_EVERY_BYTES`].
struct BlobReader<'a, R, F, E> {
    source: io::Take<R>,
    sha: Sha256,
    read: u64,
    next_check: u64,
    check: &'a mut F,
    checked: Option<E>,
    failed: Option<io::Error>,
}

impl<R: Read, F: FnMut() -> Result<(), E>, E> Read for BlobReader<'_, R, F, E> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.read >= self.next_check {
            self.next_check += CHECK_EVERY_BYTES;
            if let Err(error) = (self.check)() {
                self.checked = Some(error);
                return Err(io::Error::other("the export must stop"));
            }
        }
        match self.source.read(buf) {
            Ok(read) => {
                self.sha.update(&buf[..read]);
                self.read += read as u64;
                Ok(read)
            }
            Err(error) => {
                let kind = error.kind();
                self.failed = Some(error);
                Err(io::Error::new(kind, "the blob could not be read"))
            }
        }
    }
}

impl ModelFilesExport {
    /// How many model files the archive holds.
    pub fn count(&self) -> u32 {
        u32::try_from(self.files.len()).unwrap_or(u32::MAX)
    }

    /// The exact length of the tar [`ModelFilesExport::write_tar`] writes.
    pub fn tar_len(&self) -> u64 {
        let members: u64 = self
            .files
            .iter()
            .map(|file| TAR_BLOCK + padded(file.bytes))
            .sum();
        members + TAR_BLOCK + padded(self.manifest.len() as u64) + 2 * TAR_BLOCK
    }

    /// Writes the tar to `sink`: each blob checked against its name while it goes out, then the
    /// manifest. `check` runs before each blob and every 1 GiB within one. Blocking.
    pub fn write_tar<W: Write, E>(
        &self,
        sink: W,
        mut check: impl FnMut() -> Result<(), E>,
    ) -> Result<W, ModelTarError<E>> {
        let mut builder = tar::Builder::new(sink);
        for file in &self.files {
            check().map_err(ModelTarError::Checked)?;
            let blob = self
                .root
                .join(crate::settings::BLOBS_DIR)
                .join(&file.sha256);
            let source = match open_blob(&blob, file.bytes) {
                Ok((source, _)) => source,
                Err(BlobRefusal::SizeMismatch(_)) => return Err(ModelTarError::Corrupt),
                Err(BlobRefusal::Io(error)) => return Err(ModelTarError::Unreadable(error)),
                Err(_) => return Err(ModelTarError::Missing),
            };
            let mut reader = BlobReader {
                source: source.take(file.bytes),
                sha: Sha256::new(),
                read: 0,
                next_check: CHECK_EVERY_BYTES,
                check: &mut check,
                checked: None,
                failed: None,
            };
            let appended =
                builder.append_data(&mut tar_header(file.bytes), &file.path, &mut reader);
            if let Some(error) = reader.checked {
                return Err(ModelTarError::Checked(error));
            }
            if let Some(error) = reader.failed {
                return Err(ModelTarError::Unreadable(error));
            }
            appended.map_err(ModelTarError::Write)?;
            if reader.read != file.bytes || hex::encode(reader.sha.finalize()) != file.sha256 {
                return Err(ModelTarError::Corrupt);
            }
        }
        check().map_err(ModelTarError::Checked)?;
        builder
            .append_data(
                &mut tar_header(self.manifest.len() as u64),
                MODELS_MANIFEST,
                self.manifest.as_slice(),
            )
            .map_err(ModelTarError::Write)?;
        builder.into_inner().map_err(ModelTarError::Write)
    }
}

/// Frees the one restore slot when the restore ends.
struct Slot(Arc<AtomicBool>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// A blob read whole into `tmp/` that hashes to its name.
#[derive(Debug)]
struct Staged {
    sha256: String,
    temp: PathBuf,
    bytes: u64,
}

/// One restore: the store hold, the one-restore slot and the staged files.
pub struct ModelFilesRestore {
    models: FleetModels,
    located: Located,
    /// Files in `tmp/` this restore owns. Removed on drop.
    temps: Vec<PathBuf>,
    staged: Vec<Staged>,
    corrupt: u32,
    _hold: OwnedRwLockReadGuard<()>,
    _slot: Slot,
}

impl Drop for ModelFilesRestore {
    fn drop(&mut self) {
        for temp in &self.temps {
            remove_temp(temp);
        }
    }
}

fn remove_temp(temp: &std::path::Path) {
    match std::fs::remove_file(temp) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(%error, "a staged model file stays until the next start"),
    }
}

/// The archive reader, keeping its own error so a parse error is told apart from a bad source.
struct Tracked<'a> {
    source: &'a mut dyn Read,
    failed: Option<io::Error>,
}

impl Read for Tracked<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.source.read(buf) {
            Ok(read) => Ok(read),
            Err(error) => {
                let kind = error.kind();
                self.failed = Some(error);
                Err(io::Error::new(kind, "the model archive could not be read"))
            }
        }
    }
}

impl FleetModels {
    /// The live models' files, with a hold on the store. Refused while the store is unavailable
    /// or moving.
    pub async fn model_files_export(&self) -> Result<ModelFilesExport, ModelsError> {
        let hold = self.store_user().await?;
        let located = self.usable_store().await?;
        let files = self
            .inner
            .store
            .read(|conn| {
                let mut statement = conn.prepare(
                    "SELECT m.sha256, m.size FROM models m
                     WHERE NOT EXISTS (SELECT 1 FROM model_revocations r WHERE r.sha256 = m.sha256)
                     ORDER BY m.sha256",
                )?;
                let files = statement
                    .query_map([], |row| {
                        let sha256: String = row.get(0)?;
                        Ok(ListedFile {
                            path: format!("{MODELS_DIR}{sha256}"),
                            bytes: row.get::<_, i64>(1)?.cast_unsigned(),
                            sha256,
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(files)
            })
            .await?;
        let manifest = serde_json::to_vec_pretty(&ModelsManifest {
            format: MODELS_FORMAT.to_owned(),
            version: MODELS_VERSION,
            store_id: self.inner.store_id.clone(),
            created_at_ms: now_ms(),
            files: files.clone(),
        })
        .expect("a manifest serializes");
        Ok(ModelFilesExport {
            root: located.root,
            files,
            manifest,
            _hold: hold,
        })
    }

    /// Starts a restore of an archive of `archive_bytes`. Refuses while another restore holds
    /// the slot (`model_restore_in_progress`), while the store is unavailable or moving, and
    /// when the store's volume has less than `2 × archive_bytes + 1 GiB` free.
    pub async fn model_files_restore(
        &self,
        archive_bytes: u64,
    ) -> Result<ModelFilesRestore, ModelsError> {
        if self
            .inner
            .restoring
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(ModelsError::ModelRestoreInProgress);
        }
        let slot = Slot(Arc::clone(&self.inner.restoring));
        let hold = self.store_user().await?;
        let located = self.usable_store().await?;
        let (root, seams) = (located.root.clone(), self.inner.seams.clone());
        let free = self
            .inner
            .space_slot
            .run(CHECK_BOUND, move || {
                read_free_space(&root, &seams).map_err(|error| error.to_string())
            })
            .await;
        let free_bytes = match free {
            Some(Ok(free)) => free,
            Some(Err(error)) => {
                tracing::error!(error, "free space of the model store could not be read");
                return Err(ModelsError::Storage);
            }
            None => return Err(ModelsError::Storage),
        };
        let needed_bytes = archive_bytes.saturating_mul(2).saturating_add(GIB);
        if free_bytes < needed_bytes {
            return Err(ModelsError::InsufficientStorage {
                needed_bytes,
                free_bytes,
            });
        }
        let tmp = located.root.join(crate::settings::TMP_DIR);
        tokio::fs::create_dir_all(&tmp).await.map_err(|error| {
            tracing::error!(%error, "the model store's tmp/ could not be created");
            ModelsError::Storage
        })?;
        Ok(ModelFilesRestore {
            models: self.clone(),
            located,
            temps: Vec::new(),
            staged: Vec::new(),
            corrupt: 0,
            _hold: hold,
            _slot: slot,
        })
    }
}

impl ModelFilesRestore {
    /// Reads the plaintext tar to its end and stages the blobs the store wants. Blocking.
    pub fn stage(&mut self, archive: &mut dyn Read, stop: &AtomicBool) -> Result<(), StageError> {
        let mut source = Tracked {
            source: archive,
            failed: None,
        };
        let staged = self.read_archive(&mut source, stop);
        let staged = match staged {
            Err(StageError::Invalid) => match source.failed.take() {
                Some(error) => Err(StageError::Read(error)),
                None => Err(StageError::Invalid),
            },
            other => other,
        };
        if staged.is_err() {
            for temp in self.temps.drain(..) {
                remove_temp(&temp);
            }
            self.staged.clear();
        }
        staged
    }

    fn read_archive(
        &mut self,
        source: &mut Tracked<'_>,
        stop: &AtomicBool,
    ) -> Result<(), StageError> {
        let mut archive = tar::Archive::new(&mut *source);
        let mut read: Vec<ListedFile> = Vec::new();
        let mut names = BTreeSet::new();
        let mut manifest = None;
        for entry in archive.entries().map_err(|_| StageError::Invalid)? {
            let mut entry = entry.map_err(|_| StageError::Invalid)?;
            if stop.load(Ordering::SeqCst) {
                return Err(StageError::Stopped);
            }
            let regular = entry.header().entry_type() == tar::EntryType::Regular;
            let member = Member::parse(&entry.path_bytes());
            if manifest.is_some() || !regular || read.len() >= MAX_MEMBERS {
                return Err(StageError::Invalid);
            }
            match member {
                None => return Err(StageError::Invalid),
                Some(Member::Manifest) => {
                    if entry.size() > MAX_MANIFEST_BYTES {
                        return Err(StageError::Invalid);
                    }
                    let mut bytes = Vec::new();
                    entry
                        .read_to_end(&mut bytes)
                        .map_err(|_| StageError::Invalid)?;
                    manifest = Some(bytes);
                }
                Some(Member::Blob(sha256)) => {
                    if !names.insert(sha256.clone()) {
                        return Err(StageError::Invalid);
                    }
                    let (bytes, actual) = self.stage_blob(sha256.clone(), &mut entry, stop)?;
                    read.push(ListedFile {
                        path: format!("{MODELS_DIR}{sha256}"),
                        bytes,
                        sha256: actual,
                    });
                }
            }
        }
        let source = archive.into_inner();
        let mut rest = [0u8; COPY_BYTES];
        loop {
            let got = source.read(&mut rest).map_err(|_| StageError::Invalid)?;
            if got == 0 {
                break;
            }
            if rest[..got].iter().any(|byte| *byte != 0) {
                return Err(StageError::Invalid);
            }
        }
        let manifest: ModelsManifest = manifest
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or(StageError::Invalid)?;
        let mut listed = manifest.files;
        listed.sort();
        read.sort();
        if manifest.format != MODELS_FORMAT || manifest.version != MODELS_VERSION || listed != read
        {
            return Err(StageError::Invalid);
        }
        if manifest.store_id != self.models.inner.store_id {
            return Err(StageError::OtherDatabase);
        }
        Ok(())
    }

    /// Copies one member into `tmp/`, hashing it. Keeps it staged when it hashes to its name
    /// `sha256`, else counts it corrupt and removes it. Answers its length and digest.
    fn stage_blob(
        &mut self,
        sha256: String,
        entry: &mut impl Read,
        stop: &AtomicBool,
    ) -> Result<(u64, String), StageError> {
        let temp = self.models.temp_path_in(&self.located.root, &temp_id());
        self.temps.push(temp.clone());
        let mut file = std::fs::File::create_new(&temp).map_err(|error| {
            tracing::error!(%error, "a staged model file could not be created");
            StageError::Storage
        })?;
        let mut sha = Sha256::new();
        let mut bytes = 0u64;
        let mut buffer = vec![0u8; COPY_BYTES];
        loop {
            if stop.load(Ordering::SeqCst) {
                return Err(StageError::Stopped);
            }
            let got = match entry.read(&mut buffer) {
                Ok(0) => break,
                Ok(got) => got,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(StageError::Invalid),
            };
            sha.update(&buffer[..got]);
            bytes += got as u64;
            file.write_all(&buffer[..got]).map_err(|error| {
                tracing::error!(%error, "a staged model file could not be written");
                StageError::Storage
            })?;
        }
        let actual = hex::encode(sha.finalize());
        if actual == sha256 {
            file.sync_all().map_err(|error| {
                tracing::error!(%error, "a staged model file could not be synced");
                StageError::Storage
            })?;
            self.staged.push(Staged {
                sha256,
                temp,
                bytes,
            });
        } else {
            drop(file);
            remove_temp(&temp);
            self.temps.retain(|kept| *kept != temp);
            self.corrupt += 1;
        }
        Ok((bytes, actual))
    }

    /// Places the staged blobs, blob by blob, after re-reading each row and revocation.
    pub async fn commit(mut self) -> Result<ModelFilesRestored, ModelsError> {
        self.models.point(Point::RestoreBeforeCommit).await;
        let models = self.models.clone();
        let _blobs = models.inner.blobs.lock().await;
        let mut counts = ModelFilesRestored {
            corrupt: self.corrupt,
            ..ModelFilesRestored::default()
        };
        while let Some(staged) = self.staged.pop() {
            let sha = staged.sha256.clone();
            let (row, revoked) = models
                .inner
                .store
                .read(move |conn| {
                    Ok::<_, StoreError>((read_model(conn, &sha)?, revoked_at(conn, &sha)?))
                })
                .await?;
            let model: Model = match (row, revoked) {
                (_, Some(_)) => {
                    counts.revoked += 1;
                    remove_temp(&staged.temp);
                    continue;
                }
                (None, None) => {
                    counts.unknown_to_database += 1;
                    remove_temp(&staged.temp);
                    continue;
                }
                (Some((model, _)), None) => model,
            };
            let stored = Stored {
                temp: staged.temp,
                sha256: staged.sha256,
                size: staged.bytes,
                format: model.format,
                filename: model.filename.clone(),
            };
            if models
                .restore_if_bad(&stored, &model, &self.located)
                .await?
            {
                counts.restored += 1;
                models
                    .point(Point::RestorePlaced {
                        sha256: stored.sha256,
                    })
                    .await;
            } else {
                counts.already_present += 1;
            }
        }
        Ok(counts)
    }
}

fn temp_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the OS has randomness");
    format!("restore-{}", hex::encode(bytes))
}
