//! The `retrieval_jobs` table: planning a start, reading jobs back, and pruning finished ones.

use std::collections::{BTreeMap, HashSet};
use std::num::NonZeroU64;

use ops_api::Sysid;
use simi_store::StoreError;
use simi_store::rusqlite::{Connection, OptionalExtension as _, Transaction, params};

use super::{Job, OPEN_STATES, Plan, RetrievalReason, RetrievalState, RetrievalTrigger};
use crate::index::{self, DeviceId, EndReason, Holding, SortieFile, SortieId, SortieKey};
use crate::listing::OfferedSortie;
use crate::{RecordOrigin, RecordsError};

/// Finished jobs kept, newest first, and the longest any is kept.
const KEEP_FINISHED: i64 = 1000;
const KEEP_FINISHED_MS: i64 = 90 * 24 * 60 * 60 * 1000;

/// Whether a start for `offer` resumes `job` instead of superseding it: the same generation, with
/// every file of the job still offered as it was.
pub(super) fn resumes(job: &Job, offer: &OfferedSortie) -> bool {
    let offered: HashSet<&SortieFile> = offer.files.iter().collect();
    job.generation == offer.generation && job.files.iter().all(|file| offered.contains(file))
}

/// Whether the auto watcher resumes its own open landing job of the listed generation: only when a
/// retry may cure what stopped it.
pub(crate) fn landing_resumes(state: RetrievalState, reason: Option<RetrievalReason>) -> bool {
    use RetrievalReason as R;
    match state {
        // Seen under the start's slot, so no task runs it.
        RetrievalState::Running => true,
        // The arm that paused it is over.
        RetrievalState::PausedArmed => true,
        // A person paused it, so it is theirs.
        RetrievalState::Paused => false,
        RetrievalState::Interrupted => {
            matches!(reason, Some(R::GcsRestarted | R::CompanionUnreachable))
        }
        // A full disk may have room now, a status error may pass, a truncated answer is asked
        // again, and the listing just proved the device is paired to the listed sysid. A hash
        // mismatch or another device's answer waits for a person.
        RetrievalState::Failed => matches!(
            reason,
            Some(R::ArchiveWriteFailed | R::CompanionFailed | R::ChunkInvalid | R::DeviceChanged)
        ),
        RetrievalState::Verified | RetrievalState::Cancelled | RetrievalState::Superseded => false,
    }
}

/// Whether a person started, widened or cancelled any job of the sortie, at any generation, or
/// deleted it from the archive.
pub(super) fn person_owned(conn: &Connection, key: &SortieKey) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM retrieval_jobs WHERE device_id = ?1 AND sortie_id = ?2
             AND (trigger = 'manual' OR state = 'cancelled'))
         OR EXISTS (SELECT 1 FROM sortie_deletions WHERE device_id = ?1 AND sortie_id = ?2)",
        params![key.device.as_str(), key.sortie.as_str()],
        |row| row.get(0),
    )?)
}

/// The sortie's newest job a person started, widened or cancelled.
pub(super) fn newest_person_job(
    conn: &Connection,
    key: &SortieKey,
) -> Result<Option<Job>, StoreError> {
    conn.query_row(
        &format!(
            "{SELECT_JOBS} WHERE device_id = ?1 AND sortie_id = ?2
                 AND (trigger = 'manual' OR state = 'cancelled') ORDER BY id DESC LIMIT 1"
        ),
        params![key.device.as_str(), key.sortie.as_str()],
        job_row,
    )
    .optional()?
    .transpose()
}

