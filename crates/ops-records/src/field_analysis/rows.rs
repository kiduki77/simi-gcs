//! The `field_analyses` and `field_analysis_sorties` tables.

use serde::Serialize;
use serde::de::DeserializeOwned;
use simi_store::StoreError;
use simi_store::rusqlite::{Connection, OptionalExtension as _, Row, Transaction, params};
use world_api::reshoot::ReshootRequest;

use super::{
    AnalysedSortie, FieldAnalysis, FieldRequest, FieldState, IntakeState, group::group_key,
};
use crate::index::SortieKey;

/// An analysis as stored, with what only the analyser reads.
#[derive(Debug, Clone)]
pub(super) struct Stored {
    pub(super) analysis: FieldAnalysis,
    pub(super) request: Option<ReshootRequest>,
    pub(super) requeued: bool,
}

fn corrupt(column: &'static str) -> StoreError {
    StoreError::from(simi_store::rusqlite::Error::FromSqlConversionFailure(
        0,
        simi_store::rusqlite::types::Type::Text,
        format!("field_analyses.{column} holds a value this build does not read").into(),
    ))
}

fn to_json<T: Serialize>(value: &T) -> Result<String, StoreError> {
    serde_json::to_string(value).map_err(|_| corrupt("json"))
}

fn from_json<T: DeserializeOwned>(text: &str, column: &'static str) -> Result<T, StoreError> {
    serde_json::from_str(text).map_err(|_| corrupt(column))
}

/// The snake_case name serde gives a unit variant.
pub(super) fn name<T: Serialize>(value: T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(text)) => text,
        _ => String::new(),
    }
}

fn from_name<T: DeserializeOwned>(text: &str, column: &'static str) -> Result<T, StoreError> {
    serde_json::from_value(serde_json::Value::String(text.to_owned())).map_err(|_| corrupt(column))
}

/// Writes a new analysis and its sorties, and returns its id.
pub(super) fn insert(tx: &Transaction<'_>, analysis: &FieldAnalysis) -> Result<i64, StoreError> {
    tx.execute(
        "INSERT INTO field_analyses (group_key, trigger, mode, machine, state, reason_json,
             stages_json, notes_json, blockers_json, budget_s, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            group_key(&analysis.sorties),
            name(analysis.trigger),
            name(analysis.mode),
            name(analysis.machine),
            name(analysis.state),
            analysis.reason.as_ref().map(to_json).transpose()?,
            to_json(&analysis.stages)?,
            to_json(&analysis.notes)?,
            to_json(&analysis.blockers)?,
            analysis.budget_s,
            analysis.created_at_ms,
        ],
    )?;
    let id = tx.last_insert_rowid();
    for sortie in &analysis.sorties {
        tx.execute(
            "INSERT INTO field_analysis_sorties (analysis_id, device_id, sortie_id, generation)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                id,
                sortie.device_id,
                sortie.sortie_id,
                i64::try_from(sortie.generation).unwrap_or(i64::MAX),
            ],
        )?;
    }
    Ok(id)
}

/// Writes everything the analysis shows but its map and its request.
pub(super) fn save(tx: &Transaction<'_>, analysis: &FieldAnalysis) -> Result<(), StoreError> {
    let request = analysis.request.as_ref();
    tx.execute(
        "UPDATE field_analyses SET mode = ?2, machine = ?3, state = ?4, reason_json = ?5,
             stages_json = ?6, notes_json = ?7, blockers_json = ?8, intake = ?9, refusal = ?10,
             finished_at_ms = ?11
         WHERE id = ?1",
        params![
            analysis.id,
            name(analysis.mode),
            name(analysis.machine),
            name(analysis.state),
            analysis.reason.as_ref().map(to_json).transpose()?,
            to_json(&analysis.stages)?,
            to_json(&analysis.notes)?,
            to_json(&analysis.blockers)?,
            request.map(|request| name(request.intake)),
            request.and_then(|request| request.refusal.clone()),
            analysis.finished_at_ms,
        ],
    )?;
    Ok(())
}

pub(super) fn save_map(tx: &Transaction<'_>, analysis: &FieldAnalysis) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE field_analyses SET map_json = ?2 WHERE id = ?1",
        params![
            analysis.id,
            analysis.quality_map.as_ref().map(to_json).transpose()?
        ],
    )?;
    Ok(())
}

/// Stores the request before it is submitted, so a restart submits the same one again.
pub(super) fn save_request(
    tx: &Transaction<'_>,
    id: i64,
    request: &ReshootRequest,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE field_analyses SET request_id = ?2, request_json = ?3,
             intake = COALESCE(intake, 'pending')
         WHERE id = ?1",
        params![id, request.id.to_string(), to_json(request)?],
    )?;
    Ok(())
}

pub(super) fn set_requeued(tx: &Transaction<'_>, id: i64) -> Result<(), StoreError> {
    tx.execute("UPDATE field_analyses SET requeued = 1 WHERE id = ?1", [id])?;
    Ok(())
}

/// The request any analysis stored under `request_id` first, to submit it again as it was.
pub(super) fn request_named(
    conn: &Connection,
    request_id: &str,
) -> Result<Option<ReshootRequest>, StoreError> {
    let json: Option<String> = conn
        .query_row(
            "SELECT request_json FROM field_analyses WHERE request_id = ?1
                 AND request_json IS NOT NULL ORDER BY id LIMIT 1",
            [request_id],
            |row| row.get(0),
        )
        .optional()?;
    json.map(|json| from_json(&json, "request_json"))
        .transpose()
}

