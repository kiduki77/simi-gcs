//! The `fences` table.

use std::collections::BTreeSet;
use std::time::{SystemTime, UNIX_EPOCH};

use ops_api::{FenceKind, FenceName, Sysid};
use serde_json::Value;
use simi_geo::ValidPolygon;
use simi_store::rusqlite::{self, OptionalExtension, Transaction};
use simi_store::{Durability, MigrationSet, Store, StoreError};

use super::{AppliesTo, Fence, FenceSet};

pub const MIGRATIONS: MigrationSet =
    simi_store::migrations!("ops_vehicle", ["0001_fences", "0002_onboard_fence_records"]);

/// A fence as a write asks for it, already valid.
#[derive(Debug, Clone, PartialEq)]
pub struct FenceDraft {
    pub name: FenceName,
    pub kind: FenceKind,
    pub polygon: ValidPolygon,
    pub applies_to: AppliesTo,
}

#[derive(Debug)]
pub(crate) enum LoadError {
    Store(StoreError),
    /// A stored row no longer parses or validates. The registry stays unread until it is fixed
    /// or deleted: judging moves without one of its fences would be worse than refusing them.
    BadRow {
        name: String,
        problem: String,
    },
}

impl From<StoreError> for LoadError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(error) => write!(f, "{error}"),
            Self::BadRow { name, problem } => write!(f, "fence {name:?}: {problem}"),
        }
    }
}

struct Row {
    name: String,
    kind: String,
    polygon_geojson: String,
    applies_to_json: String,
    revision: i64,
    updated_by: String,
    updated_at: i64,
}

#[derive(Clone)]
pub(crate) struct FenceStore {
    store: Store,
}

impl FenceStore {
    pub(crate) fn new(store: Store) -> Self {
        Self { store }
    }

    pub(crate) async fn load(&self) -> Result<FenceSet, LoadError> {
        let rows = self
            .store
            .read(|conn| {
                let mut statement = conn.prepare(
                    "SELECT name, kind, polygon_geojson, applies_to_json, revision, updated_by,
                            updated_at
                     FROM fences ORDER BY name",
                )?;
                let rows = statement
                    .query_map([], |row| {
                        Ok(Row {
                            name: row.get(0)?,
                            kind: row.get(1)?,
                            polygon_geojson: row.get(2)?,
                            applies_to_json: row.get(3)?,
                            revision: row.get(4)?,
                            updated_by: row.get(5)?,
                            updated_at: row.get(6)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<Row>>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await?;
        // Validation and the depth search are bounded but not cheap: off the async threads.
        let fences = tokio::task::spawn_blocking(move || {
            rows.into_iter()
                .map(|row| {
                    let name = row.name.clone();
                    parse(row).map_err(|problem| LoadError::BadRow { name, problem })
                })
                .collect::<Result<Vec<Fence>, LoadError>>()
        })
        .await
        .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))?;
        Ok(FenceSet::new(fences))
    }

    /// Inserts or replaces the fence and runs `also` with the new revision in the same
    /// transaction.
    pub(crate) async fn put<F>(
        &self,
        draft: FenceDraft,
        updated_by: String,
        also: F,
    ) -> Result<u64, StoreError>
    where
        F: FnOnce(&Transaction<'_>, u64) -> rusqlite::Result<()> + Send + 'static,
    {
        let kind = kind_column(draft.kind);
        let polygon = draft.polygon.to_geojson().to_string();
        let applies_to = applies_to_json(&draft.applies_to);
        let name = draft.name.as_str().to_owned();
        self.store
            .write(Durability::Critical, move |tx| {
                let previous: Option<i64> = tx
                    .query_row(
                        "SELECT revision FROM fences WHERE name = ?1",
                        [&name],
                        |row| row.get(0),
                    )
                    .optional()?;
                let revision = previous.unwrap_or(0) + 1;
                tx.execute(
                    "INSERT INTO fences (name, kind, polygon_geojson, applies_to_json, revision,
                                         updated_by, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT (name) DO UPDATE SET
                         kind = excluded.kind,
                         polygon_geojson = excluded.polygon_geojson,
                         applies_to_json = excluded.applies_to_json,
                         revision = excluded.revision,
                         updated_by = excluded.updated_by,
                         updated_at = excluded.updated_at",
                    (
                        &name,
                        kind,
                        &polygon,
                        &applies_to,
                        revision,
                        &updated_by,
                        unix_ms(),
                    ),
                )?;
                let revision = u64::try_from(revision).unwrap_or(u64::MAX);
                also(tx, revision)?;
                Ok(revision)
            })
            .await
    }

    /// Deletes the fence and runs `also` in the same transaction. `false` when there was none,
    /// and then `also` does not run.
    pub(crate) async fn delete<F>(&self, name: FenceName, also: F) -> Result<bool, StoreError>
    where
        F: FnOnce(&Transaction<'_>) -> rusqlite::Result<()> + Send + 'static,
    {
        self.store
            .write(Durability::Critical, move |tx| {
                let deleted = tx.execute("DELETE FROM fences WHERE name = ?1", [name.as_str()])?;
                if deleted == 0 {
                    return Ok(false);
                }
                also(tx)?;
                Ok(true)
            })
            .await
    }
}

fn parse(row: Row) -> Result<Fence, String> {
    let name = FenceName::new(&row.name).ok_or("empty name")?;
    let kind = match row.kind.as_str() {
        "keep_in" => FenceKind::KeepIn,
        "keep_out" => FenceKind::KeepOut,
        other => return Err(format!("unknown kind {other:?}")),
    };
    let geojson: Value =
        serde_json::from_str(&row.polygon_geojson).map_err(|error| error.to_string())?;
    let polygon = ValidPolygon::try_from(&geojson).map_err(|error| error.to_string())?;
    let applies_to = parse_applies_to(&row.applies_to_json)?;
    let revision = u64::try_from(row.revision).map_err(|_| "negative revision")?;
    Ok(Fence::new(
        name,
        kind,
        polygon,
        applies_to,
        revision,
        row.updated_by,
        row.updated_at,
    ))
}

fn parse_applies_to(json: &str) -> Result<AppliesTo, String> {
    let value: Option<Vec<u8>> = serde_json::from_str(json).map_err(|error| error.to_string())?;
    let Some(ids) = value else {
        return Ok(AppliesTo::All);
    };
    let sysids = ids
        .into_iter()
        .map(|id| Sysid::new(id).ok_or(format!("sysid {id} is not a vehicle")))
        .collect::<Result<BTreeSet<Sysid>, String>>()?;
    AppliesTo::only(sysids).ok_or_else(|| "empty applies_to".to_owned())
}

fn applies_to_json(applies_to: &AppliesTo) -> String {
    match applies_to {
        AppliesTo::All => "null".to_owned(),
        AppliesTo::Only(sysids) => {
            let ids: Vec<u8> = sysids.iter().map(|sysid| sysid.get()).collect();
            serde_json::to_string(&ids).expect("a list of numbers serializes")
        }
    }
}

pub(crate) fn kind_column(kind: FenceKind) -> &'static str {
    match kind {
        FenceKind::KeepIn => "keep_in",
        FenceKind::KeepOut => "keep_out",
    }
}

fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| i64::try_from(since.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}
