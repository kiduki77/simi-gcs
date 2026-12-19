//! `GET /lineage/{kind}/{id}` (spec REC-26): one record's ancestors nearest first, the edges
//! between them, its direct children, and what could not be resolved.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use simi_store::Store;

use crate::RecordsError;
use crate::archive_io::ContextPort;

#[derive(Clone)]
pub(crate) struct Lineage {
    pub(crate) store: Store,
    pub(crate) context: Arc<dyn ContextPort>,
}

#[utoipa::path(get, path = "/lineage/{kind}/{id}",
    params(("kind" = String, Path), ("id" = String, Path)),
    responses(
        (status = 200, description = "LineageTrace"),
        (status = 422, description = "invalid_lineage_node"),
        (status = 503, description = "records_unavailable"),
    ))]
pub(crate) async fn get_lineage(
    State(lineage): State<Lineage>,
    Path((_kind, _id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, RecordsError> {
    let _ = (&lineage.store, &lineage.context);
    todo!("G6-12: lineage read")
}
