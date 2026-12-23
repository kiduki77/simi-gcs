//! `GET /sorties/{device_id}/{sortie_id}/judgment` and `POST /sorties/judgments`.

use axum::Json;
use axum::extract::{Path, State};

use super::service::{GroupJudgmentAnswer, GroupJudgmentRequest, Judgments, SortieJudgmentAnswer};
use crate::RecordsError;

#[utoipa::path(get, path = "/sorties/{device_id}/{sortie_id}/judgment",
    params(("device_id" = String, Path), ("sortie_id" = String, Path)),
    responses(
        (status = 200, body = SortieJudgmentAnswer),
        (status = 422, description = "invalid_sortie_key"),
        (status = 404, description = "sortie_not_held"),
        (status = 503, description = "records_unavailable"),
    ))]
pub(crate) async fn sortie_judgment(
    State(_judgments): State<Judgments>,
    Path((_device_id, _sortie_id)): Path<(String, String)>,
) -> Result<Json<SortieJudgmentAnswer>, RecordsError> {
    todo!("G6-09c: GET judgment")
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
    State(_judgments): State<Judgments>,
    Json(_request): Json<GroupJudgmentRequest>,
) -> Result<Json<GroupJudgmentAnswer>, RecordsError> {
    todo!("G6-09c: POST group judgment")
}
