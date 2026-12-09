use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use axum::Router;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::{Value, json};
use simi_store::Store;
use tempfile::TempDir;

use super::*;

const KEY: &str = "SECRETKEY-1111-2222-3333";
const FIXTURE_OK: &str = include_str!("../../tests/fixtures/vworld/getfeature_ok.json");
const FIXTURE_BAD_KEY: &str =
    include_str!("../../tests/fixtures/vworld/getfeature_incorrect_key.json");
const FIXTURE_NOT_FOUND: &str =
    include_str!("../../tests/fixtures/vworld/getfeature_not_found.json");
const FIXTURE_INVALID_RANGE: &str =
    include_str!("../../tests/fixtures/vworld/getfeature_invalid_range.json");

/// About 1.8 km by 1.1 km near Seoul: two boxes.
const SMALL: Bbox = Bbox {
    west: 127.0,
    south: 37.0,
    east: 127.02,
    north: 37.01,
};

struct FakeHost {
    key: StdMutex<Option<String>>,
    max_age_days: AtomicU32,
}

impl FakeHost {
    fn new() -> Arc<FakeHost> {
        Arc::new(FakeHost {
            key: StdMutex::new(Some(KEY.to_owned())),
            max_age_days: AtomicU32::new(DEFAULT_MAX_AGE_DAYS),
        })
    }
}

impl SpatialHost for FakeHost {
    fn key(&self) -> BoxFuture<'_, Option<ApiKey>> {
        let key = self.key.lock().unwrap().clone().map(ApiKey::new);
        Box::pin(async move { key })
    }

    fn max_age_days(&self) -> BoxFuture<'_, u32> {
        let days = self.max_age_days.load(Ordering::Relaxed);
        Box::pin(async move { days })
    }
}

/// How the fake answers every request.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Features of [`FakeVworld::features`] that meet the box, paged.
    Serve,
    /// The recorded `INCORRECT_KEY` reply.
    BadKey,
    Http500,
}

#[derive(Default)]
struct FakeState {
    /// By layer ID. A layer of [`LAYERS`] missing here, or a box meeting none, answers
    /// `NOT_FOUND`; an ID outside [`LAYERS`] answers `INVALID_RANGE`, as V-World does.
    features: HashMap<String, Vec<Value>>,
    /// Layers answered `INVALID_RANGE` whatever the box, as V-World answers a box too big.
    out_of_range: Vec<String>,
    /// Added to every `record.total`, as if V-World counted features it then never sent.
    total_extra: usize,
    /// Rows per page at most, whatever `size` asked for.
    page_cap: Option<usize>,
    /// Every page answers with page 1's rows, as an unstable offset ordering can.
    repeat_first_page: bool,
    requests: Vec<HashMap<String, String>>,
    mode: Option<Mode>,
}

#[derive(Clone, Default)]
struct FakeVworld(Arc<StdMutex<FakeState>>);

impl FakeVworld {
    fn with(&self, layer: &str, features: Vec<Value>) {
        self.0
            .lock()
            .unwrap()
            .features
            .insert(layer.to_owned(), features);
    }

    fn set_total_extra(&self, extra: usize) {
        self.0.lock().unwrap().total_extra = extra;
    }

    fn set_page_cap(&self, cap: usize) {
        self.0.lock().unwrap().page_cap = Some(cap);
    }

    fn set_out_of_range(&self, layer: &str) {
        self.0.lock().unwrap().out_of_range.push(layer.to_owned());
    }

    fn set_repeat_first_page(&self) {
        self.0.lock().unwrap().repeat_first_page = true;
    }

    fn set_mode(&self, mode: Mode) {
        self.0.lock().unwrap().mode = Some(mode);
    }

    fn requests(&self, layer: &str) -> Vec<HashMap<String, String>> {
        self.0
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|r| r.get("data").map(String::as_str) == Some(layer))
            .cloned()
            .collect()
    }

    /// Serves on loopback; the base URL that reaches it.
    async fn serve(&self) -> String {
        let app = Router::new()
            .route("/req/data", get(answer))
            .with_state(self.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }
}

