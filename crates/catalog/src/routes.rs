//! `/api/catalog/v1`. Reads for a logged-in user and snapshot import for
//! an admin.

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use catalog_api::{
    CatalogSnapshot, MAX_SNAPSHOT_BYTES, PartDetail, PartId, PartKind, PartSummary, SnapshotError,
};
use serde::Deserialize;
use simi_http::{Actor, AssistantClass, Audit, Auth, Role, RouteSpec, Routes};
use utoipa::IntoParams;

use crate::db::{self, PhotoLookup};
use crate::{Catalog, CatalogError, SnapshotImport};

/// Photos change only when a new catalog is seeded or imported, so the
/// browser keeps its copy and asks with its ETag whether it is still good.
const PHOTO_CACHE: &str = "private, no-cache";

impl Catalog {
    /// The routes to nest under `/api/catalog/v1`.
    pub fn routes(&self) -> Routes {
        let read = RouteSpec {
            auth: Auth::Session(Role::Operator),
            audit: Audit::NotAudited("read only"),
            assistant: AssistantClass::Read,
        };
        Routes::new()
            .route(simi_http::handler!(list_parts), read)
            .route(simi_http::handler!(get_part), read)
            .route(
                simi_http::handler!(part_photo),
                RouteSpec {
                    assistant: AssistantClass::Forbidden,
                    ..read
                },
            )
            .route(
                simi_http::handler!(import_snapshot),
                RouteSpec {
                    auth: Auth::Session(Role::Admin),
                    audit: Audit::NotAudited(
                        "audited in the import's own transaction, with the file digest and                          counts, so the row exists exactly when the import committed",
                    ),
                    assistant: AssistantClass::Forbidden,
                },
            )
            .with_state(self.clone())
    }
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct ListQuery {
    /// Only parts of this kind.
    // Inline, since a parameter's schema reference is not collected into
    // the document's components.
    #[param(inline)]
    kind: Option<PartKind>,
}

/// The latest revision of every part, ordered by vendor and model name.
#[utoipa::path(get, path = "/parts", params(ListQuery), responses((status = 200, body = [PartSummary])))]
async fn list_parts(
    State(catalog): State<Catalog>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Vec<PartSummary>>, CatalogError> {
    let kind = query.kind;
    let parts = catalog
        .store
        .read(move |conn| db::latest_parts(conn, kind))
        .await?;
    Ok(Json(parts))
}

/// The latest revision of one part, with every value.
#[utoipa::path(
    get,
    path = "/parts/{id}",
    params(("id" = PartId, Path)),
    responses((status = 200, body = PartDetail))
)]
async fn get_part(
    State(catalog): State<Catalog>,
    Path(id): Path<PartId>,
) -> Result<Json<PartDetail>, CatalogError> {
    let part = catalog
        .store
        .read(move |conn| db::part(conn, &id, None))
        .await?
        .ok_or(CatalogError::PartNotFound)?;
    Ok(Json(part))
}

/// The part's product photo. Answers 304 when `If-None-Match` names the
/// photo's current ETag.
#[utoipa::path(
    get,
    path = "/parts/{id}/photo",
    params(("id" = PartId, Path)),
    responses(
        (status = 200, description = "The photo: webp, png, or jpeg", content_type = "image/*"),
        (status = 304, description = "The cached photo is current"),
    )
)]
async fn part_photo(
    State(catalog): State<Catalog>,
    Path(id): Path<PartId>,
    headers: HeaderMap,
) -> Result<Response, CatalogError> {
    let photo = match catalog.store.read(move |conn| db::photo(conn, &id)).await? {
        PhotoLookup::Found(photo) => photo,
        PhotoLookup::NoPhoto => return Err(CatalogError::PhotoNotFound),
        PhotoLookup::NoPart => return Err(CatalogError::PartNotFound),
    };
    let etag = format!("\"{}\"", photo.sha256);
    let cached = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|tags| {
            tags.split(',')
                .map(|tag| tag.trim().trim_start_matches("W/"))
                .any(|tag| tag == etag || tag == "*")
        });
    let etag = HeaderValue::from_str(&etag).expect("a hex digest in quotes is a header value");
    let cache = [
        (header::ETAG, etag),
        (header::CACHE_CONTROL, HeaderValue::from_static(PHOTO_CACHE)),
    ];
    if cached {
        return Ok((StatusCode::NOT_MODIFIED, cache).into_response());
    }
    let content_type =
        HeaderValue::from_str(&photo.content_type).map_err(|_| CatalogError::StorageUnavailable)?;
    Ok((
        cache,
        [
            (header::CONTENT_TYPE, content_type),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
        ],
        photo.bytes,
    )
        .into_response())
}

/// A `.simicatalog` file's bytes.
#[derive(utoipa::ToSchema)]
#[schema(value_type = String, format = Binary)]
#[expect(dead_code, reason = "only describes the request body")]
struct SnapshotFile(Vec<u8>);

/// Imports a `.simicatalog` file, the request body as is. A part new to the
/// catalog gets revision 1 and a part whose content differs from its latest
/// revision gets the next one. Earlier revisions never change. A refused
/// file imports nothing.
#[utoipa::path(
    post,
    path = "/snapshots",
    request_body(
        content = inline(SnapshotFile),
        content_type = "application/octet-stream",
        description = "A .simicatalog file"
    ),
    responses((status = 200, body = SnapshotImport))
)]
async fn import_snapshot(
    actor: Actor,
    State(catalog): State<Catalog>,
    body: Body,
) -> Result<Json<SnapshotImport>, CatalogError> {
    let bytes = axum::body::to_bytes(body, MAX_SNAPSHOT_BYTES)
        .await
        .map_err(|_| CatalogError::SnapshotTooLarge)?;
    let file_bytes = bytes.len();
    // Parsing and hashing a file near the cap takes long enough to stall an
    // async worker.
    let snapshot = tokio::task::spawn_blocking(move || CatalogSnapshot::read(&bytes))
        .await
        .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
        .inspect_err(|error: &SnapshotError| {
            tracing::warn!(?actor, %error, "catalog snapshot refused");
        })?;
    Ok(Json(catalog.import(&actor, snapshot, file_bytes).await?))
}
