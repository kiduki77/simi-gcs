//! The engine's tables. Every job state change is a compare-and-set on the
//! state it changes from, and writes a `job_events` row in the same
//! transaction.

use ops_api::Sysid;
use simi_store::StoreError;
use simi_store::rusqlite::{self, Connection, OptionalExtension, Row, Transaction, params};

use crate::model::{
    ActivationHold, CancelResult, HaltReason, HoldReason, Job, JobId, JobState, Rollout, RolloutId,
    RolloutPolicy, Strategy,
};
use crate::views::JobEvent;

fn conversion(at: usize, message: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(at, rusqlite::types::Type::Text, message.into())
}

fn json<T: serde::de::DeserializeOwned>(row: &Row<'_>, at: usize) -> rusqlite::Result<T> {
    let text: String = row.get(at)?;
    serde_json::from_str(&text).map_err(|error| conversion(at, error.to_string()))
}

fn word<T>(row: &Row<'_>, at: usize, parse: fn(&str) -> Option<T>) -> rusqlite::Result<T> {
    let text: String = row.get(at)?;
    parse(&text).ok_or_else(|| conversion(at, format!("unknown word {text}")))
}

fn optional_word<T>(
    row: &Row<'_>,
    at: usize,
    parse: fn(&str) -> Option<T>,
) -> rusqlite::Result<Option<T>> {
    match row.get::<_, Option<String>>(at)? {
        None => Ok(None),
        Some(_) => word(row, at, parse).map(Some),
    }
}

fn unsigned(row: &Row<'_>, at: usize) -> rusqlite::Result<u32> {
    let value: i64 = row.get(at)?;
    u32::try_from(value).map_err(|_| conversion(at, format!("{value} out of range")))
}

const ROLLOUT_COLUMNS: &str = "id, kind, strategy, max_concurrent, max_failures, scheduled_at, \
     released_wave, failures_acknowledged, halted_at, halt_reason, created_by, created_at, \
     paused_at, canceled_at";

fn rollout_row(row: &Row<'_>) -> rusqlite::Result<Rollout> {
    let strategy: Strategy = json(row, 2)?;
    let max_concurrent = std::num::NonZeroU32::new(unsigned(row, 3)?)
        .ok_or_else(|| conversion(3, "max_concurrent 0".into()))?;
    let halted_at: Option<i64> = row.get(8)?;
    let halt_reason = optional_word(row, 9, HaltReason::parse)?;
    Ok(Rollout {
        id: RolloutId::from_db(row.get(0)?),
        kind: row.get(1)?,
        policy: RolloutPolicy {
            strategy,
            max_concurrent,
            max_failures: unsigned(row, 4)?,
            scheduled_at: row.get(5)?,
        },
        released_wave: unsigned(row, 6)?,
        failures_acknowledged: unsigned(row, 7)?,
        halted: halted_at.zip(halt_reason),
        paused_at: row.get(12)?,
        canceled_at: row.get(13)?,
        created_by: row.get(10)?,
        created_at: row.get(11)?,
    })
}

const JOB_COLUMNS: &str = "jobs.id, jobs.rollout_id, jobs.kind, jobs.sysid, jobs.wave, \
     jobs.target, jobs.payload, jobs.artifacts, jobs.base_url, jobs.state, jobs.hold_reason, \
     jobs.holds_slot, jobs.word, jobs.reason, jobs.detail, jobs.created_at, jobs.updated_at, \
     jobs.finished_at, jobs.activation_hold, jobs.cancel_request, jobs.abandon_note, \
     jobs.retry_of, jobs.staged, jobs.activate_requested_at";