async fn answer(
    State(fake): State<FakeVworld>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let mut state = fake.0.lock().unwrap();
    state.requests.push(query.clone());
    match state.mode.unwrap_or(Mode::Serve) {
        Mode::BadKey => return FIXTURE_BAD_KEY.into_response(),
        Mode::Http500 => return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        Mode::Serve => {}
    }
    let layer = &query["data"];
    if !LAYERS.iter().any(|known| known.id == layer) || state.out_of_range.contains(layer) {
        return FIXTURE_INVALID_RANGE.into_response();
    }
    let Some(features) = state.features.get(layer) else {
        return FIXTURE_NOT_FOUND.into_response();
    };
    let filter = query["geomFilter"]
        .trim_start_matches("BOX(")
        .trim_end_matches(')');
    let bbox = Bbox::parse(filter).expect("a BOX filter");
    let meeting: Vec<&Value> = features
        .iter()
        .filter(|feature| {
            let f = feature_bbox(feature);
            f.east >= bbox.west
                && f.west <= bbox.east
                && f.north >= bbox.south
                && f.south <= bbox.north
        })
        .collect();
    if meeting.is_empty() {
        return FIXTURE_NOT_FOUND.into_response();
    }
    let asked: usize = query["size"].parse().unwrap();
    let size = state.page_cap.map_or(asked, |cap| cap.min(asked));
    let page: usize = if state.repeat_first_page {
        1
    } else {
        query["page"].parse().unwrap()
    };
    let rows: Vec<&Value> = meeting
        .iter()
        .skip((page - 1) * size)
        .take(size)
        .copied()
        .collect();
    json!({ "response": {
        "status": "OK",
        "record": { "total": (meeting.len() + state.total_extra).to_string(), "current": rows.len().to_string() },
        "result": { "featureCollection": { "type": "FeatureCollection", "features": rows } },
    }})
    .to_string()
    .into_response()
}

fn feature_bbox(feature: &Value) -> Bbox {
    let ring = feature["geometry"]["coordinates"][0].as_array().unwrap();
    let points: Vec<(f64, f64)> = ring
        .iter()
        .map(|p| (p[0].as_f64().unwrap(), p[1].as_f64().unwrap()))
        .collect();
    Bbox {
        west: points.iter().map(|p| p.0).fold(f64::MAX, f64::min),
        south: points.iter().map(|p| p.1).fold(f64::MAX, f64::min),
        east: points.iter().map(|p| p.0).fold(f64::MIN, f64::max),
        north: points.iter().map(|p| p.1).fold(f64::MIN, f64::max),
    }
}

/// A square polygon feature with corners `west,south` and `east,north`.
fn square(id: &str, b: Bbox) -> Value {
    json!({
        "type": "Feature",
        "id": id,
        "geometry": { "type": "Polygon", "coordinates": [[
            [b.west, b.south], [b.east, b.south], [b.east, b.north], [b.west, b.north], [b.west, b.south]
        ]] },
        "properties": { "fixture_name": id },
    })
}

async fn store() -> (TempDir, Store) {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store.migrate(&[crate::MIGRATIONS]).await.unwrap();
    (dir, store)
}

/// The job that started after `since`, once it ended.
async fn ended(progress: &mut watch::Receiver<Option<SpatialFetch>>, since: u64) -> SpatialFetch {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Some(job) = progress.borrow_and_update().clone()
                && job.job > since
                && job.ended.is_some()
            {
                return job;
            }
            progress.changed().await.unwrap();
        }
    })
    .await
    .expect("the fetch job ends")
}

fn layer_run<'a>(job: &'a SpatialFetch, layer: &str) -> &'a LayerRun {
    &job.layers.iter().find(|l| l.layer == layer).unwrap().run
}

fn layer_state(region: &RegionView, layer: &str) -> LayerState {
    region
        .layers
        .iter()
        .find(|l| l.layer == layer)
        .unwrap()
        .state
}

#[test]
fn fetch_splits_box_under_2km2() {
    // 10 km by 10 km at 37N: the largest region.
    let region = Bbox {
        west: 127.0,
        south: 37.0,
        east: 127.0 + 10_000.0 / (111_320.0 * 37f64.to_radians().cos()),
        north: 37.0 + 10_000.0 / 111_320.0,
    };
    assert!((area_m2(region) - MAX_REGION_M2).abs() < 1.0);
    let boxes = split_box(region);
    assert!(boxes.len() >= 50, "{} boxes", boxes.len());
    for b in &boxes {
        assert!(
            area_m2(*b) <= client::MAX_BOX_M2,
            "{b:?} is {} m²",
            area_m2(*b)
        );
        assert!(b.is_valid());
    }
    let covered = boxes.iter().copied().reduce(Bbox::union).unwrap();
    assert_eq!(covered, region);
    let summed: f64 = boxes.iter().map(|b| area_m2(*b)).sum();
    assert!(
        (summed - area_m2(region)).abs() / area_m2(region) < 0.01,
        "no overlaps"
    );

    assert_eq!(split_box(SMALL).len(), 2);
    let tiny = Bbox {
        west: 127.0,
        south: 37.0,
        east: 127.001,
        north: 37.001,
    };
    assert_eq!(split_box(tiny), vec![tiny]);
}

