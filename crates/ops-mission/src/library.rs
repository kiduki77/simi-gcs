//! The mission library (spec MIS-18 to MIS-21): saved plans and every revision of each.
//!
//! - A revision is immutable. Saving, reverting and importing each add one; nothing rewrites one.
//!   Revert copies an old revision's plan into a new revision.
//! - A change to a plan names the revision it was made from. When another save got there first
//!   the change is refused with `revision_conflict` and the current revision, so two windows
//!   editing one mission never overwrite each other unseen.
//! - Only plans that pass the plan check are stored; a refused save is 422 with its issues. The
//!   editor keeps an unsaved draft on its own (MIS-02). The check here is the plan alone: the
//!   firmware and the fences belong to the vehicle and the moment of upload.
//! - Each write is one transaction on the store's writer with its audit row, so the check, the
//!   change and the row commit together or not at all.
//! - Deleting hides a mission from the list. Its revisions stay, because uploads name them.
//! - Revisions are not pruned. A revision is at most one request body (axum's 2 MB default), and
//!   an upload's record names the revision it flew, so pruning waits for upload records to say
//!   which revisions nothing names.
//!
//! The library name is the plan's `name`. Renaming is a save; moving between folders is not.

use std::num::NonZeroU32;

use ops_api::Sysid;
use ops_api::lineage;
use serde::Serialize;
use serde_json::json;
use simi_http::{Actor, EventKind, record_audit};
use simi_store::lineage::NodeKey;
use simi_store::rusqlite::{self, OptionalExtension, Transaction, params};
use simi_store::{Durability, MigrationSet, Store, StoreError};
use utoipa::ToSchema;
use world_api::ReshootRequestId;

use crate::file::{self, FileFormat, ImportError};
use crate::plan::MissionPlan;
use crate::qgc::NotImported;
use crate::validate::{Checks, PlanIssue, validate};

pub const MIGRATIONS: MigrationSet = simi_store::migrations!(
    "ops_mission",
    [
        "0001_missions",
        "0002_spatial",
        "0003_world_packages",
        "0004_mission_safety",
        "0005_mission_uploads",
        "0006_mission_upload_cleared",
        "0007_mission_verify",
        "0008_rehearsals",
        "0009_reshoot",
        "0010_mission_templates",
        "0011_spatial_id_floor"
    ]
);

const CREATE: EventKind = EventKind::setting("ops.mission.create");
const UPDATE: EventKind = EventKind::setting("ops.mission.update");
const MOVE: EventKind = EventKind::setting("ops.mission.move");
const DELETE: EventKind = EventKind::setting("ops.mission.delete");
const REVERT: EventKind = EventKind::setting("ops.mission.revert");
const IMPORT: EventKind = EventKind::setting("ops.mission.import");

/// Longest mission or folder name, in characters.
pub const MAX_NAME_CHARS: usize = 100;

/// A mission's key: 32 lowercase hex digits, made by the server.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, ToSchema)]
#[schema(value_type = String, pattern = "^[0-9a-f]{32}$")]
pub struct MissionKey(String);