/// Resumes the sortie's open job when it is for the offered generation and files, or replaces it
/// with a new one. The job fetches what was asked, what the open job fetches, and what the index
/// already holds of this generation, so the index row it writes loses nothing. The id of the open
/// job it superseded and its generation go with it. A generation older than the indexed one is refused: its job
/// would replace the archive's newer files with older ones.
///
/// A resume writes the starter's sysid, as the device may have been paired anew, and a person's
/// resume makes the job `manual`. A landing start never takes a sortie a person owns, and resumes
/// its open job of this generation only when [`landing_resumes`] allows.
#[expect(clippy::too_many_arguments, reason = "one start's facts, used once")]
pub(super) fn plan_job(
    tx: &Transaction<'_>,
    key: &SortieKey,
    sysid: Sysid,
    origin: RecordOrigin,
    trigger: RetrievalTrigger,
    offer: &OfferedSortie,
    chosen: &[SortieFile],
    now: i64,
) -> Result<Plan, RecordsError> {
    if trigger.is_automatic() && person_owned(tx, key)? {
        return Ok(Plan::PersonOwned);
    }
    let offered: BTreeMap<&str, &SortieFile> = offer
        .files
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect();
    let still_offered = |file: &&SortieFile| offered.get(file.path.as_str()) == Some(file);
    let mut wanted: BTreeMap<String, SortieFile> = chosen
        .iter()
        .map(|file| (file.path.clone(), file.clone()))
        .collect();
    if let Some(held) = index::get(tx, key)? {
        if held.row.generation > offer.generation {
            return Err(RecordsError::GenerationRegressed {
                held: held.row.generation.get(),
                offered: offer.generation.get(),
            });
        }
        if held.row.generation == offer.generation {
            for file in held.files.iter().filter(still_offered) {
                wanted.insert(file.path.clone(), file.clone());
            }
        }
    }
    // The caller holds the sortie's slot, so a `running` row here has no task: its last state
    // write failed. It resumes like any open job.
    let open = open_job(tx, key)?;
    let resumable = open.as_ref().filter(|job| resumes(job, offer));
    if trigger.is_automatic()
        && let Some(job) = resumable
        && !landing_resumes(job.state, job.reason)
    {
        return Ok(Plan::NotResumable);
    }
    if let Some(job) = resumable {
        for file in &job.files {
            wanted.insert(file.path.clone(), file.clone());
        }
    }
    let files: Vec<SortieFile> = wanted.into_values().collect();
    let holding = if files.len() == offer.files.len() {
        Holding::All
    } else {
        Holding::Some
    };
    let total_bytes: u64 = files.iter().map(|file| file.bytes).sum();
    let files_json = serde_json::to_string(&files).map_err(|_| RecordsError::Storage)?;
    let mut superseded = None;
    let id = match (resumable, &open) {
        (Some(job), _) => {
            tx.execute(
                "UPDATE retrieval_jobs SET state = 'running', reason = NULL, holding = ?2,
                     files_json = ?3, total_bytes = ?4, updated_at_ms = ?5, sysid = ?6,
                     trigger = CASE WHEN ?7 = 'manual' THEN 'manual' ELSE trigger END
                 WHERE id = ?1",
                params![
                    job.id,
                    holding.as_str(),
                    files_json,
                    to_i64(total_bytes),
                    now,
                    sysid.get(),
                    trigger.as_str(),
                ],
            )
            .map_err(StoreError::from)?;
            job.id
        }
        (None, open) => {
            if let Some(old) = open {
                let reason = if offer.generation > old.generation {
                    RetrievalReason::NewerGeneration
                } else {
                    RetrievalReason::SortieChanged
                };
                tx.execute(
                    "UPDATE retrieval_jobs SET state = 'superseded', reason = ?3,
                         updated_at_ms = ?2 WHERE id = ?1",
                    params![old.id, now, reason.as_str()],
                )
                .map_err(StoreError::from)?;
                superseded = Some((old.id, old.generation));
            }
            tx.execute(
                "INSERT INTO retrieval_jobs (device_id, sortie_id, sysid, generation, origin,
                     armed_at_ms, disarmed_at_ms, end_reason, holding, files_json, total_bytes,
                     state, created_at_ms, updated_at_ms, trigger)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'running', ?12, ?12, ?13)",
                params![
                    key.device.as_str(),
                    key.sortie.as_str(),
                    sysid.get(),
                    index::generation_column(offer.generation)?,
                    origin.as_str(),
                    offer.armed_at_ms,
                    offer.disarmed_at_ms,
                    offer.end.as_str(),
                    holding.as_str(),
                    files_json,
                    to_i64(total_bytes),
                    now,
                    trigger.as_str(),
                ],
            )
            .map_err(StoreError::from)?;
            tx.last_insert_rowid()
        }
    };
    let job = load(tx, id)?.ok_or(RecordsError::Storage)?;
    Ok(Plan::Job { job, superseded })
}

/// Every generation that the index or an open job names for a sortie sharing `key`'s directory,
/// where a volume that folds ASCII case puts them all.
pub(super) fn directory_generations(
    conn: &Connection,
    key: &SortieKey,
) -> Result<Vec<NonZeroU64>, StoreError> {
    let mut statement = conn.prepare(&format!(
        "SELECT generation FROM sorties
             WHERE device_id = ?1 COLLATE NOCASE AND sortie_id = ?2 COLLATE NOCASE
         UNION SELECT generation FROM retrieval_jobs
             WHERE device_id = ?1 COLLATE NOCASE AND sortie_id = ?2 COLLATE NOCASE
                 AND state IN {OPEN_STATES}"
    ))?;
    let rows = statement.query_map(params![key.device.as_str(), key.sortie.as_str()], |row| {
        row.get::<_, i64>(0)
    })?;
    let mut generations = Vec::new();
    for row in rows {
        let generation = u64::try_from(row?)
            .ok()
            .and_then(NonZeroU64::new)
            .ok_or_else(|| corrupt("generation"))?;
        generations.push(generation);
    }
    Ok(generations)
}

