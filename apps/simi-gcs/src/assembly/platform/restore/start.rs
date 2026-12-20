//! The next start's side of a restore: the swap before anything opens `var/`, the verify that
//! carries forward what the backup cannot know, and the rollback when the restored set does not
//! open. Every phase is journalled in `pending.json` first and every step in it is idempotent.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use ops_api::{SigningFloors, SigningSave, SigningTimestampStore as _};
use ops_link::LinkStore;
use simi_identity::{GcsIdentity, KeyOrigin};
use simi_store::{Durability, MigrationSet, Store, StoreError};

use super::journal::{
    self, DB, Failure, KEY, LIVE_SET, Last, Outcome, PENDING, Pending, Phase, RESTORE_DIR,
    RESTORED_SET, SECRETS, VarLock,
};
use super::stage::{self, Here};
use super::{
    ApplyError, ApplyFault, ApplyOutcome, ApplyParts, ApplyStep, SortieFileCounts, blocking,
    system_ms,
};

const APPLIED: &str = "platform.restore.applied";
const ROLLED_BACK: &str = "platform.restore.rolled_back";
/// The verify step whose failure means the replay floors could not be carried forward.
const CARRY_FLOORS: &str = "carry_floors";
const STAGED_MISSING: &str = "staged_missing";

/// Applies or rolls back `var/restore/pending.json`. `serve` calls it after logging starts and
/// before anything opens a file in `var`.
pub async fn apply_pending(
    var: &Path,
    migrations: &'static [MigrationSet],
) -> Result<ApplyOutcome, ApplyError> {
    apply(ApplyParts {
        var: var.to_owned(),
        migrations,
        hook: None,
        fault: None,
    })
    .await
}

/// [`apply_pending`] with the test seams.
pub async fn apply(parts: ApplyParts) -> Result<ApplyOutcome, ApplyError> {
    let lock = VarLock::take(&parts.var)?.ok_or(ApplyError::AlreadyRunning)?;
    let restore = parts.var.join(RESTORE_DIR);
    let Some(pending) = journal::read_json::<Pending>(&restore.join(PENDING))? else {
        remove_stale_staging(&restore)?;
        return Ok(ApplyOutcome::NothingPending);
    };
    tracing::info!(restore_id = %pending.restore_id, phase = ?pending.phase, "applying a pending restore");
    Run {
        parts,
        pending,
        lock: Some(lock),
        moves: 0,
        verify_steps: 0,
        rollback_steps: 0,
    }
    .resume()
    .await
}

fn remove_stale_staging(restore: &Path) -> std::io::Result<()> {
    let entries = match fs::read_dir(restore) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with("staged-") {
            tracing::info!(dir = %entry.path().display(), "stale restore staging removed");
            journal::remove_dir(&entry.path())?;
        }
    }
    Ok(())
}

/// A verify that did not finish.
enum Halt {
    /// Another instance opened `var/gcs.db` once this one let go of the lock. It applies.
    AlreadyRunning,
    Failed(Failure),
}

fn failed(step: &str, error: impl std::fmt::Display) -> Halt {
    tracing::error!(step, %error, "the restored set did not verify");
    Halt::Failed(Failure {
        step: step.to_owned(),
        error: error.to_string(),
    })
}

/// What the replaced database knew that the backup cannot: replay floors and revocations.
#[derive(Default)]
struct Carried {
    floors: SigningFloors,
    revocations: Vec<Revocation>,
}

struct Revocation {
    sha256: String,
    revoked_by: String,
    revoked_at: i64,
    reason: String,
}

struct Run {
    parts: ApplyParts,
    pending: Pending,
    /// Held while files move; let go while the verify's stores hold it themselves.
    lock: Option<VarLock>,
    moves: u32,
    verify_steps: u32,
    rollback_steps: u32,
}

impl Run {
    fn var(&self) -> &Path {
        &self.parts.var
    }

    fn id(&self) -> &str {
        &self.pending.restore_id
    }

    fn staged(&self) -> PathBuf {
        journal::staged_dir(self.var(), self.id())
    }

    fn previous(&self) -> PathBuf {
        journal::previous_dir(self.var(), self.id())
    }

    fn failed_dir(&self) -> PathBuf {
        journal::failed_dir(self.var(), self.id())
    }

    fn sorties(&self) -> PathBuf {
        self.var().join(ops_records::index::ARCHIVE_DIR)
    }

    fn marker(&self) -> PathBuf {
        self.sorties().join(ops_records::index::RESTORED_MARKER)
    }

