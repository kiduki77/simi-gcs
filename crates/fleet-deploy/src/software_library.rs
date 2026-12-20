//! Signed drone software releases (DEP-20): `POST /software` keeps a bundle a trusted key signed
//! as `var/drone-releases/<bundle_sha256>.tar.xz` with one `drone_releases` row, and
//! `GET /software` lists them.

use std::io;
use std::path::Path;
use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use simi_http::{ApiError, BoxFuture};

use crate::kinds::software::SoftwareUpdates;

/// A named moment on an async task. The future the seam returns is awaited there, so a test can
/// hold the moment.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Point {
    /// An upload verified its bundle's signature and read its manifest; the library lock is next.
    UploadVerified { version: String },
    /// Under the library lock, a prune found `version` used by no open job; deleting its row is
    /// next.
    PruneChecked { version: String },
    /// Under the library lock, a software start found the bundle file of `version`; the engine
    /// insert is next.
    StartChecked { version: String },
}

/// A filesystem step on the thread that runs it. The seam may answer `Err` to fail the step with
/// that error instead of running it.
#[derive(Debug)]
#[non_exhaustive]
pub enum FsEvent<'a> {
    /// A free-space read of the library folder. Setting `free` replaces what the volume reports.
    FreeSpace { free: &'a mut Option<u64> },
    /// A release bundle file is about to be removed. `Err` fails the remove, as Windows does while
    /// the transfer listener has the file open.
    Remove { path: &'a Path },
}

pub type PointSeam = Arc<dyn Fn(Point) -> BoxFuture<'static, ()> + Send + Sync>;
pub type FsSeam = Arc<dyn Fn(FsEvent<'_>) -> io::Result<()> + Send + Sync>;

/// Test seams. Production opens with `Seams::default()`, which changes nothing.
#[derive(Clone, Default)]
pub struct Seams {
    pub point: Option<PointSeam>,
    pub fs: Option<FsSeam>,
}

#[utoipa::path(post, path = "/software",
    request_body(content = inline(Vec<u8>), content_type = "application/octet-stream"),
    responses((status = 201, description = "The stored release"),
        (status = 200, description = "The same bytes were already stored")))]
pub(crate) async fn upload(
    State(_software): State<SoftwareUpdates>,
    _headers: HeaderMap,
    _body: Body,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    todo!("G5-29: stream, verify, store and prune")
}

#[utoipa::path(get, path = "/software", responses((status = 200, description = "The library")))]
pub(crate) async fn list(
    State(_software): State<SoftwareUpdates>,
) -> Result<Json<serde_json::Value>, ApiError> {
    todo!("G5-29: list the stored releases")
}
