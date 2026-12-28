//! Restore from a backup (spec PLT-23, appendix B `RestoreRestart`).
//!
//! `POST /restore` takes a kept backup by id or an uploaded `.dxsbak` with its password. Every
//! check on the backup runs on a private copy under `var/restore/staged-<id>/` while the GCS
//! serves. Only then, and only while no vehicle may be armed, is `var/restore/pending.json`
//! written and the process restarted. At the next start [`apply_pending`] swaps the files in
//! before anything opens them, carries forward the replay floors and model revocations the
//! backup cannot know, keeps the replaced set in `var/restore/previous-<id>/`, and returns to it
//! when the restored set does not open.

use std::collections::BTreeSet;
use std::fs::File;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode, header};
use ops_api::{ArmedGuard, Blocker, GuardDecision, GuardScope, GuardSite};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, Authenticator, BoxFuture, DomainError, EventKind,
    LOCAL_ACTOR, Params, Role, RouteSpec, Routes,
};
use simi_store::rusqlite::types::Value as SqlValue;
use simi_store::rusqlite::{self, OptionalExtension};
use simi_store::{Durability, MigrationSet, Store, StoreError};
use subtle::ConstantTimeEq as _;
use tokio::sync::{mpsc, oneshot, watch};
use utoipa::ToSchema;
use zeroize::Zeroizing;

use super::backup::Backups;
use super::backup::export::kept_file_name;
use super::backup::sealed::{self, OpeningReader, SealError};
use super::first_run::{RestartRequest, blockers_param};
use super::listener::LinksHeard;
use super::retention::{DiskSpace, DiskSpacePort, WallClock};

mod journal;
mod stage;
mod start;

#[cfg(test)]
mod tests;

#[cfg(test)]
pub use start::apply;
pub use start::apply_pending;

/// The largest upload, as the old GCS allowed.
pub const MAX_UPLOAD_BYTES: u64 = 32 << 30;
/// Space that must stay free on `var`'s volume while a restore stages.
pub const FREE_MARGIN_BYTES: u64 = 1 << 30;
/// Staging re-reads the free space after this many bytes written.
pub const SPACE_CHECK_EVERY_BYTES: u64 = 64 << 20;

/// The most one text part of the form may hold.
const MAX_TEXT_BYTES: u64 = 64 * 1024;
/// The form's framing and its text parts around the file, beside the upload cap.
const FORM_OVERHEAD_BYTES: u64 = 2 * MAX_TEXT_BYTES + 64 * 1024;
/// A restore password is any the export accepted, so the floor is one character.
const PASSWORD_MIN_CHARS: usize = 1;
/// The install token file must hold at least this many characters, as accounts requires.
const MIN_INSTALL_TOKEN_CHARS: usize = 32;
const SETUP_TOKEN_HEADER: &str = "x-setup-token";
/// Upload pieces queued between the request body and the staging thread.
const UPLOAD_QUEUE: usize = 8;

const REQUEST: EventKind = EventKind::setting("platform.restore.request");

/// The size and space bounds a restore enforces while it stages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoreLimits {
    /// An upload longer than this is refused, declared or not.
    pub max_upload_bytes: u64,
    /// Staging stops once less than this would stay free.
    pub free_margin_bytes: u64,
    pub space_check_every_bytes: u64,
}

impl RestoreLimits {
    pub const PRODUCT: RestoreLimits = RestoreLimits {
        max_upload_bytes: MAX_UPLOAD_BYTES,
        free_margin_bytes: FREE_MARGIN_BYTES,
        space_check_every_bytes: SPACE_CHECK_EVERY_BYTES,
    };
}

/// Where a staging restore waits on the test hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreStep {
    /// Every check on the staged copy passed. The second guard check and `pending.json` come
    /// next.
    AfterStage,
}

/// Awaited at each [`RestoreStep`]. `None` in the product.
pub type RestoreHook = Arc<dyn Fn(RestoreStep) -> BoxFuture<'static, ()> + Send + Sync>;

/// Whether an admin account exists.
pub type AdminExists = Arc<dyn Fn() -> BoxFuture<'static, Result<bool, StoreError>> + Send + Sync>;

pub struct RestoreParts {
    /// The live `gcs.db`: kept backups, the request audit row.
    pub store: Store,
    /// Kept backups by id.
    pub backups: Backups,
    /// Holds the live files; staging goes to `var/restore/`.
    pub var: PathBuf,
    /// Every migration set of this binary. A staged database is checked and migrated with these.
    pub migrations: &'static [MigrationSet],
    /// Checked for `RestoreRestart` over every vehicle the GCS knows.
    pub guard: ArmedGuard,
    /// The links must have run long enough that the fleet holds every vehicle that flies.
    pub links: LinksHeard,
    pub restart: RestartRequest,
    /// Who the request's session is. The route is public because a fresh PC has no admin.
    pub authenticator: Arc<dyn Authenticator>,
    pub admin_exists: AdminExists,
    /// Free and total space of the volume that holds `var`.
    pub disk_space: DiskSpacePort,
    pub limits: RestoreLimits,
    pub wall_ms: WallClock,
    pub step: Option<RestoreHook>,
}

impl RestoreParts {
    /// What `main` wires: the accounts for sessions and the admin rule, `var`'s volume, the
    /// system clock, and no hook.
    #[allow(clippy::too_many_arguments)]
    pub fn product(
        store: Store,
        backups: Backups,
        var: &Path,
        migrations: &'static [MigrationSet],
        guard: ArmedGuard,
        links: LinksHeard,
        restart: RestartRequest,
        accounts: &accounts::Accounts,
    ) -> RestoreParts {
        let volume = var.to_owned();
        let admins = accounts.clone();
        RestoreParts {
            store,
            backups,
            var: var.to_owned(),
            migrations,
            guard,
            links,
            restart,
            authenticator: Arc::new(accounts.clone()),
            admin_exists: Arc::new(move || {
                let admins = admins.clone();
                Box::pin(async move {
                    admins
                        .first_admin_needed()
                        .await
                        .map(|needed| !needed)
                        .map_err(|error| {
                            tracing::error!(?error, "whether an admin exists is unreadable");
                            StoreError::Closed
                        })
                })
            }),
            disk_space: Arc::new(move || {
                Ok(DiskSpace {
                    free_bytes: fs4::available_space(&volume)?,
                    total_bytes: fs4::total_space(&volume)?,
                })
            }),
            limits: RestoreLimits::PRODUCT,
            wall_ms: Arc::new(system_ms),
            step: None,
        }
    }
}

