use std::collections::HashMap;
use std::sync::Mutex as StdMutex;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::json;
use simi_http::{Actor, Api, ApiContext, Authenticator, BoxFuture};
use simi_store::rusqlite::Connection;
use tempfile::TempDir;
use tokio::sync::Semaphore;
use tower::ServiceExt;

use super::*;

const KEY: &str = "SECRETKEY-1111-2222-3333";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
const PNG_END: &[u8] = b"\0\0\0\0IEND\xaeB`\x82";
const JPEG: &[u8] = &[0xff, 0xd8, 0xff, 0xe0];
const JPEG_END: &[u8] = &[0xff, 0xd9];

mod resilience;

/// About 1.1 km square near Seoul. At zoom 16: a few dozen tiles a layer.
const SMALL: Bbox = Bbox {
    west: 127.0,
    south: 37.5,
    east: 127.0125,
    north: 37.51,
};

/// Overlaps the east half of [`SMALL`].
const EAST: Bbox = Bbox {
    west: 127.006,
    south: 37.5,
    east: 127.02,
    north: 37.51,
};

struct FakeHost {
    key: StdMutex<Option<String>>,
}

impl FakeHost {
    fn new() -> Arc<FakeHost> {
        Arc::new(FakeHost {
            key: StdMutex::new(Some(KEY.to_owned())),
        })
    }
}

impl SpatialHost for FakeHost {
    fn key(&self) -> BoxFuture<'_, Option<ApiKey>> {
        let key = self.key.lock().unwrap().clone().map(ApiKey::new);
        Box::pin(async move { key })
    }

    fn max_age_days(&self) -> BoxFuture<'_, u32> {
        Box::pin(async { 28 })
    }
}

#[derive(Default)]
struct FakeState {
    /// `layer/z/x/y` of every tile asked for.
    tiles: Vec<String>,
    searches: Vec<HashMap<String, String>>,
    /// Tiles answered 404, as V-World does for open sea.
    sea: Vec<(u8, u32, u32)>,
    bad_key: bool,
    /// Tiles answer later than any timeout here.
    slow: bool,
    /// Tiles answered with a scripted reply while its count lasts, then normally.
    scripted: HashMap<(u8, u32, u32), (Scripted, u32)>,
    /// When each scripted tile was asked for.
    scripted_asks: HashMap<(u8, u32, u32), Vec<std::time::Instant>>,
    /// Requests that reached `/elsewhere`, where a redirect points.
    redirected: u32,
}

