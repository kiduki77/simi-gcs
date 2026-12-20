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
     jobs.finished_at, jobs.activation_hold, jobs.cancel_request, jobs.abandon_note";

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
        "SELECT {JOB_COLUMNS} FROM jobs WHERE rollout_id = ?1 ORDER BY position"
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
/// writer moved the job first.
pub fn transition(
    tx: &Transaction<'_>,
    from: JobState,
    job: &Job,
    now: i64,
) -> Result<bool, StoreError> {
    let changed = tx.execute(
        "UPDATE jobs SET state = ?1, hold_reason = ?2, holds_slot = ?3, word = ?4, reason = ?5, \
         detail = ?6, base_url = ?7, updated_at = ?8, finished_at = ?9, activation_hold = ?12 \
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

#[cfg(test)]
mod tests;
