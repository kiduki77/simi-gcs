//! Sortie file tickets and playback (spec REC-11): a read ticket for one indexed file of a held
//! sortie, a URL that serves that file with byte ranges, and a segment index spliced into a
//! fragmented MP4 so it plays at once.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use serde::{Deserialize, Serialize};
use simi_store::Store;
use utoipa::{IntoParams, ToSchema};

use crate::RecordsError;
use crate::index::Archive;

/// The ticket book and the segment index verdicts, over the sortie index and the archive.
#[derive(Clone)]
pub struct Files {
    #[expect(
        dead_code,
        reason = "acceptance-test scaffolding; the implementation reads it"
    )]
    inner: Arc<Inner>,
}

#[expect(
    dead_code,
    reason = "acceptance-test scaffolding; the implementation reads them"
)]
struct Inner {
    index: Store,
    archive: Archive,
    clock: Arc<dyn ops_api::Clock>,
}

impl Files {
    pub fn new(index: Store, archive: Archive, clock: Arc<dyn ops_api::Clock>) -> Files {
        Files {
            inner: Arc::new(Inner {
                index,
                archive,
                clock,
            }),
        }
    }

    /// File bodies alive now. A test hook.
    #[doc(hidden)]
    pub fn open_readers(&self) -> usize {
        todo!("G6-06")
    }

    /// Segment index verdicts built so far, a sidx or "none". A test hook.
    #[doc(hidden)]
    pub fn sidx_builds(&self) -> usize {
        todo!("G6-06")
    }
}

/// A URL that opens one file without a session, until `expires_at_ms`.
#[derive(Debug, Serialize, ToSchema)]
pub struct FileTicket {
    pub url: String,
    pub expires_at_ms: i64,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct FileQuery {
    /// The archived bytes as an attachment, never spliced.
    #[serde(default)]
    pub download: bool,
}

/// A read ticket for one file the held sortie indexes. `name` is the indexed path as one segment.
#[utoipa::path(post, path = "/sorties/{device_id}/{sortie_id}/files/{name}/ticket",
    params(("device_id" = String, Path), ("sortie_id" = String, Path), ("name" = String, Path)),
    responses(
        (status = 200, body = FileTicket),
        (status = 404, description = "sortie_not_held or sortie_file_not_held"),
        (status = 409, description = "sortie_file_damaged"),
        (status = 503, description = "records_unavailable"),
    ))]
pub(crate) async fn issue_ticket(
    State(_files): State<Files>,
    UrlPath((_device_id, _sortie_id, _name)): UrlPath<(String, String, String)>,
) -> Result<Json<FileTicket>, RecordsError> {
    todo!("G6-06")
}

/// The ticket's file, with byte ranges.
#[utoipa::path(get, path = "/files/{ticket}",
    params(("ticket" = String, Path), FileQuery),
    responses(
        (status = 200, description = "The file", content_type = "application/octet-stream"),
        (status = 206, description = "One range of the file"),
        (status = 404, description = "unknown_file_ticket"),
        (status = 409, description = "sortie_file_damaged"),
        (status = 416, description = "The range is past the end"),
        (status = 503, description = "records_unavailable"),
    ))]
pub(crate) async fn serve_file(
    State(_files): State<Files>,
    UrlPath(_ticket): UrlPath<String>,
    Query(_query): Query<FileQuery>,
    _headers: HeaderMap,
) -> Result<Response, RecordsError> {
    todo!("G6-06")
}
