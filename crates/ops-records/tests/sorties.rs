//! The sortie index, the vehicle sortie listing at `/api/ops/v1/vehicles/{sysid}/sorties`, and the
//! derived cache built from the archive.

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use ops_api::{
    Armed, ArmedBasis, ArmedGuard, Availabilities, Availability, BlockReason, Blocker,
    FleetSnapshot, Fresh, IdentityState, LinkId, LinkState, Priority, RouteSummary, Stamp, Sysid,
    SystemClock, VehicleOrigin, VehicleSnapshot, VehicleStates,
};
use ops_records::auto::{LandingBook, LandingRetrieval};
use ops_records::cache::{
    CACHE_FILE, CacheWrite, DeriveError, DerivedStep, Fill, Filler, SortieCache,
};
use ops_records::index::{
    self, Archive, ArchiveState, DeviceId, EndReason, Holding, IndexedSortie, SortieFile, SortieId,
    SortieIndexRow, SortieKey,
};
use ops_records::listing::{
    CompanionListing, CompanionSortiesPort, ListingError, OfferState, OfferedSortie, OfferedSorties,
};
use ops_records::release::{CompanionReleasePort, ReleaseAnswer, ReleaseCallError};
use ops_records::retrieval::{
    ChunkError, ChunkRequest, CompanionFilesPort, RetrievalParts, Retrievals,
};
use ops_records::{RecordOrigin, Sorties};
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::rusqlite::params;
use simi_store::{Durability, Store, StoreError};
use tempfile::TempDir;
use tokio::sync::watch;
use tower::ServiceExt;

const PREFIX: &str = "/api/ops/v1";
const DEVICE: &str = "dx-0123456789ABCDEF";

struct Operator;

impl Authenticator for Operator {
    fn identify<'a>(&'a self, _: &'a HeaderMap) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        Box::pin(async {
            Ok(Some(Actor::User {
                id: 1,
                username: "operator".to_owned(),
                role: Role::Operator,
            }))
        })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

/// A companion whose next answer the test sets. Sysid 9 has none paired.
#[derive(Clone)]
struct Companion(Arc<Mutex<Result<OfferedSorties, ListingError>>>);

impl CompanionSortiesPort for Companion {
    fn list(&self, sysid: Sysid) -> BoxFuture<'_, CompanionListing> {
        let listing = self.0.lock().unwrap().clone();
        Box::pin(async move {
            if sysid.get() == 9 {
                return CompanionListing::NotPaired;
            }
            CompanionListing::Paired {
                device: DeviceId::parse(DEVICE).unwrap(),
                listing,
            }
        })
    }
}

async fn store(dir: &Path) -> Store {
    let store = Store::open(&dir.join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, ops_records::MIGRATIONS])
        .await
        .unwrap();
    store
}

fn key(sortie: &str) -> SortieKey {
    SortieKey {
        device: DeviceId::parse(DEVICE).unwrap(),
        sortie: SortieId::parse(sortie).unwrap(),
    }
}

fn file(path: &str, sha: char) -> SortieFile {
    SortieFile {
        path: path.to_owned(),
        role: "channel".to_owned(),
        sha256: sha.to_string().repeat(64),
        bytes: 10,
    }
}

fn generation(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).unwrap()
}

fn held(sortie: &str, at: u64, holding: Holding, files: Vec<SortieFile>) -> IndexedSortie {
    IndexedSortie {
        row: SortieIndexRow {
            key: key(sortie),
            generation: generation(at),
            origin: RecordOrigin::Real,
            sysid: Sysid::new(3),
            armed_at_ms: Some(1_765_000_000_000),
            disarmed_at_ms: Some(1_765_000_600_000),
            end: EndReason::Disarm,
            holding,
            archive: ArchiveState::Ok,
        },
        files,
    }
}

fn offer(sortie: &str, at: u64, files: Vec<SortieFile>) -> OfferedSortie {
    OfferedSortie {
        sortie: SortieId::parse(sortie).unwrap(),
        generation: generation(at),
        state: OfferState::Complete,
        end: EndReason::Disarm,
        armed_at_ms: None,
        disarmed_at_ms: None,
        files,
    }
}

