//! Sortie retrieval from a vehicle's companion: `POST /vehicles/{sysid}/retrievals`,
//! `GET /retrievals`, `POST /retrievals/{id}/cancel` and `GET /archive/usage` (spec REC-17, REC-18,
//! appendix B `FlightLogRetrieval`).

use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroU64;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use ops_api::{
    Armed, ArmedBasis, ArmedGuard, Availabilities, Availability, FleetSnapshot, Fresh,
    IdentityState, LinkId, LinkState, Priority, RouteSummary, Stamp, Sysid, SystemClock,
    VehicleOrigin, VehicleSnapshot, VehicleStates,
};
use ops_records::index::{self, Archive, DeviceId, EndReason, Holding, SortieFile, SortieId};
use ops_records::listing::{
    CompanionListing, CompanionSortiesPort, ListingError, OfferState, OfferedSortie, OfferedSorties,
};
use ops_records::retrieval::{
    ChunkError, ChunkRequest, CompanionFilesPort, RetrievalParts, Retrievals,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::Store;
use tempfile::TempDir;
use tokio::sync::{Semaphore, watch};
use tower::ServiceExt;

const PREFIX: &str = "/api/ops/v1";
const DEVICE: &str = "dx-0123456789ABCDEF";
const SORTIE: &str = "3-20261208T101500Z";
const CHUNK: u64 = 4;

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

fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// What the vehicle holds: the listed files and the bytes it serves for each path.
#[derive(Clone, Default)]
struct Vehicle {
    generation: u64,
    listed: Vec<SortieFile>,
    served: HashMap<String, Vec<u8>>,
}

impl Vehicle {
    fn with(files: &[(&str, &[u8])]) -> Self {
        let mut vehicle = Vehicle {
            generation: 1,
            ..Vehicle::default()
        };
        for (path, bytes) in files {
            vehicle.listed.push(SortieFile {
                path: (*path).to_owned(),
                role: "channel".to_owned(),
                sha256: sha_hex(bytes),
                bytes: bytes.len() as u64,
            });
            vehicle.served.insert((*path).to_owned(), bytes.to_vec());
        }
        vehicle
    }
}

/// The companion as both ports see it. Each fetch first takes a permit when `paced` is set, and
/// fails once as unreachable at `fail_at` bytes into a file.
#[derive(Clone)]
struct Companion {
    vehicle: Arc<Mutex<Vehicle>>,
    listed: Arc<AtomicUsize>,
    fetched: Arc<Mutex<Vec<(String, u64)>>>,
    fail_at: Arc<Mutex<Option<u64>>>,
    paced: Arc<Mutex<Option<Arc<Semaphore>>>>,
}

impl Companion {
    fn new(vehicle: Vehicle) -> Self {
        Companion {
            vehicle: Arc::new(Mutex::new(vehicle)),
            listed: Arc::default(),
            fetched: Arc::default(),
            fail_at: Arc::default(),
            paced: Arc::default(),
        }
    }

    fn pace(&self) -> Arc<Semaphore> {
        let gate = Arc::new(Semaphore::new(0));
        *self.paced.lock().unwrap() = Some(Arc::clone(&gate));
        gate
    }

    fn offsets(&self, path: &str) -> Vec<u64> {
        self.fetched
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p == path)
            .map(|(_, offset)| *offset)
            .collect()
    }
}

impl CompanionSortiesPort for Companion {
    fn list(&self, sysid: Sysid) -> BoxFuture<'_, CompanionListing> {
        self.listed.fetch_add(1, Ordering::SeqCst);
        let vehicle = self.vehicle.lock().unwrap().clone();
        Box::pin(async move {
            if sysid.get() == 9 {
                return CompanionListing::NotPaired;
            }
            let listing: Result<OfferedSorties, ListingError> = Ok(OfferedSorties {
                sorties: vec![OfferedSortie {
                    sortie: SortieId::parse(SORTIE).unwrap(),
                    generation: NonZeroU64::new(vehicle.generation).unwrap(),
                    state: OfferState::Complete,
                    end: EndReason::Disarm,
                    armed_at_ms: Some(1_765_000_000_000),
                    disarmed_at_ms: Some(1_765_000_600_000),
                    files: vehicle.listed,
                }],
                rejected: Vec::new(),
            });
            CompanionListing::Paired {
                device: DeviceId::parse(DEVICE).unwrap(),
                listing,
            }
        })
    }
}