#[derive(Clone, Copy)]
enum Scripted {
    Status(StatusCode, Option<u64>),
    /// V-World's `200` answer to a tile outside its service area.
    OutsideAreaXml,
    Html,
    /// `503` or `429` with this raw `Retry-After` value.
    RetryAfter(StatusCode, &'static str),
    /// A redirect to `/elsewhere`.
    Redirect(StatusCode),
    /// `200` with exactly these bytes.
    Raw(&'static [u8]),
    /// `200` whose body stops with a connection error.
    BrokenBody,
}

/// The OWS exception report V-World sends with `200` for a tile outside its service area
/// (application/xml, about 436 bytes, probed 2026-12-09).
const OUTSIDE_AREA_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<ExceptionReport xmlns="http://www.opengis.net/ows/1.1" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:schemaLocation="http://www.opengis.net/ows/1.1 http://schemas.opengis.net/ows/1.1.0/owsExceptionReport.xsd" version="1.1.0" language="ko">
  <Exception exceptionCode="FileNotFound">
    <ExceptionText>서비스 제공영역이 아닙니다</ExceptionText>
  </Exception>
</ExceptionReport>
"#;

impl FakeState {
    fn script(&mut self, id: TileId, reply: Scripted, times: u32) {
        self.scripted.insert((id.z, id.x, id.y), (reply, times));
    }

    fn asks(&self, id: TileId) -> Vec<std::time::Instant> {
        self.scripted_asks
            .get(&(id.z, id.x, id.y))
            .cloned()
            .unwrap_or_default()
    }
}

/// A local V-World. Each tile answer takes one permit of `gate`.
#[derive(Clone)]
struct FakeVworld {
    state: Arc<StdMutex<FakeState>>,
    gate: Arc<Semaphore>,
}

impl FakeVworld {
    fn new() -> FakeVworld {
        FakeVworld {
            state: Arc::default(),
            gate: Arc::new(Semaphore::new(Semaphore::MAX_PERMITS)),
        }
    }

    /// Answers `permits` tiles, then holds every later tile until [`Self::open_gate`].
    fn gated(permits: usize) -> FakeVworld {
        FakeVworld {
            state: Arc::default(),
            gate: Arc::new(Semaphore::new(permits)),
        }
    }

    fn open_gate(&self) {
        self.gate.add_permits(Semaphore::MAX_PERMITS / 2);
    }

    fn tile_requests(&self) -> Vec<String> {
        self.state.lock().unwrap().tiles.clone()
    }

    async fn serve(&self) -> String {
        let app = Router::new()
            .route(
                "/req/wmts/1.0.0/{key}/{layer}/{z}/{y}/{file}",
                get(answer_tile),
            )
            .route("/req/search", get(answer_search))
            .route("/elsewhere", get(answer_elsewhere))
            .with_state(self.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }
}

/// The body the fake sends for one tile, so a test can tell tiles apart.
fn tile_body(layer: TileLayer, z: u8, x: u32, y: u32) -> Vec<u8> {
    let magic = match layer {
        TileLayer::Base => PNG,
        TileLayer::Satellite => JPEG,
    };
    let end = match layer {
        TileLayer::Base => PNG_END,
        TileLayer::Satellite => JPEG_END,
    };
    [magic, format!("{}/{z}/{x}/{y}", layer.id()).as_bytes(), end].concat()
}

async fn answer_elsewhere(State(fake): State<FakeVworld>) -> Response {
    fake.state.lock().unwrap().redirected += 1;
    tile_body(TileLayer::Base, 0, 0, 0).into_response()
}

async fn answer_tile(
    State(fake): State<FakeVworld>,
    UrlPath((key, layer, z, y, file)): UrlPath<(String, String, u8, u32, String)>,
) -> Response {
    fake.gate.acquire().await.unwrap().forget();
    let (x, extension) = file.split_once('.').unwrap();
    let x: u32 = x.parse().unwrap();
    let layer = match (layer.as_str(), extension) {
        ("Base", "png") => TileLayer::Base,
        ("Satellite", "jpeg") => TileLayer::Satellite,
        other => panic!("unexpected WMTS layer {other:?}"),
    };
    let slow = {
        let mut state = fake.state.lock().unwrap();
        state.tiles.push(format!("{}/{z}/{x}/{y}", layer.id()));
        state.slow
    };
    if slow {
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
    let mut state = fake.state.lock().unwrap();
    if key != KEY || state.bad_key {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if let Some((reply, times)) = state.scripted.get_mut(&(z, x, y)) {
        let reply = *reply;
        let live = *times > 0;
        *times = times.saturating_sub(1);
        state
            .scripted_asks
            .entry((z, x, y))
            .or_default()
            .push(std::time::Instant::now());
        if live {
            return match reply {
                Scripted::Status(status, None) => status.into_response(),
                Scripted::Status(status, Some(seconds)) => {
                    (status, [("retry-after", seconds.to_string())]).into_response()
                }
                Scripted::OutsideAreaXml => {
                    ([("content-type", "application/xml")], OUTSIDE_AREA_XML).into_response()
                }
                Scripted::Html => {
                    ([("content-type", "text/html")], "<html>busy</html>").into_response()
                }
                Scripted::RetryAfter(status, value) => {
                    (status, [("retry-after", value)]).into_response()
                }
                Scripted::Redirect(status) => {
                    (status, [("location", "/elsewhere")]).into_response()
                }
                Scripted::Raw(bytes) => bytes.into_response(),
                Scripted::BrokenBody => {
                    let chunks = futures_util::stream::iter([
                        Ok(axum::body::Bytes::from_static(PNG)),
                        Err(std::io::Error::other("connection reset")),
                    ]);
                    Body::from_stream(chunks).into_response()
                }
            };
        }
    }
    if state.sea.contains(&(z, x, y)) {
        return StatusCode::NOT_FOUND.into_response();
    }
    tile_body(layer, z, x, y).into_response()
}

async fn answer_search(
    State(fake): State<FakeVworld>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let mut state = fake.state.lock().unwrap();
    state.searches.push(query.clone());
    if query["key"] != KEY || state.bad_key {
        return json!({ "response": { "status": "ERROR",
            "error": { "level": "1", "code": "INCORRECT_KEY", "text": "인증키 정보가 올바르지 않습니다." } } })
        .to_string()
        .into_response();
    }
    let items = match query["type"].as_str() {
        "place" => json!([{
            "id": "11680101",
            "title": "서울특별시청",
            "category": "공공기관",
            "address": { "road": "서울특별시 중구 세종대로 110", "parcel": "태평로1가 31" },
            "point": { "x": "126.97843", "y": "37.56668" },
        }]),
        "address" => json!([{
            "id": "1114010300100310000",
            "address": { "zipcode": "04524", "category": "road",
                "road": "서울특별시 중구 세종대로 110", "parcel": "서울특별시 중구 태평로1가 31" },
            "point": { "x": "126.97842", "y": "37.56661" },
        }]),
        other => panic!("unexpected search type {other}"),
    };
    json!({ "response": {
        "status": "OK",
        "record": { "total": "1", "current": "1" },
        "result": { "crs": "EPSG:4326", "type": query["type"], "items": items },
    }})
    .to_string()
    .into_response()
}

/// A base URL nothing listens on.
async fn unreachable_base() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    format!("http://{addr}")
}

async fn open(dir: &TempDir, base: &str) -> Basemap {
    Basemap::open(
        &dir.path().join(BASEMAP_FILE),
        dir.path(),
        FakeHost::new(),
        base,
    )
    .await
    .unwrap()
}

fn request(name: &str, bbox: Bbox, layers: &[TileLayer], max_zoom: u8) -> NewDownload {
    NewDownload {
        name: name.to_owned(),
        bbox,
        layers: layers.to_vec(),
        max_zoom,
    }
}

/// Download `id` once it ended.
async fn ended(basemap: &Basemap, id: i64) -> BasemapDownload {
    let mut progress = basemap.subscribe();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Some(download) = progress.borrow_and_update().clone()
                && download.id == id
                && download.ended.is_some()
            {
                return download;
            }
            progress.changed().await.unwrap();
        }
    })
    .await
    .expect("the download ends")
}

async fn region(basemap: &Basemap, id: i64) -> BasemapRegion {
    basemap
        .regions()
        .await
        .unwrap()
        .regions
        .into_iter()
        .find(|region| region.id == id)
        .expect("the region is listed")
}

/// Tiles held by a region but absent, and tiles no region holds, read straight from the file.
fn dangling_and_orphans(path: &Path) -> (i64, i64) {
    let conn = Connection::open(path).unwrap();
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    let count = |sql: &str| conn.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap();
    (
        count(
            "SELECT COUNT(*) FROM gcs_region_tiles h WHERE NOT EXISTS (SELECT 1 FROM layer_tiles t
             WHERE t.layer = h.layer AND t.zoom_level = h.zoom_level
             AND t.tile_column = h.tile_column AND t.tile_row = h.tile_row)",
        ),
        count(
            "SELECT COUNT(*) FROM layer_tiles t WHERE NOT EXISTS (SELECT 1 FROM gcs_region_tiles h
             WHERE t.layer = h.layer AND t.zoom_level = h.zoom_level
             AND t.tile_column = h.tile_column AND t.tile_row = h.tile_row)",
        ),
    )
}