fn job_row(row: &Row<'_>) -> rusqlite::Result<Job> {
    let sysid: u8 = row.get(3)?;
    Ok(Job {
        id: JobId::from_db(row.get(0)?),
        rollout: RolloutId::from_db(row.get(1)?),
        kind: row.get(2)?,
        sysid: Sysid::new(sysid).ok_or_else(|| conversion(3, "sysid 0".into()))?,
        wave: unsigned(row, 4)?,
        transfer: json(row, 5)?,
        payload: json(row, 6)?,
        artifacts: json(row, 7)?,
        base_url: row.get(8)?,
        state: word(row, 9, JobState::parse)?,
        hold: optional_word(row, 10, HoldReason::parse)?,
        activation_hold: optional_word(row, 18, ActivationHold::parse)?,
        holds_slot: row.get(11)?,
        word: row.get(12)?,
        reason: row.get(13)?,
        detail: row.get(14)?,
        cancel: optional_word(row, 19, CancelResult::parse)?,
        abandon_note: row.get(20)?,
        retry_of: row.get::<_, Option<String>>(21)?.map(JobId::from_db),
        staged: row.get(22)?,
        activate_requested_at: row.get(23)?,
        created_at: row.get(15)?,
        updated_at: row.get(16)?,
        finished_at: row.get(17)?,
    })
}

fn to_json<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("engine shapes serialize")
}

/// The sysids among `sysids` that already run an unfinished job.
pub fn busy(conn: &Connection, sysids: &[Sysid]) -> Result<Vec<Sysid>, StoreError> {
    let mut statement = conn.prepare(
        "SELECT 1 FROM jobs WHERE sysid = ?1 AND state IN ('queued', 'dispatching', 'running')",
    )?;
    let mut busy = Vec::new();
    for &sysid in sysids {
        if statement.exists([sysid.get()])? {
            busy.push(sysid);
        }
    }
    Ok(busy)
}

/// Jobs not yet finished (`queued`, `dispatching`, `running`) whose artifacts include one with
/// this sha256, or whose payload names it as `model_sha256` (a `.dxmodel` deploy sends files
/// derived from the package, never the package itself).
pub fn open_jobs_with_artifact(
    conn: &Connection,
    sha256: &str,
) -> Result<Vec<(JobId, RolloutId, Sysid)>, StoreError> {
    let mut statement = conn.prepare(
        "SELECT jobs.id, jobs.rollout_id, jobs.sysid FROM jobs
         WHERE jobs.state IN ('queued', 'dispatching', 'running')
           AND (json_extract(jobs.payload, '$.model_sha256') = ?1
                OR EXISTS (SELECT 1 FROM json_each(jobs.artifacts)
                           WHERE json_extract(json_each.value, '$.sha256') = ?1))
         ORDER BY jobs.created_at, jobs.id",
    )?;
    let rows = statement.query_map([sha256], |row| {
        let sysid: u8 = row.get(2)?;
        Ok((
            JobId::from_db(row.get(0)?),
            RolloutId::from_db(row.get(1)?),
            Sysid::new(sysid).ok_or_else(|| conversion(2, "sysid 0".into()))?,
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn insert_rollout(
    tx: &Transaction<'_>,
    rollout: &Rollout,
    jobs: &[Job],
) -> Result<(), StoreError> {
    tx.execute(
        &format!("INSERT INTO rollouts ({ROLLOUT_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, NULL, ?9, ?10, NULL, NULL)"),
        params![
            rollout.id.as_str(),
            rollout.kind,
            to_json(&rollout.policy.strategy),
            rollout.policy.max_concurrent.get(),
            rollout.policy.max_failures,
            rollout.policy.scheduled_at,
            rollout.released_wave,
            rollout.failures_acknowledged,
            rollout.created_by,
            rollout.created_at,
        ],
    )?;
    let mut insert = tx.prepare(
        "INSERT INTO jobs (id, rollout_id, kind, sysid, wave, position, target, payload, artifacts, \
         state, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'queued', ?10, ?10)",
    )?;
    for (position, job) in jobs.iter().enumerate() {
        insert.execute(params![
            job.id.as_str(),
            rollout.id.as_str(),
            job.kind,
            job.sysid.get(),
            job.wave,
            i64::try_from(position).unwrap_or(i64::MAX),
            to_json(&job.transfer),
            to_json(&job.payload),
            to_json(&job.artifacts),
            job.created_at,
        ])?;
        event(tx, job, None, JobState::Queued, job.created_at)?;
    }
    Ok(())
}

fn event(
    tx: &Transaction<'_>,
    job: &Job,
    from: Option<JobState>,
    to: JobState,
    at: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO job_events (job_id, sysid, at, from_state, to_state, word, reason) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            job.id.as_str(),
            job.sysid.get(),
            at,
            from.map(JobState::as_str),
            to.as_str(),
            job.word,
            job.reason,
        ],
    )?;
    Ok(())
}

pub fn rollout(
    conn: &Connection,
    id: &RolloutId,
) -> Result<Option<(Rollout, Vec<Job>)>, StoreError> {
    let Some(rollout) = conn
        .query_row(
            &format!("SELECT {ROLLOUT_COLUMNS} FROM rollouts WHERE id = ?1"),
            [id.as_str()],
            rollout_row,
        )
        .optional()?
    else {
        return Ok(None);
    };
    let jobs = jobs_of(conn, id)?;
    Ok(Some((rollout, jobs)))
}

fn jobs_of(conn: &Connection, id: &RolloutId) -> Result<Vec<Job>, StoreError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {JOB_COLUMNS} FROM jobs WHERE rollout_id = ?1 ORDER BY position, rowid"
    ))?;
    let jobs = statement
        .query_map([id.as_str()], job_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(jobs)
}

/// Rollouts with at least one unfinished job, oldest first.
pub fn open_rollouts(conn: &Connection) -> Result<Vec<(Rollout, Vec<Job>)>, StoreError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {ROLLOUT_COLUMNS} FROM rollouts WHERE id IN \
         (SELECT rollout_id FROM jobs WHERE state IN ('queued', 'dispatching', 'running')) \
         ORDER BY created_at, id"
    ))?;
    let rollouts = statement
        .query_map([], rollout_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rollouts
        .into_iter()
        .map(|rollout| {
            let jobs = jobs_of(conn, &rollout.id)?;
            Ok((rollout, jobs))
        })
        .collect()
}