impl CompanionFilesPort for Companion {
    fn fetch(&self, _: Sysid, chunk: ChunkRequest) -> BoxFuture<'_, Result<Vec<u8>, ChunkError>> {
        Box::pin(async move {
            let gate = self.paced.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.acquire().await.unwrap().forget();
            }
            self.fetched
                .lock()
                .unwrap()
                .push((chunk.path.clone(), chunk.offset));
            {
                let mut fail_at = self.fail_at.lock().unwrap();
                if fail_at.is_some_and(|at| chunk.offset >= at) {
                    *fail_at = None;
                    return Err(ChunkError::Unreachable);
                }
            }
            let vehicle = self.vehicle.lock().unwrap().clone();
            let listed = vehicle.listed.iter().find(|file| file.path == chunk.path);
            if listed.is_none_or(|file| file.sha256 != chunk.sha256) {
                return Err(ChunkError::SortieChanged);
            }
            let bytes = &vehicle.served[&chunk.path];
            let start = usize::try_from(chunk.offset).unwrap().min(bytes.len());
            let end = (start + usize::try_from(chunk.len).unwrap()).min(bytes.len());
            Ok(bytes[start..end].to_vec())
        })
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
    /// Vehicle 3 on a live link, last seen `armed` just now.
    fn put(&self, armed: Armed) {
        let now = Stamp::now();
        let sysid = Sysid::new(3).unwrap();
        let link = LinkState::Alive {
            route: RouteSummary {
                link: LinkId::new(1),
                autopilot_component: 1,
                priority: Priority(10),
                signed: false,
            },
            last_heartbeat: now,
        };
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
        self.0
            .send_replace(Arc::new(BTreeMap::from([(sysid, Arc::new(snapshot))])));
    }

    fn forget(&self) {
        self.0.send_replace(Arc::new(BTreeMap::new()));
    }
}

struct Gcs {
    router: Router,
    store: Store,
    archive: Archive,
    fleet: Arc<Fleet>,
    companion: Companion,
    retrievals: Retrievals,
    indexed: Arc<AtomicUsize>,
    dir: TempDir,
}

async fn open_store(dir: &Path) -> Store {
    let store = Store::open(&dir.join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, ops_records::MIGRATIONS])
        .await
        .unwrap();
    store
}

async fn gcs(vehicle: Vehicle) -> Gcs {
    let dir = TempDir::new().unwrap();
    let store = open_store(dir.path()).await;
    gcs_on(dir, store, vehicle).await
}

async fn gcs_on(dir: TempDir, store: Store, vehicle: Vehicle) -> Gcs {
    let archive = Archive::new(dir.path().join("sorties"));
    let fleet = Arc::new(Fleet(watch::channel(Arc::new(BTreeMap::new())).0));
    fleet.put(Armed::Disarmed);
    let companion = Companion::new(vehicle);
    let indexed = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&indexed);
    let retrievals = Retrievals::open(RetrievalParts {
        store: store.clone(),
        archive: archive.clone(),
        guard: ArmedGuard::new(fleet.clone(), Arc::new(SystemClock)),
        vehicles: fleet.clone(),
        listings: Arc::new(companion.clone()),
        files: Arc::new(companion.clone()),
        on_indexed: Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
        }),
        chunk_bytes: CHUNK,
    })
    .await
    .unwrap();
    let api = Api::new(ApiContext::new(store.clone(), Arc::new(Operator)))
        .nest(PREFIX, ops_records::retrieval_routes(retrievals.clone()));
    let (router, _) = api.into_parts();
    Gcs {
        router,
        store,
        archive,
        fleet,
        companion,
        retrievals,
        indexed,
        dir,
    }
}