#[test]
fn tile_grid_matches_web_mercator() {
    // Seoul City Hall at zoom 10, by the Web Mercator tile formula.
    let city_hall = Bbox {
        west: 126.978,
        south: 37.566,
        east: 126.979,
        north: 37.567,
    };
    let tiles = tiles_for(city_hall, 10);
    assert!(tiles.contains(&TileId::new(10, 873, 396).unwrap()));
    assert_eq!(tiles.len() as u64, tile_count(city_hall, 10));
    assert_eq!(TileId::new(10, 873, 396).unwrap().tms_row(), 1023 - 396);
    assert_eq!(TileId::new(5, 0, 0), None, "below V-World's zoom 6");
    assert_eq!(TileId::new(6, 64, 0), None, "outside the zoom 6 grid");
}

#[tokio::test]
async fn tile_requires_session() {
    struct CookieAuth;
    impl Authenticator for CookieAuth {
        fn identify<'a>(
            &'a self,
            headers: &'a HeaderMap,
        ) -> BoxFuture<'a, Result<Option<Actor>, simi_http::ApiError>> {
            let signed_in = headers
                .get_all("cookie")
                .iter()
                .filter_map(|value| value.to_str().ok())
                .any(|value| value.contains("simi_session=valid"));
            let actor = signed_in.then(|| Actor::User {
                id: 1,
                username: "operator".to_owned(),
                role: simi_http::Role::Operator,
            });
            Box::pin(async move { Ok(actor) })
        }

        fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
            Box::pin(std::future::pending())
        }
    }

    let dir = TempDir::new().unwrap();
    let fake = FakeVworld::new();
    let basemap = open(&dir, &fake.serve().await).await;
    let started = basemap
        .start_download(
            request("시청", SMALL, &[TileLayer::Satellite], 12),
            "operator".into(),
        )
        .await
        .unwrap();
    ended(&basemap, started.id).await;
    let gcs = Store::open(&dir.path().join("gcs.db")).unwrap();
    gcs.migrate(&[simi_http::MIGRATIONS]).await.unwrap();
    let (router, _) = Api::new(ApiContext::new(gcs, Arc::new(CookieAuth)))
        .nest("/api/ops/v1", http::routes(basemap))
        .into_parts();
    let tile = tiles_for(SMALL, 12)[0];
    let uri = format!(
        "/api/ops/v1/basemap/satellite/{}/{}/{}",
        tile.z, tile.x, tile.y
    );
    let send = |cookie: Option<&'static str>| {
        let mut builder = Request::get(&uri);
        if let Some(cookie) = cookie {
            builder = builder.header("cookie", cookie);
        }
        router.clone().oneshot(builder.body(Body::empty()).unwrap())
    };

    let anonymous = send(None).await.unwrap();
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
    let stale = send(Some("simi_session=expired")).await.unwrap();
    assert_eq!(stale.status(), StatusCode::UNAUTHORIZED);

    let signed_in = send(Some("simi_session=valid")).await.unwrap();
    assert_eq!(signed_in.status(), StatusCode::OK);
    assert_eq!(signed_in.headers()["content-type"], "image/jpeg");
    assert_eq!(signed_in.headers()[http::TILE_SOURCE], "kept");
    let body = axum::body::to_bytes(signed_in.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        body.as_ref(),
        tile_body(TileLayer::Satellite, tile.z, tile.x, tile.y)
    );
}