pub fn job(conn: &Connection, id: &JobId) -> Result<Option<Job>, StoreError> {
    Ok(conn
        .query_row(
            &format!("SELECT {JOB_COLUMNS} FROM jobs WHERE id = ?1"),
            [id.as_str()],
            job_row,
        )
        .optional()?)
}

/// Each vehicle's newest jobs of `kinds`, at most `per_vehicle` of each vehicle, by sysid and
/// newest first.
pub fn newest_jobs(
    conn: &Connection,
    kinds: &[&str],
    per_vehicle: u32,
) -> Result<Vec<Job>, StoreError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {JOB_COLUMNS} FROM (
             SELECT *, ROW_NUMBER() OVER (PARTITION BY sysid ORDER BY created_at DESC, id DESC) AS n
             FROM jobs WHERE kind IN (SELECT value FROM json_each(?1))
         ) AS jobs
         WHERE n <= ?2 ORDER BY sysid, created_at DESC, id DESC"
    ))?;
    let jobs = statement
        .query_map((to_json(&kinds), per_vehicle), job_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(jobs)
}

/// Jobs a vehicle had taken, or was being sent, when the GCS stopped.
pub fn sent_jobs(conn: &Connection) -> Result<Vec<Job>, StoreError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {JOB_COLUMNS} FROM jobs WHERE state IN ('dispatching', 'running') ORDER BY created_at"
    ))?;
    let jobs = statement
        .query_map([], job_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(jobs)
}