#[tokio::test]
async fn paging_stops_at_total() {
    let fake = FakeVworld::default();
    let inside = Bbox {
        west: 127.001,
        south: 37.001,
        east: 127.002,
        north: 37.002,
    };
    fake.with(
        "LT_C_SPBD",
        (0..2500)
            .map(|i| square(&format!("b{i}"), inside))
            .collect(),
    );
    let client = VworldClient::new(&fake.serve().await);
    let mut into = BTreeMap::new();
    let box_ = Bbox {
        west: 127.0,
        south: 37.0,
        east: 127.01,
        north: 37.01,
    };
    let fetched = client
        .fetch_box(
            &ApiKey::new(KEY.into()),
            "LT_C_SPBD",
            box_,
            &AtomicBool::new(false),
            &mut into,
        )
        .await
        .unwrap();
    assert_eq!(fetched, BoxFetch::Complete);
    assert_eq!(into.len(), 2500);
    let pages: Vec<String> = fake
        .requests("LT_C_SPBD")
        .iter()
        .map(|r| r["page"].clone())
        .collect();
    assert_eq!(pages, ["1", "2", "3"], "no page past the total");

    // An empty box is one request.
    let mut empty = BTreeMap::new();
    client
        .fetch_box(
            &ApiKey::new(KEY.into()),
            "LT_C_AISPRHC",
            box_,
            &AtomicBool::new(false),
            &mut empty,
        )
        .await
        .unwrap();
    assert!(empty.is_empty());
    assert_eq!(fake.requests("LT_C_AISPRHC").len(), 1);

    // The recorded reply: an `id` is kept, a feature without one gets a stable hash.
    let found = |body: &str| match client::parse_page(body.as_bytes()).unwrap() {
        client::Reply::Found(page) => page,
        client::Reply::NotFound => panic!("found"),
    };
    let page = found(FIXTURE_OK);
    assert_eq!(page.total, 2);
    assert_eq!(page.features[0].feature_id, "LT_C_AISPRHC.1");
    assert!(page.features[1].feature_id.starts_with("sha256:"));
    assert_eq!(
        page.features[1].feature_id,
        found(FIXTURE_OK).features[1].feature_id
    );
    assert_eq!(
        client::parse_page(FIXTURE_NOT_FOUND.as_bytes()),
        Ok(client::Reply::NotFound)
    );
}

#[tokio::test]
async fn dedupe_by_feature_id() {
    let fake = FakeVworld::default();
    // One zone over both boxes of SMALL, one in each.
    fake.with(
        "LT_C_AISCTRC",
        vec![
            square("ctr", SMALL),
            square(
                "west",
                Bbox {
                    east: 127.005,
                    ..SMALL
                },
            ),
            square(
                "east",
                Bbox {
                    west: 127.015,
                    ..SMALL
                },
            ),
        ],
    );
    let (_dir, store) = store().await;
    let spatial = Spatial::new(store, FakeHost::new(), &fake.serve().await);
    let mut progress = spatial.subscribe();
    let region = spatial
        .create_region("small", SMALL, "admin".into())
        .await
        .unwrap();
    let job = ended(&mut progress, 0).await;
    assert_eq!(job.ended.as_ref().unwrap().outcome, JobOutcome::Done);
    assert_eq!(fake.requests("LT_C_AISCTRC").len(), 2, "one request a box");
    assert_eq!(
        *layer_run(&job, "LT_C_AISCTRC"),
        LayerRun::Kept {
            status: FetchStatus::Complete,
            features: 3
        }
    );
    let list = spatial
        .features(LayerKind::AirspaceBlocking, SMALL)
        .await
        .unwrap();
    let mut ids: Vec<&str> = list
        .features
        .iter()
        .map(|f| f.feature_id.as_str())
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, ["ctr", "east", "west"]);
    assert!(list.features.iter().all(|f| f.region_id == region.id));

    // A second region over the same place: features still come once.
    let mut progress = spatial.subscribe();
    spatial
        .create_region("again", SMALL, "admin".into())
        .await
        .unwrap();
    ended(&mut progress, job.job).await;
    let list = spatial
        .features(LayerKind::AirspaceBlocking, SMALL)
        .await
        .unwrap();
    assert_eq!(list.features.len(), 3);
}