/// The ids of every analysis that stored `request_id`.
pub(super) fn ids_with_request(
    conn: &Connection,
    request_id: &str,
) -> Result<Vec<i64>, StoreError> {
    let mut statement = conn.prepare("SELECT id FROM field_analyses WHERE request_id = ?1")?;
    let rows = statement.query_map([request_id], |row| row.get(0))?;
    Ok(rows.collect::<Result<Vec<i64>, _>>()?)
}

pub(super) fn set_intake(
    tx: &Transaction<'_>,
    request_id: &str,
    intake: IntakeState,
    refusal: Option<&str>,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE field_analyses SET intake = ?2, refusal = ?3 WHERE request_id = ?1",
        params![request_id, name(intake), refusal],
    )?;
    Ok(())
}

const SELECT: &str = "SELECT id, trigger, mode, machine, state, reason_json, stages_json, map_json,
    notes_json, blockers_json, budget_s, request_json, intake, refusal, requeued, created_at_ms,
    finished_at_ms FROM field_analyses";

fn sorties(conn: &Connection, id: i64) -> Result<Vec<AnalysedSortie>, StoreError> {
    let mut statement = conn.prepare(
        "SELECT device_id, sortie_id, generation FROM field_analysis_sorties
             WHERE analysis_id = ?1 ORDER BY device_id, sortie_id",
    )?;
    let rows = statement.query_map([id], |row| {
        Ok(AnalysedSortie {
            device_id: row.get(0)?,
            sortie_id: row.get(1)?,
            generation: u64::try_from(row.get::<_, i64>(2)?).unwrap_or(0),
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

fn read(conn: &Connection, row: &Row<'_>) -> Result<Stored, StoreError> {
    let text = |index: usize| row.get::<_, String>(index);
    let optional = |index: usize| row.get::<_, Option<String>>(index);
    let id: i64 = row.get(0)?;
    let request: Option<ReshootRequest> = optional(11)?
        .map(|json| from_json(&json, "request_json"))
        .transpose()?;
    let intake: Option<IntakeState> = optional(12)?
        .map(|text| from_name(&text, "intake"))
        .transpose()?;
    let analysis = FieldAnalysis {
        id,
        sorties: sorties(conn, id)?,
        trigger: from_name(&text(1)?, "trigger")?,
        mode: from_name(&text(2)?, "mode")?,
        machine: from_name(&text(3)?, "machine")?,
        state: from_name(&text(4)?, "state")?,
        reason: optional(5)?
            .map(|json| from_json(&json, "reason_json"))
            .transpose()?,
        stages: from_json(&text(6)?, "stages_json")?,
        quality_map: optional(7)?
            .map(|json| from_json(&json, "map_json"))
            .transpose()?,
        notes: from_json(&text(8)?, "notes_json")?,
        blockers: from_json(&text(9)?, "blockers_json")?,
        budget_s: row.get(10)?,
        request: request.as_ref().map(|request| FieldRequest {
            id: request.id,
            round: request.round,
            targets: u32::try_from(request.targets.len()).unwrap_or(u32::MAX),
            intake: intake.unwrap_or(IntakeState::Pending),
            refusal: row.get(13).ok().flatten(),
        }),
        created_at_ms: row.get(15)?,
        finished_at_ms: row.get(16)?,
    };
    Ok(Stored {
        analysis,
        request,
        requeued: row.get::<_, i64>(14)? != 0,
    })
}

pub(super) fn load(conn: &Connection, id: i64) -> Result<Option<Stored>, StoreError> {
    let mut statement = conn.prepare(&format!("{SELECT} WHERE id = ?1"))?;
    let mut rows = statement.query([id])?;
    match rows.next()? {
        Some(row) => Ok(Some(read(conn, row)?)),
        None => Ok(None),
    }
}

/// The newest analysis that includes the sortie.
pub(super) fn newest_of(conn: &Connection, key: &SortieKey) -> Result<Option<Stored>, StoreError> {
    let id: Option<i64> = conn
        .query_row(
            "SELECT MAX(analysis_id) FROM field_analysis_sorties
                 WHERE device_id = ?1 AND sortie_id = ?2",
            params![key.device.as_str(), key.sortie.as_str()],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    match id {
        Some(id) => load(conn, id),
        None => Ok(None),
    }
}

/// Every analysis in a state that is not an end, and every planned one whose request intake has
/// not answered.
pub(super) fn unfinished(conn: &Connection) -> Result<Vec<Stored>, StoreError> {
    let ends = [
        FieldState::NotAnalysable,
        FieldState::Interrupted,
        FieldState::Abandoned,
    ]
    .map(|state| format!("'{}'", name(state)))
    .join(", ");
    let mut statement = conn.prepare(&format!(
        "{SELECT} WHERE state NOT IN ({ends}, 'planned')
             OR (state = 'planned' AND intake = 'pending') ORDER BY id"
    ))?;
    let mut rows = statement.query([])?;
    let mut found = Vec::new();
    while let Some(row) = rows.next()? {
        found.push(read(conn, row)?);
    }
    Ok(found)
}

/// Whether an analysis of this trigger already holds exactly this set.
pub(super) fn exists(
    conn: &Connection,
    sorties: &[AnalysedSortie],
    trigger: super::FieldTrigger,
) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM field_analyses WHERE group_key = ?1 AND trigger = ?2)",
        params![group_key(sorties), name(trigger)],
        |row| row.get(0),
    )?)
}