#[tokio::test]
async fn download_cancel_keeps_partial_tiles_consistent() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join(BASEMAP_FILE);
    let fake = FakeVworld::gated(40);
    let basemap = open(&dir, &fake.serve().await).await;
    let layers = [TileLayer::Base, TileLayer::Satellite];
    let started = basemap
        .start_download(request("현장", SMALL, &layers, 17), "operator".into())
        .await
        .unwrap();
    let total = 2 * tile_count(SMALL, 17);
    assert_eq!(started.total, total);
    assert_eq!(started.ended, None);
    assert_eq!(
        region(&basemap, started.id).await.status,
        BasemapRegionStatus::Downloading
    );

    // The gate holds the 41st tile, so one batch of 32 is kept and the rest is in flight.
    let mut progress = basemap.subscribe();
    tokio::time::timeout(
        Duration::from_secs(20),
        progress.wait_for(|d| d.as_ref().is_some_and(|d| d.fetched >= 32)),
    )
    .await
    .expect("a first batch is kept")
    .unwrap();
    basemap.cancel_download(started.id).await.unwrap();
    fake.open_gate();
    let download = ended(&basemap, started.id).await;

    assert_eq!(
        download.ended.as_ref().unwrap().outcome,
        DownloadOutcome::Cancelled
    );
    assert!(
        download.fetched >= 32 && download.fetched < total,
        "{download:?}"
    );
    let kept = region(&basemap, started.id).await;
    assert_eq!(kept.status, BasemapRegionStatus::Partial);
    assert_eq!(kept.tiles, download.fetched);
    assert!(kept.ended_at.is_some());
    assert_eq!(dangling_and_orphans(&path), (0, 0));

    // After a restart with V-World gone, every kept tile still comes from the file.
    basemap.close().await.unwrap();
    let offline = open(&dir, &unreachable_base().await).await;
    let reopened = region(&offline, started.id).await;
    assert_eq!(reopened.status, BasemapRegionStatus::Partial);
    assert_eq!(reopened.tiles, kept.tiles);
    let mut served = 0;
    for layer in layers {
        for id in tiles_for(SMALL, 17) {
            if let Ok(tile) = offline.tile(layer, id).await {
                assert_eq!(tile.source, TileSource::Kept);
                assert_eq!(tile.bytes, tile_body(layer, id.z, id.x, id.y));
                served += 1;
            }
        }
    }
    assert_eq!(served, kept.tiles);
}