#[tokio::test]
async fn stale_after_max_age() {
    let fake = FakeVworld::default();
    fake.with("LT_C_AISPRHC", vec![square("p", SMALL)]);
    let (_dir, store) = store().await;
    let host = FakeHost::new();
    let spatial = Spatial::new(
        store,
        Arc::clone(&host) as Arc<dyn SpatialHost>,
        &fake.serve().await,
    );
    let mut progress = spatial.subscribe();
    spatial
        .create_region("small", SMALL, "admin".into())
        .await
        .unwrap();
    ended(&mut progress, 0).await;
    let regions = spatial.regions().await.unwrap();
    let LayerState::Fetched {
        fetched_at,
        freshness,
        status,
        ..
    } = layer_state(&regions.regions[0], "LT_C_AISPRHC")
    else {
        panic!("fetched");
    };
    assert_eq!(
        (freshness, status),
        (Freshness::Fresh, FetchStatus::Complete)
    );
    assert_eq!(regions.max_age_days, 28);

    let at = |days: i64, extra_ms: i64| fetched_at + days * DAY_MS + extra_ms;
    let freshness_at = |list: RegionList| match layer_state(&list.regions[0], "LT_C_AISPRHC") {
        LayerState::Fetched { freshness, .. } => freshness,
        LayerState::NotFetched => panic!("fetched"),
    };
    assert_eq!(
        freshness_at(spatial.regions_at(Some(at(28, 0))).await.unwrap()),
        Freshness::Fresh
    );
    assert_eq!(
        freshness_at(spatial.regions_at(Some(at(28, 1))).await.unwrap()),
        Freshness::Stale
    );
    let features = spatial
        .features_at(LayerKind::AirspaceBlocking, SMALL, Some(at(28, 1)))
        .await
        .unwrap();
    assert_eq!(features.features[0].freshness, Freshness::Stale);
    assert_eq!(features.features[0].fetched_at, fetched_at);

    host.max_age_days.store(7, Ordering::Relaxed);
    assert_eq!(
        freshness_at(spatial.regions_at(Some(at(7, 1))).await.unwrap()),
        Freshness::Stale
    );

    // A layer V-World had nothing for is fetched with no features, not unknown.
    assert!(matches!(
        layer_state(&spatial.regions().await.unwrap().regions[0], "LT_C_AISALTC"),
        LayerState::Fetched {
            feature_count: 0,
            status: FetchStatus::Complete,
            ..
        }
    ));
}

/// One region of SMALL fetched with `LT_C_AISPRHC` holding one zone, and that layer's fetch time.
async fn fetched_once() -> (TempDir, Spatial, i64) {
    let fake = FakeVworld::default();
    fake.with("LT_C_AISPRHC", vec![square("p", SMALL)]);
    let (dir, store) = store().await;
    let spatial = Spatial::new(store, FakeHost::new(), &fake.serve().await);
    let mut progress = spatial.subscribe();
    spatial
        .create_region("small", SMALL, "admin".into())
        .await
        .unwrap();
    ended(&mut progress, 0).await;
    let LayerState::Fetched { fetched_at, .. } =
        layer_state(&spatial.regions().await.unwrap().regions[0], "LT_C_AISPRHC")
    else {
        panic!("fetched");
    };
    (dir, spatial, fetched_at)
}

async fn freshness_seen(spatial: &Spatial, now: Option<i64>) -> (Freshness, Freshness) {
    let region = match layer_state(
        &spatial.regions_at(now).await.unwrap().regions[0],
        "LT_C_AISPRHC",
    ) {
        LayerState::Fetched { freshness, .. } => freshness,
        LayerState::NotFetched => panic!("fetched"),
    };
    let feature = spatial
        .features_at(LayerKind::AirspaceBlocking, SMALL, now)
        .await
        .unwrap()
        .features[0]
        .freshness;
    (region, feature)
}

#[tokio::test]
async fn future_fetched_at_is_not_fresh() {
    let (_dir, spatial, fetched_at) = fetched_once().await;
    // A field PC whose dead RTC booted it in 2000 reads the 2026 fetch as from the future.
    let year_2000 = 946_684_800_000;
    assert_eq!(
        freshness_seen(&spatial, Some(year_2000)).await,
        (Freshness::ClockUntrusted, Freshness::ClockUntrusted)
    );
    assert_eq!(
        freshness_seen(&spatial, Some(fetched_at - CLOCK_SKEW_MS - 1)).await,
        (Freshness::ClockUntrusted, Freshness::ClockUntrusted)
    );
    // Ordinary drift between two clocks is not a dead RTC.
    assert_eq!(
        freshness_seen(&spatial, Some(fetched_at - CLOCK_SKEW_MS)).await,
        (Freshness::Fresh, Freshness::Fresh)
    );
    assert_eq!(
        serde_json::to_value(Freshness::ClockUntrusted).unwrap(),
        "clock_untrusted"
    );
}

#[tokio::test]
async fn clock_read_failure_is_not_fresh() {
    let (_dir, spatial, _) = fetched_once().await;
    assert_eq!(
        freshness_seen(&spatial, None).await,
        (Freshness::ClockUntrusted, Freshness::ClockUntrusted)
    );
}