/// Writes `job` (already carrying its new fields) if its state is still
/// `from`. A terminal state also ends its tickets. `false` when another
/// writer moved the job first. An admin's activate request is never written from `job`: the
/// route and a pause write it, and a move out of `running` clears it with `staged`.
pub fn transition(
    tx: &Transaction<'_>,
    from: JobState,
    job: &Job,
    now: i64,
) -> Result<bool, StoreError> {
    let changed = tx.execute(
        "UPDATE jobs SET state = ?1, hold_reason = ?2, holds_slot = ?3, word = ?4, reason = ?5, \
         detail = ?6, base_url = ?7, updated_at = ?8, finished_at = ?9, activation_hold = ?12, \
         staged = ?13, activate_requested_at = CASE WHEN ?1 = 'running' \
         THEN activate_requested_at END \
         WHERE id = ?10 AND state = ?11",
        params![
            job.state.as_str(),
            job.hold.map(HoldReason::as_str),
            job.holds_slot,
            job.word,
            job.reason,
            job.detail,
            job.base_url,
            now,
            job.finished_at,
            job.id.as_str(),
            from.as_str(),
            job.activation_hold.map(ActivationHold::as_str),
            job.staged && job.state == JobState::Running,
        ],
    )?;
    if changed == 0 {
        return Ok(false);
    }
    if from != job.state {
        event(tx, job, Some(from), job.state, now)?;
    }
    if job.state.is_terminal() {
        tx.execute("DELETE FROM tickets WHERE job_id = ?1", [job.id.as_str()])?;
    }
    Ok(true)
}

/// Ends the tickets a job was sent with, once the vehicle refused the send.
pub fn delete_tickets(tx: &Transaction<'_>, job: &JobId) -> Result<(), StoreError> {
    tx.execute("DELETE FROM tickets WHERE job_id = ?1", [job.as_str()])?;
    Ok(())
}

pub fn set_hold(
    tx: &Transaction<'_>,
    id: &JobId,
    hold: Option<HoldReason>,
    now: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE jobs SET hold_reason = ?1, updated_at = ?2 WHERE id = ?3 AND state = 'queued'",
        params![hold.map(HoldReason::as_str), now, id.as_str()],
    )?;
    Ok(())
}

pub fn release(tx: &Transaction<'_>, id: &RolloutId, wave: u32) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE rollouts SET released_wave = max(released_wave, ?1) WHERE id = ?2",
        params![wave, id.as_str()],
    )?;
    Ok(())
}

pub fn halt(
    tx: &Transaction<'_>,
    id: &RolloutId,
    reason: HaltReason,
    now: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE rollouts SET halted_at = ?1, halt_reason = ?2 WHERE id = ?3 AND halted_at IS NULL",
        params![now, reason.as_str(), id.as_str()],
    )?;
    Ok(())
}

/// Clears a halt, accepting the failures so far, and releases `wave`.
pub fn resume(
    tx: &Transaction<'_>,
    id: &RolloutId,
    acknowledged: u32,
    wave: Option<u32>,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE rollouts SET halted_at = NULL, halt_reason = NULL, failures_acknowledged = ?1, \
         released_wave = max(released_wave, coalesce(?2, released_wave)) WHERE id = ?3",
        params![acknowledged, wave, id.as_str()],
    )?;
    Ok(())
}

pub fn insert_ticket(
    tx: &Transaction<'_>,
    sha256: &str,
    job: &JobId,
    now: i64,
    expires_at: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO tickets (sha256, job_id, issued_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
        params![sha256, job.as_str(), now, expires_at],
    )?;
    Ok(())
}

/// The job an unexpired ticket was issued for.
pub fn ticket_job(conn: &Connection, sha256: &str, now: i64) -> Result<Option<Job>, StoreError> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {JOB_COLUMNS} FROM tickets JOIN jobs ON jobs.id = tickets.job_id \
                 WHERE tickets.sha256 = ?1 AND tickets.expires_at > ?2"
            ),
            params![sha256, now],
            job_row,
        )
        .optional()?)
}

/// Whether `id` ever went out to its vehicle, so a late request may still reach it.
pub fn ever_dispatched(conn: &Connection, id: &JobId) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT 1 FROM job_events WHERE job_id = ?1 AND to_state = 'dispatching' LIMIT 1",
        )?
        .exists([id.as_str()])?)
}

/// The cancel word a person's cancel or abandon of `job` records: `pending` once a send may
/// have reached the vehicle, else `unsent`.
pub fn cancel_word(conn: &Connection, job: &Job) -> Result<CancelResult, StoreError> {
    Ok(if ever_dispatched(conn, &job.id)? {
        CancelResult::Pending
    } else {
        CancelResult::Unsent
    })
}