async fn index(store: &Store, sorties: Vec<IndexedSortie>) {
    store
        .write(Durability::Normal, move |tx| {
            for sortie in &sorties {
                index::put(tx, sortie, 0)?;
            }
            Ok::<_, index::PutError>(())
        })
        .await
        .unwrap();
}

struct Gcs {
    router: Router,
    store: Store,
    companion: Companion,
    landing: watch::Sender<LandingBook>,
    dir: TempDir,
}

async fn gcs(first: Result<OfferedSorties, ListingError>) -> Gcs {
    let dir = TempDir::new().unwrap();
    let store = store(dir.path()).await;
    let companion = Companion(Arc::new(Mutex::new(first)));
    let (landing, landing_book) = watch::channel(LandingBook::new());
    let sorties = Sorties::new(store.clone(), Arc::new(companion.clone()), landing_book);
    let api = Api::new(ApiContext::new(store.clone(), Arc::new(Operator)))
        .nest(PREFIX, ops_records::sortie_routes(sorties));
    let (router, _) = api.into_parts();
    Gcs {
        router,
        store,
        companion,
        landing,
        dir,
    }
}

async fn send(router: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

impl Gcs {
    async fn get(&self, sysid: u8) -> (StatusCode, Value) {
        let request = Request::get(format!("{PREFIX}/vehicles/{sysid}/sorties"))
            .header("host", "localhost")
            .body(Body::empty())
            .unwrap();
        send(&self.router, request).await
    }

    fn answer(&self, next: Result<OfferedSorties, ListingError>) {
        *self.companion.0.lock().unwrap() = next;
    }
}

fn states(body: &Value) -> Vec<(String, String)> {
    body["sorties"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["sortie_id"].as_str().unwrap().to_owned(),
                row["download_state"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

const A: &str = "3-20261208T101500Z";
const B: &str = "3-20261208T111500Z";
const C: &str = "3-20261208T121500Z";
const D: &str = "3-20261207T091500Z";
const E: &str = "3-20261206T091500Z";

#[tokio::test]
async fn each_sortie_gets_its_download_state_from_the_listing_and_the_index() {
    let listed = OfferedSorties {
        sorties: vec![
            offer(A, 1, vec![file("a.jsonl", 'a')]),
            offer(B, 2, vec![file("b.jsonl", 'b'), file("photo.jpg", 'c')]),
            offer(C, 1, vec![file("c.jsonl", 'c'), file("photo.jpg", 'd')]),
            offer(D, 1, vec![file("d.jsonl", 'd')]),
        ],
        rejected: Vec::new(),
    };
    let gcs = gcs(Ok(listed)).await;
    index(
        &gcs.store,
        vec![
            held(B, 1, Holding::All, vec![file("b.jsonl", 'b')]),
            held(C, 1, Holding::Some, vec![file("c.jsonl", 'c')]),
            held(D, 1, Holding::All, vec![file("d.jsonl", 'd')]),
            held(E, 2, Holding::All, vec![file("e.jsonl", 'e')]),
        ],
    )
    .await;

    let (status, body) = gcs.get(3).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["device_id"], DEVICE);
    assert_eq!(body["reachable"], true);
    assert_eq!(body["error"], Value::Null);
    assert!(body["checked_at_ms"].is_i64());
    assert_eq!(
        states(&body),
        [
            (A, "vehicle_only"),
            (B, "newer_generation_available"),
            (C, "partial"),
            (D, "downloaded"),
            (E, "downloaded"),
        ]
        .map(|(id, state)| (id.to_owned(), state.to_owned()))
    );
    let rows = body["sorties"].as_array().unwrap();
    assert_eq!(rows[1]["vehicle_generation"], 2);
    assert_eq!(rows[1]["held_generation"], 1);
    assert_eq!(rows[1]["changed_files"], json!(["photo.jpg"]));
    assert_eq!(rows[2]["held_files"], json!(["c.jsonl"]));
    assert_eq!(rows[4]["on_vehicle"], false, "held, no longer listed");
    assert_eq!(rows[4]["files"][0]["path"], "e.jsonl");
    assert_eq!(rows[4]["archive"], "ok");
}

#[tokio::test]
async fn an_unreadable_companion_answers_from_the_last_listing_with_its_reason() {
    let gcs = gcs(Err(ListingError::Unreachable)).await;
    index(
        &gcs.store,
        vec![held(D, 1, Holding::All, vec![file("d.jsonl", 'd')])],
    )
    .await;

    let (status, body) = gcs.get(3).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["reachable"], false);
    assert_eq!(body["error"], json!({"code": "unreachable"}));
    assert_eq!(body["checked_at_ms"], Value::Null, "no listing ever read");
    assert_eq!(states(&body), [(D.to_owned(), "downloaded".to_owned())]);
    assert_eq!(
        body["sorties"][0]["on_vehicle"],
        Value::Null,
        "with no listing, whether the vehicle still holds it is not known"
    );

    gcs.answer(Ok(OfferedSorties {
        sorties: vec![offer(A, 1, vec![file("a.jsonl", 'a')])],
        rejected: Vec::new(),
    }));
    let (_, read) = gcs.get(3).await;
    assert_eq!(read["reachable"], true);

    gcs.answer(Err(ListingError::ListingTooLarge));
    let (_, body) = gcs.get(3).await;
    assert_eq!(body["reachable"], false);
    assert_eq!(body["error"], json!({"code": "listing_too_large"}));
    assert_eq!(body["checked_at_ms"], read["checked_at_ms"]);
    assert_eq!(
        states(&body),
        [
            (A.to_owned(), "vehicle_only".to_owned()),
            (D.to_owned(), "downloaded".to_owned()),
        ],
        "the last listing read still answers"
    );

    gcs.answer(Err(ListingError::CompanionFailed { status: 503 }));
    let (_, body) = gcs.get(3).await;
    assert_eq!(
        body["error"],
        json!({"code": "companion_failed", "status": 503})
    );
}

#[tokio::test]
async fn an_unpaired_or_impossible_vehicle_is_not_found() {
    let gcs = gcs(Err(ListingError::Unreachable)).await;
    let (status, body) = gcs.get(9).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "device_not_paired");
    let (status, body) = gcs.get(0).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "unknown_vehicle");
}