/// The newest row of each sortie a person started, widened or cancelled. It marks the sortie as
/// theirs for the auto watcher, so it is never pruned.
const PERSON_OWNED: &str = "SELECT MAX(id) FROM retrieval_jobs
    WHERE trigger = 'manual' OR state = 'cancelled' GROUP BY device_id, sortie_id";

/// Drops finished jobs past the newest [`KEEP_FINISHED`] by id and older than [`KEEP_FINISHED_MS`].
/// Ids only grow, so a clock stepped back never ranks a new job below old ones. The newest
/// person-owned row of each sortie stays and does not count.
pub(super) fn prune(tx: &Transaction<'_>, now: i64) -> Result<(), StoreError> {
    tx.execute(
        &format!(
            "DELETE FROM retrieval_jobs WHERE state NOT IN {OPEN_STATES}
                 AND id NOT IN ({PERSON_OWNED})
                 AND (updated_at_ms < ?1
                     OR id NOT IN (SELECT id FROM retrieval_jobs WHERE state NOT IN {OPEN_STATES}
                         AND id NOT IN ({PERSON_OWNED})
                         ORDER BY id DESC LIMIT ?2))"
        ),
        params![now - KEEP_FINISHED_MS, KEEP_FINISHED],
    )?;
    Ok(())
}

const SELECT_JOBS: &str = "SELECT id, device_id, sortie_id, sysid, generation, origin, armed_at_ms,
    disarmed_at_ms, end_reason, holding, files_json, total_bytes, received_bytes, state, reason,
    created_at_ms, updated_at_ms, trigger FROM retrieval_jobs";

pub(super) fn load(conn: &Connection, id: i64) -> Result<Option<Job>, StoreError> {
    conn.query_row(&format!("{SELECT_JOBS} WHERE id = ?1"), [id], job_row)
        .optional()?
        .transpose()
}

pub(super) fn open_job(conn: &Connection, key: &SortieKey) -> Result<Option<Job>, StoreError> {
    conn.query_row(
        &format!(
            "{SELECT_JOBS} WHERE device_id = ?1 AND sortie_id = ?2 AND state IN {OPEN_STATES}"
        ),
        params![key.device.as_str(), key.sortie.as_str()],
        job_row,
    )
    .optional()?
    .transpose()
}

/// Every open landing job of the device's sorties.
pub(super) fn open_landing_jobs(
    conn: &Connection,
    device: &DeviceId,
) -> Result<Vec<Job>, StoreError> {
    let mut statement = conn.prepare(&format!(
        "{SELECT_JOBS} WHERE device_id = ?1 AND trigger = 'landing' AND state IN {OPEN_STATES}"
    ))?;
    let rows = statement.query_map([device.as_str()], job_row)?;
    let mut jobs = Vec::new();
    for row in rows {
        jobs.push(row??);
    }
    Ok(jobs)
}

/// Sets the sortie's job `id` `superseded` for `reason` while it is an open landing job. A
/// sortie a person owns is left as it is. `None` when nothing changed.
pub(super) fn close_landing(
    tx: &Transaction<'_>,
    key: &SortieKey,
    id: i64,
    reason: RetrievalReason,
    now: i64,
) -> Result<Option<Job>, StoreError> {
    if person_owned(tx, key)? {
        return Ok(None);
    }
    let changed = tx.execute(
        &format!(
            "UPDATE retrieval_jobs SET state = 'superseded', reason = ?2, updated_at_ms = ?3
                 WHERE id = ?1 AND device_id = ?4 AND sortie_id = ?5 AND trigger = 'landing'
                     AND state IN {OPEN_STATES}"
        ),
        params![
            id,
            reason.as_str(),
            now,
            key.device.as_str(),
            key.sortie.as_str()
        ],
    )?;
    if changed == 0 {
        return Ok(None);
    }
    load(tx, id)
}

/// Cancels every open job of the sortie for its deletion, and returns them as stored now.
pub(super) fn cancel_for_deletion(
    tx: &Transaction<'_>,
    key: &SortieKey,
    now: i64,
) -> Result<Vec<Job>, StoreError> {
    let mut statement = tx.prepare(&format!(
        "{SELECT_JOBS} WHERE device_id = ?1 AND sortie_id = ?2 AND state IN {OPEN_STATES}"
    ))?;
    let rows = statement.query_map(params![key.device.as_str(), key.sortie.as_str()], job_row)?;
    let mut open = Vec::new();
    for row in rows {
        open.push(row??);
    }
    let mut cancelled = Vec::new();
    for mut job in open {
        tx.execute(
            "UPDATE retrieval_jobs SET state = 'cancelled', reason = ?2, updated_at_ms = ?3
                 WHERE id = ?1",
            params![job.id, RetrievalReason::SortieDeleted.as_str(), now],
        )?;
        job.state = RetrievalState::Cancelled;
        job.reason = Some(RetrievalReason::SortieDeleted);
        job.updated_at_ms = now;
        cancelled.push(job);
    }
    if !cancelled.is_empty() {
        prune(tx, now)?;
    }
    Ok(cancelled)
}