async fn fetch_one_box(fake: &FakeVworld, layer: &str) -> (BoxFetch, usize) {
    let client = VworldClient::new(&fake.serve().await);
    let mut into = BTreeMap::new();
    let box_ = Bbox {
        west: 127.0,
        south: 37.0,
        east: 127.01,
        north: 37.01,
    };
    let fetched = client
        .fetch_box(
            &ApiKey::new(KEY.into()),
            layer,
            box_,
            &AtomicBool::new(false),
            &mut into,
        )
        .await
        .unwrap();
    (fetched, into.len())
}

fn buildings(count: usize) -> Vec<Value> {
    let inside = Bbox {
        west: 127.001,
        south: 37.001,
        east: 127.002,
        north: 37.002,
    };
    (0..count)
        .map(|i| square(&format!("b{i}"), inside))
        .collect()
}

#[tokio::test]
async fn short_page_count_is_partial() {
    // V-World counts 1500 but sends 1000, then an empty page 2.
    let fake = FakeVworld::default();
    fake.with("LT_C_SPBD", buildings(1000));
    fake.set_total_extra(500);
    assert_eq!(
        fetch_one_box(&fake, "LT_C_SPBD").await,
        (BoxFetch::Short, 1000)
    );
    let pages: Vec<String> = fake
        .requests("LT_C_SPBD")
        .iter()
        .map(|r| r["page"].clone())
        .collect();
    assert_eq!(pages, ["1", "2"]);

    // A blocking layer short of its total is kept as partial, never complete.
    let fake = FakeVworld::default();
    fake.with("LT_C_AISPRHC", vec![square("p", SMALL)]);
    fake.set_total_extra(1);
    let (_dir, store) = store().await;
    let spatial = Spatial::new(store, FakeHost::new(), &fake.serve().await);
    let mut progress = spatial.subscribe();
    spatial
        .create_region("small", SMALL, "admin".into())
        .await
        .unwrap();
    let job = ended(&mut progress, 0).await;
    assert_eq!(
        *layer_run(&job, "LT_C_AISPRHC"),
        LayerRun::Kept {
            status: FetchStatus::Partial,
            features: 1
        }
    );
    assert!(matches!(
        layer_state(&spatial.regions().await.unwrap().regions[0], "LT_C_AISPRHC"),
        LayerState::Fetched {
            status: FetchStatus::Partial,
            ..
        }
    ));
}

#[tokio::test]
async fn repeated_page_is_short_not_complete() {
    // V-World counts 2500 but answers every page with the same 1000 rows.
    let fake = FakeVworld::default();
    fake.with("LT_C_SPBD", buildings(1000));
    fake.set_total_extra(1500);
    fake.set_repeat_first_page();
    assert_eq!(
        fetch_one_box(&fake, "LT_C_SPBD").await,
        (BoxFetch::Short, 1000)
    );
    assert_eq!(
        fake.requests("LT_C_SPBD").len(),
        2,
        "stops at the first page that brings nothing new"
    );
}

#[tokio::test]
async fn server_smaller_page_size_still_pages_to_total() {
    let fake = FakeVworld::default();
    fake.with("LT_C_SPBD", buildings(2500));
    fake.set_page_cap(300);
    assert_eq!(
        fetch_one_box(&fake, "LT_C_SPBD").await,
        (BoxFetch::Complete, 2500)
    );
    assert_eq!(fake.requests("LT_C_SPBD").len(), 9, "300 a page up to 2500");
}

#[tokio::test]
async fn not_found_on_confirmed_blocking_layer_is_empty_complete() {
    let fake = FakeVworld::default();
    // `LT_C_AISRESC` has a zone in the west box only; the east box answers NOT_FOUND.
    fake.with(
        "LT_C_AISRESC",
        vec![square(
            "west",
            Bbox {
                east: 127.005,
                ..SMALL
            },
        )],
    );
    let (_dir, store) = store().await;
    let spatial = Spatial::new(store, FakeHost::new(), &fake.serve().await);
    let mut progress = spatial.subscribe();
    spatial
        .create_region("small", SMALL, "admin".into())
        .await
        .unwrap();
    let job = ended(&mut progress, 0).await;
    assert_eq!(job.ended.as_ref().unwrap().outcome, JobOutcome::Done);
    // A confirmed ID answering NOT_FOUND everywhere is an empty layer.
    assert_eq!(
        *layer_run(&job, "LT_C_AISPRHC"),
        LayerRun::Kept {
            status: FetchStatus::Complete,
            features: 0
        }
    );
    assert_eq!(
        *layer_run(&job, "LT_C_AISRESC"),
        LayerRun::Kept {
            status: FetchStatus::Complete,
            features: 1
        }
    );
    // An advisory layer never blocks, so NOT_FOUND is kept as empty.
    assert_eq!(
        *layer_run(&job, "LT_C_AISALTC"),
        LayerRun::Kept {
            status: FetchStatus::Complete,
            features: 0
        }
    );
}

