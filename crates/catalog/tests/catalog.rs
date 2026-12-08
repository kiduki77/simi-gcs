use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use catalog::{Catalog, SeedSummary};
use catalog_api::{PartDetail, PartKind, PartSpec, PartSummary, Shutter};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, ErrorEnvelope, Role};
use simi_store::Store;
use tempfile::TempDir;
use tower::ServiceExt;

const PREFIX: &str = "/api/catalog/v1";
const SHIPPED_PARTS: usize = 168;

/// A request with `x-test-actor: operator` is a logged-in operator.
struct FakeAuth;

impl Authenticator for FakeAuth {
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let actor = headers.get("x-test-actor").map(|_| Actor::User {
            id: 1,
            username: "operator".to_owned(),
            role: Role::Operator,
        });
        Box::pin(async move { Ok(actor) })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

struct Server {
    router: Router,
    catalog: Catalog,
    store: Store,
    _dir: TempDir,
}

async fn server() -> Server {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, catalog::MIGRATIONS])
        .await
        .unwrap();
    let catalog = Catalog::new(store.clone());
    let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(FakeAuth)))
        .nest(PREFIX, catalog.routes())
        .into_parts();
    Server {
        router,
        catalog,
        store,
        _dir: dir,
    }
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn json<T: serde::de::DeserializeOwned>(&self) -> T {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|error| panic!("{error}: {}", String::from_utf8_lossy(&self.body)))
    }

    fn header(&self, name: header::HeaderName) -> &str {
        self.headers[name].to_str().unwrap()
    }
}

async fn get(router: &Router, path: &str, headers: &[(&str, &str)]) -> Reply {
    let mut request = Request::get(format!("{PREFIX}{path}")).header(header::HOST, "localhost");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = router
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    Reply {
        status,
        headers,
        body,
    }
}

const OPERATOR: (&str, &str) = ("x-test-actor", "operator");

#[tokio::test]
async fn embedded_catalog_loads() {
    let server = server().await;
    let first = server.catalog.seed_shipped().await.unwrap();
    assert_eq!(
        first,
        SeedSummary {
            added: SHIPPED_PARTS,
            revised: 0,
            unchanged: 0,
            photos_written: SHIPPED_PARTS,
        }
    );

    let all = get(&server.router, "/parts", &[OPERATOR]).await;
    assert_eq!(all.status, StatusCode::OK);
    let all: Vec<PartSummary> = all.json();
    assert_eq!(all.len(), SHIPPED_PARTS);
    assert!(
        all.iter()
            .all(|part| part.part.revision == 1 && part.has_photo)
    );
    let count = |kind| all.iter().filter(|part| part.spec.kind() == kind).count();
    assert_eq!(
        PartKind::ALL.map(count),
        [62, 23, 12, 33, 16, 0, 9, 4, 9],
        "motor, propeller, frame, battery, esc, misc_payload, camera, gimbal, gimbal_camera"
    );

    let cameras: Vec<PartSummary> = get(&server.router, "/parts?kind=camera", &[OPERATOR])
        .await
        .json();
    assert_eq!(cameras.len(), 9);
    assert!(cameras.iter().all(|part| part.spec.camera().is_some()));

    let sony = get(
        &server.router,
        "/parts/sony__ilx-lr1-sel35f28z",
        &[OPERATOR],
    )
    .await;
    assert_eq!(sony.status, StatusCode::OK);
    let sony: PartDetail = sony.json();
    assert_eq!(sony.summary.part.revision, 1);
    assert_eq!(sony.summary.vendor, "Sony");
    let PartSpec::Camera { camera } = &sony.summary.spec else {
        panic!("{:?}", sony.summary.spec);
    };
    assert_eq!(camera.sensor_width_m, 0.0357);
    assert_eq!(
        (camera.image_width_px, camera.image_height_px),
        (9504, 6336)
    );
    assert_eq!(camera.shutter, Shutter::Mechanical);
    assert_eq!(sony.items["focal_length_m"]["basis"], "datasheet");
    assert!(sony.source_urls[0].starts_with("https://"));

    let siyi: PartDetail = get(&server.router, "/parts/siyi__a8-mini", &[OPERATOR])
        .await
        .json();
    let gimbal = siyi
        .summary
        .spec
        .gimbal()
        .expect("a gimbal camera has a gimbal");
    assert!(gimbal.pitch.is_some() && siyi.summary.spec.camera().is_some());

    let again = server.catalog.seed_shipped().await.unwrap();
    assert_eq!(
        again,
        SeedSummary {
            added: 0,
            revised: 0,
            unchanged: SHIPPED_PARTS,
            photos_written: 0,
        }
    );
    let rows: i64 = server
        .store
        .read(|conn| {
            conn.query_row("SELECT COUNT(*) FROM catalog_parts", [], |row| row.get(0))
                .map_err(simi_store::StoreError::from)
        })
        .await
        .unwrap();
    assert_eq!(rows, SHIPPED_PARTS as i64, "a restart adds no rows");
}

#[tokio::test]
async fn ids_and_kinds_are_checked_before_the_store() {
    let server = server().await;
    server.catalog.seed_shipped().await.unwrap();
    for path in [
        "/parts?kind=lens",
        "/parts/Sony",
        "/parts/sony%2Filx-lr1-sel35f28z",
        "/parts/..%2F..%2Fgcs.db/photo",
    ] {
        let reply = get(&server.router, path, &[OPERATOR]).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(reply.json::<ErrorEnvelope>().code, "bad_request", "{path}");
    }
    for path in [
        "/parts/sony__no-such-camera",
        "/parts/sony__no-such-camera/photo",
    ] {
        let reply = get(&server.router, path, &[OPERATOR]).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(
            reply.json::<ErrorEnvelope>().code,
            "part_not_found",
            "{path}"
        );
    }
}

#[tokio::test]
async fn part_photo_requires_session() {
    let server = server().await;
    server.catalog.seed_shipped().await.unwrap();
    let path = "/parts/siyi__a8-mini/photo";

    let anonymous = get(&server.router, path, &[]).await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    assert_eq!(anonymous.json::<ErrorEnvelope>().code, "unauthorized");
    let listing = get(&server.router, "/parts", &[]).await;
    assert_eq!(listing.status, StatusCode::UNAUTHORIZED);

    let photo = get(&server.router, path, &[OPERATOR]).await;
    assert_eq!(photo.status, StatusCode::OK);
    assert_eq!(photo.header(header::CONTENT_TYPE), "image/webp");
    assert_eq!(photo.header(header::CACHE_CONTROL), "private, no-cache");
    assert_eq!(photo.header(header::X_CONTENT_TYPE_OPTIONS), "nosniff");
    let shipped = include_bytes!("../assets/photos/siyi__a8-mini.webp");
    assert_eq!(photo.body, shipped);

    let etag = photo.header(header::ETAG).to_owned();
    let revalidated = get(
        &server.router,
        path,
        &[OPERATOR, ("if-none-match", etag.as_str())],
    )
    .await;
    assert_eq!(revalidated.status, StatusCode::NOT_MODIFIED);
    assert!(revalidated.body.is_empty());
    assert_eq!(revalidated.header(header::ETAG), etag);

    let stale = get(
        &server.router,
        path,
        &[OPERATOR, ("if-none-match", "\"0000\"")],
    )
    .await;
    assert_eq!(stale.status, StatusCode::OK);
}