/// Moves `id`'s cancel word from `from` to `to`. `false` when another writer changed it first.
pub fn set_cancel(
    tx: &Transaction<'_>,
    id: &JobId,
    from: Option<CancelResult>,
    to: CancelResult,
    now: i64,
) -> Result<bool, StoreError> {
    let changed = tx.execute(
        "UPDATE jobs SET cancel_request = ?1, updated_at = ?2 WHERE id = ?3 AND cancel_request IS ?4",
        params![
            to.as_str(),
            now,
            id.as_str(),
            from.map(CancelResult::as_str)
        ],
    )?;
    Ok(changed == 1)
}

/// The cancel word as the store has it, if the job is still in `state`.
fn stored_cancel(
    tx: &Transaction<'_>,
    id: &JobId,
    state: JobState,
) -> Result<Option<Option<CancelResult>>, StoreError> {
    let word: Option<Option<String>> = tx
        .query_row(
            "SELECT cancel_request FROM jobs WHERE id = ?1 AND state = ?2",
            params![id.as_str(), state.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(word.map(|word| word.as_deref().and_then(CancelResult::parse)))
}

/// Writes a sent `job` back to `queued`, or to `failed` after a refusal, like [`transition`]. A
/// job someone canceled since is never queued or failed for the vehicle's answer: it ends
/// `canceled` instead, keeping its cancel word, so it is never sent again. `None` when another
/// writer moved the job first.
pub fn transition_unless_canceled(
    tx: &Transaction<'_>,
    from: JobState,
    job: &Job,
    now: i64,
) -> Result<Option<Job>, StoreError> {
    let Some(cancel) = stored_cancel(tx, &job.id, from)? else {
        return Ok(None);
    };
    let mut moved = job.clone();
    moved.cancel = cancel;
    if cancel.is_some() && matches!(job.state, JobState::Queued | JobState::Failed) {
        moved.state = JobState::Canceled;
        moved.hold = None;
        moved.activation_hold = None;
        moved.holds_slot = false;
        moved.finished_at = Some(now);
    }
    if moved.state != JobState::Running {
        moved.staged = false;
        moved.activate_requested_at = None;
    }
    Ok(transition(tx, from, &moved, now)?.then_some(moved))
}

/// Takes a queued job for sending, unless its rollout is paused or canceled. Its vehicle gets
/// nothing new from a stopped rollout.
pub fn claim(tx: &Transaction<'_>, job: &Job, now: i64) -> Result<bool, StoreError> {
    let stopped: bool = tx.query_row(
        "SELECT paused_at IS NOT NULL OR canceled_at IS NOT NULL FROM rollouts WHERE id = ?1",
        [job.rollout.as_str()],
        |row| row.get(0),
    )?;
    if stopped {
        return Ok(false);
    }
    transition(tx, JobState::Queued, job, now)
}

/// The job, and its rollout, as the store has them now.
pub fn job_and_rollout(
    conn: &Connection,
    id: &JobId,
) -> Result<Option<(Job, Rollout)>, StoreError> {
    let Some(job) = job(conn, id)? else {
        return Ok(None);
    };
    let rollout = conn.query_row(
        &format!("SELECT {ROLLOUT_COLUMNS} FROM rollouts WHERE id = ?1"),
        [job.rollout.as_str()],
        rollout_row,
    )?;
    Ok(Some((job, rollout)))
}

/// Ends a job a person closed: `canceled` before it was sent, `abandoned` whatever its state.
/// The cancel word and the note are written after the state, so the table's checks hold at every
/// statement. `None` when another writer moved the job first.
pub fn close(
    tx: &Transaction<'_>,
    job: &Job,
    to: JobState,
    cancel: Option<CancelResult>,
    note: Option<&str>,
    now: i64,
) -> Result<Option<Job>, StoreError> {
    let mut closed = job.clone();
    closed.state = to;
    closed.hold = None;
    closed.activation_hold = None;
    closed.staged = false;
    closed.activate_requested_at = None;
    closed.holds_slot = false;
    closed.finished_at = Some(now);
    closed.updated_at = now;
    if to == JobState::Abandoned {
        closed.reason = Some("abandoned".to_owned());
    }
    if !transition(tx, job.state, &closed, now)? {
        return Ok(None);
    }
    tx.execute(
        "UPDATE jobs SET cancel_request = ?1, abandon_note = ?2 WHERE id = ?3",
        params![cancel.map(CancelResult::as_str), note, closed.id.as_str()],
    )?;
    closed.cancel = cancel;
    closed.abandon_note = note.map(str::to_owned);
    Ok(Some(closed))
}

pub fn set_paused(
    tx: &Transaction<'_>,
    id: &RolloutId,
    paused_at: Option<i64>,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE rollouts SET paused_at = ?1 WHERE id = ?2",
        params![paused_at, id.as_str()],
    )?;
    Ok(())
}

/// Clears every activate request of the rollout's jobs: a pause wins over a request made before
/// it.
pub fn clear_activate_requests(tx: &Transaction<'_>, id: &RolloutId) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE jobs SET activate_requested_at = NULL \
         WHERE rollout_id = ?1 AND activate_requested_at IS NOT NULL",
        [id.as_str()],
    )?;
    Ok(())
}