#[tokio::test]
async fn a_new_generation_replaces_the_held_files() {
    let dir = TempDir::new().unwrap();
    let store = store(dir.path()).await;
    index(
        &store,
        vec![held(
            A,
            1,
            Holding::Some,
            vec![file("a.jsonl", 'a'), file("x.jpg", 'b')],
        )],
    )
    .await;
    index(
        &store,
        vec![held(A, 2, Holding::All, vec![file("a.jsonl", 'c')])],
    )
    .await;
    let device = DeviceId::parse(DEVICE).unwrap();
    let read = store
        .read(move |conn| index::of_device(conn, &device))
        .await
        .unwrap();
    assert_eq!(
        read,
        vec![held(A, 2, Holding::All, vec![file("a.jsonl", 'c')])]
    );
}

#[test]
fn ids_name_one_archive_directory() {
    for good in [DEVICE, A, "6f1c2b9e-1d2a-4c3b-8e7f-0a1b2c3d4e5f"] {
        assert!(SortieId::parse(good).is_some(), "{good}");
    }
    for bad in [
        "",
        "..",
        "a/b",
        "a\\b",
        "con",
        "NUL",
        "a b",
        &"x".repeat(65),
    ] {
        assert!(SortieId::parse(bad).is_none(), "{bad:?}");
        assert!(DeviceId::parse(bad).is_none(), "{bad:?}");
    }
}

/// Copies each line of the sortie's `channels/position.jsonl` into `lines`.
struct Lines {
    version: u32,
}

impl DerivedStep for Lines {
    fn name(&self) -> &'static str {
        "lines"
    }

    fn version(&self) -> u32 {
        self.version
    }

    fn schema(&self) -> &'static str {
        "CREATE TABLE lines (device_id TEXT, sortie_id TEXT, n INTEGER, line TEXT)"
    }

    fn derive(&self, sortie: &IndexedSortie, dir: &Path) -> Result<CacheWrite, DeriveError> {
        let text = std::fs::read_to_string(dir.join("channels/position.jsonl"))
            .map_err(|error| DeriveError(error.to_string()))?;
        let lines: Vec<String> = text.lines().map(str::to_owned).collect();
        let key = sortie.row.key.clone();
        Ok(Box::new(move |tx| {
            let (device, id) = (key.device.as_str(), key.sortie.as_str());
            tx.execute(
                "DELETE FROM lines WHERE device_id = ?1 AND sortie_id = ?2",
                params![device, id],
            )?;
            for (n, line) in lines.iter().enumerate() {
                tx.execute(
                    "INSERT INTO lines VALUES (?1, ?2, ?3, ?4)",
                    params![device, id, n as i64, line],
                )?;
            }
            Ok(())
        }))
    }

    fn forget(
        &self,
        tx: &simi_store::rusqlite::Transaction<'_>,
        key: &SortieKey,
    ) -> Result<(), StoreError> {
        tx.execute(
            "DELETE FROM lines WHERE device_id = ?1 AND sortie_id = ?2",
            params![key.device.as_str(), key.sortie.as_str()],
        )?;
        Ok(())
    }
}

