//! Model files to and from a backup drive (spec PLT-21, PLT-22).
//!
//! A restore reads the plaintext tar of a `.dxsmodels` archive: regular files `models/<sha256>`,
//! then `models-manifest.json` last. Wanted blobs stage into the store's `tmp/`. Nothing enters
//! `blobs/` before the whole archive was read to its end, its manifest lists exactly what was
//! read, its store id is this database's, and each blob hashes to its name. The commit re-reads
//! every row and revocation under the `blobs` lock: a restore adds no row, revives no revoked
//! model and replaces no good blob.

use std::io::{self, Read};
use std::sync::atomic::AtomicBool;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::{FleetModels, ModelsError};

/// The last member of a model archive.
pub const MODELS_MANIFEST: &str = "models-manifest.json";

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

/// One restore: the store hold, the one-restore slot and the staged files.
pub struct ModelFilesRestore {
    models: FleetModels,
}

impl FleetModels {
    /// Starts a restore of an archive of `archive_bytes`. Refuses while another restore holds
    /// the slot (`model_restore_in_progress`), while the store is unavailable or moving, and
    /// when the store's volume has less than `2 × archive_bytes + 1 GiB` free.
    pub async fn model_files_restore(
        &self,
        archive_bytes: u64,
    ) -> Result<ModelFilesRestore, ModelsError> {
        let _ = archive_bytes;
        todo!("G8-02")
    }
}

impl ModelFilesRestore {
    /// Reads the plaintext tar to its end and stages the blobs the store wants. Blocking.
    pub fn stage(&mut self, archive: &mut dyn Read, stop: &AtomicBool) -> Result<(), StageError> {
        let _ = (archive, stop, &self.models);
        todo!("G8-02")
    }

    /// Places the staged blobs, blob by blob, after re-reading each row and revocation.
    pub async fn commit(self) -> Result<ModelFilesRestored, ModelsError> {
        todo!("G8-02")
    }
}