#[tokio::test]
async fn not_found_on_unconfirmed_blocking_layer_is_never_clear() {
    let fake = FakeVworld::default();
    let (_dir, store) = store().await;
    let spatial = Spatial::new(store, FakeHost::new(), &fake.serve().await);
    let unconfirmed = VworldLayer {
        id_confirmed: false,
        ..LAYERS[0]
    };
    let mut progress = SpatialFetch {
        job: 1,
        region_id: 1,
        started_at: 0,
        ended: None,
        layers: vec![LayerProgress {
            layer: unconfirmed.id,
            kind: unconfirmed.kind,
            run: LayerRun::Waiting,
        }],
    };
    let fetched = fetch_layer(
        &spatial.inner,
        &unconfirmed,
        &split_box(SMALL),
        &AtomicBool::new(false),
        &mut progress,
        0,
    )
    .await;
    assert_eq!(
        fetched.map(|(status, features)| (status, features.len())),
        Err(FetchError::UnconfirmedNotFound)
    );
}

#[tokio::test]
async fn invalid_range_is_a_failure_never_empty() {
    let fake = FakeVworld::default();
    let client = VworldClient::new(&fake.serve().await);
    let invalid_range = FetchError::Refused {
        code: "INVALID_RANGE".into(),
    };
    assert_eq!(
        client
            .fetch_box(
                &ApiKey::new(KEY.into()),
                "LT_C_NO_SUCH_LAYER",
                SMALL,
                &AtomicBool::new(false),
                &mut BTreeMap::new(),
            )
            .await,
        Err(invalid_range.clone())
    );

    // A blocking layer refused as out of range fails and is not kept.
    fake.set_out_of_range("LT_C_AISPRHC");
    let (_dir, store) = store().await;
    let spatial = Spatial::new(store, FakeHost::new(), &fake.serve().await);
    let mut progress = spatial.subscribe();
    spatial
        .create_region("small", SMALL, "admin".into())
        .await
        .unwrap();
    let job = ended(&mut progress, 0).await;
    assert_eq!(
        *layer_run(&job, "LT_C_AISPRHC"),
        LayerRun::Failed {
            error: invalid_range
        }
    );
    let region = &spatial.regions().await.unwrap().regions[0];
    assert_eq!(layer_state(region, "LT_C_AISPRHC"), LayerState::NotFetched);
}

#[tokio::test]
async fn unparseable_geometry_is_an_error() {
    let fake = FakeVworld::default();
    fake.with("LT_C_AISPRHC", vec![square("p", SMALL)]);
    let (_dir, store) = store().await;
    let spatial = Spatial::new(store.clone(), FakeHost::new(), &fake.serve().await);
    let mut progress = spatial.subscribe();
    spatial
        .create_region("small", SMALL, "admin".into())
        .await
        .unwrap();
    ended(&mut progress, 0).await;
    store
        .write(simi_store::Durability::Normal, |tx| {
            tx.execute("UPDATE spatial_features SET geometry = '{not json'", [])
                .map(drop)
                .map_err(simi_store::StoreError::from)
        })
        .await
        .unwrap();
    assert_eq!(
        spatial
            .features(LayerKind::AirspaceBlocking, SMALL)
            .await
            .unwrap_err(),
        SpatialError::Storage
    );
}

/// Every log line written.
#[derive(Clone, Default)]
struct Logs(Arc<StdMutex<Vec<u8>>>);