/// Records an admin's request to switch a prepared job, if it is still running and staged.
pub fn request_activate(tx: &Transaction<'_>, id: &JobId, now: i64) -> Result<bool, StoreError> {
    let changed = tx.execute(
        "UPDATE jobs SET activate_requested_at = ?1, updated_at = ?1 \
         WHERE id = ?2 AND state = 'running' AND staged = 1",
        params![now, id.as_str()],
    )?;
    Ok(changed == 1)
}

/// Inserts `retry`, a queued job that retries `of`: the same rollout, vehicle, wave, position,
/// target, payload and artifacts, under a new id.
pub fn insert_retry(tx: &Transaction<'_>, retry: &Job, of: &JobId) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO jobs (id, rollout_id, kind, sysid, wave, position, target, payload, artifacts, \
         state, created_at, updated_at, retry_of) \
         SELECT ?1, rollout_id, kind, sysid, wave, position, target, payload, artifacts, 'queued', \
         ?2, ?2, id FROM jobs WHERE id = ?3",
        params![retry.id.as_str(), retry.created_at, of.as_str()],
    )?;
    event(tx, retry, None, JobState::Queued, retry.created_at)
}

/// Whether `sysid` has a job of one of `kinds` inserted after `job`.
pub fn newer_job(
    conn: &Connection,
    job: &JobId,
    sysid: Sysid,
    kinds: &[&str],
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT 1 FROM jobs WHERE sysid = ?1 AND kind IN (SELECT value FROM json_each(?2)) \
             AND rowid > (SELECT rowid FROM jobs WHERE id = ?3) LIMIT 1",
        )?
        .exists(params![sysid.get(), to_json(&kinds), job.as_str()])?)
}

pub fn set_canceled(tx: &Transaction<'_>, id: &RolloutId, now: i64) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE rollouts SET canceled_at = coalesce(canceled_at, ?1) WHERE id = ?2",
        params![now, id.as_str()],
    )?;
    Ok(())
}