/// Every job a person can still resume.
pub(super) fn open_jobs(conn: &Connection) -> Result<Vec<Job>, StoreError> {
    let mut statement = conn.prepare(&format!("{SELECT_JOBS} WHERE state IN {OPEN_STATES}"))?;
    let rows = statement.query_map([], job_row)?;
    let mut jobs = Vec::new();
    for row in rows {
        jobs.push(row??);
    }
    Ok(jobs)
}

pub(super) fn select(
    conn: &Connection,
    sysid: Option<u8>,
    state: Option<RetrievalState>,
    before: Option<i64>,
    limit: u32,
) -> Result<Vec<Job>, StoreError> {
    let mut statement = conn.prepare(&format!(
        "{SELECT_JOBS} WHERE (?1 IS NULL OR sysid = ?1) AND (?2 IS NULL OR state = ?2)
             AND (?3 IS NULL OR id < ?3) ORDER BY id DESC LIMIT ?4"
    ))?;
    let rows = statement.query_map(
        params![sysid, state.map(RetrievalState::as_str), before, limit],
        job_row,
    )?;
    let mut jobs = Vec::new();
    for row in rows {
        jobs.push(row??);
    }
    Ok(jobs)
}

/// A row, or the column this build cannot read.
pub(super) fn job_row(
    raw: &simi_store::rusqlite::Row<'_>,
) -> simi_store::rusqlite::Result<Result<Job, StoreError>> {
    let text = |index: usize| raw.get::<_, String>(index);
    let read = (|| -> Result<Job, &'static str> {
        let key = SortieKey {
            device: DeviceId::parse(&text(1).map_err(|_| "device_id")?).ok_or("device_id")?,
            sortie: SortieId::parse(&text(2).map_err(|_| "sortie_id")?).ok_or("sortie_id")?,
        };
        let count = |index: usize, column: &'static str| {
            raw.get::<_, i64>(index)
                .ok()
                .and_then(|value| u64::try_from(value).ok())
                .ok_or(column)
        };
        Ok(Job {
            id: raw.get(0).map_err(|_| "id")?,
            key,
            sysid: raw
                .get::<_, u8>(3)
                .ok()
                .and_then(Sysid::new)
                .ok_or("sysid")?,
            generation: NonZeroU64::new(count(4, "generation")?).ok_or("generation")?,
            origin: RecordOrigin::parse(&text(5).map_err(|_| "origin")?).ok_or("origin")?,
            armed_at_ms: raw.get(6).map_err(|_| "armed_at_ms")?,
            disarmed_at_ms: raw.get(7).map_err(|_| "disarmed_at_ms")?,
            end: EndReason::parse(&text(8).map_err(|_| "end_reason")?).ok_or("end_reason")?,
            holding: Holding::parse(&text(9).map_err(|_| "holding")?).ok_or("holding")?,
            files: serde_json::from_str(&text(10).map_err(|_| "files_json")?)
                .map_err(|_| "files_json")?,
            total_bytes: count(11, "total_bytes")?,
            received_bytes: count(12, "received_bytes")?,
            state: RetrievalState::parse(&text(13).map_err(|_| "state")?).ok_or("state")?,
            reason: match raw.get::<_, Option<String>>(14).map_err(|_| "reason")? {
                Some(reason) => Some(RetrievalReason::parse(&reason).ok_or("reason")?),
                None => None,
            },
            created_at_ms: raw.get(15).map_err(|_| "created_at_ms")?,
            updated_at_ms: raw.get(16).map_err(|_| "updated_at_ms")?,
            trigger: RetrievalTrigger::parse(&text(17).map_err(|_| "trigger")?).ok_or("trigger")?,
        })
    })();
    Ok(read.map_err(corrupt))
}

pub(super) fn corrupt(column: &'static str) -> StoreError {
    StoreError::from(simi_store::rusqlite::Error::FromSqlConversionFailure(
        0,
        simi_store::rusqlite::types::Type::Text,
        format!("retrieval_jobs.{column} holds a value this build does not read").into(),
    ))
}

pub(super) fn to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}