#[tokio::test]
async fn a_download_stopped_with_the_process_opens_as_partial() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join(BASEMAP_FILE);
    let tiles = TileStore::open(Store::open(&path).unwrap()).await.unwrap();
    let wanted = tiles_for(SMALL, 12)
        .into_iter()
        .map(|id| (TileLayer::Base, id))
        .collect();
    let (id, _) = tiles
        .create_region(
            NewRegion {
                name: "멈춘 내려받기".into(),
                bbox: SMALL,
                layers: vec![TileLayer::Base],
                min_zoom: MIN_ZOOM,
                max_zoom: 12,
                created_by: "operator".into(),
                created_at: 1,
            },
            wanted,
        )
        .await
        .unwrap();
    let first = tiles_for(SMALL, 12)[0];
    tiles
        .put_tiles(
            id,
            vec![(
                TileLayer::Base,
                first,
                tile_body(TileLayer::Base, first.z, first.x, first.y),
            )],
        )
        .await
        .unwrap();
    tiles.store().clone().close().await.unwrap();

    let basemap = open(&dir, &unreachable_base().await).await;
    let reopened = region(&basemap, id).await;
    assert_eq!(reopened.status, BasemapRegionStatus::Partial);
    assert_eq!(reopened.tiles, 1);
    assert_eq!(
        basemap.tile(TileLayer::Base, first).await.unwrap().source,
        TileSource::Kept
    );
}

#[tokio::test]
async fn deleting_a_region_keeps_tiles_another_region_uses() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join(BASEMAP_FILE);
    let fake = FakeVworld::new();
    let basemap = open(&dir, &fake.serve().await).await;
    let west = basemap
        .start_download(request("서쪽", SMALL, &[TileLayer::Base], 16), "a".into())
        .await
        .unwrap();
    let west = ended(&basemap, west.id).await;
    assert_eq!(west.ended.unwrap().outcome, DownloadOutcome::Done);
    let asked_before = fake.tile_requests().len();

    let east = basemap
        .start_download(request("동쪽", EAST, &[TileLayer::Base], 16), "b".into())
        .await
        .unwrap();
    let small: BTreeSet<TileId> = tiles_for(SMALL, 16).into_iter().collect();
    let shared: Vec<TileId> = tiles_for(EAST, 16)
        .into_iter()
        .filter(|id| small.contains(id))
        .collect();
    assert!(!shared.is_empty());
    assert_eq!(east.already_kept, shared.len() as u64);
    let east = ended(&basemap, east.id).await;
    assert_eq!(
        (fake.tile_requests().len() - asked_before) as u64,
        east.total - shared.len() as u64,
        "kept tiles are not fetched again"
    );
    assert_eq!(
        region(&basemap, west.id).await.status,
        BasemapRegionStatus::Complete
    );

    basemap.delete_region(west.id).await.unwrap();
    assert_eq!(
        basemap.delete_region(west.id).await,
        Err(BasemapError::UnknownRegion)
    );
    assert_eq!(region(&basemap, east.id).await.tiles, east.total);
    assert_eq!(dangling_and_orphans(&path), (0, 0));
    basemap.close().await.unwrap();

    let offline = open(&dir, &unreachable_base().await).await;
    for id in &shared {
        assert_eq!(
            offline.tile(TileLayer::Base, *id).await.unwrap().source,
            TileSource::Kept
        );
    }
    let west_only = small.iter().find(|id| !shared.contains(id)).unwrap();
    assert_eq!(
        offline.tile(TileLayer::Base, *west_only).await,
        Err(BasemapError::TileNotFound)
    );
}