    async fn hook(&self, step: ApplyStep) {
        if let Some(hook) = &self.parts.hook {
            hook(step).await;
        }
    }

    async fn after_move(&mut self) {
        let n = self.moves;
        self.moves += 1;
        self.hook(ApplyStep::AfterMove(n)).await;
    }

    async fn after_verify_step(&mut self) {
        let n = self.verify_steps;
        self.verify_steps += 1;
        self.hook(ApplyStep::AfterVerifyStep(n)).await;
    }

    async fn after_rollback_step(&mut self) {
        let n = self.rollback_steps;
        self.rollback_steps += 1;
        self.hook(ApplyStep::AfterRollbackStep(n)).await;
    }

    fn enter(&mut self, phase: Phase) -> Result<(), ApplyError> {
        self.pending.phase = phase;
        journal::write_json(&self.var().join(RESTORE_DIR).join(PENDING), &self.pending)?;
        Ok(())
    }

    /// Turns back: the failure goes into the journal with the phase that undoes what moved.
    fn turn_back(&mut self, failure: Failure, phase: Phase) -> Result<(), ApplyError> {
        tracing::warn!(step = %failure.step, error = %failure.error, "restore rolls back");
        self.pending.failure = Some(failure);
        self.enter(phase)
    }

    fn relock(&mut self) -> Result<(), ApplyError> {
        if self.lock.is_none() {
            self.lock = Some(VarLock::take(self.var())?.ok_or(ApplyError::AlreadyRunning)?);
        }
        Ok(())
    }

    async fn resume(mut self) -> Result<ApplyOutcome, ApplyError> {
        loop {
            match self.pending.phase {
                Phase::Staged => self.plan()?,
                Phase::MovingLiveOut => match self.move_live_out().await {
                    Ok(()) => self.enter(Phase::MovingRestoredIn)?,
                    Err(error) => {
                        self.turn_back(io_failure("swap", &error), Phase::MovingLiveBack)?;
                    }
                },
                Phase::MovingRestoredIn => match self.move_restored_in().await {
                    Ok(()) => self.enter(Phase::Verifying)?,
                    Err(error) => {
                        self.turn_back(io_failure("swap", &error), Phase::MovingRestoredOut)?;
                    }
                },
                Phase::Verifying => {
                    self.lock = None;
                    self.hook(ApplyStep::BetweenLocks).await;
                    match self.verify().await {
                        Ok(()) => return self.finish_applied(),
                        Err(Halt::AlreadyRunning) => return Err(ApplyError::AlreadyRunning),
                        Err(Halt::Failed(failure)) => {
                            self.relock()?;
                            self.turn_back(failure, Phase::MovingRestoredOut)?;
                        }
                    }
                }
                Phase::MovingRestoredOut => {
                    self.relock()?;
                    self.move_restored_out().await?;
                    self.enter(Phase::MovingLiveBack)?;
                }
                Phase::MovingLiveBack => {
                    self.relock()?;
                    self.move_live_back().await?;
                    return self.finish_rolled_back().await;
                }
            }
        }
    }

    /// Fixes what the swap replaces and adds, from `var/` as it is now, under the lock. A
    /// staging that is gone turns back with nothing moved.
    fn plan(&mut self) -> Result<(), ApplyError> {
        let staged = self.staged();
        let complete = journal::exists(&staged)?
            && self
                .pending
                .members
                .iter()
                .map(|member| journal::exists(&staged.join(member)))
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .all(|here| here);
        if !complete {
            self.pending.replaced.clear();
            self.pending.added.clear();
            self.pending.marker_added = false;
            return self.turn_back(
                Failure {
                    step: "swap".to_owned(),
                    error: STAGED_MISSING.to_owned(),
                },
                Phase::MovingLiveBack,
            );
        }
        let var = self.var().to_owned();
        let mut replaced = Vec::new();
        for name in LIVE_SET {
            if journal::exists(&var.join(name))? {
                replaced.push(name.to_owned());
            }
        }
        let mut counts = self.pending.sortie_files.unwrap_or(SortieFileCounts {
            add: 0,
            present: 0,
            conflict: 0,
            missing: 0,
        });
        (counts.add, counts.present, counts.conflict) = (0, 0, 0);
        let mut added = Vec::new();
        for member in self
            .pending
            .members
            .iter()
            .filter(|member| is_sortie(member))
        {
            let here = var.join(member);
            let found = if journal::exists(&here)? {
                let sha256 = stage::sha256_of(&mut fs::File::open(staged.join(member))?)?;
                stage::compare(&here, &sha256)
            } else {
                Here::Absent
            };
            match found {
                Here::Absent => {
                    counts.add += 1;
                    added.push(member.clone());
                }
                Here::Same => counts.present += 1,
                Here::Other => counts.conflict += 1,
            }
        }
        self.pending.replaced = replaced;
        self.pending.added = added;
        self.pending.marker_added = !journal::exists(&self.marker())?;
        self.pending.sortie_files = Some(counts);
        self.enter(Phase::MovingLiveOut)
    }