struct Fleet(watch::Sender<FleetSnapshot>);

impl VehicleStates for Fleet {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.0.borrow().get(&sysid).cloned()
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.0.subscribe()
    }
}

impl Fleet {
    fn put(&self, vehicles: &[(u8, Armed)]) {
        let now = Stamp::now();
        let link = LinkState::Alive {
            route: RouteSummary {
                link: LinkId::new(1),
                autopilot_component: 1,
                priority: Priority(10),
                signed: false,
            },
            last_heartbeat: now,
        };
        let fleet: BTreeMap<Sysid, Arc<VehicleSnapshot>> = vehicles
            .iter()
            .map(|&(id, armed)| {
                let sysid = Sysid::new(id).unwrap();
                let snapshot = VehicleSnapshot {
                    armed: Fresh::observed((armed, ArmedBasis::Telemetry), now),
                    ..VehicleSnapshot::unobserved(
                        sysid,
                        VehicleOrigin::Real,
                        link,
                        IdentityState::Ok,
                        Availabilities::from_fn(|_| Availability::Allowed),
                        now,
                    )
                };
                (sysid, Arc::new(snapshot))
            })
            .collect();
        self.0.send_replace(Arc::new(fleet));
    }
}

struct Archived {
    dir: TempDir,
    store: Store,
    archive: Archive,
    fleet: Arc<Fleet>,
}

/// Two held sorties with their channel files in the archive, and a fleet with nothing flying.
async fn archived() -> Archived {
    let dir = TempDir::new().unwrap();
    let store = store(dir.path()).await;
    let archive = Archive::new(dir.path().join("sorties"));
    for (sortie, lines) in [(A, "{\"lat\":1}\n{\"lat\":2}\n"), (B, "{\"lat\":3}\n")] {
        let channels = archive
            .generation_dir(&key(sortie), NonZeroU64::new(1).unwrap())
            .join("channels");
        std::fs::create_dir_all(&channels).unwrap();
        std::fs::write(channels.join("position.jsonl"), lines).unwrap();
    }
    index(
        &store,
        vec![
            held(
                A,
                1,
                Holding::All,
                vec![file("channels/position.jsonl", 'a')],
            ),
            held(
                B,
                1,
                Holding::All,
                vec![file("channels/position.jsonl", 'b')],
            ),
        ],
    )
    .await;
    let fleet = Arc::new(Fleet(watch::channel(FleetSnapshot::default()).0));
    Archived {
        dir,
        store,
        archive,
        fleet,
    }
}

impl Archived {
    fn cache_path(&self) -> std::path::PathBuf {
        self.dir.path().join(CACHE_FILE)
    }

    async fn filler(&self, version: u32) -> Filler {
        let steps: Vec<Arc<dyn DerivedStep>> = vec![Arc::new(Lines { version })];
        Filler {
            cache: SortieCache::open(&self.cache_path(), &steps).await.unwrap(),
            index: self.store.clone(),
            archive: self.archive.clone(),
            guard: ArmedGuard::new(self.fleet.clone(), Arc::new(SystemClock)),
            registered: Arc::new(Vec::new),
            steps,
        }
    }
}