impl Write for Logs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn key_never_logged() {
    let logs = Logs::default();
    let writer = logs.clone();
    // Global, since a thread-local subscriber misses callsites that other tests' threads
    // registered first. Other tests' lines land here too; none may carry a key either.
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish(),
    )
    .expect("only this test sets the global subscriber");
    let fake = FakeVworld::default();
    fake.with("LT_C_AISPRHC", vec![square("p", SMALL)]);
    let base = fake.serve().await;
    let (_dir, store) = store().await;
    let spatial = Spatial::new(store.clone(), FakeHost::new(), &base);
    let mut progress = spatial.subscribe();
    let region = spatial
        .create_region("small", SMALL, "admin".into())
        .await
        .unwrap();
    let mut seen = vec![ended(&mut progress, 0).await];

    for mode in [Mode::BadKey, Mode::Http500] {
        fake.set_mode(mode);
        let since = seen.last().unwrap().job;
        spatial.refresh(region.id).await.unwrap();
        seen.push(ended(&mut progress, since).await);
    }
    let closed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    };
    let offline = Spatial::new(store, FakeHost::new(), &format!("http://{closed}"));
    let mut offline_progress = offline.subscribe();
    offline.refresh(region.id).await.unwrap();
    seen.push(ended(&mut offline_progress, 0).await);

    let outcomes: Vec<&JobOutcome> = seen
        .iter()
        .map(|j| &j.ended.as_ref().unwrap().outcome)
        .collect();
    assert_eq!(
        outcomes,
        [
            &JobOutcome::Done,
            &JobOutcome::Failed {
                error: FetchError::KeyRejected
            },
            &JobOutcome::Done,
            &JobOutcome::Failed {
                error: FetchError::Unreachable
            },
        ]
    );
    assert_eq!(
        *layer_run(&seen[2], "LT_C_AISPRHC"),
        LayerRun::Failed {
            error: FetchError::HttpStatus { status: 500 }
        }
    );
    assert!(
        fake.requests("LT_C_AISPRHC")
            .iter()
            .all(|r| r["key"] == KEY),
        "the key was sent to V-World"
    );

    let logged = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(
        logged.contains("spatial fetch ended"),
        "logs were captured: {logged}"
    );
    assert!(logged.contains("a V-World answer did not arrive"));
    let mut everything = logged;
    for job in &seen {
        everything.push_str(&serde_json::to_string(job).unwrap());
        everything.push_str(&format!("{job:?}"));
    }
    everything.push_str(&serde_json::to_string(&spatial.regions().await.unwrap()).unwrap());
    everything.push_str(&format!("{:?}", ApiKey::new(KEY.into())));
    assert!(!everything.contains(KEY), "the key leaked");
    assert!(!everything.contains("SECRETKEY"), "part of the key leaked");
}

#[tokio::test]
async fn offline_answers_from_store_with_date() {
    let fake = FakeVworld::default();
    fake.with("LT_C_AISCTRC", vec![square("ctr", SMALL)]);
    let inside = Bbox {
        east: 127.001,
        north: 37.001,
        ..SMALL
    };
    fake.with("LT_C_SPBD", vec![square("building", inside)]);
    let (_dir, store) = store().await;
    let online = Spatial::new(store.clone(), FakeHost::new(), &fake.serve().await);
    let mut progress = online.subscribe();
    let region = online
        .create_region("small", SMALL, "admin".into())
        .await
        .unwrap();
    ended(&mut progress, 0).await;
    let before = online.regions().await.unwrap();

    // V-World is gone: the refresh fails and changes nothing.
    let closed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    };
    let offline = Spatial::new(store, FakeHost::new(), &format!("http://{closed}"));
    let mut progress = offline.subscribe();
    offline.refresh(region.id).await.unwrap();
    let job = ended(&mut progress, 0).await;
    assert_eq!(
        job.ended.unwrap().outcome,
        JobOutcome::Failed {
            error: FetchError::Unreachable
        }
    );
    assert_eq!(offline.regions().await.unwrap(), before);

    let LayerState::Fetched { fetched_at, .. } = layer_state(&before.regions[0], "LT_C_AISCTRC")
    else {
        panic!("fetched");
    };
    let airspace = offline
        .features(LayerKind::AirspaceBlocking, SMALL)
        .await
        .unwrap();
    assert_eq!(airspace.features.len(), 1);
    let zone = &airspace.features[0];
    assert_eq!(
        (zone.layer.as_str(), zone.feature_id.as_str()),
        ("LT_C_AISCTRC", "ctr")
    );
    assert_eq!(zone.fetched_at, fetched_at);
    assert_eq!(zone.freshness, Freshness::Fresh);
    assert_eq!(zone.geometry["type"], "Polygon");
    assert_eq!(zone.properties["fixture_name"], "ctr");
    let buildings = offline.features(LayerKind::Building, SMALL).await.unwrap();
    assert_eq!(buildings.features.len(), 1);
    assert_eq!(buildings.features[0].feature_id, "building");

    // Away from the region nothing is kept.
    let far = Bbox {
        west: 128.0,
        south: 36.0,
        east: 128.01,
        north: 36.01,
    };
    assert!(
        offline
            .features(LayerKind::AirspaceBlocking, far)
            .await
            .unwrap()
            .features
            .is_empty()
    );
}