    /// The replaced set into the private `previous-<id>/`.
    async fn move_live_out(&mut self) -> std::io::Result<()> {
        let previous = self.previous();
        journal::private_dir(&previous)?;
        for name in self.pending.replaced.clone() {
            journal::move_if_there(&self.var().join(&name), &previous.join(&name), true)?;
            self.after_move().await;
        }
        Ok(())
    }

    /// The staged database, key and secrets, the sortie files `var/` lacked, and the marker
    /// that tells the archive check this archive came from a backup.
    async fn move_restored_in(&mut self) -> std::io::Result<()> {
        let staged = self.staged();
        let members: Vec<String> = self
            .pending
            .members
            .iter()
            .filter(|member| !is_sortie(member))
            .chain(&self.pending.added)
            .cloned()
            .collect();
        for member in members {
            journal::move_if_there(&staged.join(&member), &self.var().join(&member), false)?;
            self.after_move().await;
        }
        if self.pending.marker_added && !journal::exists(&self.marker())? {
            fs::create_dir_all(self.sorties())?;
            fs::File::create(self.marker())?.sync_all()?;
            self.after_move().await;
        }
        Ok(())
    }

    /// The restored set loads, opens, migrates and takes the floors and revocations of the set
    /// it replaces; then one audit row in the restored database.
    async fn verify(&mut self) -> Result<(), Halt> {
        let var = self.var().to_owned();
        match GcsIdentity::load_or_create(&var.join(KEY)) {
            Ok((identity, KeyOrigin::Loaded)) if identity.gcs_id() == self.pending.gcs_id => {}
            Ok((_, KeyOrigin::Loaded)) => return Err(failed("verify_key", "another gcs_id")),
            Ok((_, KeyOrigin::Created)) => return Err(failed("verify_key", "the key was missing")),
            Err(error) => return Err(failed("verify_key", error)),
        }
        self.after_verify_step().await;
        if self.pending.members.iter().any(|member| member == SECRETS)
            && let Err(error) = simi_secrets::Secrets::open(var.join(SECRETS))
        {
            return Err(failed("verify_secrets", error));
        }
        self.after_verify_step().await;
        let carried = self.carried().await?;
        self.after_verify_step().await;
        if !journal::exists(&var.join(DB)).unwrap_or(false) {
            return Err(failed("open_restored", "the restored database is missing"));
        }
        let store = match Store::open(&var.join(DB)) {
            Ok(store) => store,
            Err(StoreError::AlreadyRunning { .. }) => return Err(Halt::AlreadyRunning),
            Err(error) => return Err(failed("open_restored", error)),
        };
        let verified = self.carry_forward(&store, carried).await;
        let closed = store.close().await;
        verified?;
        closed.map_err(|error| failed("close_restored", error))?;
        self.after_verify_step().await;
        Ok(())
    }

    /// The replaced database's floors and revocations. None when it had no database.
    async fn carried(&mut self) -> Result<Carried, Halt> {
        if self.parts.fault == Some(ApplyFault::PreviousFloorsUnreadable) {
            return Err(failed(CARRY_FLOORS, "the previous floors are unreadable"));
        }
        let previous = self.previous();
        let db = previous.join(DB);
        if !journal::exists(&db).map_err(|error| failed(CARRY_FLOORS, error))? {
            return Ok(Carried::default());
        }
        let store = match Store::open(&db) {
            Ok(store) => store,
            Err(StoreError::AlreadyRunning { .. }) => return Err(Halt::AlreadyRunning),
            Err(error) => return Err(failed(CARRY_FLOORS, error)),
        };
        let read = async {
            let floors = LinkStore::new(store.clone())
                .load_signing_floors()
                .await
                .map_err(|_| failed(CARRY_FLOORS, "the previous floors are unreadable"))?;
            let revocations = store
                .read(|conn| {
                    let mut statement = conn.prepare(
                        "SELECT sha256, revoked_by, revoked_at, reason FROM model_revocations",
                    )?;
                    let rows = statement
                        .query_map([], |row| {
                            Ok(Revocation {
                                sha256: row.get(0)?,
                                revoked_by: row.get(1)?,
                                revoked_at: row.get(2)?,
                                reason: row.get(3)?,
                            })
                        })?
                        .collect::<simi_store::rusqlite::Result<Vec<_>>>()?;
                    Ok::<_, StoreError>(rows)
                })
                .await
                .map_err(|error| failed("carry_revocations", error))?;
            Ok(Carried {
                floors,
                revocations,
            })
        }
        .await;
        let closed = store.close().await;
        let carried = read?;
        closed.map_err(|error| failed(CARRY_FLOORS, error))?;
        blocking(move || keep_private(&previous))
            .await
            .map_err(|error| failed(CARRY_FLOORS, error))?;
        Ok(carried)
    }

