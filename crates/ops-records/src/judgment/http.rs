//! `GET /sorties/{device_id}/{sortie_id}/judgment` and `POST /sorties/judgments`.

use axum::Json;
use axum::extract::{Path, State};

use super::service::{GroupJudgmentAnswer, GroupJudgmentRequest, Judgments, SortieJudgmentAnswer};
use crate::RecordsError;
use crate::index::{DeviceId, SortieId, SortieKey};

#[utoipa::path(get, path = "/sorties/{device_id}/{sortie_id}/judgment",
    params(("device_id" = String, Path), ("sortie_id" = String, Path)),
    responses(
        (status = 200, body = SortieJudgmentAnswer),
        (status = 422, description = "invalid_sortie_key"),
        (status = 404, description = "sortie_not_held"),
        (status = 503, description = "records_unavailable"),
    ))]
pub(crate) async fn sortie_judgment(
    State(judgments): State<Judgments>,
    Path((device_id, sortie_id)): Path<(String, String)>,
) -> Result<Json<SortieJudgmentAnswer>, RecordsError> {
    let key = DeviceId::parse(&device_id)
        .zip(SortieId::parse(&sortie_id))
        .map(|(device, sortie)| SortieKey { device, sortie })
        .ok_or_else(|| RecordsError::InvalidSortieKey {
            value: format!("{device_id}/{sortie_id}"),
        })?;
    judgments.sortie(&key).await.map(Json)
}

#[utoipa::path(post, path = "/sorties/judgments",
    request_body = GroupJudgmentRequest,
    responses(
        (status = 200, body = GroupJudgmentAnswer),
        (status = 422, description = "sortie_keys_too_many, invalid_sortie_key"),
        (status = 404, description = "sortie_not_held"),
        (status = 503, description = "records_unavailable"),
    ))]
pub(crate) async fn group_judgment(
    State(judgments): State<Judgments>,
    Json(request): Json<GroupJudgmentRequest>,
) -> Result<Json<GroupJudgmentAnswer>, RecordsError> {
    judgments.group(&request.sorties).await.map(Json)
}