/// The newest [`EVENTS_SHOWN`] state changes of a job, oldest first.
pub fn job_events(conn: &Connection, id: &JobId) -> Result<Vec<JobEvent>, StoreError> {
    let mut statement = conn.prepare(
        "SELECT at, from_state, to_state, word, reason FROM \
         (SELECT id, at, from_state, to_state, word, reason FROM job_events WHERE job_id = ?1 \
          ORDER BY id DESC LIMIT ?2) ORDER BY id",
    )?;
    let events = statement
        .query_map(params![id.as_str(), EVENTS_SHOWN], |row| {
            Ok(JobEvent {
                at: row.get(0)?,
                from: optional_word(row, 1, JobState::parse)?,
                to: word(row, 2, JobState::parse)?,
                word: row.get(3)?,
                reason: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(events)
}

/// Events a job detail shows at most.
pub const EVENTS_SHOWN: i64 = 500;

/// A rollout is open while a job of it runs, or, once canceled, while a cancel of one is
/// unanswered: its status is neither `finished` nor `canceled`.
const OPEN: &str = "EXISTS (SELECT 1 FROM jobs WHERE jobs.rollout_id = rollouts.id AND \
     (jobs.state IN ('queued', 'dispatching', 'running') \
      OR (rollouts.canceled_at IS NOT NULL AND jobs.cancel_request = 'pending')))";

fn with_jobs(
    conn: &Connection,
    rollouts: Vec<Rollout>,
) -> Result<Vec<(Rollout, Vec<Job>)>, StoreError> {
    rollouts
        .into_iter()
        .map(|rollout| {
            let jobs = jobs_of(conn, &rollout.id)?;
            Ok((rollout, jobs))
        })
        .collect()
}

/// Where a page of the rollout list starts: rollouts older than this one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    pub created_at: i64,
    pub id: RolloutId,
}

/// Rollouts newest first, `limit` of them, before `cursor`.
pub fn list_rollouts(
    conn: &Connection,
    query: &ListFilter,
) -> Result<Vec<(Rollout, Vec<Job>)>, StoreError> {
    let mut sql = format!("SELECT {ROLLOUT_COLUMNS} FROM rollouts WHERE 1 = 1");
    if query.kind.is_some() {
        sql.push_str(" AND kind = ?1");
    }
    match query.open {
        Some(true) => sql.push_str(&format!(" AND {OPEN}")),
        Some(false) => sql.push_str(&format!(" AND NOT {OPEN}")),
        None => {}
    }
    if query.from.is_some() {
        sql.push_str(" AND created_at >= ?2");
    }
    if query.to.is_some() {
        sql.push_str(" AND created_at < ?3");
    }
    if query.before.is_some() {
        sql.push_str(" AND (created_at < ?4 OR (created_at = ?4 AND id < ?5))");
    }
    sql.push_str(" ORDER BY created_at DESC, id DESC LIMIT ?6");
    let mut statement = conn.prepare(&sql)?;
    let before = query.before.as_ref();
    let rollouts = statement
        .query_map(
            params![
                query.kind,
                query.from,
                query.to,
                before.map(|cursor| cursor.created_at),
                before.map(|cursor| cursor.id.as_str()),
                query.limit,
            ],
            rollout_row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    with_jobs(conn, rollouts)
}

/// `GET /rollouts` filters as the store reads them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListFilter {
    pub kind: Option<String>,
    pub open: Option<bool>,
    pub from: Option<i64>,
    pub to: Option<i64>,
    pub limit: u32,
    pub before: Option<Cursor>,
}

/// Every open rollout and the `finished` newest closed ones, newest first.
pub fn book_rollouts(
    conn: &Connection,
    finished: u32,
) -> Result<Vec<(Rollout, Vec<Job>)>, StoreError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {ROLLOUT_COLUMNS} FROM rollouts WHERE {OPEN} \
         UNION ALL \
         SELECT * FROM (SELECT {ROLLOUT_COLUMNS} FROM rollouts WHERE NOT {OPEN} \
                        ORDER BY created_at DESC, id DESC LIMIT ?1) \
         ORDER BY created_at DESC, id DESC"
    ))?;
    let rollouts = statement
        .query_map([finished], rollout_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    with_jobs(conn, rollouts)
}

/// Ended jobs whose cancel the vehicle has not answered yet.
pub fn follow_ups(conn: &Connection) -> Result<Vec<Job>, StoreError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {JOB_COLUMNS} FROM jobs WHERE cancel_request = 'pending' \
         AND state NOT IN ('queued', 'dispatching', 'running') ORDER BY updated_at"
    ))?;
    let jobs = statement
        .query_map([], job_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(jobs)
}

#[cfg(test)]
mod tests;