impl MissionKey {
    fn fresh() -> MissionKey {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).expect("the OS random source works");
        MissionKey(hex::encode(bytes))
    }

    pub fn parse(text: &str) -> Option<MissionKey> {
        (text.len() == 32 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
            .then(|| MissionKey(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct MissionSummary {
    pub key: MissionKey,
    pub name: String,
    /// `null` is the top level.
    pub folder: Option<String>,
    pub revision: u32,
    pub updated_by: String,
    /// Unix milliseconds.
    pub updated_at: i64,
    /// Set by the server only.
    pub source: MissionSource,
}

/// Where a mission came from. Only an operator's approval of a reshoot request (G4-34) stores a
/// `reshoot` mission; a save, an import or a copy is always a `plan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MissionSource {
    Plan,
    Reshoot { request: ReshootRequestId },
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct Mission {
    #[serde(flatten)]
    pub summary: MissionSummary,
    pub plan: MissionPlan,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RevisionInfo {
    pub revision: u32,
    pub saved_by: String,
    /// Unix milliseconds.
    pub saved_at: i64,
    /// Set when this revision is a revert: the revision whose plan it copies.
    pub reverted_from: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct MissionRevision {
    #[serde(flatten)]
    pub info: RevisionInfo,
    pub plan: MissionPlan,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct Imported {
    pub mission: Mission,
    pub not_imported: NotImported,
}

/// A file to import into the library.
#[derive(Debug, Clone)]
pub struct ImportRequest {
    pub format: FileFormat,
    pub bytes: Vec<u8>,
    /// Names the mission instead of the file. Needed for a QGC file.
    pub name: Option<String>,
    pub folder: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LibraryError {
    UnknownMission,
    UnknownRevision,
    /// Another save changed the mission since `base_revision`. Nothing changed.
    RevisionConflict {
        current: u32,
    },
    /// The plan does not pass the plan check. Nothing was stored.
    InvalidPlan(Vec<PlanIssue>),
    /// Empty, over [`MAX_NAME_CHARS`], or with control characters.
    InvalidName,
    InvalidFolder,
    Import(ImportError),
    /// No step of the lane has a position, so a `.plan` has no home.
    ExportNoHome,
    /// The fence registry is not read yet, so an export's fences are unknown.
    FencesUnknown,
    Storage,
}

impl From<StoreError> for LibraryError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "mission library store failed");
        LibraryError::Storage
    }
}

impl From<rusqlite::Error> for LibraryError {
    fn from(error: rusqlite::Error) -> Self {
        StoreError::from(error).into()
    }
}

#[derive(Clone)]
pub struct Library {
    store: Store,
}

/// One new revision to write: whose, when, and its plan already checked.
struct Revision {
    plan_json: String,
    by: String,
    at: i64,
    reverted_from: Option<u32>,
}

impl Library {
    pub fn new(store: Store) -> Library {
        Library { store }
    }

    /// Every mission not deleted, by folder then name.
    pub async fn list(&self) -> Result<Vec<MissionSummary>, LibraryError> {
        self.store
            .read(|conn| {
                let mut statement = conn.prepare(
                    "SELECT key, name, folder, revision, updated_by, updated_at, source_request \
                     FROM missions WHERE deleted_at IS NULL ORDER BY folder, name, key",
                )?;
                let rows = statement.query_map([], summary_of)?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await
    }

    pub async fn get(&self, key: MissionKey) -> Result<Mission, LibraryError> {
        self.store
            .read(move |conn| {
                let row = conn
                    .query_row(
                        "SELECT key, name, folder, revision, updated_by, updated_at, \
                         source_request, plan_json FROM missions \
                         WHERE key = ?1 AND deleted_at IS NULL",
                        params![key.as_str()],
                        |row| Ok((summary_of(row)?, row.get::<_, String>(7)?)),
                    )
                    .optional()?;
                let (summary, plan_json) = row.ok_or(LibraryError::UnknownMission)?;
                Ok(Mission {
                    summary,
                    plan: stored_plan(&plan_json)?,
                })
            })
            .await
    }

    pub async fn create(
        &self,
        folder: Option<String>,
        plan: MissionPlan,
        actor: Actor,
    ) -> Result<Mission, LibraryError> {
        check_name(&plan.name).ok_or(LibraryError::InvalidName)?;
        check_folder(folder.as_deref())?;
        check_plan(&plan)?;
        let key = MissionKey::fresh();
        let revision = revision_of(&plan, &actor);
        let audited =
            json!({ "key": key.as_str(), "name": plan.name, "folder": folder, "revision": 1 });
        self.store
            .write(Durability::Normal, move |tx| {
                insert_mission(tx, &key, &plan.name, folder.as_deref(), &revision)?;
                record_audit(tx, &actor, CREATE, &target(&key), &audited)?;
                read_mission(tx, &key)
            })
            .await
    }

    /// Stores `plan` as a new mission made to reinspect sortie `of` (spec REC-15): the mission,
    /// its revision 1, the lineage edge `reinspects` from that revision to the sortie, and the
    /// audit row commit together or not at all. `sysid` is the source sortie's vehicle.
    pub async fn create_reinspection(
        &self,
        folder: Option<String>,
        plan: MissionPlan,
        of: lineage::Sortie,
        sysid: Option<Sysid>,
        actor: Actor,
    ) -> Result<Mission, LibraryError> {
        check_name(&plan.name).ok_or(LibraryError::InvalidName)?;
        check_folder(folder.as_deref())?;
        check_plan(&plan)?;
        let key = MissionKey::fresh();
        let first = lineage::MissionRevision::new(key.as_str(), NonZeroU32::MIN)
            .expect("a library key names a mission revision");
        let edge = lineage::Edge::reinspects(first, of.clone());
        let child = NodeKey::parse(&edge.child().key()).expect("a revision node key parses");
        let parent = NodeKey::parse(&edge.parent().key()).expect("a sortie node key parses");
        let revision = revision_of(&plan, &actor);
        let audited = json!({
            "key": key.as_str(), "name": plan.name, "folder": folder, "revision": 1,
            "reinspects": format!("{}.{}", of.device_id(), of.sortie_id()),
            "sysid": sysid.map(Sysid::get),
        });
        self.store
            .write(Durability::Normal, move |tx| {
                insert_mission(tx, &key, &plan.name, folder.as_deref(), &revision)?;
                simi_store::lineage::link(
                    tx,
                    &child,
                    &parent,
                    edge.relation().as_str(),
                    revision.at,
                )?;
                record_audit(tx, &actor, CREATE, &target(&key), &audited)?;
                read_mission(tx, &key)
            })
            .await
    }

    /// Saves `plan` as the next revision, if `base_revision` is still the current one.
    pub async fn update(
        &self,
        key: MissionKey,
        base_revision: u32,
        plan: MissionPlan,
        actor: Actor,
    ) -> Result<Mission, LibraryError> {
        check_name(&plan.name).ok_or(LibraryError::InvalidName)?;
        check_plan(&plan)?;
        let revision = revision_of(&plan, &actor);
        let name = plan.name;
        self.store
            .write(Durability::Normal, move |tx| {
                let saved = save_revision(tx, &key, base_revision, &name, &revision)?;
                let audited = json!({
                    "key": key.as_str(), "name": name, "base_revision": base_revision, "revision": saved,
                });
                record_audit(tx, &actor, UPDATE, &target(&key), &audited)?;
                read_mission(tx, &key)
            })
            .await
    }

    /// Moves a mission to `folder` (`None` for the top level). Its plan and revision stay.
    pub async fn move_to(
        &self,
        key: MissionKey,
        folder: Option<String>,
        actor: Actor,
    ) -> Result<MissionSummary, LibraryError> {
        check_folder(folder.as_deref())?;
        self.store
            .write(Durability::Normal, move |tx| {
                let from = live_mission(tx, &key)?.folder;
                tx.execute(
                    "UPDATE missions SET folder = ?2 WHERE key = ?1",
                    params![key.as_str(), folder],
                )?;
                let audited = json!({ "key": key.as_str(), "from_folder": from, "folder": folder });
                record_audit(tx, &actor, MOVE, &target(&key), &audited)?;
                live_mission(tx, &key)
            })
            .await
    }

    /// Takes a mission off the list. Its revisions stay readable to the records that name them.
    pub async fn delete(&self, key: MissionKey, actor: Actor) -> Result<(), LibraryError> {
        let at = now_ms();
        self.store
            .write(Durability::Normal, move |tx| {
                let mission = live_mission(tx, &key)?;
                tx.execute(
                    "UPDATE missions SET deleted_at = ?2 WHERE key = ?1",
                    params![key.as_str(), at],
                )?;
                let audited = json!({
                    "key": key.as_str(), "name": mission.name, "revision": mission.revision,
                });
                record_audit(tx, &actor, DELETE, &target(&key), &audited)?;
                Ok(())
            })
            .await
    }

    /// Every revision of a mission, newest first.
    pub async fn revisions(&self, key: MissionKey) -> Result<Vec<RevisionInfo>, LibraryError> {
        self.store
            .read(move |conn| {
                live_mission(conn, &key)?;
                let mut statement = conn.prepare(
                    "SELECT revision, saved_by, saved_at, reverted_from FROM mission_revisions \
                     WHERE key = ?1 ORDER BY revision DESC",
                )?;
                let rows = statement.query_map(params![key.as_str()], revision_info_of)?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await
    }

    pub async fn revision(
        &self,
        key: MissionKey,
        revision: u32,
    ) -> Result<MissionRevision, LibraryError> {
        self.store
            .read(move |conn| {
                live_mission(conn, &key)?;
                read_revision(conn, &key, revision)
            })
            .await
    }

    /// Saves the plan of `revision` again as the next revision, if `base_revision` is still the
    /// current one. The old plan must still pass today's plan check.
    pub async fn revert(
        &self,
        key: MissionKey,
        base_revision: u32,
        revision: u32,
        actor: Actor,
    ) -> Result<Mission, LibraryError> {
        let by = updated_by(&actor);
        let at = now_ms();
        self.store
            .write(Durability::Normal, move |tx| {
                let old = read_revision(tx, &key, revision)?;
                check_plan(&old.plan)?;
                let write = Revision {
                    plan_json: plan_json(&old.plan),
                    by,
                    at,
                    reverted_from: Some(revision),
                };
                let saved = save_revision(tx, &key, base_revision, &old.plan.name, &write)?;
                let audited = json!({
                    "key": key.as_str(), "base_revision": base_revision, "revision": saved,
                    "reverted_from": revision,
                });
                record_audit(tx, &actor, REVERT, &target(&key), &audited)?;
                read_mission(tx, &key)
            })
            .await
    }

    /// Reads a file into a new mission. A name another mission has gets ` (2)`, ` (3)` and so on.
    pub async fn import(
        &self,
        request: ImportRequest,
        actor: Actor,
    ) -> Result<Imported, LibraryError> {
        let ImportRequest {
            format,
            bytes,
            name,
            folder,
        } = request;
        check_folder(folder.as_deref())?;
        let read = file::read(format, &bytes, name).map_err(LibraryError::Import)?;
        let mut plan = read.plan;
        check_name(&plan.name).ok_or(LibraryError::InvalidName)?;
        check_plan(&plan)?;
        let not_imported = read.not_imported;
        let key = MissionKey::fresh();
        let by = updated_by(&actor);
        let at = now_ms();
        let mission = self
            .store
            .write(Durability::Normal, move |tx| {
                plan.name = free_name(tx, &plan.name)?;
                let revision = Revision {
                    plan_json: plan_json(&plan),
                    by,
                    at,
                    reverted_from: None,
                };
                insert_mission(tx, &key, &plan.name, folder.as_deref(), &revision)?;
                let audited = json!({
                    "key": key.as_str(), "name": plan.name, "folder": folder, "revision": 1,
                    "format": format, "not_imported": not_imported,
                });
                record_audit(tx, &actor, IMPORT, &target(&key), &audited)?;
                read_mission(tx, &key)
            })
            .await?;
        Ok(Imported {
            mission,
            not_imported,
        })
    }

    /// Stores `plan` as a new mission that came from reshoot request `request`, in one
    /// transaction with `decide`, which writes the decision that names it and can refuse it: the
    /// mission exists exactly when its approval does (G4-34). The plan passes the same plan check
    /// every stored plan passes.
    pub(crate) async fn insert_reshoot<T, E, F>(
        &self,
        plan: MissionPlan,
        actor: Actor,
        request: ReshootRequestId,
        decide: F,
    ) -> Result<T, E>
    where
        F: FnOnce(&Transaction<'_>, &Mission) -> Result<T, E> + Send + 'static,
        T: Send + 'static,
        E: From<LibraryError> + From<StoreError> + Send + 'static,
    {
        check_name(&plan.name).ok_or(LibraryError::InvalidName)?;
        check_plan(&plan)?;
        self.store
            .write(Durability::Normal, move |tx| {
                let mission = insert_reshoot(tx, &plan, &actor, request)?;
                decide(tx, &mission)
            })
            .await
    }
}

fn insert_reshoot(
    tx: &Transaction<'_>,
    plan: &MissionPlan,
    actor: &Actor,
    request: ReshootRequestId,
) -> Result<Mission, LibraryError> {
    let key = MissionKey::fresh();
    insert_mission(tx, &key, &plan.name, None, &revision_of(plan, actor))?;
    tx.execute(
        "UPDATE missions SET source_request = ?2 WHERE key = ?1",
        params![key.as_str(), request.to_string()],
    )?;
    let audited = json!({
        "key": key.as_str(), "name": plan.name, "folder": null, "revision": 1,
        "request": request,
    });
    record_audit(tx, actor, CREATE, &target(&key), &audited)?;
    read_mission(tx, &key)
}

/// The reshoot request a stored mission came from, `None` for any other mission. Deleted
/// missions included, since uploads name their revisions.
pub(crate) fn source_request(
    conn: &rusqlite::Connection,
    key: &MissionKey,
) -> Result<Option<String>, LibraryError> {
    Ok(conn
        .query_row(
            "SELECT source_request FROM missions WHERE key = ?1",
            params![key.as_str()],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}

fn target(key: &MissionKey) -> String {
    format!("/api/ops/v1/missions/{}", key.as_str())
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

/// How an actor is named in `*_by` columns.
pub(crate) fn updated_by(actor: &Actor) -> String {
    match actor {
        Actor::User { username, .. } => username.clone(),
        Actor::Service { name, .. } => format!("service:{name}"),
    }
}

fn plan_json(plan: &MissionPlan) -> String {
    serde_json::to_string(plan).expect("a plan serializes")
}

fn revision_of(plan: &MissionPlan, actor: &Actor) -> Revision {
    Revision {
        plan_json: plan_json(plan),
        by: updated_by(actor),
        at: now_ms(),
        reverted_from: None,
    }
}

/// The plan check the library holds every stored plan to.
fn check_plan(plan: &MissionPlan) -> Result<(), LibraryError> {
    let issues = validate(plan, &Checks::default());
    if issues.is_empty() {
        Ok(())
    } else {
        Err(LibraryError::InvalidPlan(issues))
    }
}

pub(crate) fn check_name(name: &str) -> Option<()> {
    let ok = !name.trim().is_empty()
        && name.chars().count() <= MAX_NAME_CHARS
        && !name.chars().any(char::is_control);
    ok.then_some(())
}

fn check_folder(folder: Option<&str>) -> Result<(), LibraryError> {
    match folder {
        Some(folder) if check_name(folder).is_none() => Err(LibraryError::InvalidFolder),
        _ => Ok(()),
    }
}

fn stored_plan(plan_json: &str) -> Result<MissionPlan, LibraryError> {
    serde_json::from_str(plan_json).map_err(|error| {
        tracing::error!(%error, "a stored mission plan does not parse");
        LibraryError::Storage
    })
}

/// A summary from the columns key, name, folder, revision, updated_by, updated_at and
/// source_request, in that order.
fn summary_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<MissionSummary> {
    let key: String = row.get(0)?;
    let source = match row.get::<_, Option<String>>(6)? {
        None => MissionSource::Plan,
        Some(text) => MissionSource::Reshoot {
            request: text.parse().map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    6,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
        },
    };
    Ok(MissionSummary {
        key: MissionKey(key),
        name: row.get(1)?,
        folder: row.get(2)?,
        revision: row.get(3)?,
        updated_by: row.get(4)?,
        updated_at: row.get(5)?,
        source,
    })
}

fn revision_info_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<RevisionInfo> {
    Ok(RevisionInfo {
        revision: row.get(0)?,
        saved_by: row.get(1)?,
        saved_at: row.get(2)?,
        reverted_from: row.get(3)?,
    })
}

fn live_mission(
    conn: &rusqlite::Connection,
    key: &MissionKey,
) -> Result<MissionSummary, LibraryError> {
    conn.query_row(
        "SELECT key, name, folder, revision, updated_by, updated_at, source_request \
         FROM missions WHERE key = ?1 AND deleted_at IS NULL",
        params![key.as_str()],
        summary_of,
    )
    .optional()?
    .ok_or(LibraryError::UnknownMission)
}

fn read_mission(tx: &Transaction<'_>, key: &MissionKey) -> Result<Mission, LibraryError> {
    let summary = live_mission(tx, key)?;
    let plan_json: String = tx.query_row(
        "SELECT plan_json FROM missions WHERE key = ?1",
        params![key.as_str()],
        |row| row.get(0),
    )?;
    Ok(Mission {
        summary,
        plan: stored_plan(&plan_json)?,
    })
}

fn read_revision(
    conn: &rusqlite::Connection,
    key: &MissionKey,
    revision: u32,
) -> Result<MissionRevision, LibraryError> {
    let row = conn
        .query_row(
            "SELECT revision, saved_by, saved_at, reverted_from, plan_json FROM mission_revisions \
             WHERE key = ?1 AND revision = ?2",
            params![key.as_str(), revision],
            |row| Ok((revision_info_of(row)?, row.get::<_, String>(4)?)),
        )
        .optional()?;
    let (info, plan_json) = row.ok_or(LibraryError::UnknownRevision)?;
    Ok(MissionRevision {
        info,
        plan: stored_plan(&plan_json)?,
    })
}

fn insert_mission(
    tx: &Transaction<'_>,
    key: &MissionKey,
    name: &str,
    folder: Option<&str>,
    revision: &Revision,
) -> Result<(), LibraryError> {
    tx.execute(
        "INSERT INTO missions (key, name, folder, revision, plan_json, updated_by, updated_at) \
         VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6)",
        params![
            key.as_str(),
            name,
            folder,
            revision.plan_json,
            revision.by,
            revision.at
        ],
    )?;
    insert_revision(tx, key, 1, revision)
}

fn insert_revision(
    tx: &Transaction<'_>,
    key: &MissionKey,
    number: u32,
    revision: &Revision,
) -> Result<(), LibraryError> {
    tx.execute(
        "INSERT INTO mission_revisions (key, revision, plan_json, saved_by, saved_at, reverted_from) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![key.as_str(), number, revision.plan_json, revision.by, revision.at, revision.reverted_from],
    )?;
    Ok(())
}

/// Adds the next revision when `base` is the current one, and returns its number.
fn save_revision(
    tx: &Transaction<'_>,
    key: &MissionKey,
    base: u32,
    name: &str,
    revision: &Revision,
) -> Result<u32, LibraryError> {
    let current = live_mission(tx, key)?.revision;
    if current != base {
        return Err(LibraryError::RevisionConflict { current });
    }
    let next = current + 1;
    insert_revision(tx, key, next, revision)?;
    tx.execute(
        "UPDATE missions SET name = ?2, revision = ?3, plan_json = ?4, updated_by = ?5, \
         updated_at = ?6 WHERE key = ?1",
        params![
            key.as_str(),
            name,
            next,
            revision.plan_json,
            revision.by,
            revision.at
        ],
    )?;
    Ok(next)
}

/// `name`, or the first of `name (2)`, `name (3)`, ... no listed mission has.
fn free_name(tx: &Transaction<'_>, name: &str) -> Result<String, LibraryError> {
    let taken = |candidate: &str| -> rusqlite::Result<bool> {
        tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM missions WHERE name = ?1 AND deleted_at IS NULL)",
            params![candidate],
            |row| row.get(0),
        )
    };
    if !taken(name)? {
        return Ok(name.to_owned());
    }
    for n in 2.. {
        let candidate = format!("{name} ({n})");
        if !taken(&candidate)? {
            return check_name(&candidate)
                .map(|()| candidate)
                .ok_or(LibraryError::InvalidName);
        }
    }
    unreachable!("some suffix is free")
}