fn system_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}

/// The restore route's state. Cheap to clone.
#[derive(Clone)]
pub struct Restores {
    inner: Arc<Inner>,
}

struct Inner {
    parts: RestoreParts,
    slot: Mutex<Slot>,
    /// True while a restore stages; its task clears it as its last act.
    staging: watch::Sender<bool>,
    stop: watch::Sender<bool>,
    /// [`Inner::stop`] for the staging thread.
    stopped: Arc<AtomicBool>,
}

/// At most one restore at a time, and none once one waits for the restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    Free,
    Staging,
    Pending,
}

impl Restores {
    pub fn new(parts: RestoreParts) -> Restores {
        Restores {
            inner: Arc::new(Inner {
                parts,
                slot: Mutex::new(Slot::Free),
                staging: watch::channel(false).0,
                stop: watch::channel(false).0,
                stopped: Arc::new(AtomicBool::new(false)),
            }),
        }
    }

    /// Ends a staging restore and resolves once nothing of it writes any more. A stopped restore
    /// leaves no staging folder and no `pending.json`.
    pub async fn stop(&self) {
        self.inner.stopped.store(true, Ordering::SeqCst);
        self.inner.stop.send_replace(true);
        self.idle().await;
    }

    /// Resolves once no restore stages.
    #[cfg(test)]
    pub async fn settled(&self) {
        self.idle().await;
    }

    async fn idle(&self) {
        let mut staging = self.inner.staging.subscribe();
        let _ = staging.wait_for(|staging| !*staging).await;
    }

    /// Authorizes and checks what needs no body, then stages on a task of its own, so a client
    /// that leaves does not leave a half-staged restore.
    async fn request(
        &self,
        peer: SocketAddr,
        headers: &HeaderMap,
        body: Body,
    ) -> Result<RestoreAccepted, RestoreError> {
        let requester = self.inner.authorize(peer, headers).await?;
        let claim = self.inner.claim()?;
        self.inner.check_vehicles()?;
        let declared = headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        self.inner.check_before_reading(declared)?;
        let boundary = headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| multer::parse_boundary(value).ok())
            .ok_or(RestoreError::FormInvalid)?;
        let (answer, answered) = oneshot::channel();
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            let staged = inner.stage(requester, body, boundary).await;
            claim.end(staged.is_ok());
            let _ = answer.send(staged);
        });
        answered.await.unwrap_or(Err(RestoreError::Failed))
    }
}

/// Who may restore: an admin's session, or, while no admin exists, the console.
enum Requester {
    Admin(Actor),
    Console,
}

impl Requester {
    fn audit_name(&self) -> String {
        match self {
            Requester::Admin(actor) => Actor::audit_name(Some(actor)),
            Requester::Console => LOCAL_ACTOR.to_owned(),
        }
    }
}

/// The slot a request holds while it stages. Dropped without [`Claim::end`], as when its task
/// panicked, it frees the slot.
struct Claim {
    inner: Arc<Inner>,
    ended: bool,
}

impl Claim {
    fn end(mut self, accepted: bool) {
        self.ended = true;
        *self.inner.slot() = if accepted { Slot::Pending } else { Slot::Free };
        self.inner.staging.send_replace(false);
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if !self.ended {
            *self.inner.slot() = Slot::Free;
            self.inner.staging.send_replace(false);
        }
    }
}

/// What a request asks to restore.
enum Source {
    Kept(i64),
    Upload {
        password: Zeroizing<String>,
        file: Box<multer::Field<'static>>,
    },
}

/// A kept backup the live store vouches for.
struct Kept {
    file: PathBuf,
    bytes: u64,
    sha256: String,
    /// The run's row as the live store holds it, column by column.
    row: Vec<(String, SqlValue)>,
}

/// What the trial rewrites in the staged copy's `backup_runs`, so the restored GCS never treats
/// its own source as a run that was interrupted and deletes it.
enum SourceRow {
    /// The live row, `done`, in place of the copy's `running` one.
    Replace(Vec<(String, SqlValue)>),
    /// An upload's run is no row of the restored GCS.
    Remove(i64),
}