    async fn carry_forward(&mut self, store: &Store, carried: Carried) -> Result<(), Halt> {
        store
            .migrate(self.parts.migrations)
            .await
            .map_err(|error| failed("open_restored", error))?;
        self.after_verify_step().await;
        let Carried {
            floors,
            revocations,
        } = carried;
        let links = LinkStore::new(store.clone());
        let saving = (links.clone(), floors.clone());
        blocking(move || saving.0.save(&saving.1, SigningSave::Durable)).await;
        self.after_verify_step().await;
        let restored = links
            .load_signing_floors()
            .await
            .map_err(|_| failed(CARRY_FLOORS, "the restored floors are unreadable"))?;
        if !covers(&restored, &floors) {
            return Err(failed(CARRY_FLOORS, "a restored floor stays lower"));
        }
        self.after_verify_step().await;
        store
            .write(Durability::Critical, move |tx| {
                for revocation in &revocations {
                    tx.execute(
                        "INSERT INTO model_revocations (sha256, revoked_by, revoked_at, reason)
                         SELECT ?1, ?2, ?3, ?4
                         WHERE EXISTS (
                             SELECT 1 FROM models WHERE sha256 = ?1 AND approval = 'approved')
                         ON CONFLICT (sha256) DO NOTHING",
                        (
                            &revocation.sha256,
                            &revocation.revoked_by,
                            revocation.revoked_at,
                            &revocation.reason,
                        ),
                    )?;
                }
                Ok::<_, StoreError>(())
            })
            .await
            .map_err(|error| failed("carry_revocations", error))?;
        self.after_verify_step().await;
        audit_once(store, &self.pending, APPLIED)
            .await
            .map_err(|error| failed("audit", error))?;
        self.after_verify_step().await;
        if self.parts.fault == Some(ApplyFault::AfterRestoredWrite) {
            return Err(failed(
                "verify",
                "a fault after the restored database wrote",
            ));
        }
        Ok(())
    }