#[tokio::test]
async fn sea_tiles_are_missing_not_failures() {
    let dir = TempDir::new().unwrap();
    let fake = FakeVworld::new();
    let sea = tiles_for(SMALL, 14)[0];
    fake.state.lock().unwrap().sea.push((sea.z, sea.x, sea.y));
    let basemap = open(&dir, &fake.serve().await).await;
    let started = basemap
        .start_download(request("바다", SMALL, &[TileLayer::Base], 14), "a".into())
        .await
        .unwrap();
    let download = ended(&basemap, started.id).await;
    assert_eq!(download.ended.unwrap().outcome, DownloadOutcome::Done);
    assert_eq!(download.missing, 1);
    let kept = region(&basemap, started.id).await;
    assert_eq!(kept.status, BasemapRegionStatus::Complete);
    assert_eq!((kept.tiles, kept.missing), (download.total - 1, 1));
}

#[tokio::test]
async fn a_refused_key_ends_the_download_as_partial() {
    let dir = TempDir::new().unwrap();
    let fake = FakeVworld::new();
    fake.state.lock().unwrap().bad_key = true;
    let basemap = open(&dir, &fake.serve().await).await;
    let started = basemap
        .start_download(request("키", SMALL, &[TileLayer::Base], 14), "a".into())
        .await
        .unwrap();
    let download = ended(&basemap, started.id).await;
    assert_eq!(
        download.ended.unwrap().outcome,
        DownloadOutcome::Failed {
            error: FetchError::KeyRejected
        }
    );
    assert_eq!(
        region(&basemap, started.id).await.status,
        BasemapRegionStatus::Partial
    );
}

#[tokio::test]
async fn downloads_are_checked_and_run_one_at_a_time() {
    let dir = TempDir::new().unwrap();
    let fake = FakeVworld::gated(0);
    let basemap = open(&dir, &fake.serve().await).await;
    let base = [TileLayer::Base];
    let refused = |field, reason| Err(BasemapError::InvalidDownload { field, reason });
    let cases = [
        (request(" ", SMALL, &base, 14), refused("name", "empty")),
        (
            request(
                "a",
                Bbox {
                    west: 128.0,
                    ..SMALL
                },
                &base,
                14,
            ),
            refused("bbox", "invalid"),
        ),
        (request("a", SMALL, &[], 14), refused("layers", "empty")),
        (
            request("a", SMALL, &[TileLayer::Base, TileLayer::Base], 14),
            refused("layers", "repeated"),
        ),
        (
            request("a", SMALL, &base, 20),
            refused("max_zoom", "out_of_range"),
        ),
        (
            request("a", SMALL, &base, 5),
            refused("max_zoom", "out_of_range"),
        ),
        (
            request(
                "a",
                Bbox {
                    east: 127.1,
                    north: 37.6,
                    ..SMALL
                },
                &base,
                19,
            ),
            refused("bbox", "too_many_tiles"),
        ),
    ];
    for (request, expected) in cases {
        let got = basemap.start_download(request.clone(), "a".into()).await;
        assert_eq!(got.map(|_| ()), expected, "{request:?}");
    }
    assert!(basemap.regions().await.unwrap().regions.is_empty());

    let first = basemap
        .start_download(request("하나", SMALL, &base, 14), "a".into())
        .await
        .unwrap();
    assert_eq!(
        basemap
            .start_download(request("둘", SMALL, &base, 14), "a".into())
            .await,
        Err(BasemapError::DownloadBusy { id: first.id })
    );
    assert_eq!(
        basemap.delete_region(first.id).await,
        Err(BasemapError::DownloadBusy { id: first.id })
    );
    assert_eq!(
        basemap.cancel_download(first.id + 1).await,
        Err(BasemapError::UnknownRegion)
    );
    basemap.cancel_download(first.id).await.unwrap();
    fake.open_gate();
    ended(&basemap, first.id).await;
    // Cancelling an ended download changes nothing.
    basemap.cancel_download(first.id).await.unwrap();
    basemap.delete_region(first.id).await.unwrap();

    // #137: a stale request for the deleted region cannot reach the next one.
    let next = basemap
        .start_download(request("셋", SMALL, &base, 14), "a".into())
        .await
        .unwrap();
    assert!(next.id > first.id, "region {} reused {}", next.id, first.id);
    ended(&basemap, next.id).await;
}