#[tokio::test]
async fn one_job_at_a_time_cancel_keeps_partial_and_regions_are_checked() {
    let fake = FakeVworld::default();
    let (_dir, store) = store().await;
    let host = FakeHost::new();
    let spatial = Spatial::new(
        store,
        Arc::clone(&host) as Arc<dyn SpatialHost>,
        &fake.serve().await,
    );

    let huge = Bbox {
        west: 127.0,
        south: 37.0,
        east: 127.2,
        north: 37.2,
    };
    assert_eq!(
        spatial.create_region("huge", huge, "admin".into()).await,
        Err(SpatialError::InvalidRegion {
            field: "bbox",
            reason: "too_large"
        })
    );
    assert_eq!(
        spatial.create_region("  ", SMALL, "admin".into()).await,
        Err(SpatialError::InvalidRegion {
            field: "name",
            reason: "empty"
        })
    );
    assert_eq!(spatial.refresh(99).await, Err(SpatialError::UnknownRegion));

    // Many boxes, so the job is still running when the second request comes.
    let wide = Bbox {
        west: 127.0,
        south: 37.0,
        east: 127.1,
        north: 37.05,
    };
    fake.with("LT_C_AISPRHC", vec![square("p", wide)]);
    let mut progress = spatial.subscribe();
    let region = spatial
        .create_region("wide", wide, "admin".into())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            progress.changed().await.unwrap();
            if let Some(job) = progress.borrow_and_update().as_ref()
                && matches!(
                    layer_run(job, "LT_C_AISPRHC"),
                    LayerRun::Fetching {
                        boxes_done: 1..,
                        ..
                    }
                )
            {
                return;
            }
        }
    })
    .await
    .expect("the first layer is under way");
    assert_eq!(
        spatial.create_region("second", SMALL, "admin".into()).await,
        Err(SpatialError::FetchBusy {
            region_id: region.id
        })
    );
    assert_eq!(
        spatial.delete_region(region.id).await,
        Err(SpatialError::FetchBusy {
            region_id: region.id
        })
    );
    spatial.cancel().await;
    let job = ended(&mut progress, 0).await;
    assert_eq!(job.ended.as_ref().unwrap().outcome, JobOutcome::Cancelled);
    assert!(matches!(
        *layer_run(&job, "LT_C_AISPRHC"),
        LayerRun::Kept {
            status: FetchStatus::Partial,
            ..
        }
    ));
    let list = spatial.regions().await.unwrap();
    assert!(matches!(
        layer_state(&list.regions[0], "LT_C_AISPRHC"),
        LayerState::Fetched {
            status: FetchStatus::Partial,
            ..
        }
    ));
    assert_eq!(
        layer_state(&list.regions[0], "LT_C_AISRESC"),
        LayerState::NotFetched
    );

    // No key: the job fails at once and keeps nothing new.
    *host.key.lock().unwrap() = None;
    spatial.refresh(region.id).await.unwrap();
    let failed = ended(&mut progress, job.job).await;
    assert_eq!(
        failed.ended.unwrap().outcome,
        JobOutcome::Failed {
            error: FetchError::NoKey
        }
    );
    assert_eq!(spatial.regions().await.unwrap(), list);

    spatial.delete_region(region.id).await.unwrap();
    assert!(spatial.regions().await.unwrap().regions.is_empty());
    assert_eq!(
        spatial.delete_region(region.id).await,
        Err(SpatialError::UnknownRegion)
    );
}

/// Opt-in, never in CI: `SIMI_VWORLD_LIVE_KEY=<key> cargo test -p ops-mission vworld_live_smoke
/// -- --nocapture` asks the real V-World for one small box of every layer near Gimpo airport and
/// prints each layer's total (or NOT_FOUND) and the property names of its first feature. Features
/// or NOT_FOUND mean a valid ID; `Refused { code: "INVALID_RANGE" }` means an unknown one.
#[tokio::test]
async fn vworld_live_smoke() {
    let Ok(key) = std::env::var("SIMI_VWORLD_LIVE_KEY") else {
        return;
    };
    let client = VworldClient::new(VWORLD_BASE_URL);
    let gimpo = Bbox {
        west: 126.79,
        south: 37.55,
        east: 126.80,
        north: 37.56,
    };
    for layer in &LAYERS {
        match client
            .page(&ApiKey::new(key.clone()), layer.id, gimpo, 1)
            .await
        {
            Ok(client::Reply::NotFound) => println!("{} NOT_FOUND", layer.id),
            Ok(client::Reply::Found(page)) => {
                let names: Vec<String> = page
                    .features
                    .first()
                    .and_then(|f| {
                        serde_json::from_str::<serde_json::Map<String, Value>>(&f.properties).ok()
                    })
                    .map(|p| p.keys().cloned().collect())
                    .unwrap_or_default();
                println!("{} total={} properties={names:?}", layer.id, page.total);
            }
            Err(error) => println!("{} {error:?}", layer.id),
        }
    }
}
