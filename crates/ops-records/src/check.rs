//! The archive check (spec REC-24): every held file against its recorded size and sha256, and every
//! entry under the archive root that the index and the open jobs do not name. A quick check reads
//! metadata only and only downgrades. A full check hashes, asks `ArmedGuard(BackgroundDefer)`
//! before each file and every [`HASH_GUARD_EVERY`] bytes within one, and may set `ok`. Orphans are
//! removed only by an admin, with a reason, and only from the latest finished archive-scope list.

use std::path::Path;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use ops_api::ArmedGuard;
use serde::{Deserialize, Serialize};
use simi_http::Actor;
use simi_store::StoreError;
use simi_store::rusqlite::Connection;
use tokio::sync::watch;
use utoipa::ToSchema;

use crate::cache::Registered;
use crate::index::{ArchiveState, SortieKeyRef};
use crate::release::SortieReleaseState;
use crate::retrieval::Retrievals;
use crate::{Recorder, RecordsError};

/// How many bytes a full check hashes within one file between two guard checks.
pub const HASH_GUARD_EVERY: u64 = 1 << 30;
/// Result caps. Totals are always counted.
pub const MAX_PROBLEM_SORTIES: usize = 1000;
pub const MAX_FILE_PROBLEMS: usize = 20;
pub const MAX_ORPHANS: usize = 1000;
/// Paths in one orphan removal.
pub const MAX_ORPHAN_PATHS: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CheckDepth {
    /// Metadata only: presence and size.
    Quick,
    /// Every byte against its sha256.
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CheckScope {
    /// Every held sortie and the orphan walk.
    Archive,
    /// The chosen sorties only, no orphan walk.
    Chosen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CheckState {
    Running,
    Deferred,
    Done,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CheckCounts {
    pub ok: u64,
    pub files_missing: u64,
    pub hash_mismatch: u64,
    /// Rows that changed between the read and the write. Nothing was written for them.
    pub changed: u64,
    /// Chosen keys the archive does not hold.
    pub not_held: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FileProblemKind {
    Missing,
    Size,
    Hash,
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct FileProblem {
    pub path: String,
    pub problem: FileProblemKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct SortieProblem {
    pub device_id: String,
    pub sortie_id: String,
    pub sysid: Option<u8>,
    pub generation: u64,
    pub state: ArchiveState,
    /// At most [`MAX_FILE_PROBLEMS`].
    pub files: Vec<FileProblem>,
    pub file_problem_count: u64,
    pub release_state: Option<SortieReleaseState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OrphanKind {
    File,
    Directory,
    Link,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OrphanReason {
    UnnamedGeneration,
    UnnamedFile,
    StalePartial,
    UnknownEntry,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OrphanEntry {
    /// Relative to the archive root, `/`-separated.
    pub path: String,
    pub kind: OrphanKind,
    pub bytes: u64,
    pub files: u64,
    pub why: OrphanReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ArchiveCheck {
    /// Counts from 1 in each process.
    pub id: u64,
    pub depth: CheckDepth,
    pub scope: CheckScope,
    pub state: CheckState,
    pub deferred_by: Vec<u8>,
    pub restored_marker: bool,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
    pub sorties_total: u64,
    pub sorties_checked: u64,
    pub bytes_total: u64,
    pub bytes_hashed: u64,
    pub found: CheckCounts,
    /// At most [`MAX_PROBLEM_SORTIES`].
    pub problems: Vec<SortieProblem>,
    pub problem_sorties: u64,
    /// At most [`MAX_ORPHANS`].
    pub orphans: Vec<OrphanEntry>,
    pub orphan_count: u64,
    pub orphan_bytes: u64,
    pub error: Option<String>,
}

/// What the stream sends of a running check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ArchiveCheckProgress {
    pub id: u64,
    pub depth: CheckDepth,
    pub state: CheckState,
    pub deferred_by: Vec<u8>,
    pub restored_marker: bool,
    pub sorties_total: u64,
    pub sorties_checked: u64,
    pub bytes_total: u64,
    pub bytes_hashed: u64,
    pub found: CheckCounts,
}

/// `POST /archive/check`. No `keys` checks the whole archive and walks it for orphans.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct ArchiveCheckRequest {
    pub depth: Option<CheckDepth>,
    pub keys: Option<Vec<SortieKeyRef>>,
}

/// The running check, else the latest since start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ArchiveCheckView {
    pub check: Option<ArchiveCheck>,
}

/// `POST /archive/orphans/remove`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct OrphanRemoveRequest {
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OrphanOutcome {
    Removed,
    Gone,
    NotListed,
    NotOrphan,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OrphanRemoveResult {
    pub path: String,
    pub outcome: OrphanOutcome,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OrphanRemoval {
    pub results: Vec<OrphanRemoveResult>,
}

/// What [`ArchiveChecks::new`] needs.
pub struct CheckParts {
    pub retrievals: Retrievals,
    pub guard: ArmedGuard,
    pub registered: Registered,
    /// Where `archive_problems_found` goes.
    pub recorder: Recorder,
    /// [`HASH_GUARD_EVERY`], or smaller in tests.
    pub hash_guard_every: u64,
    /// How often a deferred check asks the guard again: [`crate::cache::DEFER_RECHECK`], or
    /// shorter in tests.
    pub defer_recheck: std::time::Duration,
}

/// The archive checks of this process. Cheap to clone.
#[derive(Clone)]
pub struct ArchiveChecks {
    inner: std::sync::Arc<CheckParts>,
}

impl ArchiveChecks {
    pub fn new(parts: CheckParts) -> Self {
        Self {
            inner: std::sync::Arc::new(parts),
        }
    }

    /// Starts the quick check of the whole archive that runs at every start, in the background.
    pub fn spawn_startup(&self) {
        let _ = &self.inner;
        todo!("G6-10a: ArchiveChecks::spawn_startup")
    }

    pub async fn start(
        &self,
        actor: &Actor,
        request: ArchiveCheckRequest,
    ) -> Result<ArchiveCheck, RecordsError> {
        let _ = (actor, request);
        todo!("G6-10a: ArchiveChecks::start")
    }

    pub async fn cancel(&self) -> Result<ArchiveCheck, RecordsError> {
        todo!("G6-10a: ArchiveChecks::cancel")
    }

    /// The running check, else the latest since start.
    pub fn latest(&self) -> Option<ArchiveCheck> {
        todo!("G6-10a: ArchiveChecks::latest")
    }

    /// `None` before the first check.
    pub fn subscribe(&self) -> watch::Receiver<Option<ArchiveCheckProgress>> {
        todo!("G6-10a: ArchiveChecks::subscribe")
    }

    pub async fn remove_orphans(
        &self,
        actor: &Actor,
        request: OrphanRemoveRequest,
    ) -> Result<OrphanRemoval, RecordsError> {
        let _ = (actor, request);
        todo!("G6-10a: ArchiveChecks::remove_orphans")
    }

    /// Stops a running check where it is.
    pub async fn stop(&self) {
        todo!("G6-10a: ArchiveChecks::stop")
    }
}

/// Every generation directory, held file and open job's partial directory that the index and the
/// open jobs name, as one snapshot.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the G6-10a check reads it; unit tests reach it now"
    )
)]
pub(crate) struct Named {
    _private: (),
}

/// Reads the named set. Read it through the writer, so it sees every committed write.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the G6-10a check reads it; unit tests reach it now"
    )
)]
pub(crate) fn named(conn: &Connection) -> Result<Named, StoreError> {
    let _ = conn;
    todo!("G6-10a: check::named")
}

/// Walks the archive under `root` without following links, and lists each entry that both
/// snapshots leave unnamed, once, at its topmost unnamed path. The restore marker is never listed.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the G6-10a check reads it; unit tests reach it now"
    )
)]
pub(crate) fn find_orphans(root: &Path, before: &Named, after: &Named) -> Vec<OrphanEntry> {
    let _ = (root, before, after);
    todo!("G6-10a: check::find_orphans")
}

