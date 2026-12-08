use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use catalog::{Catalog, SeedSummary, SnapshotImport};
use catalog_api::{
    CatalogRead, CatalogSnapshot, ContentHash, MAX_SNAPSHOT_BYTES, PartDetail, PartEntry, PartId,
    PartKind, PartRef, PartSummary, PhotoSha256,
};
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, ErrorEnvelope, Role};
use simi_store::{Store, StoreError};
use tempfile::TempDir;
use tower::ServiceExt;

const PREFIX: &str = "/api/catalog/v1";
const SHIPPED_PARTS: usize = 168;
const SONY: &str = "sony__ilx-lr1-sel35f28z";
const SONY_PHOTO: &[u8] = include_bytes!("../assets/photos/sony__ilx-lr1-sel35f28z.webp");
const MINIMAL: &[u8] = include_bytes!("../../catalog-api/tests/fixtures/minimal.simicatalog");
/// A 1x1 PNG.
const PIXEL: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0x63, 0xd0, 0xca, 0xbf, 0x00,
    0x00, 0x02, 0x30, 0x01, 0x6a, 0xac, 0x98, 0xaf, 0xda, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e,
    0x44, 0xae, 0x42, 0x60, 0x82,
];

const ADMIN: (&str, &str) = ("x-test-actor", "admin");
const OPERATOR: (&str, &str) = ("x-test-actor", "operator");

/// `x-test-actor: admin` or `operator` is that logged-in user.
struct FakeAuth;