impl Inner {
    fn slot(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn pending_path(&self) -> PathBuf {
        self.parts
            .var
            .join(journal::RESTORE_DIR)
            .join(journal::PENDING)
    }

    async fn authorize(
        &self,
        peer: SocketAddr,
        headers: &HeaderMap,
    ) -> Result<Requester, RestoreError> {
        let admin_exists = (self.parts.admin_exists)().await.map_err(|error| {
            tracing::error!(%error, "whether an admin exists is unreadable");
            RestoreError::StoreUnavailable
        })?;
        if admin_exists {
            return match self.parts.authenticator.identify(headers).await {
                Ok(Some(
                    actor @ Actor::User {
                        role: Role::Admin, ..
                    },
                )) => Ok(Requester::Admin(actor)),
                Ok(Some(_)) => Err(RestoreError::Forbidden),
                Ok(None) => Err(RestoreError::Unauthorized),
                Err(refused) => Err(RestoreError::Refused(refused)),
            };
        }
        if !peer.ip().to_canonical().is_loopback() {
            return Err(RestoreError::LocalOnly);
        }
        let offered = headers
            .get(SETUP_TOKEN_HEADER)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if install_token_matches(&self.parts.var.join("install-token"), offered).await {
            Ok(Requester::Console)
        } else {
            Err(RestoreError::InstallTokenInvalid)
        }
    }

    fn claim(self: &Arc<Self>) -> Result<Claim, RestoreError> {
        let mut slot = self.slot();
        if self.stopped.load(Ordering::SeqCst) {
            return Err(RestoreError::StoreUnavailable);
        }
        match *slot {
            Slot::Staging => return Err(RestoreError::InProgress),
            Slot::Pending => return Err(RestoreError::RestartPending),
            Slot::Free => {}
        }
        if journal::exists(&self.pending_path()).unwrap_or(true) {
            return Err(RestoreError::RestartPending);
        }
        *slot = Slot::Staging;
        self.staging.send_replace(true);
        Ok(Claim {
            inner: Arc::clone(self),
            ended: false,
        })
    }

    /// The links have run long enough and no vehicle may be armed.
    fn check_vehicles(&self) -> Result<(), RestoreError> {
        if !self.parts.links.settled() {
            let retry_after_s = self.parts.links.settles_in().as_secs_f64().ceil();
            return Err(RestoreError::LinksSettling {
                retry_after_s: (retry_after_s as u64).max(1),
            });
        }
        match self
            .parts
            .guard
            .check(GuardSite::RestoreRestart, &GuardScope::AllVehicles)
        {
            GuardDecision::Clear => Ok(()),
            GuardDecision::Blocked(blockers) => Err(RestoreError::Blocked(blockers)),
        }
    }

    /// The declared length within the cap, and room for it beside the margin.
    fn check_before_reading(&self, declared: Option<u64>) -> Result<(), RestoreError> {
        let limits = self.parts.limits;
        if declared.is_some_and(|length| length > limits.max_upload_bytes + FORM_OVERHEAD_BYTES) {
            return Err(RestoreError::TooLarge {
                max_bytes: limits.max_upload_bytes,
            });
        }
        self.check_room(declared.unwrap_or(0))
    }

    fn check_room(&self, bytes: u64) -> Result<(), RestoreError> {
        let needed_bytes = self.parts.limits.free_margin_bytes.saturating_add(bytes);
        match (self.parts.disk_space)() {
            Ok(space) if space.free_bytes < needed_bytes => {
                Err(RestoreError::InsufficientDiskSpace {
                    needed_bytes,
                    free_bytes: space.free_bytes,
                })
            }
            Ok(_) => Ok(()),
            Err(error) => {
                tracing::warn!(%error, "free space unreadable; the staging writes decide");
                Ok(())
            }
        }
    }

    fn bounds(&self) -> stage::Bounds {
        stage::Bounds {
            limits: self.parts.limits,
            disk_space: Arc::clone(&self.parts.disk_space),
            stop: Arc::clone(&self.stopped),
        }
    }

    /// Reads the form, stages and checks the backup, then marks it for the next start and asks
    /// for the restart, unless a vehicle armed meanwhile.
    async fn stage(
        &self,
        requester: Requester,
        body: Body,
        boundary: String,
    ) -> Result<RestoreAccepted, RestoreError> {
        let size_limit = multer::SizeLimit::new()
            .for_field("backup_id", MAX_TEXT_BYTES)
            .for_field("password", MAX_TEXT_BYTES);
        let mut form = multer::Multipart::with_constraints(
            body.into_data_stream(),
            boundary,
            multer::Constraints::new().size_limit(size_limit),
        );
        let source = read_form(&mut form).await?;
        let restore_id = new_restore_id();
        let staging = stage::Staging::create(journal::staged_dir(&self.parts.var, &restore_id))?;
        let (extracted, source_kind, source_row) = match source {
            Source::Kept(id) => {
                form_ends(&mut form).await?;
                let kept = self.kept(id).await?;
                self.check_room(kept.bytes)?;
                let extracted = self.stage_kept(&kept, staging.dir()).await?;
                (extracted, RestoreSource::Kept, SourceRow::Replace(kept.row))
            }
            Source::Upload { password, file } => {
                let extracted = self.stage_upload(password, file, staging.dir()).await?;
                form_ends(&mut form).await?;
                let run_id = extracted.manifest.run_id;
                (extracted, RestoreSource::Upload, SourceRow::Remove(run_id))
            }
        };
        let checked = stage::check_manifest(extracted)?;
        self.trial(staging.dir(), &checked, source_row).await?;
        let (dir, var) = (staging.dir().to_owned(), self.parts.var.clone());
        let (checked, sortie_files) = blocking(move || {
            stage::check_var_files(&dir, &checked)?;
            let counts = stage::count_sortie_files(&var, &checked);
            Ok::<_, RestoreError>((checked, counts))
        })
        .await?;
        let manifest = &checked.manifest;
        let accepted = RestoreAccepted {
            restore_id: restore_id.clone(),
            source: source_kind,
            gcs_id: manifest.gcs_id.clone(),
            run_id: manifest.run_id,
            snapshot_at_ms: manifest.snapshot_at_ms,
            software_version: manifest.software_version.clone(),
            includes_sortie_archives: manifest.includes_sortie_archives,
            sortie_files,
        };
        self.step(RestoreStep::AfterStage).await?;
        self.check_stopped()?;
        self.audit_request(&requester, &accepted).await?;
        self.check_vehicles()?;
        self.check_stopped()?;
        let pending = journal::Pending {
            restore_id,
            phase: journal::Phase::Staged,
            actor: requester.audit_name(),
            source: source_kind,
            run_id: accepted.run_id,
            gcs_id: accepted.gcs_id.clone(),
            snapshot_at_ms: accepted.snapshot_at_ms,
            members: checked.members.clone(),
            replaced: Vec::new(),
            added: Vec::new(),
            marker_added: false,
            sortie_files: Some(accepted.sortie_files),
            failure: None,
        };
        journal::write_json(&self.pending_path(), &pending).map_err(|error| {
            tracing::error!(%error, "pending.json not written");
            RestoreError::Failed
        })?;
        staging.keep();
        self.parts.restart.request();
        tracing::info!(restore_id = %accepted.restore_id, "restore staged; restarting to apply it");
        Ok(accepted)
    }

    fn check_stopped(&self) -> Result<(), RestoreError> {
        if self.stopped.load(Ordering::SeqCst) {
            Err(RestoreError::Stopped)
        } else {
            Ok(())
        }
    }

    async fn step(&self, step: RestoreStep) -> Result<(), RestoreError> {
        if let Some(hook) = &self.parts.step {
            let mut stopped = self.stop.subscribe();
            tokio::select! {
                () = hook(step) => {}
                _ = stopped.wait_for(|stopped| *stopped) => return Err(RestoreError::Stopped),
            }
        }
        Ok(())
    }

    /// A `done` run that is not pruned, its file on disk, and its row.
    async fn kept(&self, id: i64) -> Result<Kept, RestoreError> {
        let name = kept_file_name(&self.parts.backups, id)
            .await?
            .ok_or(RestoreError::UnknownBackup)?;
        let row = self
            .parts
            .store
            .read(move |conn| {
                let mut statement = conn.prepare("SELECT * FROM backup_runs WHERE id = ?1")?;
                let names: Vec<String> = statement.column_names().map(str::to_owned).collect();
                let values = statement
                    .query_row([id], |row| {
                        (0..names.len())
                            .map(|column| row.get::<_, SqlValue>(column))
                            .collect::<rusqlite::Result<Vec<_>>>()
                    })
                    .optional()?;
                Ok::<_, StoreError>(
                    values.map(|values| names.into_iter().zip(values).collect::<Vec<_>>()),
                )
            })
            .await?
            .ok_or(RestoreError::UnknownBackup)?;
        let column = |name: &str| {
            row.iter()
                .find(|(column, _)| column == name)
                .map(|(_, v)| v)
        };
        let Some(SqlValue::Text(sha256)) = column("sha256").cloned() else {
            return Err(RestoreError::BackupCorrupt);
        };
        let file = self.parts.var.join("backups").join(name);
        let bytes = match std::fs::metadata(&file) {
            Ok(meta) => meta.len(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(RestoreError::BackupFileMissing);
            }
            Err(error) => {
                tracing::error!(%error, "kept backup unreadable");
                return Err(RestoreError::BackupCorrupt);
            }
        };
        Ok(Kept {
            file,
            bytes,
            sha256,
            row,
        })
    }

    /// The kept tar, hashed against its row first, then staged.
    async fn stage_kept(
        &self,
        kept: &Kept,
        staging: &Path,
    ) -> Result<stage::Extracted, RestoreError> {
        let (file, sha256, staging) = (kept.file.clone(), kept.sha256.clone(), staging.to_owned());
        let bounds = self.bounds();
        blocking(move || {
            let unreadable = |error: io::Error| {
                if error.kind() == io::ErrorKind::NotFound {
                    RestoreError::BackupFileMissing
                } else {
                    tracing::error!(%error, "kept backup unreadable");
                    RestoreError::BackupCorrupt
                }
            };
            let found = stage::sha256_of(&mut File::open(&file).map_err(unreadable)?)
                .map_err(unreadable)?;
            if found != sha256 {
                tracing::error!(file = %file.display(), "a kept backup is not the file its run wrote");
                return Err(RestoreError::BackupCorrupt);
            }
            let source = File::open(&file).map_err(unreadable)?;
            stage::extract(source, &staging, &bounds).map_err(|refusal| match refusal {
                RestoreError::SourceFailed => RestoreError::BackupCorrupt,
                refusal => refusal,
            })
        })
        .await
    }

    /// The upload, streamed from the body through the opening reader into the staging folder.
    /// A failure of the body itself wins over what the reader made of the missing bytes.
    async fn stage_upload(
        &self,
        password: Zeroizing<String>,
        mut file: Box<multer::Field<'static>>,
        staging: &Path,
    ) -> Result<stage::Extracted, RestoreError> {
        let (pieces, received) = mpsc::channel::<Bytes>(UPLOAD_QUEUE);
        let max_bytes = self.parts.limits.max_upload_bytes;
        let pump = async move {
            let mut total = 0u64;
            loop {
                let piece = file.chunk().await.map_err(|error| form_error(&error))?;
                let Some(piece) = piece else {
                    return Ok(());
                };
                total += piece.len() as u64;
                if total > max_bytes {
                    return Err(RestoreError::TooLarge { max_bytes });
                }
                if pieces.send(piece).await.is_err() {
                    return Ok(());
                }
            }
        };
        let (staging, bounds) = (staging.to_owned(), self.bounds());
        let staged = blocking(move || {
            let upload = Upload {
                received,
                piece: Bytes::new(),
            };
            let reader = OpeningReader::new(upload, &password).map_err(|error| {
                SealError::of(&error).map_or(RestoreError::SourceFailed, RestoreError::Seal)
            })?;
            stage::extract(reader, &staging, &bounds)
        });
        let (pumped, staged) = tokio::join!(pump, staged);
        pumped?;
        staged.map_err(|refusal| match refusal {
            RestoreError::SourceFailed => RestoreError::Failed,
            refusal => refusal,
        })
    }

    /// The staged database checked, migrated, its source row rewritten and closed; then its
    /// sortie files against its own index.
    async fn trial(
        &self,
        staging: &Path,
        checked: &stage::Checked,
        source_row: SourceRow,
    ) -> Result<(), RestoreError> {
        let known = known_migrations(self.parts.migrations, staging).await?;
        let dir = staging.to_owned();
        blocking(move || stage::check_database(&dir, &known)).await?;
        let store = Store::open(&staging.join(journal::DB)).map_err(|error| {
            tracing::warn!(%error, "the staged database does not open");
            RestoreError::BackupCorrupt
        })?;
        let tried = async {
            store
                .migrate(self.parts.migrations)
                .await
                .map_err(|error| match error {
                    StoreError::MigrationHistoryMismatch { domain, version } => {
                        RestoreError::FromNewerVersion(vec![(domain.to_owned(), version)])
                    }
                    error => {
                        tracing::warn!(%error, "the staged database does not migrate");
                        RestoreError::BackupCorrupt
                    }
                })?;
            store
                .write(Durability::Normal, move |tx| {
                    match source_row {
                        SourceRow::Remove(id) => {
                            tx.execute("DELETE FROM backup_runs WHERE id = ?1", [id])?;
                        }
                        SourceRow::Replace(row) => {
                            let id = row
                                .iter()
                                .find(|(name, _)| name == "id")
                                .map(|(_, value)| value.clone())
                                .unwrap_or(SqlValue::Null);
                            tx.execute("DELETE FROM backup_runs WHERE id = ?1", [id])?;
                            let names: Vec<&str> =
                                row.iter().map(|(name, _)| name.as_str()).collect();
                            let marks = vec!["?"; names.len()].join(", ");
                            tx.execute(
                                &format!(
                                    "INSERT INTO backup_runs ({}) VALUES ({marks})",
                                    names.join(", ")
                                ),
                                rusqlite::params_from_iter(row.iter().map(|(_, value)| value)),
                            )?;
                        }
                    }
                    Ok::<_, StoreError>(())
                })
                .await
                .map_err(|error| {
                    tracing::warn!(%error, "the staged backup row not rewritten");
                    RestoreError::BackupCorrupt
                })
        }
        .await;
        let closed = store.close().await;
        tried?;
        closed.map_err(|error| {
            tracing::warn!(%error, "the staged database did not close");
            RestoreError::BackupCorrupt
        })?;
        let (dir, sorties) = (staging.to_owned(), checked.sortie_hashes());
        blocking(move || stage::settle_database(&dir, &sorties)).await
    }

    /// The request's audit row, in the live store, before the restart.
    async fn audit_request(
        &self,
        requester: &Requester,
        accepted: &RestoreAccepted,
    ) -> Result<(), RestoreError> {
        let params = json!({
            "requested_at_ms": (self.parts.wall_ms)(),
            "restore_id": accepted.restore_id,
            "source": accepted.source,
            "run_id": accepted.run_id,
            "gcs_id": accepted.gcs_id,
            "snapshot_at_ms": accepted.snapshot_at_ms,
            "software_version": accepted.software_version,
        });
        let actor = match requester {
            Requester::Admin(actor) => Some(actor.clone()),
            Requester::Console => None,
        };
        let target = accepted.restore_id.clone();
        self.parts
            .store
            .write(Durability::Critical, move |tx| {
                match &actor {
                    Some(actor) => simi_http::record_audit(tx, actor, REQUEST, &target, &params)?,
                    None => simi_http::record_local_audit(tx, REQUEST, &target, &params)?,
                }
                Ok::<_, StoreError>(())
            })
            .await
            .map_err(|error| {
                tracing::error!(%error, "restore request not audited");
                RestoreError::StoreUnavailable
            })
    }
}

/// The text parts, then the file part last when there is one.
async fn read_form(form: &mut multer::Multipart<'static>) -> Result<Source, RestoreError> {
    let mut backup_id = None;
    let mut password = None;
    while let Some(field) = form
        .next_field()
        .await
        .map_err(|error| form_error(&error))?
    {
        let name = field.name().unwrap_or_default().to_owned();
        match name.as_str() {
            "file" => {
                let Some(password) = password.take() else {
                    return Err(RestoreError::FormInvalid);
                };
                if backup_id.is_some() {
                    return Err(RestoreError::FormInvalid);
                }
                return Ok(Source::Upload {
                    password,
                    file: Box::new(field),
                });
            }
            "backup_id" if backup_id.is_none() && password.is_none() => {
                let text = field.text().await.map_err(|error| form_error(&error))?;
                backup_id = Some(
                    text.trim()
                        .parse::<i64>()
                        .map_err(|_| RestoreError::FormInvalid)?,
                );
            }
            "password" if backup_id.is_none() && password.is_none() => {
                let bytes = Zeroizing::new(
                    field
                        .bytes()
                        .await
                        .map_err(|error| form_error(&error))?
                        .to_vec(),
                );
                let text = std::str::from_utf8(&bytes).map_err(|_| RestoreError::FormInvalid)?;
                match sealed::password_bounds(text, PASSWORD_MIN_CHARS) {
                    Ok(()) => {}
                    Err(sealed::Bounds::TooShort) => {
                        return Err(RestoreError::PasswordTooShort {
                            min_chars: PASSWORD_MIN_CHARS,
                        });
                    }
                    Err(sealed::Bounds::TooLong) => {
                        return Err(RestoreError::PasswordTooLong {
                            max_chars: sealed::PASSWORD_MAX_CHARS,
                        });
                    }
                }
                password = Some(Zeroizing::new(text.to_owned()));
            }
            _ => return Err(RestoreError::FormInvalid),
        }
    }
    match (backup_id, password) {
        (Some(id), None) => Ok(Source::Kept(id)),
        _ => Err(RestoreError::FormInvalid),
    }
}

/// Nothing may follow the part that names the backup.
async fn form_ends(form: &mut multer::Multipart<'static>) -> Result<(), RestoreError> {
    match form
        .next_field()
        .await
        .map_err(|error| form_error(&error))?
    {
        None => Ok(()),
        Some(_) => Err(RestoreError::FormInvalid),
    }
}

fn form_error(error: &multer::Error) -> RestoreError {
    tracing::warn!(%error, "restore form unreadable");
    RestoreError::FormInvalid
}

/// The upload's pieces as a blocking reader. A closed queue is the end of the body.
struct Upload {
    received: mpsc::Receiver<Bytes>,
    piece: Bytes,
}

impl io::Read for Upload {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.piece.is_empty() {
            match self.received.blocking_recv() {
                Some(piece) => self.piece = piece,
                None => return Ok(0),
            }
        }
        let take = buf.len().min(self.piece.len());
        buf[..take].copy_from_slice(&self.piece.split_to(take));
        Ok(take)
    }
}