/// Starts a check. Admins only.
#[utoipa::path(post, path = "/archive/check",
    request_body = ArchiveCheckRequest,
    responses(
        (status = 202, body = ArchiveCheck),
        (status = 400, description = "too_many_sorties"),
        (status = 409, description = "archive_check_running"),
    ))]
pub(crate) async fn start_check(
    State(checks): State<ArchiveChecks>,
    actor: Actor,
    Json(request): Json<ArchiveCheckRequest>,
) -> Result<(StatusCode, Json<ArchiveCheck>), RecordsError> {
    Ok((
        StatusCode::ACCEPTED,
        Json(checks.start(&actor, request).await?),
    ))
}

/// The running check, else the latest since start.
#[utoipa::path(get, path = "/archive/check", responses((status = 200, body = ArchiveCheckView)))]
pub(crate) async fn latest_check(
    State(checks): State<ArchiveChecks>,
) -> Result<Json<ArchiveCheckView>, RecordsError> {
    Ok(Json(ArchiveCheckView {
        check: checks.latest(),
    }))
}

/// Cancels the running check. What it already wrote stays.
#[utoipa::path(post, path = "/archive/check/cancel",
    responses(
        (status = 200, body = ArchiveCheck),
        (status = 409, description = "archive_check_not_running"),
    ))]