async fn cached_lines(cache: &SortieCache) -> Vec<(String, String, i64, String)> {
    cache
        .store()
        .read(|conn| {
            let mut rows = conn.prepare(
                "SELECT device_id, sortie_id, n, line FROM lines ORDER BY device_id, sortie_id, n",
            )?;
            let read = rows
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok::<_, StoreError>(read)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn cache_rebuildable_from_archive() {
    let archived = archived().await;
    let filler = archived.filler(1).await;
    assert_eq!(
        filler.fill().await.unwrap(),
        Fill::Done {
            derived: 2,
            failed: 0
        }
    );
    let built = cached_lines(&filler.cache).await;
    assert_eq!(built.len(), 3);
    assert_eq!(
        filler.fill().await.unwrap(),
        Fill::Done {
            derived: 0,
            failed: 0
        },
        "a filled cache has nothing left to derive"
    );
    filler.cache.close().await.unwrap();

    for name in [CACHE_FILE, "sortie-cache.db-wal", "sortie-cache.db-shm"] {
        let _ = std::fs::remove_file(archived.dir.path().join(name));
    }
    assert!(!archived.cache_path().exists(), "the cache is gone");
    let rebuilt = archived.filler(1).await;
    assert!(cached_lines(&rebuilt.cache).await.is_empty());
    assert_eq!(
        rebuilt.fill().await.unwrap(),
        Fill::Done {
            derived: 2,
            failed: 0
        }
    );
    assert_eq!(
        cached_lines(&rebuilt.cache).await,
        built,
        "rebuilt from the archive alone, the cache holds the same rows"
    );
    rebuilt.cache.close().await.unwrap();

    let upgraded = archived.filler(2).await;
    assert!(
        cached_lines(&upgraded.cache).await.is_empty(),
        "a changed step empties the cache"
    );
    upgraded.fill().await.unwrap();
    assert_eq!(cached_lines(&upgraded.cache).await, built);
}

#[tokio::test]
async fn a_new_generation_is_derived_again_and_a_missing_file_is_retried() {
    let archived = archived().await;
    let filler = archived.filler(1).await;
    filler.fill().await.unwrap();

    let dir = archived
        .archive
        .generation_dir(&key(A), NonZeroU64::new(2).unwrap())
        .join("channels");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("position.jsonl"), "{\"lat\":9}\n").unwrap();
    index(
        &archived.store,
        vec![held(
            A,
            2,
            Holding::All,
            vec![file("channels/position.jsonl", 'c')],
        )],
    )
    .await;
    std::fs::remove_file(
        archived
            .archive
            .generation_dir(&key(B), NonZeroU64::new(1).unwrap())
            .join("channels/position.jsonl"),
    )
    .unwrap();
    index(
        &archived.store,
        vec![held(
            B,
            2,
            Holding::All,
            vec![file("channels/position.jsonl", 'd')],
        )],
    )
    .await;

    assert_eq!(
        filler.fill().await.unwrap(),
        Fill::Done {
            derived: 1,
            failed: 1
        }
    );
    let lines = cached_lines(&filler.cache).await;
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.1 == A)
            .map(|line| line.3.as_str())
            .collect::<Vec<_>>(),
        ["{\"lat\":9}"],
        "the new generation replaced the old rows"
    );
    assert_eq!(
        filler.fill().await.unwrap(),
        Fill::Done {
            derived: 0,
            failed: 1
        },
        "the sortie whose file is missing is tried again on the next pass"
    );
}

#[tokio::test]
async fn b_site_background_defer() {
    let archived = archived().await;
    archived
        .fleet
        .put(&[(1, Armed::Armed), (2, Armed::Disarmed)]);
    let filler = archived.filler(1).await;

    assert_eq!(
        filler.fill().await.unwrap(),
        Fill::Deferred(vec![Blocker {
            sysid: Sysid::new(1).unwrap(),
            reason: BlockReason::Armed,
        }]),
        "an armed vehicle anywhere in the fleet defers the fill"
    );
    assert!(
        cached_lines(&filler.cache).await.is_empty(),
        "nothing derived while deferred"
    );

    archived
        .fleet
        .put(&[(1, Armed::Disarmed), (2, Armed::Disarmed)]);
    assert_eq!(
        filler.fill().await.unwrap(),
        Fill::Done {
            derived: 2,
            failed: 0
        },
        "the fill goes on once every vehicle is down"
    );
}