#[tokio::test]
async fn a_missing_tile_comes_from_vworld_and_is_not_kept() {
    let dir = TempDir::new().unwrap();
    let fake = FakeVworld::new();
    let basemap = open(&dir, &fake.serve().await).await;
    let id = tiles_for(SMALL, 15)[0];
    let tile = basemap.tile(TileLayer::Satellite, id).await.unwrap();
    assert_eq!(tile.source, TileSource::Online);
    assert_eq!(tile.content_type, "image/jpeg");
    assert_eq!(
        tile.bytes,
        tile_body(TileLayer::Satellite, id.z, id.x, id.y)
    );
    assert!(basemap.regions().await.unwrap().regions.is_empty());

    fake.state.lock().unwrap().sea.push((id.z, id.x, id.y));
    assert_eq!(
        basemap.tile(TileLayer::Base, id).await,
        Err(BasemapError::TileNotFound)
    );
}

#[tokio::test]
async fn offline_tiles_do_not_wait_on_vworld_again() {
    let dir = TempDir::new().unwrap();
    let fake = FakeVworld::new();
    fake.state.lock().unwrap().slow = true;
    let basemap = open(&dir, &fake.serve().await).await;
    let [first, second] = [tiles_for(SMALL, 15)[0], tiles_for(SMALL, 15)[1]];
    let asked = std::time::Instant::now();
    assert_eq!(
        basemap.tile(TileLayer::Base, first).await,
        Err(BasemapError::TileNotFound)
    );
    assert!(asked.elapsed() < Duration::from_secs(5));
    assert_eq!(
        basemap.tile(TileLayer::Base, second).await,
        Err(BasemapError::TileNotFound)
    );
    assert_eq!(
        fake.tile_requests().len(),
        1,
        "V-World is not asked again within 30 s"
    );
}

#[tokio::test]
async fn search_wraps_vworld_places_then_addresses() {
    let dir = TempDir::new().unwrap();
    let fake = FakeVworld::new();
    let basemap = open(&dir, &fake.serve().await).await;
    let found = basemap.search("  서울시청 ").await.unwrap();
    assert_eq!(
        found.hits,
        vec![
            SearchHit {
                kind: SearchKind::Place,
                title: "서울특별시청".into(),
                address: Some("서울특별시 중구 세종대로 110".into()),
                lon: 126.978_43,
                lat: 37.566_68,
            },
            SearchHit {
                kind: SearchKind::Address,
                title: "서울특별시 중구 세종대로 110".into(),
                address: Some("서울특별시 중구 태평로1가 31".into()),
                lon: 126.978_42,
                lat: 37.566_61,
            },
        ]
    );
    let searches = fake.state.lock().unwrap().searches.clone();
    assert_eq!(searches.len(), 2);
    assert!(
        searches
            .iter()
            .all(|q| q["query"] == "서울시청" && q["crs"] == "EPSG:4326")
    );

    assert_eq!(basemap.search(" ").await, Err(BasemapError::InvalidQuery));
    assert_eq!(
        basemap.search(&"가".repeat(101)).await,
        Err(BasemapError::InvalidQuery)
    );
    fake.state.lock().unwrap().bad_key = true;
    assert_eq!(
        basemap.search("서울시청").await,
        Err(BasemapError::Search(FetchError::KeyRejected))
    );
}

#[tokio::test]
async fn transient_5xx_retried_then_partial() {
    let dir = TempDir::new().unwrap();
    let fake = FakeVworld::new();
    let tiles = tiles_for(SMALL, 14);
    let (recovers, stays_down) = (tiles[0], tiles[1]);
    {
        let mut state = fake.state.lock().unwrap();
        state.script(
            recovers,
            Scripted::Status(StatusCode::SERVICE_UNAVAILABLE, None),
            2,
        );
        state.script(
            stays_down,
            Scripted::Status(StatusCode::INTERNAL_SERVER_ERROR, None),
            u32::MAX,
        );
    }
    let basemap = open(&dir, &fake.serve().await).await;
    let started = basemap
        .start_download(request("장애", SMALL, &[TileLayer::Base], 14), "a".into())
        .await
        .unwrap();
    let download = ended(&basemap, started.id).await;
    assert_eq!(download.ended.unwrap().outcome, DownloadOutcome::Done);
    assert_eq!((download.missing, download.failed), (0, 1));
    let (recovers_asks, stays_down_asks) = {
        let state = fake.state.lock().unwrap();
        (state.asks(recovers).len(), state.asks(stays_down).len())
    };
    assert_eq!(recovers_asks, 3, "two 503s, then the tile");
    assert_eq!(stays_down_asks, 1 + RETRIES as usize);

    let kept = region(&basemap, started.id).await;
    assert_eq!(
        kept.status,
        BasemapRegionStatus::Partial,
        "a hole is not complete"
    );
    assert_eq!(
        (kept.tiles, kept.missing, kept.failed),
        (download.total - 1, 0, 1)
    );
    basemap.close().await.unwrap();
    let offline = open(&dir, &unreachable_base().await).await;
    assert_eq!(
        offline
            .tile(TileLayer::Base, recovers)
            .await
            .unwrap()
            .source,
        TileSource::Kept
    );
    assert_eq!(
        offline.tile(TileLayer::Base, stays_down).await,
        Err(BasemapError::TileNotFound)
    );
}