pub(crate) async fn cancel_check(
    State(checks): State<ArchiveChecks>,
) -> Result<Json<ArchiveCheck>, RecordsError> {
    Ok(Json(checks.cancel().await?))
}

/// Removes orphans the latest finished archive-scope check listed, with a reason. Admins only.
#[utoipa::path(post, path = "/archive/orphans/remove",
    request_body = OrphanRemoveRequest,
    responses(
        (status = 200, body = OrphanRemoval),
        (status = 400, description = "invalid_reason or too_many_paths"),
    ))]
pub(crate) async fn remove_orphans(
    State(checks): State<ArchiveChecks>,
    actor: Actor,
    Json(request): Json<OrphanRemoveRequest>,
) -> Result<Json<OrphanRemoval>, RecordsError> {
    Ok(Json(checks.remove_orphans(&actor, request).await?))
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use ops_api::Sysid;
    use simi_store::{Durability, Store};

    use super::*;
    use crate::RecordOrigin;
    use crate::index::{
        self, Archive, DeviceId, EndReason, Holding, IndexedSortie, SortieFile, SortieId,
        SortieIndexRow, SortieKey,
    };

    const DEVICE: &str = "dx-0123456789ABCDEF";

    fn key(sortie: &str) -> SortieKey {
        SortieKey {
            device: DeviceId::parse(DEVICE).unwrap(),
            sortie: SortieId::parse(sortie).unwrap(),
        }
    }

    fn sortie(name: &str, generation: u64, sha: char) -> IndexedSortie {
        IndexedSortie {
            row: SortieIndexRow {
                key: key(name),
                generation: NonZeroU64::new(generation).unwrap(),
                origin: RecordOrigin::Real,
                sysid: Sysid::new(3),
                armed_at_ms: None,
                disarmed_at_ms: None,
                end: EndReason::Disarm,
                holding: Holding::All,
                archive: ArchiveState::Ok,
            },
            files: vec![SortieFile {
                path: "x.bin".to_owned(),
                role: "channel".to_owned(),
                sha256: sha.to_string().repeat(64),
                bytes: 1,
            }],
        }
    }

    async fn store(dir: &Path) -> Store {
        let store = Store::open(&dir.join("gcs.db")).unwrap();
        store
            .migrate(&[simi_http::MIGRATIONS, crate::MIGRATIONS])
            .await
            .unwrap();
        store
    }

    async fn put(store: &Store, sortie: IndexedSortie, at: i64) {
        store
            .write(Durability::Normal, move |tx| index::put(tx, &sortie, at))
            .await
            .unwrap();
    }

    async fn seen(store: &Store) -> (IndexedSortie, i64) {
        let key = key("3-20261208T101500Z");
        store
            .read(move |conn| index::get_stamped(conn, &key))
            .await
            .unwrap()
            .expect("held")
    }

    async fn mark(store: &Store, seen: (IndexedSortie, i64), state: ArchiveState) -> bool {
        store
            .write(Durability::Normal, move |tx| {
                index::mark_checked(tx, &seen, state)
            })
            .await
            .unwrap()
    }

    async fn state(store: &Store) -> Option<ArchiveState> {
        let key = key("3-20261208T101500Z");
        store
            .read(move |conn| index::get(conn, &key))
            .await
            .unwrap()
            .map(|held| held.row.archive)
    }

    #[tokio::test]
    async fn mark_checked_writes_only_an_unchanged_row() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store(dir.path()).await;
        let name = "3-20261208T101500Z";
        put(&store, sortie(name, 1, 'a'), 100).await;

        let read = seen(&store).await;
        assert_eq!(read.1, 100, "the stamp is the row's indexed_at_ms");
        assert!(mark(&store, read, ArchiveState::FilesMissing).await);
        assert_eq!(state(&store).await, Some(ArchiveState::FilesMissing));

        let read = seen(&store).await;
        put(&store, sortie(name, 2, 'a'), 101).await;
        assert!(
            !mark(&store, read, ArchiveState::Ok).await,
            "another generation"
        );

        let read = seen(&store).await;
        put(&store, sortie(name, 2, 'b'), 101).await;
        assert!(
            !mark(&store, read, ArchiveState::HashMismatch).await,
            "other files"
        );

        let read = seen(&store).await;
        let key = key(name);
        store
            .write(Durability::Normal, move |tx| {
                index::mark_archive(
                    tx,
                    &key,
                    NonZeroU64::new(2).unwrap(),
                    ArchiveState::HashMismatch,
                )
            })
            .await
            .unwrap();
        assert!(
            !mark(&store, read, ArchiveState::Ok).await,
            "another archive_state"
        );
        assert_eq!(state(&store).await, Some(ArchiveState::HashMismatch));

        let read = seen(&store).await;
        put(&store, sortie(name, 2, 'b'), 200).await;
        assert!(
            !mark(&store, read, ArchiveState::FilesMissing).await,
            "indexed again"
        );
        assert_eq!(
            state(&store).await,
            Some(ArchiveState::Ok),
            "the new indexing stands"
        );

        let read = seen(&store).await;
        store
            .write(Durability::Normal, |tx| {
                tx.execute("DELETE FROM sorties", [])?;
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
        assert!(!mark(&store, read, ArchiveState::Ok).await, "deleted");
        assert_eq!(state(&store).await, None, "no row is recreated");
    }

    #[tokio::test]
    async fn an_entry_named_by_either_snapshot_is_not_an_orphan() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store(dir.path()).await;
        let archive = Archive::new(dir.path().join("sorties"));
        let s1 = "3-20261208T101500Z";
        let s2 = "3-20261208T111500Z";
        for (name, generation) in [(s1, 1), (s1, 2), (s1, 3), (s2, 1)] {
            let generation_dir =
                archive.generation_dir(&key(name), NonZeroU64::new(generation).unwrap());
            std::fs::create_dir_all(&generation_dir).unwrap();
            std::fs::write(generation_dir.join("x.bin"), b"x").unwrap();
        }
        put(&store, sortie(s1, 1, 'a'), 1).await;
        let before = store.read(named).await.unwrap();
        put(&store, sortie(s1, 2, 'a'), 2).await;
        put(&store, sortie(s2, 1, 'a'), 2).await;
        let after = store.read(named).await.unwrap();

        let orphans = find_orphans(archive.root(), &before, &after);
        let paths: Vec<&str> = orphans.iter().map(|orphan| orphan.path.as_str()).collect();
        assert_eq!(
            paths,
            [format!("{DEVICE}/{s1}/g3").as_str()],
            "g1 is named before, g2 and S2's g1 after; only g3 is named by neither"
        );
        assert_eq!(orphans[0].why, OrphanReason::UnnamedGeneration);
    }
}