/// The `(domain, version)` pairs this binary records, read from an empty database it migrates.
async fn known_migrations(
    migrations: &'static [MigrationSet],
    staging: &Path,
) -> Result<BTreeSet<(String, u32)>, RestoreError> {
    let scratch = tempfile::TempDir::new_in(staging).map_err(|error| {
        tracing::error!(%error, "scratch folder not made");
        RestoreError::Failed
    })?;
    let failed = |error: StoreError| {
        tracing::error!(%error, "this binary's migrations did not apply to an empty database");
        RestoreError::Failed
    };
    let store = Store::open(&scratch.path().join(journal::DB)).map_err(failed)?;
    let known = async {
        store.migrate(migrations).await?;
        store
            .read(|conn| {
                let mut statement =
                    conn.prepare("SELECT domain, version FROM schema_migrations")?;
                let pairs = statement
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?))
                    })?
                    .collect::<rusqlite::Result<BTreeSet<_>>>()?;
                Ok::<_, StoreError>(pairs)
            })
            .await
    }
    .await;
    let closed = store.close().await;
    let known = known.map_err(failed)?;
    closed.map_err(failed)?;
    Ok(known)
}

async fn install_token_matches(path: &Path, offered: &str) -> bool {
    let expected = match tokio::fs::read_to_string(path).await {
        Ok(text) => Zeroizing::new(text),
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                tracing::error!(%error, "install token unreadable");
            }
            return false;
        }
    };
    let expected = expected.trim();
    if expected.len() < MIN_INSTALL_TOKEN_CHARS {
        tracing::error!("install token shorter than {MIN_INSTALL_TOKEN_CHARS} characters, refused");
        return false;
    }
    bool::from(expected.as_bytes().ct_eq(offered.trim().as_bytes()))
}

