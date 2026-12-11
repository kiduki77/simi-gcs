//! Deleting held sorties from the archive (spec REC-22). An admin names one or many sorties and a
//! reason. The index rows go first, in one `Critical` transaction that also cancels the sortie's
//! open jobs and writes the tombstone and the audit row. The files go after, in a task that holds
//! the sortie's slot and finishes even when the client goes away.

use std::collections::VecDeque;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path as UrlPath, Query, State};
use serde::{Deserialize, Serialize};
use simi_http::{Actor, BoxFuture};
use tokio::sync::watch;
use utoipa::{IntoParams, ToSchema};

use crate::index::{ArchiveState, Holding, SortieKey};
use crate::release::SortieReleaseState;
use crate::retrieval::Retrievals;
use crate::{RecordOrigin, RecordsError};

/// A reason holds 1 to 500 characters after trimming.
pub const REASON_MIN_CHARS: usize = 1;
pub const REASON_MAX_CHARS: usize = 500;
/// Keys in one batch delete, check or rebuild.
pub const MAX_KEYS: usize = 200;
/// Entries the deletion book keeps for the app stream.
pub const DELETION_BOOK_CAPACITY: usize = 1000;

/// Test parts: awaited in the delete task right after its transaction committed, before the job
/// book, the deletion book, the `on_deleted` wake, the answer and the cleanup.
pub type AfterCommit = Arc<dyn Fn(SortieKey) -> BoxFuture<'static, ()> + Send + Sync>;

/// What [`Deletions::new`] needs.
pub struct DeletionParts {
    pub retrievals: Retrievals,
    /// `None` in the product.
    pub after_commit: Option<AfterCommit>,
}

/// `DELETE /sorties/{device_id}/{sortie_id}`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct SortieDeleteRequest {
    /// Missing reads as empty, which answers `invalid_reason`.
    #[serde(default)]
    pub reason: String,
    /// Required when the vehicle original was released, or may have been.
    #[serde(default)]
    pub confirm_last_copy: bool,
    /// The generation the caller means. Another held generation answers `sortie_changed`.
    pub generation: Option<u64>,
}

/// One key of a batch delete.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct SortieDeleteKey {
    pub device_id: String,
    pub sortie_id: String,
    pub generation: Option<u64>,
}

/// `POST /sorties/delete`. `confirm_last_copy` applies to every key.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct SortieBatchDeleteRequest {
    #[serde(default)]
    pub keys: Vec<SortieDeleteKey>,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub confirm_last_copy: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeletionOutcome {
    Deleted,
    /// A tombstone already records the deletion. Its generation, files and bytes are answered.
    AlreadyDeleted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SortieDeletion {
    pub device_id: String,
    pub sortie_id: String,
    pub outcome: DeletionOutcome,
    pub generation: u64,
    pub file_count: u64,
    pub bytes: u64,
    pub deleted_at_ms: i64,
    pub release_state: Option<SortieReleaseState>,
    pub last_copy_confirmed: bool,
}

/// Why one key of a batch was not deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeleteRefusal {
    SortieNotHeld,
    RetrievalInProgress,
    ReleaseInProgress,
    SortieDeletionInProgress,
    LastCopyUnconfirmed,
    SortieChanged,
    InternalError,
}

/// Exactly one of `deletion` and `refusal` is set. `release_state` is set with
/// `last_copy_unconfirmed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SortieBatchResult {
    pub device_id: String,
    pub sortie_id: String,
    pub deletion: Option<SortieDeletion>,
    pub refusal: Option<DeleteRefusal>,
    pub release_state: Option<SortieReleaseState>,
}

/// In request order, a repeated key once at its first position.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SortieBatchDeletion {
    pub results: Vec<SortieBatchResult>,
}

/// A deleted sortie, as the app stream sends it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SortieDeleted {
    pub device_id: String,
    pub sortie_id: String,
    pub generation: u64,
    pub sysid: Option<u8>,
}

/// The newest deletions, each under its sequence, at most [`DELETION_BOOK_CAPACITY`]. `next_seq`
/// is the sequence the next entry gets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeletionBook {
    pub next_seq: u64,
    pub recent: VecDeque<(u64, SortieDeleted)>,
}

/// What the age of a deletion candidate is counted from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgeBasis {
    Disarmed,
    Armed,
    Indexed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct DeletionCandidate {
    pub device_id: String,
    pub sortie_id: String,
    pub sysid: Option<u8>,
    pub origin: RecordOrigin,
    pub age_basis: AgeBasis,
    pub aged_at_ms: i64,
    pub bytes: u64,
    pub file_count: u64,
    pub holding: Holding,
    pub archive: ArchiveState,
    pub release_state: Option<SortieReleaseState>,
}

/// Oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct DeletionCandidates {
    pub candidates: Vec<DeletionCandidate>,
    /// Pass as `cursor` for the next page. `null` on the last page.
    pub next_cursor: Option<String>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct CandidatesQuery {
    /// 1 to 3650, default 365.
    older_than_days: Option<u32>,
    cursor: Option<String>,
    limit: Option<u32>,
}

/// The deletions and their tasks. Cheap to clone.
#[derive(Clone)]
pub struct Deletions {
    inner: Arc<DeletionParts>,
}

impl Deletions {
    pub fn new(parts: DeletionParts) -> Self {
        Self {
            inner: Arc::new(parts),
        }
    }

    /// Deletes one held sortie in a task that holds its slot, and answers at the commit.
    pub async fn delete(
        &self,
        actor: &Actor,
        device_id: &str,
        sortie_id: &str,
        request: SortieDeleteRequest,
    ) -> Result<SortieDeletion, RecordsError> {
        let _ = (&self.inner, actor, device_id, sortie_id, request);
        let _ = crate::retrieval::SlotHolder::Deletion;
        todo!("G6-10a: Deletions::delete")
    }

    /// Deletes each key in order in one detached task.
    pub async fn delete_batch(
        &self,
        actor: &Actor,
        request: SortieBatchDeleteRequest,
    ) -> Result<SortieBatchDeletion, RecordsError> {
        let _ = (actor, request);
        todo!("G6-10a: Deletions::delete_batch")
    }

    /// The newest deletions, for the app stream.
    pub fn book(&self) -> watch::Receiver<DeletionBook> {
        todo!("G6-10a: Deletions::book")
    }

    /// Waits for the batch tasks, which end once every reserve refuses after `Retrievals::stop`.
    pub async fn stop(&self) {
        todo!("G6-10a: Deletions::stop")
    }

    async fn candidates(&self, query: CandidatesQuery) -> Result<DeletionCandidates, RecordsError> {
        let _ = (query.older_than_days, query.cursor, query.limit);
        todo!("G6-10a: deletion candidates")
    }
}

/// Deletes a held sortie with a reason. Admins only. A sortie whose vehicle original was released,
/// or may have been, needs `confirm_last_copy`.
#[utoipa::path(delete, path = "/sorties/{device_id}/{sortie_id}",
    params(("device_id" = String, Path), ("sortie_id" = String, Path)),
    request_body = SortieDeleteRequest,
    responses(
        (status = 200, body = SortieDeletion),
        (status = 400, description = "invalid_reason"),
        (status = 404, description = "sortie_not_held"),
        (status = 409, description = "retrieval_in_progress, release_in_progress, sortie_deletion_in_progress, last_copy_unconfirmed or sortie_changed"),
        (status = 500, description = "internal_error"),
    ))]
pub(crate) async fn delete_sortie(
    State(deletions): State<Deletions>,
    actor: Actor,
    UrlPath((device_id, sortie_id)): UrlPath<(String, String)>,
    Json(request): Json<SortieDeleteRequest>,
) -> Result<Json<SortieDeletion>, RecordsError> {
    Ok(Json(
        deletions
            .delete(&actor, &device_id, &sortie_id, request)
            .await?,
    ))
}

/// Deletes up to 200 held sorties with one reason, answering each.
#[utoipa::path(post, path = "/sorties/delete",
    request_body = SortieBatchDeleteRequest,
    responses(
        (status = 200, body = SortieBatchDeletion),
        (status = 400, description = "invalid_reason, no_sorties_chosen or too_many_sorties"),
    ))]
pub(crate) async fn delete_sorties(
    State(deletions): State<Deletions>,
    actor: Actor,
    Json(request): Json<SortieBatchDeleteRequest>,
) -> Result<Json<SortieBatchDeletion>, RecordsError> {
    Ok(Json(deletions.delete_batch(&actor, request).await?))
}

/// Held sorties older than `older_than_days`, oldest first, without those being retrieved.
#[utoipa::path(get, path = "/sorties/deletion-candidates", params(CandidatesQuery),
    responses(
        (status = 200, body = DeletionCandidates),
        (status = 400, description = "invalid_query"),
    ))]
pub(crate) async fn deletion_candidates(
    State(deletions): State<Deletions>,
    Query(query): Query<CandidatesQuery>,
) -> Result<Json<DeletionCandidates>, RecordsError> {
    Ok(Json(deletions.candidates(query).await?))
}