#[tokio::test]
async fn a_vehicle_of_unknown_armed_state_defers_the_fill_too() {
    let archived = archived().await;
    archived.fleet.put(&[(4, Armed::Disarmed)]);
    let unknown = {
        let fleet = archived.fleet.0.borrow();
        let vehicle = fleet.values().next().unwrap();
        VehicleSnapshot {
            armed: Fresh::unknown(),
            ..(**vehicle).clone()
        }
    };
    archived.fleet.0.send_replace(Arc::new(BTreeMap::from([(
        Sysid::new(4).unwrap(),
        Arc::new(unknown),
    )])));
    let filler = archived.filler(1).await;
    assert_eq!(
        filler.fill().await.unwrap(),
        Fill::Deferred(vec![Blocker {
            sysid: Sysid::new(4).unwrap(),
            reason: BlockReason::ArmedUnknown,
        }])
    );
}

#[tokio::test]
async fn the_running_filler_fills_when_woken() {
    let archived = archived().await;
    let filler = archived.filler(1).await;
    let cache = filler.cache.clone();
    let task = filler.spawn();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while cached_lines(&cache).await.len() < 3 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the first pass runs at start");

    let channels = archived
        .archive
        .generation_dir(&key(C), NonZeroU64::new(1).unwrap())
        .join("channels");
    std::fs::create_dir_all(&channels).unwrap();
    std::fs::write(channels.join("position.jsonl"), "{\"lat\":5}\n").unwrap();
    index(
        &archived.store,
        vec![held(
            C,
            1,
            Holding::All,
            vec![file("channels/position.jsonl", 'e')],
        )],
    )
    .await;
    task.wake();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while cached_lines(&cache).await.len() < 4 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a wake runs a pass before the rescan");
    task.stop().await;
}

#[tokio::test]
async fn a_registered_vehicle_not_yet_heard_defers_the_fill() {
    let archived = archived().await;
    let mut filler = archived.filler(1).await;
    filler.registered = Arc::new(|| vec![Sysid::new(7).unwrap()]);
    assert_eq!(
        filler.fill().await.unwrap(),
        Fill::Deferred(vec![Blocker {
            sysid: Sysid::new(7).unwrap(),
            reason: BlockReason::ArmedUnknown,
        }]),
        "an empty fleet is not a landed one while a registered vehicle is unheard"
    );

    archived.fleet.put(&[(7, Armed::Disarmed)]);
    assert_eq!(
        filler.fill().await.unwrap(),
        Fill::Done {
            derived: 2,
            failed: 0
        }
    );
}

#[tokio::test]
async fn a_corrupt_cache_is_made_again() {
    let archived = archived().await;
    std::fs::write(archived.cache_path(), b"not a sqlite database, only noise").unwrap();
    let filler = archived.filler(1).await;
    assert_eq!(
        filler.fill().await.unwrap(),
        Fill::Done {
            derived: 2,
            failed: 0
        },
        "the cache opened empty and filled from the archive"
    );
    assert_eq!(cached_lines(&filler.cache).await.len(), 3);
}

#[tokio::test]
async fn put_refuses_a_file_list_the_archive_cannot_hold() {
    let dir = TempDir::new().unwrap();
    let store = store(dir.path()).await;
    for files in [
        vec![file("../escape.jsonl", 'a')],
        vec![file("/rooted.jsonl", 'a')],
        vec![file("a/./b.jsonl", 'a')],
        vec![file("c:/drive.jsonl", 'a')],
        vec![file("dir\\name.jsonl", 'a')],
        vec![file("nul.jsonl", 'a')],
        vec![file("PROGRA~1/x", 'a')],
        vec![file("trailing. ", 'a')],
        vec![file("Photo.jpg", 'a'), file("photo.JPG", 'b')],
        vec![file("οδός.txt", 'a'), file("οδόσ.txt", 'b')],
        vec![file("track", 'a'), file("track/position.jsonl", 'b')],
        vec![SortieFile {
            sha256: "AB".repeat(32),
            ..file("upper.jsonl", 'a')
        }],
    ] {
        let sortie = held(A, 1, Holding::All, files.clone());
        let refused = store
            .write(Durability::Normal, move |tx| index::put(tx, &sortie, 0))
            .await;
        assert!(
            matches!(refused, Err(index::PutError::InvalidFile(_))),
            "{files:?} refused, got {refused:?}"
        );
    }
    assert!(
        store.read(index::rows).await.unwrap().is_empty(),
        "nothing was written"
    );
    index(
        &store,
        vec![held(
            A,
            1,
            Holding::All,
            vec![
                file("channels/position.jsonl", 'a'),
                file("photo 1.jpg", 'b'),
            ],
        )],
    )
    .await;
}