impl Gcs {
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(format!("{PREFIX}{path}"))
            .header("host", "localhost");
        let body = match body {
            Some(body) => {
                request = request.header("content-type", "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let response = self
            .router
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (status, value)
    }

    /// A start, asked again while the sortie's last task is still finishing, as a client that just
    /// read its final state over `GET /retrievals` may find it.
    async fn start(&self, files: Option<&[&str]>) -> (StatusCode, Value) {
        for _ in 0..200 {
            let (status, body) = self.start_once(files).await;
            if body["code"] != "retrieval_in_progress" {
                return (status, body);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the sortie's last task never finished");
    }

    async fn start_once(&self, files: Option<&[&str]>) -> (StatusCode, Value) {
        let body = match files {
            Some(files) => json!({"sortie_id": SORTIE, "files": files}),
            None => json!({"sortie_id": SORTIE}),
        };
        self.call("POST", "/vehicles/3/retrievals", Some(body))
            .await
    }

    async fn job(&self, id: &Value) -> Value {
        let (status, page) = self.call("GET", "/retrievals", None).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        page["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|job| job["id"] == *id)
            .cloned()
            .unwrap_or_else(|| panic!("job {id} listed in {page}"))
    }

    async fn until(&self, id: &Value, what: &str, done: impl Fn(&Value) -> bool) -> Value {
        let mut last = Value::Null;
        for _ in 0..500 {
            last = self.job(id).await;
            if done(&last) {
                return last;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{what}: last {last}");
    }

    async fn until_state(&self, id: &Value, state: &str) -> Value {
        self.until(id, &format!("job reaches {state}"), |job| {
            job["state"] == state
        })
        .await
    }

    async fn held(&self) -> Option<index::IndexedSortie> {
        let key = index::SortieKey {
            device: DeviceId::parse(DEVICE).unwrap(),
            sortie: SortieId::parse(SORTIE).unwrap(),
        };
        self.store
            .read(move |conn| index::get(conn, &key))
            .await
            .unwrap()
    }

    fn archived(&self, path: &str) -> Option<Vec<u8>> {
        let key = index::SortieKey {
            device: DeviceId::parse(DEVICE).unwrap(),
            sortie: SortieId::parse(SORTIE).unwrap(),
        };
        std::fs::read(self.archive.sortie_dir(&key).join(path)).ok()
    }

    async fn audit_params(&self) -> Vec<(String, Value)> {
        self.store
            .read(|conn| {
                let mut rows = conn
                    .prepare("SELECT kind, params_json FROM audit_events ORDER BY id")
                    .unwrap();
                let read = rows
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .unwrap()
                    .map(|row| {
                        let (kind, params) = row.unwrap();
                        (kind, serde_json::from_str(&params).unwrap())
                    })
                    .collect();
                Ok::<_, simi_store::StoreError>(read)
            })
            .await
            .unwrap()
    }
}

const LOG: &[u8] = b"flight log bytes, many chunks long";
const TRACK: &[u8] = b"{\"lat\":1}\n";
const PHOTO: &[u8] = b"jpeg";

#[tokio::test]
async fn a_sortie_is_fetched_in_chunks_verified_and_indexed() {
    let gcs = gcs(Vehicle::with(&[
        ("logs/fc.bin", LOG),
        ("channels/position.jsonl", TRACK),
    ]))
    .await;

    let (status, job) = gcs.start(None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    assert_eq!(job["sysid"], 3);
    assert_eq!(job["device_id"], DEVICE);
    assert_eq!(job["sortie_id"], SORTIE);
    assert_eq!(job["generation"], 1);
    assert_eq!(job["total_bytes"], LOG.len() + TRACK.len());

    let done = gcs.until_state(&job["id"], "verified").await;
    assert_eq!(done["received_bytes"], LOG.len() + TRACK.len());
    assert_eq!(gcs.archived("logs/fc.bin").as_deref(), Some(LOG));
    assert_eq!(
        gcs.archived("channels/position.jsonl").as_deref(),
        Some(TRACK)
    );
    assert_eq!(
        gcs.companion.offsets("logs/fc.bin"),
        (0..LOG.len() as u64)
            .step_by(CHUNK as usize)
            .collect::<Vec<_>>(),
        "the log comes in chunks"
    );

    let held = gcs.held().await.expect("indexed once verified");
    assert_eq!(held.row.generation.get(), 1);
    assert_eq!(held.row.holding, Holding::All);
    assert_eq!(held.row.sysid, Sysid::new(3));
    assert_eq!(
        held.files
            .iter()
            .map(|file| (file.path.as_str(), file.sha256.clone()))
            .collect::<Vec<_>>(),
        [
            ("channels/position.jsonl", sha_hex(TRACK)),
            ("logs/fc.bin", sha_hex(LOG)),
        ]
    );
    assert_eq!(
        gcs.indexed.load(Ordering::SeqCst),
        1,
        "the cache filler is woken"
    );
    assert!(
        !gcs.archive
            .root()
            .join(".partial")
            .join(DEVICE)
            .join(SORTIE)
            .exists(),
        "nothing is left in the partial area"
    );

    let audit = gcs.audit_params().await;
    assert_eq!(audit.len(), 1, "{audit:?}");
    assert_eq!(audit[0].0, "records.retrieval_start");
    assert_eq!(audit[0].1["sysid"], 3, "the audit row names the vehicle");
    assert_eq!(audit[0].1["sortie_id"], SORTIE);

    let (status, usage) = gcs.call("GET", "/archive/usage", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(usage["held_bytes"], LOG.len() + TRACK.len());
    assert!(usage["free_bytes"].as_u64().unwrap() > 0, "{usage}");
    assert!(usage["total_bytes"].as_u64().unwrap() >= usage["free_bytes"].as_u64().unwrap());
}

#[tokio::test]
async fn a_file_whose_sha256_does_not_match_is_never_shown_as_downloaded() {
    let mut vehicle = Vehicle::with(&[("logs/fc.bin", LOG), ("photo.jpg", PHOTO)]);
    vehicle.served.insert(
        "logs/fc.bin".to_owned(),
        b"flight log bytes, many chunks lonG".to_vec(),
    );
    let gcs = gcs(vehicle).await;

    let (status, job) = gcs.start(None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let failed = gcs.until_state(&job["id"], "failed").await;
    assert_eq!(failed["reason"], "hash_mismatch");
    assert!(gcs.held().await.is_none(), "nothing indexed");
    assert_eq!(
        gcs.archived("logs/fc.bin"),
        None,
        "the bad bytes never reach the archive"
    );
    assert_eq!(
        gcs.archived("photo.jpg"),
        None,
        "a verified file waits until the whole sortie verifies"
    );
    assert_eq!(gcs.indexed.load(Ordering::SeqCst), 0);

    gcs.companion
        .vehicle
        .lock()
        .unwrap()
        .served
        .insert("logs/fc.bin".to_owned(), LOG.to_vec());
    let (status, again) = gcs.start(None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{again}");
    assert_eq!(
        again["id"], job["id"],
        "a failed job is resumed, not doubled"
    );
    gcs.until_state(&job["id"], "verified").await;
    assert_eq!(gcs.archived("logs/fc.bin").as_deref(), Some(LOG));
}

#[tokio::test]
async fn an_interrupted_download_resumes_where_its_partial_file_ends() {
    let gcs = gcs(Vehicle::with(&[("logs/fc.bin", LOG)])).await;
    *gcs.companion.fail_at.lock().unwrap() = Some(3 * CHUNK);

    let (_, job) = gcs.start(None).await;
    let stopped = gcs.until_state(&job["id"], "interrupted").await;
    assert_eq!(stopped["reason"], "companion_unreachable");
    assert_eq!(stopped["received_bytes"], 3 * CHUNK);
    assert!(gcs.held().await.is_none());

    let (status, _) = gcs.start(None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    gcs.until_state(&job["id"], "verified").await;
    let offsets = gcs.companion.offsets("logs/fc.bin");
    assert_eq!(
        offsets[..5],
        [0, CHUNK, 2 * CHUNK, 3 * CHUNK, 3 * CHUNK],
        "the resumed fetch starts at the first byte it lacks"
    );
    assert_eq!(gcs.archived("logs/fc.bin").as_deref(), Some(LOG));
}

#[tokio::test]
async fn b_site_flight_log_retrieval() {
    let gcs = gcs(Vehicle::with(&[("logs/fc.bin", LOG)])).await;

    gcs.fleet.put(Armed::Armed);
    let (status, refused) = gcs.start(None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "vehicle_armed");
    assert_eq!(refused["params"]["reason"], "armed");
    assert_eq!(
        gcs.companion.listed.load(Ordering::SeqCst),
        0,
        "an armed vehicle is refused before its companion is asked"
    );

    gcs.fleet.forget();
    let (status, refused) = gcs.start(None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        refused["params"]["reason"], "armed_unknown",
        "a vehicle the core does not know is unknown, never a pass"
    );
    let (_, page) = gcs.call("GET", "/retrievals", None).await;
    assert_eq!(page["jobs"], json!([]), "a refused start leaves no job");

    gcs.fleet.put(Armed::Disarmed);
    let gate = gcs.companion.pace();
    let (status, job) = gcs.start(None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    gate.add_permits(1);
    gcs.until(&job["id"], "the first chunk lands", |job| {
        job["received_bytes"] == CHUNK
    })
    .await;
    let (status, busy) = gcs.start_once(None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(busy["code"], "retrieval_in_progress");

    gcs.fleet.put(Armed::Armed);
    gate.add_permits(100);
    let paused = gcs.until_state(&job["id"], "paused_armed").await;
    assert_eq!(paused["reason"], "armed");
    assert!(paused["received_bytes"].as_u64().unwrap() < LOG.len() as u64);
    assert!(
        gcs.held().await.is_none(),
        "a paused download is not shown as held"
    );

    let (status, refused) = gcs.start(None).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "resuming while armed is refused"
    );
    assert_eq!(refused["code"], "vehicle_armed");
    assert_eq!(gcs.job(&job["id"]).await["state"], "paused_armed");

    gcs.fleet.put(Armed::Disarmed);
    let (status, resumed) = gcs.start(None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{resumed}");
    assert_eq!(resumed["id"], job["id"]);
    gcs.until_state(&job["id"], "verified").await;
    assert_eq!(gcs.archived("logs/fc.bin").as_deref(), Some(LOG));
}

#[tokio::test]
async fn job_and_index_atomic() {
    let gcs = gcs(Vehicle::with(&[("logs/fc.bin", LOG)])).await;
    let trigger = |sql: &'static str| {
        gcs.store.write(simi_store::Durability::Normal, move |tx| {
            tx.execute_batch(sql)?;
            Ok::<_, simi_store::StoreError>(())
        })
    };

    trigger(
        "CREATE TRIGGER no_index BEFORE INSERT ON sorties
         BEGIN SELECT RAISE(ABORT, 'index refused'); END;",
    )
    .await
    .unwrap();
    let (_, job) = gcs.start(None).await;
    let failed = gcs.until_state(&job["id"], "failed").await;
    assert_eq!(failed["reason"], "archive_write_failed");
    assert!(gcs.held().await.is_none());

    trigger(
        "DROP TRIGGER no_index;
         CREATE TRIGGER no_verify BEFORE UPDATE OF state ON retrieval_jobs
         WHEN NEW.state = 'verified'
         BEGIN SELECT RAISE(ABORT, 'verify refused'); END;",
    )
    .await
    .unwrap();
    gcs.start(None).await;
    let failed = gcs
        .until(&job["id"], "the second commit fails", |job| {
            job["state"] == "failed" && job["received_bytes"] == LOG.len()
        })
        .await;
    assert_eq!(failed["reason"], "archive_write_failed");
    assert!(
        gcs.held().await.is_none(),
        "the index row rolls back with the job's verified transition"
    );

    trigger("DROP TRIGGER no_verify;").await.unwrap();
    gcs.start(None).await;
    gcs.until_state(&job["id"], "verified").await;
    assert!(gcs.held().await.is_some());
}

#[tokio::test]
async fn cancel_stops_at_a_chunk_boundary_and_a_new_start_resumes() {
    let gcs = gcs(Vehicle::with(&[("logs/fc.bin", LOG)])).await;
    let gate = gcs.companion.pace();
    let (_, job) = gcs.start(None).await;
    gate.add_permits(1);
    gcs.until(&job["id"], "the first chunk lands", |job| {
        job["received_bytes"] == CHUNK
    })
    .await;

    let (status, cancelled) = gcs
        .call("POST", &format!("/retrievals/{}/cancel", job["id"]), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["state"], "cancelled");
    gate.add_permits(100);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(gcs.job(&job["id"]).await["state"], "cancelled");
    assert!(gcs.held().await.is_none());

    let (status, again) = gcs
        .call("POST", &format!("/retrievals/{}/cancel", job["id"]), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(again["code"], "retrieval_finished");

    let audit = gcs.audit_params().await;
    assert_eq!(audit[1].0, "records.retrieval_cancel");
    assert_eq!(audit[1].1["sysid"], 3);

    let (status, next) = gcs.start(None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{next}");
    assert_ne!(
        next["id"], job["id"],
        "a cancelled job is finished; a new one starts"
    );
    gcs.until_state(&next["id"], "verified").await;
    let offsets = gcs.companion.offsets("logs/fc.bin");
    assert!(
        offsets.iter().filter(|offset| **offset == 0).count() == 1,
        "the new job kept the cancelled job's bytes: {offsets:?}"
    );
}

#[tokio::test]
async fn chosen_files_hold_some_and_a_later_start_widens_to_all() {
    let gcs = gcs(Vehicle::with(&[
        ("channels/position.jsonl", TRACK),
        ("photo.jpg", PHOTO),
    ]))
    .await;

    let (status, refused) = gcs.start(Some(&["missing.jpg"])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(refused["code"], "unknown_sortie_file");

    let (_, first) = gcs.start(Some(&["channels/position.jsonl"])).await;
    gcs.until_state(&first["id"], "verified").await;
    let held = gcs.held().await.unwrap();
    assert_eq!(held.row.holding, Holding::Some);
    assert_eq!(held.files.len(), 1);

    let (_, second) = gcs.start(Some(&["photo.jpg"])).await;
    assert_eq!(
        second["files"],
        json!(["channels/position.jsonl", "photo.jpg"]),
        "files already held at this generation stay held"
    );
    gcs.until_state(&second["id"], "verified").await;
    let held = gcs.held().await.unwrap();
    assert_eq!(held.row.holding, Holding::All);
    assert_eq!(gcs.archived("photo.jpg").as_deref(), Some(PHOTO));
}

#[tokio::test]
async fn a_newer_generation_supersedes_an_open_job() {
    let gcs = gcs(Vehicle::with(&[("logs/fc.bin", LOG)])).await;
    *gcs.companion.fail_at.lock().unwrap() = Some(CHUNK);
    let (_, old) = gcs.start(None).await;
    gcs.until_state(&old["id"], "interrupted").await;

    let mut newer = Vehicle::with(&[("logs/fc.bin", b"the log grew longer after landing")]);
    newer.generation = 2;
    *gcs.companion.vehicle.lock().unwrap() = newer;
    let (status, job) = gcs.start(None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_ne!(job["id"], old["id"]);
    assert_eq!(job["generation"], 2);
    assert_eq!(gcs.job(&old["id"]).await["state"], "superseded");
    gcs.until_state(&job["id"], "verified").await;
    assert_eq!(gcs.held().await.unwrap().row.generation.get(), 2);
}

#[tokio::test]
async fn a_restart_marks_running_jobs_interrupted() {
    let gcs = gcs(Vehicle::with(&[("logs/fc.bin", LOG)])).await;
    let gate = gcs.companion.pace();
    let (_, job) = gcs.start(None).await;
    gate.add_permits(1);
    gcs.until(&job["id"], "the first chunk lands", |job| {
        job["received_bytes"] == CHUNK
    })
    .await;
    gcs.retrievals.stop().await;
    let Gcs { store, dir, .. } = gcs;

    let restarted = gcs_on(dir, store, Vehicle::with(&[("logs/fc.bin", LOG)])).await;
    let stopped = restarted.job(&job["id"]).await;
    assert_eq!(stopped["state"], "interrupted");
    assert_eq!(stopped["reason"], "gcs_restarted");
    let (status, _) = restarted.start(None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    restarted.until_state(&job["id"], "verified").await;
    assert_eq!(
        restarted.companion.offsets("logs/fc.bin")[0],
        CHUNK,
        "the partial file survived the restart"
    );
}

#[tokio::test]
async fn the_job_list_filters_and_pages() {
    let gcs = gcs(Vehicle::with(&[("logs/fc.bin", LOG)])).await;
    let (_, job) = gcs.start(None).await;
    gcs.until_state(&job["id"], "verified").await;

    let (_, page) = gcs.call("GET", "/retrievals?sysid=4", None).await;
    assert_eq!(page["jobs"], json!([]));
    let (_, page) = gcs.call("GET", "/retrievals?state=failed", None).await;
    assert_eq!(page["jobs"], json!([]));
    let (_, page) = gcs
        .call("GET", "/retrievals?sysid=3&state=verified&limit=1", None)
        .await;
    assert_eq!(page["jobs"][0]["id"], job["id"]);
    assert_eq!(page["next_before"], job["id"]);
    let (_, page) = gcs
        .call("GET", &format!("/retrievals?before={}", job["id"]), None)
        .await;
    assert_eq!(page["jobs"], json!([]));
    assert_eq!(page["next_before"], Value::Null);
}

#[tokio::test]
async fn an_unpaired_vehicle_or_unlisted_sortie_is_not_found() {
    let gcs = gcs(Vehicle::with(&[("logs/fc.bin", LOG)])).await;
    let (status, body) = gcs
        .call(
            "POST",
            "/vehicles/3/retrievals",
            Some(json!({"sortie_id": "3-20201208T101500Z"})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "sortie_not_on_vehicle");
    let (status, body) = gcs.call("POST", "/retrievals/77/cancel", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "unknown_retrieval");
    drop(gcs.dir);
}