impl Authenticator for FakeAuth {
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let actor = headers.get("x-test-actor").map(|value| {
            let admin = value == "admin";
            Actor::User {
                id: if admin { 1 } else { 2 },
                username: value.to_str().unwrap().to_owned(),
                role: if admin { Role::Admin } else { Role::Operator },
            }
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

impl Server {
    async fn seeded() -> Server {
        let dir = TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[simi_http::MIGRATIONS, catalog::MIGRATIONS])
            .await
            .unwrap();
        let catalog = Catalog::new(store.clone());
        catalog.seed_shipped().await.unwrap();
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

    async fn send(&self, request: Request<Body>) -> (StatusCode, Vec<u8>) {
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        (status, body)
    }

    async fn import(&self, actor: Option<(&str, &str)>, file: Vec<u8>) -> (StatusCode, Vec<u8>) {
        let mut request = Request::post(format!("{PREFIX}/snapshots"))
            .header(header::HOST, "localhost")
            .header(header::CONTENT_TYPE, "application/octet-stream");
        if let Some((name, value)) = actor {
            request = request.header(name, value);
        }
        self.send(request.body(Body::from(file)).unwrap()).await
    }

    /// An admin import whose body is `body`, sent without Content-Length.
    fn streamed_import(body: Body) -> Request<Body> {
        Request::post(format!("{PREFIX}/snapshots"))
            .header(header::HOST, "localhost")
            .header(ADMIN.0, ADMIN.1)
            .body(body)
            .unwrap()
    }

    async fn imported(&self, file: Vec<u8>) -> SnapshotImport {
        let (status, body) = self.import(Some(ADMIN), file).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        serde_json::from_slice(&body).unwrap()
    }

    async fn refused(&self, file: Vec<u8>) -> (StatusCode, ErrorEnvelope) {
        let (status, body) = self.import(Some(ADMIN), file).await;
        (status, serde_json::from_slice(&body).unwrap())
    }

    async fn get(&self, path: &str) -> (StatusCode, Vec<u8>) {
        let request = Request::get(format!("{PREFIX}{path}"))
            .header(header::HOST, "localhost")
            .header(OPERATOR.0, OPERATOR.1);
        self.send(request.body(Body::empty()).unwrap()).await
    }

    async fn get_owned(&self, path: String) -> (StatusCode, Vec<u8>) {
        self.get(&path).await
    }

    async fn list(&self) -> Vec<PartSummary> {
        serde_json::from_slice(&self.get("/parts").await.1).unwrap()
    }

    async fn resolve(&self, id: &str, revision: u32) -> Option<PartDetail> {
        let part = PartRef {
            id: PartId::parse(id).unwrap(),
            revision,
        };
        self.catalog.resolve(part).await.unwrap()
    }

    async fn count(&self, sql: &'static str) -> i64 {
        self.store
            .read(move |conn| {
                conn.query_row(sql, [], |row| row.get(0))
                    .map_err(StoreError::from)
            })
            .await
            .unwrap()
    }

    /// Every catalog row and every import audit row, to show a refused
    /// import changed nothing.
    async fn rows(&self) -> [i64; 3] {
        [
            self.count("SELECT COUNT(*) FROM catalog_parts").await,
            self.count("SELECT COUNT(*) FROM catalog_photos").await,
            self.count("SELECT COUNT(*) FROM audit_events").await,
        ]
    }
}

/// A shipped part's latest revision as a snapshot would carry it.
async fn shipped_entry(server: &Server, id: &str, photo: Option<&[u8]>) -> PartEntry {
    let detail = server.resolve(id, 1).await.unwrap();
    PartEntry {
        id: detail.summary.part.id,
        kind: detail.summary.spec.kind(),
        vendor: detail.summary.vendor,
        model_name: detail.summary.model_name,
        source_urls: detail.source_urls,
        note: detail.note,
        items: detail.items,
        photo_sha256: photo.map(PhotoSha256::of),
    }
}

fn new_camera(id: &str) -> PartEntry {
    let mut camera: PartEntry = serde_json::from_slice::<Value>(MINIMAL).unwrap()["parts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|part| part["kind"] == "camera")
        .map(|part| serde_json::from_value(part.clone()).unwrap())
        .unwrap();
    camera.id = PartId::parse(id).unwrap();
    camera.photo_sha256 = None;
    camera
}

fn file(parts: Vec<PartEntry>, photos: Vec<&[u8]>) -> Vec<u8> {
    let photos = photos.into_iter().map(<[u8]>::to_vec).collect();
    CatalogSnapshot::new(parts, photos).unwrap().to_bytes()
}

fn set_value(entry: &mut PartEntry, item: &str, value: Value) {
    entry.items[item]["value"] = value;
}

#[tokio::test]
async fn the_fixture_adds_its_parts() {
    let server = Server::seeded().await;
    let imported = server.imported(MINIMAL.to_vec()).await;
    let added: Vec<&str> = imported.added.iter().map(|part| part.id.as_str()).collect();
    assert_eq!(added, ["simi-test__battery-1", "simi-test__cam-1"]);
    assert!(imported.added.iter().all(|part| part.revision == 1));
    assert_eq!((imported.revised.len(), imported.unchanged), (0, 0));
    assert_eq!(server.list().await.len(), SHIPPED_PARTS + 2);

    let (status, photo) = server.get("/parts/simi-test__cam-1/photo").await;
    assert_eq!((status, photo.as_slice()), (StatusCode::OK, PIXEL));
    let (status, _) = server.get("/parts/simi-test__battery-1/photo").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let again = server.imported(MINIMAL.to_vec()).await;
    assert_eq!(
        (again.added.len(), again.revised.len(), again.unchanged),
        (0, 0, 2)
    );
    assert_eq!(server.list().await.len(), SHIPPED_PARTS + 2);
}

#[tokio::test]
async fn import_requires_admin() {
    let server = Server::seeded().await;
    let before = server.rows().await;
    let (status, body) = server.import(Some(OPERATOR), MINIMAL.to_vec()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        serde_json::from_slice::<ErrorEnvelope>(&body).unwrap().code,
        "forbidden"
    );
    let (status, _) = server.import(None, MINIMAL.to_vec()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(server.rows().await, before);
}

#[tokio::test]
async fn import_is_audited_with_digest_and_counts() {
    let server = Server::seeded().await;
    let imported = server.imported(MINIMAL.to_vec()).await;
    let digest = CatalogSnapshot::read(MINIMAL).unwrap().digest().to_string();
    assert_eq!(imported.digest, digest);
    let (actor, target, params): (String, String, String) = server
        .store
        .read(|conn| {
            conn.query_row(
                "SELECT actor, target, params_json FROM audit_events
                 WHERE kind = 'catalog.snapshot.import' AND result = 'accepted'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .map_err(StoreError::from)
        })
        .await
        .unwrap();
    assert_eq!(actor, "user:admin");
    assert_eq!(target, format!("snapshots/{digest}"));
    let params: Value = serde_json::from_str(&params).unwrap();
    assert_eq!(
        params,
        json!({
            "digest": digest,
            "file_bytes": MINIMAL.len(),
            "parts": 2,
            "photos": 1,
            "added": 2,
            "revised": 0,
            "unchanged": 0,
        })
    );
}

/// The file is refused whole when one of its parts conflicts with the
/// catalog, after earlier parts were already written in the transaction.
#[tokio::test]
async fn snapshot_all_or_nothing() {
    let server = Server::seeded().await;
    let motors = server.catalog.parts(Some(PartKind::Motor)).await.unwrap();
    let last_motor = motors
        .iter()
        .map(|part| part.part.id.as_str())
        .max()
        .unwrap();
    assert!(last_motor > SONY);
    let mut not_a_motor = shipped_entry(&server, last_motor, None).await;
    not_a_motor.kind = PartKind::Battery;
    let mut sony = shipped_entry(&server, SONY, Some(SONY_PHOTO)).await;
    set_value(&mut sony, "sensor_width_m", json!(0.0358));
    let conflicting = file(
        vec![new_camera("0-new-camera"), sony, not_a_motor],
        vec![SONY_PHOTO],
    );

    let before = server.rows().await;
    let listed = server.list().await;
    let (status, error) = server.refused(conflicting).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error.code, "part_kind_changed");
    assert_eq!(error.params["part"], last_motor);
    assert_eq!(server.rows().await, before, "no part, photo, or audit row");
    assert_eq!(server.list().await, listed);
    assert_eq!(server.resolve(SONY, 2).await, None);
    assert_eq!(server.resolve("0-new-camera", 1).await, None);

    // A broken photo at the end of an otherwise good file.
    let mut object: serde_json::Map<String, Value> = serde_json::from_slice(MINIMAL).unwrap();
    object["photos"][0]["sha256"] = PhotoSha256::of(b"other").to_string().into();
    object.remove("digest");
    let digest = ContentHash::of(&object).unwrap();
    object.insert("digest".to_owned(), digest.to_string().into());
    let (status, error) = server.refused(serde_json::to_vec(&object).unwrap()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(error.code, "snapshot_invalid");
    assert_eq!(error.params["problem"], "photo_sha256_mismatch");
    assert_eq!(server.rows().await, before);
}

#[tokio::test]
async fn existing_part_refs_keep_their_values() {
    let server = Server::seeded().await;
    let shipped_sony = server.resolve(SONY, 1).await.unwrap();
    let as_shipped = shipped_entry(&server, SONY, Some(SONY_PHOTO)).await;

    let unchanged = server
        .imported(file(vec![as_shipped.clone()], vec![SONY_PHOTO]))
        .await;
    assert_eq!(
        (
            unchanged.added.len(),
            unchanged.revised.len(),
            unchanged.unchanged
        ),
        (0, 0, 1),
        "a snapshot copy of a shipped part is the same content"
    );

    let mut changed = as_shipped.clone();
    set_value(&mut changed, "sensor_width_m", json!(0.0358));
    changed.photo_sha256 = Some(PhotoSha256::of(PIXEL));
    let imported = server
        .imported(file(
            vec![changed, new_camera("simi-test__cam-2")],
            vec![PIXEL],
        ))
        .await;
    let sony_2 = PartRef {
        id: PartId::parse(SONY).unwrap(),
        revision: 2,
    };
    assert_eq!(imported.revised, [sony_2]);
    assert_eq!(imported.added.len(), 1);

    assert_eq!(server.resolve(SONY, 1).await.unwrap(), shipped_sony);
    let revised = server.resolve(SONY, 2).await.unwrap();
    assert_eq!(
        revised.summary.spec.camera().unwrap().sensor_width_m,
        0.0358
    );
    let listed = server.list().await;
    assert_eq!(listed.len(), SHIPPED_PARTS + 1);
    let sony = listed.iter().find(|part| part.part.id.as_str() == SONY);
    assert_eq!(sony.unwrap().part.revision, 2);
    let (_, photo) = server.get(&format!("/parts/{SONY}/photo")).await;
    assert_eq!(photo, PIXEL);

    let restart = server.catalog.seed_shipped().await.unwrap();
    assert_eq!(
        restart,
        SeedSummary {
            added: 0,
            revised: 0,
            unchanged: SHIPPED_PARTS,
            held: 0,
        },
        "a restart does not put the shipped values back"
    );
    assert_eq!(server.resolve(SONY, 3).await, None);

    let reverted = server
        .imported(file(vec![as_shipped], vec![SONY_PHOTO]))
        .await;
    assert_eq!(reverted.revised[0].revision, 3);
    let sony_3 = server.resolve(SONY, 3).await.unwrap();
    assert_eq!(sony_3.items, shipped_sony.items);
    assert_eq!(server.resolve(SONY, 2).await.unwrap(), revised);
    let (_, photo) = server.get(&format!("/parts/{SONY}/photo")).await;
    assert_eq!(photo, SONY_PHOTO);
}

#[tokio::test]
async fn hostile_files_import_nothing() {
    let server = Server::seeded().await;
    let before = server.rows().await;

    let mut huge = MINIMAL.to_vec();
    huge.resize(MAX_SNAPSHOT_BYTES + 1, b' ');
    let (status, error) = server.refused(huge).await;
    assert_eq!(
        (status, error.code.as_str()),
        (StatusCode::PAYLOAD_TOO_LARGE, "snapshot_too_large")
    );

    let tampered = String::from_utf8(MINIMAL.to_vec())
        .unwrap()
        .replace("Test Camera 1", "Test Camera 9");
    let (status, error) = server.refused(tampered.into_bytes()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        (error.code.as_str(), &error.params["problem"]),
        ("snapshot_invalid", &json!("digest_mismatch"))
    );

    let mut object: serde_json::Map<String, Value> = serde_json::from_slice(MINIMAL).unwrap();
    object["version"] = 2.into();
    let (status, error) = server.refused(serde_json::to_vec(&object).unwrap()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(error.code, "snapshot_version_unsupported");
    assert_eq!(
        (&error.params["version"], &error.params["supported"]),
        (&json!(2), &json!(1))
    );

    let (status, error) = server
        .refused(b"PK\x03\x04 a zip is not a snapshot".to_vec())
        .await;
    assert_eq!(
        (status, error.code.as_str(), &error.params["problem"]),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            "snapshot_invalid",
            &json!("unreadable")
        )
    );

    assert_eq!(server.rows().await, before);
}

#[tokio::test]
async fn each_revision_keeps_its_photo() {
    let server = Server::seeded().await;
    let as_shipped = shipped_entry(&server, SONY, Some(SONY_PHOTO)).await;
    let mut changed_photo = as_shipped.clone();
    set_value(&mut changed_photo, "sensor_width_m", json!(0.0358));
    changed_photo.photo_sha256 = Some(PhotoSha256::of(PIXEL));
    server
        .imported(file(vec![changed_photo.clone()], vec![PIXEL]))
        .await;
    let mut no_photo = changed_photo;
    no_photo.photo_sha256 = None;
    let third = server.imported(file(vec![no_photo], Vec::new())).await;
    assert_eq!(third.revised[0].revision, 3);

    let photo = |query: &'static str| server.get_owned(format!("/parts/{SONY}/photo{query}"));
    assert_eq!(
        photo("?revision=1").await,
        (StatusCode::OK, SONY_PHOTO.to_vec())
    );
    assert_eq!(photo("?revision=2").await, (StatusCode::OK, PIXEL.to_vec()));
    for (query, code) in [
        ("?revision=3", "part_photo_not_found"),
        ("", "part_photo_not_found"),
        ("?revision=4", "part_not_found"),
    ] {
        let (status, body) = photo(query).await;
        let error: ErrorEnvelope = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            (status, error.code.as_str()),
            (StatusCode::NOT_FOUND, code),
            "{query}"
        );
    }
}

/// The audit row is written in the import's transaction: when it fails,
/// no part or photo of the file is left behind.
#[tokio::test]
async fn a_failed_audit_row_imports_nothing() {
    let server = Server::seeded().await;
    server
        .store
        .write(simi_store::Durability::Normal, |tx| {
            tx.execute_batch(
                "CREATE TRIGGER refuse_audit BEFORE INSERT ON audit_events
                 BEGIN SELECT RAISE(ABORT, 'audit refused'); END;",
            )
            .map_err(StoreError::from)
        })
        .await
        .unwrap();
    let before = server.rows().await;
    let (status, error) = server.refused(MINIMAL.to_vec()).await;
    assert_eq!(
        (status, error.code.as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, "storage_unavailable")
    );
    assert_eq!(server.rows().await, before);
    assert_eq!(server.list().await.len(), SHIPPED_PARTS);
}

/// A body of spaces with no Content-Length is cut off while it streams, at
/// the first mebibyte past the cap, and refused as too large unparsed.
#[tokio::test]
async fn a_streamed_body_over_the_cap_is_refused_before_parsing() {
    static MIB: [u8; 1 << 20] = [b' '; 1 << 20];
    let server = Server::seeded().await;
    let sent = Arc::new(AtomicUsize::new(0));
    let counter = sent.clone();
    let chunks = futures_util::stream::repeat_with(move || {
        counter.fetch_add(1, Ordering::Relaxed);
        Ok::<_, Infallible>(Bytes::from_static(&MIB))
    });
    let request = Server::streamed_import(Body::from_stream(chunks.take(100)));
    assert_eq!(request.headers().get(header::CONTENT_LENGTH), None);
    let (status, body) = server.send(request).await;
    let error: ErrorEnvelope = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        (status, error.code.as_str()),
        (StatusCode::PAYLOAD_TOO_LARGE, "snapshot_too_large")
    );
    assert_eq!(error.params["max_bytes"], MAX_SNAPSHOT_BYTES);
    assert_eq!(
        sent.load(Ordering::Relaxed),
        MAX_SNAPSHOT_BYTES / MIB.len() + 1
    );
}

#[tokio::test]
async fn imports_run_one_at_a_time() {
    let server = Server::seeded().await;
    let (started, polled) = tokio::sync::oneshot::channel();
    let mut started = Some(started);
    let stalled = futures_util::stream::poll_fn(move |_| {
        if let Some(started) = started.take() {
            started.send(()).unwrap();
        }
        Poll::<Option<Result<Bytes, Infallible>>>::Pending
    });
    let first = tokio::spawn(
        server
            .router
            .clone()
            .oneshot(Server::streamed_import(Body::from_stream(stalled))),
    );
    polled.await.unwrap();

    let before = server.rows().await;
    let (status, error) = server.refused(MINIMAL.to_vec()).await;
    assert_eq!(
        (status, error.code.as_str()),
        (StatusCode::CONFLICT, "snapshot_import_busy")
    );
    assert_eq!(server.rows().await, before);

    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    let imported = server.imported(MINIMAL.to_vec()).await;
    assert_eq!(imported.added.len(), 2, "a cancelled import frees the slot");
}