const F: &str = "3-20261205T091500Z";

/// The retrieval routes reach only the listing before they refuse an unlisted sortie.
impl CompanionFilesPort for Companion {
    fn fetch(&self, _: Sysid, _: ChunkRequest) -> BoxFuture<'_, Result<Vec<u8>, ChunkError>> {
        Box::pin(async { Err(ChunkError::Unreachable) })
    }
}

impl CompanionReleasePort for Companion {
    fn paired_sysid(&self, _: &DeviceId) -> Option<Sysid> {
        Sysid::new(3)
    }

    fn release(
        &self,
        _: Sysid,
        _: &DeviceId,
        _: &SortieId,
        _: NonZeroU64,
    ) -> BoxFuture<'_, Result<ReleaseAnswer, ReleaseCallError>> {
        Box::pin(async { Err(ReleaseCallError::Lost) })
    }
}

/// One `sortie_releases` row of the device for vehicle 3.
struct ReleaseRow {
    sortie: &'static str,
    generation: u64,
    state: &'static str,
    attempt: u32,
}

/// Inserts the rows in order, so a later row has a larger id.
async fn release_rows(store: &Store, rows: Vec<ReleaseRow>) {
    store
        .write(Durability::Normal, move |tx| {
            for row in &rows {
                let (reason, vehicle_reason) = match row.state {
                    "unknown" => (Some("answer_lost"), None),
                    "refused" => (Some("vehicle_armed"), None),
                    "released" => (None, Some("released_by_gcs")),
                    _ => (None, None),
                };
                tx.execute(
                    "INSERT INTO sortie_releases (device_id, sortie_id, generation, sysid, state,
                         reason, vehicle_reason, file_count, total_bytes, attempt, requested_by,
                         requested_at_ms, answered_at_ms)
                     VALUES (?1, ?2, ?3, 3, ?4, ?5, ?6, 1, 10, ?7, 'admin', 1765000700000,
                         NULL)",
                    params![
                        DEVICE,
                        row.sortie,
                        i64::try_from(row.generation).unwrap(),
                        row.state,
                        reason,
                        vehicle_reason,
                        row.attempt,
                    ],
                )?;
            }
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
}

fn row_of<'a>(body: &'a Value, sortie: &str) -> &'a Value {
    body["sorties"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["sortie_id"] == sortie)
        .unwrap_or_else(|| panic!("{sortie} listed in {body}"))
}

#[tokio::test]
async fn the_vehicle_listing_carries_landing_retrieval() {
    let gcs = gcs(Ok(OfferedSorties {
        sorties: vec![offer(A, 1, vec![file("a.jsonl", 'a')])],
        rejected: Vec::new(),
    }))
    .await;
    let three = Sysid::new(3).unwrap();
    let (status, body) = gcs.get(3).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["landing_retrieval"],
        Value::Null,
        "nothing is missing before any landing"
    );

    gcs.landing.send_replace(BTreeMap::from([
        (three, LandingRetrieval::LateSortieNotOffered),
        (Sysid::new(4).unwrap(), LandingRetrieval::Closing),
    ]));
    let (_, body) = gcs.get(3).await;
    assert_eq!(body["landing_retrieval"], "late_sortie_not_offered");

    gcs.landing.send_replace(BTreeMap::from([(
        three,
        LandingRetrieval::StorageInsufficient,
    )]));
    let (_, body) = gcs.get(3).await;
    assert_eq!(
        body["landing_retrieval"], "storage_insufficient",
        "each request reads the watcher's current value"
    );

    gcs.landing.send_replace(BTreeMap::from([(
        Sysid::new(4).unwrap(),
        LandingRetrieval::Undetermined,
    )]));
    let (_, body) = gcs.get(3).await;
    assert_eq!(
        body["landing_retrieval"],
        Value::Null,
        "another vehicle's value is not this one's"
    );
}