fn new_restore_id() -> String {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).expect("the OS has randomness");
    hex::encode(bytes)
}

/// Runs file and database work off the async threads.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(work)
        .await
        .expect("restore file work does not panic")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RestoreSource {
    /// A backup kept in `var/backups/`, by id.
    Kept,
    /// An uploaded `.dxsbak`.
    Upload,
}

/// The backup's sortie archive files against `var/sorties/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SortieFileCounts {
    /// Absent here; the restore adds them.
    pub add: u32,
    /// Here with the same bytes.
    pub present: u32,
    /// Here with other bytes; left as they are.
    pub conflict: u32,
    /// Named by the backup's index but not in the backup.
    pub missing: u32,
}

/// What `POST /restore` accepted. The GCS then restarts to apply it.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RestoreAccepted {
    pub restore_id: String,
    pub source: RestoreSource,
    pub gcs_id: String,
    pub run_id: i64,
    pub snapshot_at_ms: i64,
    pub software_version: String,
    pub includes_sortie_archives: bool,
    /// Counted at staging; the start that applies counts again.
    pub sortie_files: SortieFileCounts,
}

/// The form of `POST /restore`, in part order: `backup_id`, or `password` then `file` last.
#[derive(ToSchema)]
#[allow(dead_code)]
pub struct RestoreForm {
    /// A kept backup's id.
    pub backup_id: Option<i64>,
    /// The upload's password: 1 to 1024 characters. Never stored, logged or audited.
    pub password: Option<String>,
    /// The `.dxsbak`.
    #[schema(value_type = Option<String>, format = Binary)]
    pub file: Option<Vec<u8>>,
}