    fn finish_applied(&self) -> Result<ApplyOutcome, ApplyError> {
        self.finish(Outcome::Applied)?;
        let restore = self.var().join(RESTORE_DIR);
        let kept = format!("previous-{}", self.id());
        for entry in fs::read_dir(&restore)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("previous-") && name != kept {
                journal::remove_dir(&entry.path())?;
            }
        }
        tracing::info!(restore_id = %self.id(), "restore applied");
        Ok(ApplyOutcome::Applied {
            restore_id: self.id().to_owned(),
        })
    }

    /// The restored database with its WAL, the key and the secrets into `failed-<id>/`, and the
    /// sortie files and marker the swap added out of `var/`. Nothing of the replaced set is in
    /// `var/` during this phase.
    async fn move_restored_out(&mut self) -> Result<(), ApplyError> {
        let failed = self.failed_dir();
        journal::private_dir(&failed)?;
        for name in RESTORED_SET {
            if journal::move_if_there(&self.var().join(name), &failed.join(name), true)? {
                self.after_rollback_step().await;
            }
        }
        let sorties = self.sorties();
        for member in self.pending.added.clone() {
            let file = self.var().join(&member);
            if journal::exists(&file)? {
                journal::remove_file(&file)?;
                journal::prune_empty_parents(&file, &sorties);
                self.after_rollback_step().await;
            }
        }
        if self.pending.marker_added && journal::exists(&self.marker())? {
            journal::remove_file(&self.marker())?;
            self.after_rollback_step().await;
        }
        Ok(())
    }

    async fn move_live_back(&mut self) -> Result<(), ApplyError> {
        let previous = self.previous();
        for name in self.pending.replaced.clone() {
            if journal::move_if_there(&previous.join(&name), &self.var().join(&name), false)? {
                self.after_rollback_step().await;
            }
        }
        Ok(())
    }

    /// One audit row in the database that is live again, then the journal ends.
    async fn finish_rolled_back(&mut self) -> Result<ApplyOutcome, ApplyError> {
        self.lock = None;
        let db = self.var().join(DB);
        if journal::exists(&db)? {
            let store = match Store::open(&db) {
                Ok(store) => store,
                Err(StoreError::AlreadyRunning { .. }) => return Err(ApplyError::AlreadyRunning),
                Err(error) => return Err(ApplyError::Io(std::io::Error::other(error))),
            };
            let audited = audit_once(&store, &self.pending, ROLLED_BACK).await;
            let closed = store.close().await;
            if let Err(error) = audited.and(closed) {
                tracing::error!(%error, "restore rollback not audited");
            }
        }
        self.finish(Outcome::RolledBack)?;
        journal::remove_dir(&self.failed_dir())?;
        tracing::warn!(restore_id = %self.id(), "restore rolled back; the previous set is live");
        Ok(ApplyOutcome::RolledBack {
            restore_id: self.id().to_owned(),
        })
    }

    /// `last.json`, then the journal goes, then the staging.
    fn finish(&self, outcome: Outcome) -> Result<(), ApplyError> {
        let restore = self.var().join(RESTORE_DIR);
        let failure = self.pending.failure.clone();
        journal::write_json(
            &restore.join(journal::LAST),
            &Last {
                restore_id: self.id().to_owned(),
                outcome,
                step: failure.as_ref().map(|failure| failure.step.clone()),
                error: failure.map(|failure| failure.error),
                sortie_files: self.pending.sortie_files,
                at_ms: system_ms(),
            },
        )?;
        journal::remove_file(&restore.join(PENDING))?;
        journal::sync_dir(&restore)?;
        journal::remove_dir(&self.staged())?;
        Ok(())
    }
}

fn is_sortie(member: &str) -> bool {
    member.starts_with("sorties/")
}

fn io_failure(step: &str, error: &std::io::Error) -> Failure {
    tracing::error!(step, %error, "restore swap failed");
    Failure {
        step: step.to_owned(),
        error: error.to_string(),
    }
}

/// Every floor of `previous` is in `restored`, at least as high.
fn covers(restored: &SigningFloors, previous: &SigningFloors) -> bool {
    previous.streams.iter().all(|(stream, floor)| {
        restored
            .streams
            .get(stream)
            .is_some_and(|kept| kept >= floor)
    }) && previous.beacons.iter().all(|(sysid, floor)| {
        restored
            .beacons
            .get(sysid)
            .is_some_and(|kept| kept >= floor)
    })
}

/// One row of `kind` for this restore, however often the apply runs.
async fn audit_once(
    store: &Store,
    pending: &Pending,
    kind: &'static str,
) -> Result<(), StoreError> {
    let params = serde_json::json!({
        "restore_id": pending.restore_id,
        "source": pending.source,
        "run_id": pending.run_id,
        "gcs_id": pending.gcs_id,
        "snapshot_at_ms": pending.snapshot_at_ms,
        "sortie_files": pending.sortie_files,
        "failure": pending.failure.as_ref().map(|failure| BTreeMap::from([
            ("step", failure.step.clone()),
            ("error", failure.error.clone()),
        ])),
    })
    .to_string();
    let (actor, target) = (pending.actor.clone(), pending.restore_id.clone());
    store
        .write(Durability::Critical, move |tx| {
            tx.execute(
                "INSERT INTO audit_events (actor, kind, target, params_json, result)
                 SELECT ?1, ?2, ?3, ?4, 'accepted'
                 WHERE NOT EXISTS (SELECT 1 FROM audit_events WHERE kind = ?2 AND target = ?3)",
                (&actor, kind, &target, &params),
            )?;
            Ok::<_, StoreError>(())
        })
        .await
}

/// After the verify read the replaced database: no lock file of that read stays, and on Unix
/// every file there is 0600.
fn keep_private(previous: &Path) -> std::io::Result<()> {
    journal::remove_file(&previous.join("gcs.lock"))?;
    journal::remove_file(&previous.join("gcs.pid"))?;
    for entry in fs::read_dir(previous)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            journal::make_private_file(&entry.path())?;
        }
    }
    Ok(())
}
