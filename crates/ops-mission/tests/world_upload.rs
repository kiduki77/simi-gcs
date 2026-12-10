//! World package uploads over HTTP: one at a time, a stalled one is dropped, and a dropped one
//! leaves nothing behind.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use futures_util::StreamExt;
use ops_mission::terrain::{Download, Glo30Remote, Terrain, TerrainConfig};
use ops_mission::world_import::{WorldPackages, WorldPackagesConfig};
use serde_json::Value;
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::Store;
use tempfile::TempDir;
use tower::ServiceExt;

const BOUNDARY: &str = "simi-world-boundary";

struct Admin;

impl Authenticator for Admin {
    fn identify<'a>(&'a self, _: &'a HeaderMap) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        Box::pin(async {
            Ok(Some(Actor::User {
                id: 1,
                username: "admin".to_owned(),
                role: Role::Admin,
            }))
        })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

struct Offline;

impl Glo30Remote for Offline {
    fn enabled(&self) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }

    fn download<'a>(&'a self, _: &'a str, _: &'a Path) -> BoxFuture<'a, Result<Download, String>> {
        Box::pin(async { Err("offline".to_owned()) })
    }
}

async fn router(dir: &TempDir, idle: Duration) -> Router {
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, ops_mission::MIGRATIONS])
        .await
        .unwrap();
    let terrain = Terrain::new(
        TerrainConfig::glo30(dir.path().join("glo30")),
        Arc::new(Offline),
    );
    let packages = WorldPackages::open(
        store.clone(),
        WorldPackagesConfig {
            upload_idle: idle,
            ..WorldPackagesConfig::new(dir.path().join("world-packages"))
        },
        terrain,
    )
    .await
    .unwrap();
    Api::new(ApiContext::new(store, Arc::new(Admin)))
        .nest(
            "/api/ops/v1",
            ops_mission::world_import_http::routes(packages),
        )
        .into_parts()
        .0
}

/// Posts a form whose `file` part starts and then sends nothing more, or one that is not valid
/// multipart.
async fn post(router: &Router, stalls: bool) -> (StatusCode, Value) {
    let start = Bytes::from(format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a\"\r\n\r\nab"
    ));
    let body = if stalls {
        Body::from_stream(
            futures_util::stream::iter([Ok::<_, std::io::Error>(start)])
                .chain(futures_util::stream::pending()),
        )
    } else {
        Body::from("not multipart")
    };
    let request = Request::post("/api/ops/v1/world-packages")
        .header(header::HOST, "localhost")
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .header(header::CONTENT_LENGTH, 1000)
        .body(body)
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn receiving(dir: &Path) -> bool {
    std::fs::read_dir(dir).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".incoming-")
    })
}

#[tokio::test]
async fn one_upload_at_a_time_and_a_stalled_one_times_out() {
    let dir = TempDir::new().unwrap();
    let router = router(&dir, Duration::from_secs(2)).await;
    let stalled = tokio::spawn({
        let router = router.clone();
        async move { post(&router, true).await }
    });
    // The stalled upload holds the right to upload once it streams to its incoming file.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !receiving(&dir.path().join("world-packages")) {
        assert!(
            Instant::now() < deadline,
            "the stalled upload never started"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (status, body) = post(&router, false).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "world_import_busy");
    let (status, body) = stalled.await.unwrap();
    assert_eq!(status, StatusCode::REQUEST_TIMEOUT, "{body}");
    assert_eq!(body["code"], "upload_timeout");
    let (status, body) = post(&router, false).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn a_dropped_upload_leaves_no_file() {
    let dir = TempDir::new().unwrap();
    let router = router(&dir, Duration::from_secs(60)).await;
    let stalled = tokio::spawn({
        let router = router.clone();
        async move { post(&router, true).await }
    });
    let packages = dir.path().join("world-packages");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !receiving(&packages) {
        assert!(
            Instant::now() < deadline,
            "the stalled upload never started"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // As when the client goes away: the request is dropped mid-body.
    stalled.abort();
    assert!(stalled.await.unwrap_err().is_cancelled());
    // Removed off the async threads, soon after.
    let deadline = Instant::now() + Duration::from_secs(10);
    while receiving(&packages) {
        assert!(
            Instant::now() < deadline,
            "the dropped upload's file stayed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (status, body) = post(&router, false).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}