/// Why a restore was refused. Nothing of a refused restore stays.
#[derive(Debug)]
pub enum RestoreError {
    Unauthorized,
    Forbidden,
    /// The session check itself refused, such as an invalid service token.
    Refused(ApiError),
    /// No admin exists and the request is not from this PC.
    LocalOnly,
    InstallTokenInvalid,
    UnknownBackup,
    BackupFileMissing,
    /// Appendix B refuses these vehicles.
    Blocked(Vec<Blocker>),
    LinksSettling {
        retry_after_s: u64,
    },
    InProgress,
    RestartPending,
    TooLarge {
        max_bytes: u64,
    },
    FormInvalid,
    PasswordTooShort {
        min_chars: usize,
    },
    PasswordTooLong {
        max_chars: usize,
    },
    Seal(SealError),
    BackupInvalid {
        reason: &'static str,
    },
    BackupCorrupt,
    /// `(domain, version)` pairs this binary does not know.
    FromNewerVersion(Vec<(String, u32)>),
    InsufficientDiskSpace {
        needed_bytes: u64,
        free_bytes: u64,
    },
    /// The source the staging read from failed; the caller says what that means.
    SourceFailed,
    /// The GCS stops.
    Stopped,
    Failed,
    StoreUnavailable,
}

impl RestoreError {
    fn invalid(reason: &'static str) -> RestoreError {
        RestoreError::BackupInvalid { reason }
    }
}

impl From<StoreError> for RestoreError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "restore store failed");
        RestoreError::StoreUnavailable
    }
}