#[tokio::test]
async fn rate_limited_429_retried() {
    let dir = TempDir::new().unwrap();
    let fake = FakeVworld::new();
    let limited = tiles_for(SMALL, 12)[0];
    fake.state.lock().unwrap().script(
        limited,
        Scripted::Status(StatusCode::TOO_MANY_REQUESTS, Some(1)),
        1,
    );
    let basemap = open(&dir, &fake.serve().await).await;
    let started = basemap
        .start_download(request("한도", SMALL, &[TileLayer::Base], 12), "a".into())
        .await
        .unwrap();
    let download = ended(&basemap, started.id).await;
    assert_eq!(download.ended.unwrap().outcome, DownloadOutcome::Done);
    assert_eq!((download.missing, download.failed), (0, 0));
    let asks = fake.state.lock().unwrap().asks(limited);
    assert_eq!(asks.len(), 2);
    assert!(
        asks[1] - asks[0] >= Duration::from_millis(950),
        "Retry-After: 1 is honoured, waited {:?}",
        asks[1] - asks[0]
    );
    let kept = region(&basemap, started.id).await;
    assert_eq!(kept.status, BasemapRegionStatus::Complete);
    assert_eq!(kept.tiles, download.total);
}

#[tokio::test]
async fn xml_exception_body_is_missing_not_stored() {
    let dir = TempDir::new().unwrap();
    let fake = FakeVworld::new();
    let tiles = tiles_for(SMALL, 14);
    let (outside, garbled) = (tiles[0], tiles[1]);
    {
        let mut state = fake.state.lock().unwrap();
        state.script(outside, Scripted::OutsideAreaXml, u32::MAX);
        state.script(garbled, Scripted::Html, u32::MAX);
    }
    let basemap = open(&dir, &fake.serve().await).await;
    let started = basemap
        .start_download(
            request("영역 밖", SMALL, &[TileLayer::Base], 14),
            "a".into(),
        )
        .await
        .unwrap();
    let download = ended(&basemap, started.id).await;
    assert_eq!(download.ended.unwrap().outcome, DownloadOutcome::Done);
    assert_eq!(
        (download.missing, download.failed),
        (1, 1),
        "only V-World's exception report counts as outside the area"
    );
    let kept = region(&basemap, started.id).await;
    assert_eq!(kept.status, BasemapRegionStatus::Partial);
    assert_eq!(kept.tiles, download.total - 2);
    assert_eq!(
        basemap.tile(TileLayer::Base, outside).await,
        Err(BasemapError::TileNotFound),
        "the XML is never served as a tile"
    );
    basemap.close().await.unwrap();
    let offline = open(&dir, &unreachable_base().await).await;
    assert_eq!(
        offline.tile(TileLayer::Base, outside).await,
        Err(BasemapError::TileNotFound)
    );
}

#[tokio::test]
async fn online_tiles_back_off_after_repeated_5xx() {
    let dir = TempDir::new().unwrap();
    let fake = FakeVworld::new();
    let tiles = tiles_for(SMALL, 15);
    for &id in &tiles {
        fake.state.lock().unwrap().script(
            id,
            Scripted::Status(StatusCode::BAD_GATEWAY, None),
            u32::MAX,
        );
    }
    let basemap = open(&dir, &fake.serve().await).await;
    for &id in &tiles[..4] {
        assert_eq!(
            basemap.tile(TileLayer::Base, id).await,
            Err(BasemapError::TileNotFound)
        );
    }
    assert_eq!(
        fake.tile_requests().len(),
        ONLINE_SERVER_ERRORS as usize,
        "V-World is not asked again within 30 s after three 5xx in a row"
    );
}