#[tokio::test]
async fn a_released_sortie_lists_as_released() {
    let gcs = gcs(Ok(OfferedSorties {
        sorties: vec![offer(B, 1, vec![file("b.jsonl", 'b')])],
        rejected: Vec::new(),
    }))
    .await;
    index(
        &gcs.store,
        vec![held(A, 1, Holding::All, vec![file("a.jsonl", 'a')])],
    )
    .await;
    release_rows(
        &gcs.store,
        vec![ReleaseRow {
            sortie: A,
            generation: 1,
            state: "released",
            attempt: 1,
        }],
    )
    .await;

    let (status, body) = gcs.get(3).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let released = row_of(&body, A);
    assert_eq!(released["download_state"], "released");
    assert_eq!(released["release_state"], "released");
    assert_eq!(released["on_vehicle"], false);
    assert_eq!(released["held_generation"], 1);
    assert_eq!(released["files"][0]["path"], "a.jsonl", "as held");
    assert_eq!(row_of(&body, B)["release_state"], Value::Null);

    let fleet = Arc::new(Fleet(watch::channel(FleetSnapshot::default()).0));
    fleet.put(&[(3, Armed::Disarmed)]);
    let retrievals = Retrievals::open(RetrievalParts {
        store: gcs.store.clone(),
        archive: Archive::new(gcs.dir.path().join("sorties")),
        guard: ArmedGuard::new(fleet.clone(), Arc::new(SystemClock)),
        vehicles: fleet,
        listings: Arc::new(gcs.companion.clone()),
        files: Arc::new(gcs.companion.clone()),
        releases: Arc::new(gcs.companion.clone()),
        on_indexed: Arc::new(|| {}),
        on_deleted: Arc::new(|| {}),
        chunk_bytes: 4,
    })
    .await
    .unwrap();
    let (router, _) = Api::new(ApiContext::new(gcs.store.clone(), Arc::new(Operator)))
        .nest(PREFIX, ops_records::retrieval_routes(retrievals))
        .into_parts();
    let start = Request::post(format!("{PREFIX}/vehicles/3/retrievals"))
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(json!({"sortie_id": A}).to_string()))
        .unwrap();
    let (status, refused) = send(&router, start).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
    assert_eq!(refused["code"], "sortie_not_on_vehicle");
}

#[tokio::test]
async fn release_state_prefers_released_then_unknown() {
    let gcs = gcs(Ok(OfferedSorties {
        sorties: vec![
            offer(B, 2, vec![file("b.jsonl", 'b')]),
            offer(C, 2, vec![file("c.jsonl", 'c')]),
        ],
        rejected: Vec::new(),
    }))
    .await;
    index(
        &gcs.store,
        [(A, 'a'), (B, 'b'), (C, 'c'), (D, 'd'), (E, 'e'), (F, 'f')]
            .into_iter()
            .map(|(sortie, sha)| held(sortie, 2, Holding::All, vec![file("x.jsonl", sha)]))
            .collect(),
    )
    .await;
    let row = |sortie, generation, state, attempt| ReleaseRow {
        sortie,
        generation,
        state,
        attempt,
    };
    release_rows(
        &gcs.store,
        vec![
            row(A, 2, "unknown", 1),
            row(A, 2, "released", 2),
            row(A, 2, "refused", 3),
            row(B, 2, "refused", 1),
            row(B, 2, "unknown", 2),
            row(B, 2, "refused", 3),
            row(C, 2, "refused", 1),
            row(C, 2, "pending", 2),
            row(D, 2, "refused", 1),
            row(E, 1, "unknown", 1),
            row(E, 1, "released", 2),
        ],
    )
    .await;

    let (status, body) = gcs.get(3).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let release_state = |sortie| row_of(&body, sortie)["release_state"].clone();
    assert_eq!(
        release_state(A),
        "released",
        "a released row of the held generation wins over a later refusal"
    );
    assert_eq!(
        release_state(B),
        "unknown",
        "an unknown row wins over a later refusal"
    );
    assert_eq!(
        release_state(C),
        "pending",
        "otherwise the latest row's state"
    );
    assert_eq!(release_state(D), "refused");
    assert_eq!(
        release_state(E),
        Value::Null,
        "rows of another generation do not count"
    );
    assert_eq!(release_state(F), Value::Null, "no row");
    assert_eq!(row_of(&body, A)["download_state"], "released");
    assert_eq!(row_of(&body, B)["download_state"], "downloaded");
    assert_eq!(row_of(&body, E)["download_state"], "downloaded");
}