impl DomainError for RestoreError {
    fn code(&self) -> &'static str {
        match self {
            RestoreError::Unauthorized => "unauthorized",
            RestoreError::Forbidden => "forbidden",
            RestoreError::Refused(refused) => refused.code(),
            RestoreError::LocalOnly => "restore_local_only",
            RestoreError::InstallTokenInvalid => "install_token_invalid",
            RestoreError::UnknownBackup => "unknown_backup",
            RestoreError::BackupFileMissing => "backup_file_missing",
            RestoreError::Blocked(_) => "maintenance_blocked",
            RestoreError::LinksSettling { .. } => "links_settling",
            RestoreError::InProgress => "restore_in_progress",
            RestoreError::RestartPending => "restart_pending",
            RestoreError::TooLarge { .. } => "bundle_too_large",
            RestoreError::FormInvalid => "restore_form_invalid",
            RestoreError::PasswordTooShort { .. } => "password_too_short",
            RestoreError::PasswordTooLong { .. } => "password_too_long",
            RestoreError::Seal(seal) => seal.code(),
            RestoreError::BackupInvalid { .. } => "backup_invalid",
            RestoreError::BackupCorrupt => "backup_corrupt",
            RestoreError::FromNewerVersion(_) => "backup_from_newer_version",
            RestoreError::InsufficientDiskSpace { .. } => "insufficient_disk_space",
            RestoreError::SourceFailed | RestoreError::Failed => "restore_failed",
            RestoreError::Stopped | RestoreError::StoreUnavailable => "store_unavailable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            RestoreError::Unauthorized => StatusCode::UNAUTHORIZED,
            RestoreError::Forbidden
            | RestoreError::LocalOnly
            | RestoreError::InstallTokenInvalid => StatusCode::FORBIDDEN,
            RestoreError::Refused(refused) => refused.status(),
            RestoreError::UnknownBackup | RestoreError::BackupFileMissing => StatusCode::NOT_FOUND,
            RestoreError::Blocked(_)
            | RestoreError::LinksSettling { .. }
            | RestoreError::InProgress
            | RestoreError::RestartPending => StatusCode::CONFLICT,
            RestoreError::TooLarge { .. } => StatusCode::PAYLOAD_TOO_LARGE,
            RestoreError::FormInvalid
            | RestoreError::PasswordTooShort { .. }
            | RestoreError::PasswordTooLong { .. }
            | RestoreError::Seal(_)
            | RestoreError::BackupInvalid { .. }
            | RestoreError::BackupCorrupt
            | RestoreError::FromNewerVersion(_) => StatusCode::UNPROCESSABLE_ENTITY,
            RestoreError::InsufficientDiskSpace { .. } => StatusCode::INSUFFICIENT_STORAGE,
            RestoreError::SourceFailed | RestoreError::Failed => StatusCode::INTERNAL_SERVER_ERROR,
            RestoreError::Stopped | RestoreError::StoreUnavailable => {
                StatusCode::SERVICE_UNAVAILABLE
            }
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        match self {
            RestoreError::Refused(refused) => params.clone_from(refused.params()),
            RestoreError::Blocked(blockers) => {
                params.insert("blockers".into(), blockers_param(blockers));
            }
            RestoreError::LinksSettling { retry_after_s } => {
                params.insert("retry_after_s".into(), (*retry_after_s).into());
            }
            RestoreError::TooLarge { max_bytes } => {
                params.insert("max_bytes".into(), (*max_bytes).into());
            }
            RestoreError::PasswordTooShort { min_chars } => {
                params.insert("min_chars".into(), (*min_chars).into());
            }
            RestoreError::PasswordTooLong { max_chars } => {
                params.insert("max_chars".into(), (*max_chars).into());
            }
            RestoreError::BackupInvalid { reason } => {
                params.insert("reason".into(), (*reason).into());
            }
            RestoreError::FromNewerVersion(unknown) => {
                let unknown = unknown
                    .iter()
                    .map(|(domain, version)| json!({ "domain": domain, "version": version }))
                    .collect();
                params.insert("unknown".into(), Value::Array(unknown));
            }
            RestoreError::InsufficientDiskSpace {
                needed_bytes,
                free_bytes,
            } => {
                params.insert("needed_bytes".into(), (*needed_bytes).into());
                params.insert("free_bytes".into(), (*free_bytes).into());
            }
            _ => {}
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[
            "backup_bundle_drain_bundle_tampered",
            "backup_bundle_extract_member_bundle_invalid",
            "backup_bundle_extract_member_bundle_invalid_2",
            "backup_bundle_match_bundle_invalid",
            "backup_bundle_match_bundle_tampered",
            "backup_bundle_next_chunk_bundle_tampered",
            "backup_bundle_next_chunk_bundle_tampered_2",
            "backup_bundle_next_chunk_bundle_tampered_3",
            "backup_bundle_next_chunk_bundle_tampered_4",
            "backup_bundle_open_bundle_bundle_invalid",
            "backup_bundle_open_into_bundle_invalid",
            "backup_bundle_open_into_bundle_invalid_2",
            "backup_bundle_open_into_bundle_invalid_3",
            "backup_bundle_open_into_bundle_invalid_4",
            "backup_bundle_open_into_bundle_invalid_5",
            "backup_bundle_open_into_bundle_unsupported",
            "backup_bundle_read_header_bundle_invalid",
            "backup_bundle_read_header_bundle_invalid_2",
            "backup_bundle_read_header_bundle_invalid_3",
            "backup_bundle_read_header_bundle_invalid_4",
            "backup_bundle_read_header_bundle_invalid_5",
            "backup_bundle_read_header_bundle_invalid_6",
            "backup_bundle_read_header_bundle_invalid_7",
            "backup_bundle_read_header_bundle_unsupported",
            "backup_bundle_read_header_bundle_unsupported_2",
            "backup_bundle_read_header_bundle_unsupported_3",
            "backup_bundle_read_sealed_tar_bundle_invalid",
            "backup_bundle_read_sealed_tar_bundle_invalid_2",
            "backup_bundle_unb64_bundle_invalid",
            "backup_bundle_unb64_bundle_invalid_2",
            "backup_bundle_unb64_bundle_invalid_3",
            "database_backup_restore_restore_failed",
            "restore_apply_files_failed",
            "restore_apply_not_confirmed",
            "restore_apply_nothing_staged",
            "restore_apply_swap_failed",
            "restore_confirm_nothing_staged",
            "restore_main_nothing_staged",
            "restore_rollback_swap_rollback_failed",
            "restore_summarize_not_a_gcs_backup",
            "restore_summarize_schema_ahead",
            "restore_verified_staged_files_bundle_invalid",
            "restore_verified_staged_files_bundle_tampered",
            "restore_verified_staged_files_nothing_staged",
            "setup_restore_discard_restore_busy",
            "setup_restore_require_restore_access_restore_local_only",
            "setup_restore_require_restore_access_setup_token_invalid",
            "setup_restore_require_restore_access_setup_token_required",
            "setup_restore_stage_nothing_uploaded",
            "setup_restore_stage_restore_busy",
            "setup_restore_stage_staging_exists",
            "setup_restore_upload_bundle_bundle_too_large",
            "setup_restore_upload_bundle_bundle_too_large_2",
            "setup_restore_upload_bundle_empty_upload",
            "setup_restore_upload_bundle_restore_busy",
        ]
    }
}

/// `POST /restore`, to nest under `/api/platform/v1`.
pub fn routes(restores: Restores) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(post_backup_restore),
            RouteSpec {
                auth: Auth::Public,
                audit: Audit::NotAudited(
                    "a refused restore changes nothing; an accepted one is audited by the \
                     handler, then again in the restored DB",
                ),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(restores)
}

/// Checks a backup and restarts the GCS to restore it, unless a vehicle may be armed. With no
/// admin, only a local request with the install token in `X-Setup-Token`.
#[utoipa::path(
    post,
    path = "/restore",
    request_body(content = RestoreForm, content_type = "multipart/form-data"),
    responses(
        (status = 202, body = RestoreAccepted),
        (status = 401, description = "`unauthorized`"),
        (status = 403, description = "`forbidden`, `restore_local_only`, `install_token_invalid`"),
        (status = 404, description = "`unknown_backup`, `backup_file_missing`"),
        (status = 409, description = "`maintenance_blocked` with `params.blockers`; `links_settling` with `params.retry_after_s`; `restore_in_progress`; `restart_pending`"),
        (status = 413, description = "`bundle_too_large` with `params.max_bytes`"),
        (status = 422, description = "`restore_form_invalid`, `password_too_short`, `password_too_long`, `wrong_password`, `bundle_invalid`, `bundle_unsupported`, `bundle_tampered`, `backup_invalid` with `params.reason`, `backup_corrupt`, `backup_from_newer_version` with `params.unknown`"),
        (status = 500, description = "`restore_failed`"),
        (status = 503, description = "`store_unavailable`"),
        (status = 507, description = "`insufficient_disk_space` with `params.needed_bytes` and `params.free_bytes`"),
    ),
)]
async fn post_backup_restore(
    State(restores): State<Restores>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, Json<RestoreAccepted>), ApiError> {
    let accepted = restores.request(peer, &headers, body).await?;
    Ok((StatusCode::ACCEPTED, Json(accepted)))
}

/// Where an apply waits on the test hook. A test that drops the apply there crashes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyStep {
    /// After the `n`-th rename of the swap, counted from 0.
    AfterMove(u32),
    /// The swap released its own lock on `var/gcs.lock`; the verify's `Store::open` comes next.
    BetweenLocks,
    /// After the `n`-th write or check of the verify, counted from 0.
    AfterVerifyStep(u32),
    /// After the `n`-th rename or removal of a rollback, counted from 0.
    AfterRollbackStep(u32),
}

/// Awaited at each [`ApplyStep`]. `None` in the product.
pub type ApplyHook = Arc<dyn Fn(ApplyStep) -> BoxFuture<'static, ()> + Send + Sync>;

/// A failure a test makes the verify meet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyFault {
    /// The verify fails after the restored DB wrote to its WAL.
    AfterRestoredWrite,
    /// The previous DB's signing and beacon floors cannot be read.
    PreviousFloorsUnreadable,
}

pub struct ApplyParts {
    pub var: PathBuf,
    pub migrations: &'static [MigrationSet],
    pub hook: Option<ApplyHook>,
    pub fault: Option<ApplyFault>,
}

/// How a start's apply ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// No `pending.json`. Stale staging folders are removed.
    NothingPending,
    Applied {
        restore_id: String,
    },
    /// The previous set is live again; `last.json` says why.
    RolledBack {
        restore_id: String,
    },
}

#[derive(Debug)]
pub enum ApplyError {
    /// Another process holds `var/gcs.lock`.
    AlreadyRunning,
    /// The journal or a file could not be read, written or moved.
    Io(io::Error),
}

impl std::fmt::Display for ApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApplyError::AlreadyRunning => f.write_str("another simi-gcs holds var/gcs.lock"),
            ApplyError::Io(error) => write!(f, "the pending restore could not be applied: {error}"),
        }
    }
}

impl std::error::Error for ApplyError {}

impl From<io::Error> for ApplyError {
    fn from(error: io::Error) -> Self {
        ApplyError::Io(error)
    }
}

/// The restore `var/restore/pending.json` names, for a console tool that must not write the
/// live database meanwhile. `None` when no restore is pending.
pub fn pending_restore_id(var: &Path) -> io::Result<Option<String>> {
    #[derive(Deserialize)]
    struct Named {
        restore_id: String,
    }
    let path = var.join(journal::RESTORE_DIR).join(journal::PENDING);
    if !journal::exists(&path)? {
        return Ok(None);
    }
    Ok(Some(
        journal::read_json::<Named>(&path)
            .ok()
            .flatten()
            .map_or_else(|| "unreadable".to_owned(), |named| named.restore_id),
    ))
}

#[cfg(test)]
mod own_tests {
    use super::*;

    const BOUNDARY: &str = "own-test";

    fn form(parts: &[(&str, &[u8])]) -> multer::Multipart<'static> {
        let mut body = Vec::new();
        for (name, bytes) in parts {
            body.extend_from_slice(
                format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n")
                    .as_bytes(),
            );
            body.extend_from_slice(bytes);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
        let size_limit = multer::SizeLimit::new()
            .for_field("backup_id", MAX_TEXT_BYTES)
            .for_field("password", MAX_TEXT_BYTES);
        multer::Multipart::with_constraints(
            futures_util::stream::once(async move { Ok::<_, io::Error>(Bytes::from(body)) }),
            BOUNDARY,
            multer::Constraints::new().size_limit(size_limit),
        )
    }

    async fn code(parts: &[(&str, &[u8])]) -> &'static str {
        match read_form(&mut form(parts)).await {
            Ok(Source::Kept(_)) => "kept",
            Ok(Source::Upload { .. }) => "upload",
            Err(refusal) => refusal.code(),
        }
    }

    /// The form names one backup: an id alone, or a password and then the file.
    #[tokio::test]
    async fn the_form_names_one_backup_in_order() {
        assert_eq!(code(&[("backup_id", b"7")]).await, "kept");
        assert_eq!(code(&[("password", b"pw"), ("file", b"x")]).await, "upload");
        for (case, parts) in [
            ("nothing", &[][..]),
            (
                "the file first",
                &[("file", &b"x"[..]), ("password", b"pw")][..],
            ),
            ("both", &[("backup_id", &b"7"[..]), ("password", b"pw")][..]),
            ("a password alone", &[("password", &b"pw"[..])][..]),
            (
                "an id and a file",
                &[("backup_id", &b"7"[..]), ("file", b"x")][..],
            ),
            (
                "an id that is no number",
                &[("backup_id", &b"seven"[..])][..],
            ),
            ("another part", &[("note", &b"x"[..])][..]),
        ] {
            assert_eq!(code(parts).await, "restore_form_invalid", "{case}");
        }
        let long = vec![b'7'; usize::try_from(MAX_TEXT_BYTES).unwrap() + 1];
        assert_eq!(
            code(&[("backup_id", &long)]).await,
            "restore_form_invalid",
            "a text part over 64 KiB"
        );
        assert_eq!(
            code(&[("password", b""), ("file", b"x")]).await,
            "password_too_short"
        );
    }
}
