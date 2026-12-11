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
use ops_records::auto::{ArmedSignal, AutoParts, AutoRetrieval};
use ops_records::check::{ArchiveCheckRequest, ArchiveChecks, CheckDepth, CheckParts, CheckState};
use ops_records::index::{
    self, Archive, ArchiveState, DeviceId, EndReason, Holding, IndexedSortie, SortieFile, SortieId,
    SortieIndexRow, SortieKey,
};
use ops_records::listing::{
    CompanionListing, CompanionSortiesPort, ListingError, OfferState, OfferedSortie, OfferedSorties,
};
use ops_records::release::{CompanionReleasePort, ReleaseAnswer, ReleaseCallError};
use ops_records::retrieval::{
    ChunkError, ChunkRequest, CompanionFilesPort, RetrievalBook, RetrievalParts, RetrievalReason,
    RetrievalState, Retrievals,
};
use ops_records::{RecordOrigin, Recorder};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::rusqlite::params;
use simi_store::{Durability, Store, StoreError};
use tempfile::TempDir;
use tokio::sync::{Semaphore, mpsc, watch};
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
/// fails once as `fail_as` (unreachable unless set) at `fail_at` bytes into a file, or panics once
/// at `panic_at`. With `paired` set, only that sysid reaches the device: the others list as not
/// paired and fetch as `DeviceChanged`, as after a re-pair.
#[derive(Clone)]
struct Companion {
    vehicle: Arc<Mutex<Vehicle>>,
    listed: Arc<AtomicUsize>,
    fetched: Arc<Mutex<Vec<(String, u64)>>>,
    fetched_by: Arc<Mutex<Vec<u8>>>,
    fail_at: Arc<Mutex<Option<u64>>>,
    fail_as: Arc<Mutex<Option<ChunkError>>>,
    panic_at: Arc<Mutex<Option<u64>>>,
    paired: Arc<Mutex<Option<u8>>>,
    paced: Arc<Mutex<Option<Arc<Semaphore>>>>,
}

impl Companion {
    fn new(vehicle: Vehicle) -> Self {
        Companion {
            vehicle: Arc::new(Mutex::new(vehicle)),
            listed: Arc::default(),
            fetched: Arc::default(),
            fetched_by: Arc::default(),
            fail_at: Arc::default(),
            fail_as: Arc::default(),
            panic_at: Arc::default(),
            paired: Arc::default(),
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
        let paired = *self.paired.lock().unwrap();
        Box::pin(async move {
            if sysid.get() == 9 || paired.is_some_and(|paired| paired != sysid.get()) {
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
    fn fetch(
        &self,
        sysid: Sysid,
        chunk: ChunkRequest,
    ) -> BoxFuture<'_, Result<Vec<u8>, ChunkError>> {
        Box::pin(async move {
            let gate = self.paced.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.acquire().await.unwrap().forget();
            }
            self.fetched
                .lock()
                .unwrap()
                .push((chunk.path.clone(), chunk.offset));
            self.fetched_by.lock().unwrap().push(sysid.get());
            let panics = self
                .panic_at
                .lock()
                .unwrap()
                .take_if(|at| chunk.offset >= *at)
                .is_some();
            if panics {
                panic!("the companion port panics at offset {}", chunk.offset);
            }
            if self
                .paired
                .lock()
                .unwrap()
                .is_some_and(|paired| paired != sysid.get())
            {
                return Err(ChunkError::DeviceChanged);
            }
            {
                let mut fail_at = self.fail_at.lock().unwrap();
                if fail_at.is_some_and(|at| chunk.offset >= at) {
                    *fail_at = None;
                    return Err(self
                        .fail_as
                        .lock()
                        .unwrap()
                        .unwrap_or(ChunkError::Unreachable));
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

struct Fleet(watch::Sender<FleetSnapshot>);

/// The fleet as a job's start reads the vehicle's origin, which a test can hold mid-start.
struct Vehicles {
    fleet: Arc<Fleet>,
    hold: Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
}

impl VehicleStates for Vehicles {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        let held = self.hold.lock().unwrap().take();
        if let Some((reached, release)) = held {
            reached.send(()).unwrap();
            release.recv().unwrap();
        }
        self.fleet.snapshot(sysid)
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.fleet.subscribe()
    }
}

impl Vehicles {
    /// Holds the next start after it took the sortie's slot, until the returned sender releases it.
    fn hold(&self) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (reached, held) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        *self.hold.lock().unwrap() = Some((reached, released));
        (held, release)
    }
}

impl VehicleStates for Fleet {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.restamp();
        self.0.borrow().get(&sysid).cloned()
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.restamp();
        self.0.subscribe()
    }
}

impl Fleet {
    /// Stamps every armed sample with the time of this read, without waking anyone, as the vehicle
    /// actor keeps publishing while telemetry arrives. Freshness is read on the wall clock, so a
    /// sample stamped once at setup goes stale after `STALE_AFTER` on a loaded machine.
    fn restamp(&self) {
        let now = Stamp::now();
        self.0.send_if_modified(|fleet| {
            let restamped = fleet
                .iter()
                .map(|(sysid, vehicle)| {
                    let mut vehicle = VehicleSnapshot::clone(vehicle);
                    if let Some(armed) = vehicle.armed.value().copied() {
                        vehicle.armed = Fresh::observed(armed, now);
                    }
                    (*sysid, Arc::new(vehicle))
                })
                .collect();
            *fleet = Arc::new(restamped);
            false
        });
    }

    /// Vehicle 3 on a live link, last seen `armed` just now.
    fn put(&self, armed: Armed) {
        self.put_each(&[(3, armed)]);
    }

    /// Each vehicle on a live link, last seen as given just now.
    fn put_each(&self, vehicles: &[(u8, Armed)]) {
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

    fn forget(&self) {
        self.0.send_replace(Arc::new(BTreeMap::new()));
    }
}

struct Gcs {
    router: Router,
    store: Store,
    archive: Archive,
    fleet: Arc<Fleet>,
    vehicles: Arc<Vehicles>,
    companion: Companion,
    retrievals: Retrievals,
    /// How many times `on_indexed` ran.
    indexed: watch::Receiver<usize>,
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
    let (counted, indexed) = watch::channel(0);
    let vehicles = Arc::new(Vehicles {
        fleet: fleet.clone(),
        hold: Mutex::new(None),
    });
    let retrievals = Retrievals::open(RetrievalParts {
        store: store.clone(),
        archive: archive.clone(),
        guard: ArmedGuard::new(fleet.clone(), Arc::new(SystemClock)),
        vehicles: vehicles.clone(),
        listings: Arc::new(companion.clone()),
        files: Arc::new(companion.clone()),
        releases: Arc::new(companion.clone()),
        on_indexed: Arc::new(move || {
            counted.send_modify(|count| *count += 1);
        }),
        on_deleted: Arc::new(|| {}),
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
        vehicles,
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

    /// How many times `on_indexed` ran, once it has. The task calls it just after the commit that
    /// `GET /retrievals` and the index already show.
    async fn until_indexed(&self) -> usize {
        let mut indexed = self.indexed.clone();
        let count =
            tokio::time::timeout(Duration::from_secs(5), indexed.wait_for(|count| *count > 0))
                .await
                .expect("on_indexed never ran")
                .expect("the retrievals hold the sender");
        *count
    }

    async fn held(&self) -> Option<index::IndexedSortie> {
        let key = key();
        self.store
            .read(move |conn| index::get(conn, &key))
            .await
            .unwrap()
    }

    /// The archive's copy of `path` at the indexed generation, or at the first when none is.
    async fn archived(&self, path: &str) -> Option<Vec<u8>> {
        let generation = self
            .held()
            .await
            .map_or(NonZeroU64::MIN, |held| held.row.generation);
        std::fs::read(self.generation_dir(generation.get()).join(path)).ok()
    }

    fn generation_dir(&self, generation: u64) -> std::path::PathBuf {
        self.archive
            .generation_dir(&key(), NonZeroU64::new(generation).unwrap())
    }

    /// Every file the index names, against the bytes its generation's directory holds.
    async fn assert_index_matches_disk(&self) {
        let held = self.held().await.expect("indexed");
        let dir = self.generation_dir(held.row.generation.get());
        for file in &held.files {
            let bytes = std::fs::read(dir.join(&file.path))
                .unwrap_or_else(|error| panic!("{} on disk: {error}", file.path));
            assert_eq!(
                sha_hex(&bytes),
                file.sha256,
                "the index names {} with bytes the archive holds",
                file.path
            );
        }
    }

    /// Waits for the task to remove a replaced generation's directory, which it does just after
    /// the commit the job's `verified` state shows.
    async fn until_removed(&self, generation: u64) {
        let dir = self.generation_dir(generation);
        for _ in 0..500 {
            if !dir.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{} was never removed", dir.display());
    }

    /// Waits for a task to remove its partial files, which it does as it stops, after the commit
    /// or the cancel the job's state already shows.
    async fn until_no_partials(&self) {
        for _ in 0..500 {
            if self.partial_entries().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("partial files left: {:?}", self.partial_entries());
    }

    fn partial_entries(&self) -> Vec<String> {
        std::fs::read_dir(self.archive.root().join(".partial"))
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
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

/// Indexes `key` at `generation` holding one file, `x.bin`, and writes it into the archive, as
/// another writer of the index would.
async fn index_beside(gcs: &Gcs, key: SortieKey, generation: u64) -> std::path::PathBuf {
    let generation = NonZeroU64::new(generation).unwrap();
    let file = gcs.archive.generation_dir(&key, generation).join("x.bin");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, b"x").unwrap();
    let sortie = IndexedSortie {
        row: SortieIndexRow {
            key,
            generation,
            origin: RecordOrigin::Real,
            sysid: Sysid::new(3),
            armed_at_ms: None,
            disarmed_at_ms: None,
            end: EndReason::Disarm,
            holding: Holding::All,
            archive: ArchiveState::Ok,
        },
        files: vec![SortieFile {
            path: "x.bin".to_owned(),
            role: "channel".to_owned(),
            sha256: sha_hex(b"x"),
            bytes: 1,
        }],
    };
    gcs.store
        .write(Durability::Normal, move |tx| index::put(tx, &sortie, 0))
        .await
        .unwrap();
    file
}

fn key() -> index::SortieKey {
    index::SortieKey {
        device: DeviceId::parse(DEVICE).unwrap(),
        sortie: SortieId::parse(SORTIE).unwrap(),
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
    assert_eq!(gcs.archived("logs/fc.bin").await.as_deref(), Some(LOG));
    assert_eq!(
        gcs.archived("channels/position.jsonl").await.as_deref(),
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
    assert_eq!(gcs.until_indexed().await, 1, "the cache filler is woken");
    gcs.until_no_partials().await;
    gcs.assert_index_matches_disk().await;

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
        gcs.archived("logs/fc.bin").await,
        None,
        "the bad bytes never reach the archive"
    );
    assert_eq!(
        gcs.archived("photo.jpg").await,
        None,
        "a verified file waits until the whole sortie verifies"
    );
    assert_eq!(*gcs.indexed.borrow(), 0);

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
    assert_eq!(gcs.archived("logs/fc.bin").await.as_deref(), Some(LOG));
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
    assert_eq!(gcs.archived("logs/fc.bin").await.as_deref(), Some(LOG));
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
    assert_eq!(gcs.archived("logs/fc.bin").await.as_deref(), Some(LOG));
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
async fn cancel_stops_at_a_chunk_boundary_and_removes_the_partial_files() {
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

    gcs.until_no_partials().await;

    let (status, next) = gcs.start(None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{next}");
    assert_ne!(
        next["id"], job["id"],
        "a cancelled job is finished; a new one starts"
    );
    gcs.until_state(&next["id"], "verified").await;
    let offsets = gcs.companion.offsets("logs/fc.bin");
    assert_eq!(
        offsets.iter().filter(|offset| **offset == 0).count(),
        2,
        "the new job fetched from the first byte: {offsets:?}"
    );
}

#[tokio::test]
async fn cancelling_a_job_that_is_not_running_removes_its_partial_files() {
    let gcs = gcs(Vehicle::with(&[("logs/fc.bin", LOG)])).await;
    *gcs.companion.fail_at.lock().unwrap() = Some(2 * CHUNK);
    let (_, job) = gcs.start(None).await;
    gcs.until_state(&job["id"], "interrupted").await;
    assert_eq!(gcs.partial_entries(), [job["id"].to_string()]);

    let (status, _) = gcs
        .call("POST", &format!("/retrievals/{}/cancel", job["id"]), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(gcs.partial_entries(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_never_stops_a_job_planned_after_it() {
    let gcs = Arc::new(gcs(Vehicle::with(&[("logs/fc.bin", LOG)])).await);
    let gate = gcs.companion.pace();
    let (_, paused) = gcs.start(None).await;
    gcs.fleet.put(Armed::Armed);
    gate.add_permits(100);
    gcs.until_state(&paused["id"], "paused_armed").await;
    gcs.fleet.put(Armed::Disarmed);

    let (held, release) = gcs.vehicles.hold();
    let starting = tokio::spawn({
        let gcs = Arc::clone(&gcs);
        async move { gcs.start_once(None).await }
    });
    tokio::task::spawn_blocking(move || held.recv().unwrap())
        .await
        .unwrap();
    let (status, cancelled) = gcs
        .call(
            "POST",
            &format!("/retrievals/{}/cancel", paused["id"]),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    release.send(()).unwrap();

    let (status, next) = starting.await.unwrap();
    assert_eq!(status, StatusCode::ACCEPTED, "{next}");
    assert_ne!(next["id"], paused["id"], "the cancelled job is not resumed");
    let done = gcs.until_state(&next["id"], "verified").await;
    assert_eq!(done["received_bytes"], LOG.len());
    assert_eq!(gcs.job(&paused["id"]).await["state"], "cancelled");
}

#[tokio::test]
async fn a_vehicle_that_arms_mid_chunk_stops_the_chunk() {
    let gcs = gcs(Vehicle::with(&[("logs/fc.bin", LOG)])).await;
    let gate = gcs.companion.pace();
    let (_, job) = gcs.start(None).await;
    gate.add_permits(1);
    gcs.until(&job["id"], "the first chunk lands", |job| {
        job["received_bytes"] == CHUNK
    })
    .await;

    gcs.fleet.put(Armed::Armed);
    let paused = gcs.until_state(&job["id"], "paused_armed").await;
    assert_eq!(paused["reason"], "armed");
    assert_eq!(
        paused["received_bytes"], CHUNK,
        "the chunk in flight when the vehicle armed was dropped"
    );
}

#[tokio::test]
async fn a_listed_file_the_archive_cannot_hold_refuses_the_start() {
    let gcs = gcs(Vehicle::with(&[("logs/fc.bin", LOG), ("../escape", PHOTO)])).await;
    let (status, refused) = gcs.start(None).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{refused}");
    assert_eq!(refused["code"], "companion_listing_failed");
    let (_, page) = gcs.call("GET", "/retrievals", None).await;
    assert_eq!(page["jobs"], json!([]), "no job was planned");
    assert!(gcs.companion.fetched.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_new_generation_never_overwrites_the_files_the_index_names() {
    let gcs = gcs(Vehicle::with(&[
        ("m.bin", b"generation one"),
        ("q/r.bin", b"r"),
    ]))
    .await;
    let (_, first) = gcs.start(None).await;
    gcs.until_state(&first["id"], "verified").await;
    gcs.assert_index_matches_disk().await;

    let mut newer = Vehicle::with(&[("m.bin", b"generation two!"), ("q", b"now a file")]);
    newer.generation = 2;
    *gcs.companion.vehicle.lock().unwrap() = newer;
    let (status, second) = gcs.start(None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{second}");
    gcs.until_state(&second["id"], "verified").await;

    let held = gcs.held().await.unwrap();
    assert_eq!(held.row.generation.get(), 2);
    assert_eq!(
        held.files
            .iter()
            .map(|file| file.path.as_str())
            .collect::<Vec<_>>(),
        ["m.bin", "q"],
        "a file the new generation dropped is no longer indexed"
    );
    gcs.assert_index_matches_disk().await;
    gcs.until_removed(1).await;
}

#[tokio::test]
async fn a_crash_after_the_moves_before_the_commit_leaves_index_and_disk_agreeing() {
    let first = Vehicle::with(&[("m.bin", b"generation one"), ("q/r.bin", b"r")]);
    let gcs = gcs(first).await;
    let (_, job) = gcs.start(None).await;
    gcs.until_state(&job["id"], "verified").await;

    let mut newer = Vehicle::with(&[("m.bin", b"generation two!"), ("q", b"now a file")]);
    newer.generation = 2;
    *gcs.companion.vehicle.lock().unwrap() = newer.clone();
    let gate = gcs.companion.pace();
    let (_, second) = gcs.start(None).await;
    gcs.until(&second["id"], "the second job runs", |job| {
        job["state"] == "running"
    })
    .await;
    gcs.retrievals.stop().await;
    drop(gate);
    // What the commit's moves leave on disk when the process dies before COMMIT.
    for (path, bytes) in &newer.served {
        let target = gcs.generation_dir(2).join(path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(target, bytes).unwrap();
    }
    let Gcs { store, dir, .. } = gcs;

    let restarted = gcs_on(dir, store, newer.clone()).await;
    assert_eq!(restarted.held().await.unwrap().row.generation.get(), 1);
    restarted.assert_index_matches_disk().await;
    assert_eq!(
        restarted.job(&second["id"]).await["state"],
        "interrupted",
        "the job whose commit was lost resumes"
    );
    let (status, resumed) = restarted.start(None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{resumed}");
    assert_eq!(resumed["id"], second["id"]);
    restarted.until_state(&second["id"], "verified").await;
    assert!(
        restarted.companion.fetched.lock().unwrap().is_empty(),
        "the moved files commit without being fetched again"
    );
    assert_eq!(restarted.held().await.unwrap().row.generation.get(), 2);
    restarted.assert_index_matches_disk().await;
    restarted.until_removed(1).await;
}

#[tokio::test]
async fn a_restart_removes_generation_files_no_index_or_open_job_names() {
    let gcs = gcs(Vehicle::with(&[("m.bin", b"generation one")])).await;
    let (_, job) = gcs.start(None).await;
    gcs.until_state(&job["id"], "verified").await;

    let orphan = gcs.generation_dir(2).join("m.bin");
    std::fs::create_dir_all(orphan.parent().unwrap()).unwrap();
    std::fs::write(&orphan, b"moved, never committed, job cancelled").unwrap();
    let stray_partial = gcs.archive.root().join(".partial").join("77");
    std::fs::create_dir_all(&stray_partial).unwrap();
    std::fs::write(stray_partial.join("x.part"), b"x").unwrap();
    let Gcs { store, dir, .. } = gcs;

    let restarted = gcs_on(dir, store, Vehicle::with(&[("m.bin", b"generation one")])).await;
    assert!(!restarted.generation_dir(2).exists());
    assert_eq!(restarted.partial_entries(), Vec::<String>::new());
    restarted.assert_index_matches_disk().await;
}

#[tokio::test]
async fn a_device_id_spelled_in_other_case_is_the_same_archive_key() {
    let gcs = gcs(Vehicle::with(&[("m.bin", b"generation one")])).await;
    let mut book = gcs.retrievals.subscribe();
    let (_, job) = gcs.start(None).await;
    let id = job["id"].as_i64().unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        book.wait_for(|book| {
            book.get(&id)
                .is_some_and(|job| job.state == RetrievalState::Verified)
        }),
    )
    .await
    .expect("the task ends")
    .unwrap();

    let shouted = DeviceId::parse(&DEVICE.to_ascii_uppercase()).unwrap();
    let lowered = DeviceId::parse(&DEVICE.to_ascii_lowercase()).unwrap();
    assert_eq!(
        (shouted.as_str(), lowered.as_str()),
        (DEVICE, DEVICE),
        "one spelling, the drone's"
    );
    let variant = SortieKey {
        device: shouted,
        sortie: SortieId::parse(SORTIE).unwrap(),
    };
    let fifth = index_beside(&gcs, variant, 5).await;
    let Gcs { store, dir, .. } = gcs;

    let restarted = gcs_on(dir, store, Vehicle::with(&[("m.bin", b"generation one")])).await;
    assert_eq!(restarted.held().await.unwrap().row.generation.get(), 5);
    assert!(fifth.is_file(), "the generation the index names stays");
    restarted.assert_index_matches_disk().await;
    assert!(!restarted.generation_dir(1).exists());
}

#[tokio::test]
async fn a_commit_never_removes_a_generation_another_spelling_of_its_sortie_holds() {
    let gcs = gcs(Vehicle::with(&[("m.bin", b"generation one")])).await;
    let other = SortieKey {
        device: DeviceId::parse(DEVICE).unwrap(),
        sortie: SortieId::parse(&SORTIE.to_ascii_lowercase()).unwrap(),
    };
    assert_ne!(other, key());
    let beside = index_beside(&gcs, other, 5).await;

    let mut book = gcs.retrievals.subscribe();
    let (_, job) = gcs.start(None).await;
    let id = job["id"].as_i64().unwrap();
    // The task publishes its end only after its post-commit sweep.
    tokio::time::timeout(
        Duration::from_secs(5),
        book.wait_for(|book| {
            book.get(&id)
                .is_some_and(|job| job.state == RetrievalState::Verified)
        }),
    )
    .await
    .expect("the task ends")
    .unwrap();
    assert!(
        beside.is_file(),
        "a volume that folds case shares the directory; the sweep keeps the other key's generation"
    );
    gcs.assert_index_matches_disk().await;
    let Gcs { store, dir, .. } = gcs;

    let restarted = gcs_on(dir, store, Vehicle::with(&[("m.bin", b"generation one")])).await;
    assert!(beside.is_file(), "and so does the startup sweep");
    restarted.assert_index_matches_disk().await;
}

#[tokio::test]
async fn a_listing_with_an_older_generation_than_the_archive_holds_is_refused() {
    let mut second = Vehicle::with(&[("m.bin", b"generation two")]);
    second.generation = 2;
    let gcs = gcs(second).await;
    let (_, job) = gcs.start(None).await;
    gcs.until_state(&job["id"], "verified").await;

    *gcs.companion.vehicle.lock().unwrap() = Vehicle::with(&[("m.bin", b"generation one")]);
    let (status, refused) = gcs.start(None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "sortie_generation_regressed");
    assert_eq!(refused["params"]["held_generation"], 2);
    assert_eq!(refused["params"]["offered_generation"], 1);
    assert_eq!(gcs.held().await.unwrap().row.generation.get(), 2);
    gcs.assert_index_matches_disk().await;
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
        second["file_count"], 2,
        "files already held at this generation stay held"
    );
    gcs.until_state(&second["id"], "verified").await;
    let held = gcs.held().await.unwrap();
    assert_eq!(held.row.holding, Holding::All);
    assert_eq!(gcs.archived("photo.jpg").await.as_deref(), Some(PHOTO));
    gcs.assert_index_matches_disk().await;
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
async fn a_generation_indexed_while_a_job_fetches_fails_the_job_and_keeps_the_index() {
    let gcs = gcs(Vehicle::with(&[("logs/fc.bin", LOG)])).await;
    let gate = gcs.companion.pace();
    let (_, job) = gcs.start(None).await;
    gate.add_permits(1);
    gcs.until(&job["id"], "the first chunk lands", |job| {
        job["received_bytes"] == CHUNK
    })
    .await;

    let newer = index_beside(&gcs, key(), 2).await;
    gate.add_permits(1000);
    let failed = gcs.until_state(&job["id"], "failed").await;
    assert_eq!(failed["reason"], "newer_generation");
    assert_eq!(gcs.held().await.unwrap().row.generation.get(), 2);
    assert!(newer.is_file(), "the newer generation's file stays");
    assert!(
        !gcs.generation_dir(1).join("logs/fc.bin").exists(),
        "nothing of the older generation reached the archive"
    );
    gcs.assert_index_matches_disk().await;
}

#[tokio::test]
async fn a_listing_older_than_an_open_job_replaces_it_as_a_changed_sortie() {
    let mut second = Vehicle::with(&[("logs/fc.bin", LOG)]);
    second.generation = 2;
    let gcs = gcs(second).await;
    *gcs.companion.fail_at.lock().unwrap() = Some(CHUNK);
    let (_, old) = gcs.start(None).await;
    gcs.until_state(&old["id"], "interrupted").await;

    *gcs.companion.vehicle.lock().unwrap() = Vehicle::with(&[("logs/fc.bin", LOG)]);
    let (status, job) = gcs.start(None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    let replaced = gcs.job(&old["id"]).await;
    assert_eq!(replaced["state"], "superseded");
    assert_eq!(replaced["reason"], "sortie_changed");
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

#[tokio::test]
async fn space_counts_partials_only_of_the_job_a_start_resumes() {
    const HUGE: u64 = 1 << 60;
    let mut vehicle = Vehicle::with(&[("a.bin", b"aaaaaaaa"), ("c.bin", b"cccccccc")]);
    vehicle.listed.push(SortieFile {
        path: "b.bin".to_owned(),
        role: "channel".to_owned(),
        sha256: sha_hex(b"never served"),
        bytes: HUGE,
    });
    let gcs = gcs(vehicle).await;
    *gcs.companion.fail_at.lock().unwrap() = Some(CHUNK);
    let (_, job) = gcs.start(Some(&["a.bin", "c.bin"])).await;
    let stopped = gcs.until_state(&job["id"], "interrupted").await;
    assert_eq!(stopped["received_bytes"], CHUNK, "a.bin is half staged");

    let (status, refused) = gcs.start(None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(
        refused["params"]["needed_bytes"],
        HUGE + 8 + 8 - CHUNK,
        "a resumed job's partial counts as held"
    );

    {
        let mut vehicle = gcs.companion.vehicle.lock().unwrap();
        let c = vehicle
            .listed
            .iter_mut()
            .find(|file| file.path == "c.bin")
            .unwrap();
        c.sha256 = sha_hex(b"CCCCCCCC");
        vehicle
            .served
            .insert("c.bin".to_owned(), b"CCCCCCCC".to_vec());
    }
    let (status, refused) = gcs.start(None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(
        refused["params"]["needed_bytes"],
        HUGE + 8 + 8,
        "a superseded job's partial does not count, as the start removes it"
    );
}

/// A job row as stored, read with SQL.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Stored {
    state: String,
    reason: Option<String>,
    trigger: String,
    sysid: u8,
}

const SECOND_SORTIE: &str = "3-20261208T111500Z";
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

fn now_ms() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

/// A job row of the device at generation 1 for vehicle 3, as an earlier run or the auto watcher
/// would have left it.
#[derive(Clone)]
struct JobRow {
    sortie: String,
    trigger: &'static str,
    state: &'static str,
    reason: Option<&'static str>,
    holding: &'static str,
    files: Vec<SortieFile>,
    updated_at_ms: i64,
}

impl JobRow {
    fn new(trigger: &'static str, state: &'static str, reason: Option<&'static str>) -> Self {
        JobRow {
            sortie: SORTIE.to_owned(),
            trigger,
            state,
            reason,
            holding: "all",
            files: Vec::new(),
            updated_at_ms: now_ms(),
        }
    }
}

fn insert_row(tx: &simi_store::rusqlite::Transaction<'_>, row: &JobRow) -> Result<i64, StoreError> {
    let total: u64 = row.files.iter().map(|file| file.bytes).sum();
    tx.execute(
        "INSERT INTO retrieval_jobs (device_id, sortie_id, sysid, generation, origin,
             end_reason, holding, files_json, total_bytes, state, reason, trigger,
             created_at_ms, updated_at_ms)
         VALUES (?1, ?2, 3, 1, 'real', 'disarm', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
        params![
            DEVICE,
            row.sortie,
            row.holding,
            serde_json::to_string(&row.files).unwrap(),
            i64::try_from(total).unwrap(),
            row.state,
            row.reason,
            row.trigger,
            row.updated_at_ms,
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

impl Gcs {
    async fn insert_job(&self, row: JobRow) -> i64 {
        self.store
            .write(Durability::Normal, move |tx| insert_row(tx, &row))
            .await
            .unwrap()
    }

    async fn stored(&self, id: i64) -> Stored {
        self.store
            .read(move |conn| {
                conn.query_row(
                    "SELECT state, reason, trigger, sysid FROM retrieval_jobs WHERE id = ?1",
                    [id],
                    |row| {
                        Ok(Stored {
                            state: row.get(0)?,
                            reason: row.get(1)?,
                            trigger: row.get(2)?,
                            sysid: row.get(3)?,
                        })
                    },
                )
                .map_err(StoreError::from)
            })
            .await
            .unwrap()
    }

    async fn stored_ids(&self) -> Vec<i64> {
        self.store
            .read(|conn| {
                let mut rows = conn.prepare("SELECT id FROM retrieval_jobs ORDER BY id")?;
                let ids = rows
                    .query_map([], |row| row.get(0))?
                    .collect::<Result<Vec<i64>, _>>()?;
                Ok::<_, StoreError>(ids)
            })
            .await
            .unwrap()
    }

    async fn until_stored(&self, id: i64, what: &str, done: impl Fn(&Stored) -> bool) -> Stored {
        let mut last = None;
        for _ in 0..500 {
            let row = self.stored(id).await;
            if done(&row) {
                return row;
            }
            last = Some(row);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{what}: last {last:?}");
    }

    async fn until_book(&self, id: i64, what: &str, done: impl Fn(&RetrievalBook) -> bool) {
        let mut book = self.retrievals.subscribe();
        let reached =
            tokio::time::timeout(Duration::from_secs(5), book.wait_for(|book| done(book)))
                .await
                .is_ok_and(|seen| seen.is_ok());
        assert!(reached, "{what}: book {:?}", book.borrow().get(&id));
    }

    /// The auto watcher over this GCS's ports, with the sender of its armed signals.
    fn watch_landings(&self) -> (AutoRetrieval, mpsc::Sender<ArmedSignal>) {
        let (signals, receiver) = mpsc::channel(256);
        let auto = AutoRetrieval::spawn(AutoParts {
            retrievals: self.retrievals.clone(),
            vehicles: self.vehicles.clone(),
            guard: ArmedGuard::new(self.fleet.clone(), Arc::new(SystemClock)),
            listings: Arc::new(self.companion.clone()),
            signals: receiver,
        });
        (auto, signals)
    }
}

fn task_failed(book: &RetrievalBook, id: i64) -> bool {
    book.get(&id).is_some_and(|job| {
        job.state == RetrievalState::Interrupted && job.reason == Some(RetrievalReason::TaskFailed)
    })
}

#[tokio::test]
async fn a_manual_start_during_a_running_landing_job_is_refused() {
    let vehicle = Vehicle::with(&[("channels/position.jsonl", TRACK)]);
    let gcs = gcs(vehicle.clone()).await;
    let id = gcs
        .insert_job(JobRow {
            files: vehicle.listed.clone(),
            ..JobRow::new("landing", "interrupted", Some("gcs_restarted"))
        })
        .await;
    let gate = gcs.companion.pace();
    let (auto, _signals) = gcs.watch_landings();
    gcs.until_stored(id, "the watcher resumes the landing job", |row| {
        row.state == "running"
    })
    .await;

    let (status, refused) = gcs.start_once(None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "retrieval_in_progress");
    let row = gcs.stored(id).await;
    assert_eq!(
        (row.state.as_str(), row.trigger.as_str()),
        ("running", "landing"),
        "a refused start changes nothing"
    );
    let listed = gcs.job(&json!(id)).await;
    assert_eq!(listed["state"], "running");
    assert_eq!(listed["trigger"], "landing");
    assert!(
        gcs.audit_params().await.is_empty(),
        "a refused start leaves no audit row, and an auto start writes none"
    );

    gate.add_permits(100);
    gcs.until_state(&json!(id), "verified").await;
    assert_eq!(gcs.stored(id).await.trigger, "landing");
    auto.stop().await;
}

#[tokio::test]
async fn a_person_resuming_a_landing_job_owns_it() {
    for (state, reason) in [
        ("paused_armed", "armed"),
        ("interrupted", "companion_unreachable"),
        ("failed", "hash_mismatch"),
    ] {
        let vehicle = Vehicle::with(&[("channels/position.jsonl", TRACK), ("photo.jpg", PHOTO)]);
        let gcs = gcs(vehicle.clone()).await;
        let id = gcs
            .insert_job(JobRow {
                holding: "some",
                files: vec![vehicle.listed[0].clone()],
                ..JobRow::new("landing", state, Some(reason))
            })
            .await;

        let (status, resumed) = gcs.start(None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{state}: {resumed}");
        assert_eq!(
            resumed["id"], id,
            "{state}: the landing job is resumed, not doubled"
        );
        assert_eq!(resumed["trigger"], "manual", "{state}");
        assert_eq!(
            resumed["file_count"], 2,
            "{state}: the person's start widens it to every listed file"
        );
        assert_eq!(
            gcs.stored(id).await.trigger,
            "manual",
            "{state}: the person's start made the job theirs"
        );
        let audit = gcs.audit_params().await;
        assert_eq!(audit.len(), 1, "{state}: {audit:?}");
        assert_eq!(audit[0].0, "records.retrieval_start");
        assert_eq!(audit[0].1["job_id"], id);

        gcs.until_state(&json!(id), "verified").await;
        assert_eq!(gcs.stored(id).await.trigger, "manual", "{state}");
        assert_eq!(gcs.held().await.unwrap().row.holding, Holding::All);
    }
}

#[tokio::test]
async fn a_resume_after_a_re_pair_follows_the_new_sysid() {
    let gcs = gcs(Vehicle::with(&[("logs/fc.bin", LOG)])).await;
    gcs.fleet
        .put_each(&[(3, Armed::Disarmed), (4, Armed::Disarmed)]);
    *gcs.companion.fail_at.lock().unwrap() = Some(2 * CHUNK);
    let (_, job) = gcs.start(None).await;
    let id = job["id"].as_i64().unwrap();
    gcs.until_state(&job["id"], "interrupted").await;

    *gcs.companion.paired.lock().unwrap() = Some(4);
    gcs.companion.fetched_by.lock().unwrap().clear();
    let (status, resumed) = gcs
        .call(
            "POST",
            "/vehicles/4/retrievals",
            Some(json!({"sortie_id": SORTIE})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{resumed}");
    assert_eq!(
        resumed["id"], id,
        "the device's open job resumes through its new sysid"
    );
    assert_eq!(resumed["sysid"], 4);
    assert_eq!(
        gcs.stored(id).await.sysid,
        4,
        "the resume wrote the starter's sysid"
    );

    let done = gcs
        .until(&job["id"], "the resumed job ends", |job| {
            job["state"] != "running"
        })
        .await;
    assert_eq!(done["state"], "verified", "no device_changed loop: {done}");
    let by = gcs.companion.fetched_by.lock().unwrap().clone();
    assert!(
        !by.is_empty() && by.iter().all(|sysid| *sysid == 4),
        "every chunk after the resume went to the new sysid: {by:?}"
    );
    assert_eq!(gcs.archived("logs/fc.bin").await.as_deref(), Some(LOG));
}

#[tokio::test]
async fn prune_keeps_the_newest_person_owned_row_of_each_sortie() {
    let dir = TempDir::new().unwrap();
    let store = open_store(dir.path()).await;
    let now = now_ms();
    let old = now - 100 * DAY_MS;
    let recent = now - DAY_MS;
    let row = |sortie: &str, trigger, state, updated_at_ms| JobRow {
        sortie: sortie.to_owned(),
        updated_at_ms,
        ..JobRow::new(trigger, state, None)
    };
    let (kept, pruned) = store
        .write(Durability::Normal, move |tx| {
            let mut kept = Vec::new();
            let mut pruned = Vec::new();
            let s1 = "3-20261101T000000Z";
            pruned.push(insert_row(tx, &row(s1, "manual", "verified", old))?);
            kept.push(insert_row(tx, &row(s1, "manual", "verified", old))?);
            pruned.push(insert_row(tx, &row(s1, "landing", "verified", old))?);
            let s2 = "3-20261102T000000Z";
            kept.push(insert_row(tx, &row(s2, "landing", "cancelled", old))?);
            let s3 = "3-20261103T000000Z";
            pruned.push(insert_row(tx, &row(s3, "landing", "superseded", old))?);
            let s5 = "3-20261105T000000Z";
            pruned.push(insert_row(tx, &row(s5, "manual", "verified", old))?);
            kept.push(insert_row(tx, &row(s5, "landing", "cancelled", old))?);
            for i in 0..1001_i64 {
                let sortie = format!("4-{i:05}");
                let id = insert_row(tx, &row(&sortie, "landing", "verified", recent + i))?;
                if i == 0 {
                    pruned.push(id);
                } else {
                    kept.push(id);
                }
            }
            let s4 = "3-20261104T000000Z";
            kept.push(insert_row(
                tx,
                &row(s4, "manual", "verified", recent + 5000),
            )?);
            Ok::<_, StoreError>((kept, pruned))
        })
        .await
        .unwrap();

    let gcs = gcs_on(dir, store, Vehicle::with(&[("logs/fc.bin", LOG)])).await;
    let left = gcs.stored_ids().await;
    let stayed: Vec<&i64> = pruned.iter().filter(|id| left.contains(id)).collect();
    assert!(
        stayed.is_empty(),
        "rows that prune as before stayed: {stayed:?}"
    );
    let lost: Vec<&i64> = kept.iter().filter(|id| !left.contains(id)).collect();
    assert!(
        lost.is_empty(),
        "the newest person-owned row of each sortie stays, outside the 1000: {lost:?}"
    );
    assert_eq!(left.len(), kept.len());
}

#[tokio::test]
async fn a_changed_sortie_supersedes_a_landing_job_and_fails_a_manual_one() {
    let vehicle = Vehicle::with(&[("channels/position.jsonl", TRACK)]);
    let gcs = gcs(vehicle.clone()).await;
    let landing = gcs
        .insert_job(JobRow {
            files: vehicle.listed.clone(),
            ..JobRow::new("landing", "interrupted", Some("gcs_restarted"))
        })
        .await;
    *gcs.companion.fail_as.lock().unwrap() = Some(ChunkError::SortieChanged);
    *gcs.companion.fail_at.lock().unwrap() = Some(0);
    let (auto, _signals) = gcs.watch_landings();
    let row = gcs
        .until_stored(landing, "the resumed landing job stops", |row| {
            row.state != "interrupted" && row.state != "running"
        })
        .await;
    assert_eq!(
        (row.state.as_str(), row.reason.as_deref()),
        ("superseded", Some("sortie_changed"))
    );
    assert_eq!(row.trigger, "landing");
    auto.stop().await;

    *gcs.companion.fail_at.lock().unwrap() = Some(0);
    let (status, manual) = gcs.start(None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{manual}");
    assert_ne!(manual["id"], landing);
    let failed = gcs
        .until(&manual["id"], "the manual job stops", |job| {
            job["state"] != "running"
        })
        .await;
    assert_eq!(failed["state"], "failed");
    assert_eq!(failed["reason"], "sortie_changed");
}

#[tokio::test]
async fn a_panicking_job_frees_its_slot_and_shows_interrupted() {
    let gcs = gcs(Vehicle::with(&[("logs/fc.bin", LOG)])).await;
    *gcs.companion.panic_at.lock().unwrap() = Some(2 * CHUNK);
    let (_, job) = gcs.start(None).await;
    let id = job["id"].as_i64().unwrap();

    gcs.until_book(
        id,
        "the panicked job shows interrupted task_failed",
        |book| task_failed(book, id),
    )
    .await;
    assert_eq!(
        gcs.stored(id).await.state,
        "running",
        "the store row stays running until a start resumes it"
    );
    let listed = gcs.job(&job["id"]).await;
    assert_eq!(
        (&listed["state"], &listed["reason"]),
        (&json!("interrupted"), &json!("task_failed")),
        "the list shows it as the book does"
    );

    let (status, resumed) = gcs.start_once(None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "the slot is free: {resumed}");
    assert_eq!(resumed["id"], id, "the running row is resumed");
    gcs.until_state(&job["id"], "verified").await;
    assert_eq!(gcs.archived("logs/fc.bin").await.as_deref(), Some(LOG));
}

#[tokio::test]
async fn a_job_whose_last_state_write_fails_shows_interrupted_and_resumes() {
    let gcs = gcs(Vehicle::with(&[("logs/fc.bin", LOG)])).await;
    gcs.store
        .write(Durability::Normal, |tx| {
            tx.execute_batch(
                "CREATE TRIGGER no_stop BEFORE UPDATE OF state ON retrieval_jobs
                 WHEN NEW.state = 'interrupted'
                 BEGIN SELECT RAISE(ABORT, 'stop refused'); END;",
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    *gcs.companion.fail_at.lock().unwrap() = Some(2 * CHUNK);
    let (_, job) = gcs.start(None).await;
    let id = job["id"].as_i64().unwrap();

    gcs.until_book(id, "the job shows interrupted task_failed", |book| {
        task_failed(book, id)
    })
    .await;
    assert_eq!(gcs.stored(id).await.state, "running");
    let listed = gcs.job(&job["id"]).await;
    assert_eq!(
        (&listed["state"], &listed["reason"]),
        (&json!("interrupted"), &json!("task_failed"))
    );

    gcs.store
        .write(Durability::Normal, |tx| {
            tx.execute_batch("DROP TRIGGER no_stop;")?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    let (status, resumed) = gcs.start_once(None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "the slot is free: {resumed}");
    assert_eq!(resumed["id"], id, "the running row is resumed");
    gcs.until_state(&job["id"], "verified").await;
    assert_eq!(gcs.archived("logs/fc.bin").await.as_deref(), Some(LOG));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_start_frees_its_slot() {
    let gcs = Arc::new(gcs(Vehicle::with(&[("logs/fc.bin", LOG)])).await);
    let (held, release) = gcs.vehicles.hold();
    let starting = tokio::spawn({
        let gcs = Arc::clone(&gcs);
        async move { gcs.start_once(None).await }
    });
    tokio::task::spawn_blocking(move || held.recv().unwrap())
        .await
        .unwrap();
    // The store's one writer waits here, so the start's write is queued and its future pends.
    let (unblock, blocked) = std::sync::mpsc::channel::<()>();
    let writer = gcs.store.write(Durability::Normal, move |_| {
        blocked.recv().unwrap();
        Ok::<_, StoreError>(())
    });
    starting.abort();
    release.send(()).unwrap();
    let ended = starting.await;
    assert!(
        ended.is_err_and(|error| error.is_cancelled()),
        "the start's future was dropped mid-write"
    );
    unblock.send(()).unwrap();
    writer.await.unwrap();
    gcs.store
        .write(Durability::Normal, |_| Ok::<_, StoreError>(()))
        .await
        .unwrap();

    let ids = gcs.stored_ids().await;
    assert_eq!(ids.len(), 1, "the dropped start's write committed anyway");
    let id = ids[0];
    assert_eq!(gcs.stored(id).await.state, "running");
    assert!(
        !gcs.retrievals.subscribe().borrow().contains_key(&id),
        "the book never showed the dropped start's job"
    );
    let listed = gcs.job(&json!(id)).await;
    assert_eq!(
        (&listed["state"], &listed["reason"]),
        (&json!("interrupted"), &json!("task_failed"))
    );

    let (status, resumed) = gcs.start_once(None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "the slot is free: {resumed}");
    assert_eq!(resumed["id"], id, "the running row is resumed");
    gcs.until_state(&json!(id), "verified").await;
}

/// Over HTTP in the app this is unreachable: `serve` ends before `retrievals.stop()`. The route is
/// how a test reaches `reserve` after it.
#[tokio::test]
async fn a_reserve_after_stop_is_refused() {
    let gcs = gcs(Vehicle::with(&[("logs/fc.bin", LOG)])).await;
    gcs.retrievals.stop().await;

    let (status, refused) = gcs.start_once(None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{refused}");
    assert_eq!(refused["code"], "internal_error");
    assert_eq!(gcs.stored_ids().await, Vec::<i64>::new(), "no job written");
    assert!(gcs.audit_params().await.is_empty(), "no audit row written");
    assert!(gcs.retrievals.subscribe().borrow().is_empty());
    assert!(
        gcs.companion.fetched.lock().unwrap().is_empty(),
        "nothing fetched"
    );
}

#[tokio::test]
async fn the_list_shows_a_running_row_without_a_task_as_interrupted() {
    let vehicle = Vehicle::with(&[("logs/fc.bin", LOG)]);
    let gcs = gcs(vehicle.clone()).await;
    let dead = gcs
        .insert_job(JobRow {
            sortie: SECOND_SORTIE.to_owned(),
            files: vehicle.listed.clone(),
            ..JobRow::new("manual", "running", None)
        })
        .await;
    let gate = gcs.companion.pace();
    let (_, live) = gcs.start(None).await;
    gate.add_permits(1);
    gcs.until(&live["id"], "the first chunk lands", |job| {
        job["received_bytes"] == CHUNK
    })
    .await;

    let shown = gcs.job(&json!(dead)).await;
    assert_eq!(
        (&shown["state"], &shown["reason"]),
        (&json!("interrupted"), &json!("task_failed")),
        "a running row whose sortie holds no slot has no task"
    );
    let running = gcs.job(&live["id"]).await;
    assert_eq!(running["state"], "running");
    assert_eq!(running["reason"], Value::Null);
    assert_eq!(running["received_bytes"], CHUNK, "the book's progress");

    let ids = |page: &Value| -> Vec<Value> {
        page["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|job| job["id"].clone())
            .collect()
    };
    let (_, page) = gcs.call("GET", "/retrievals?state=running", None).await;
    assert_eq!(
        ids(&page),
        [live["id"].clone(), json!(dead)],
        "the filter matches the stored state"
    );
    assert_eq!(page["jobs"][1]["state"], "interrupted");
    let (_, page) = gcs.call("GET", "/retrievals?state=interrupted", None).await;
    assert_eq!(page["jobs"], json!([]));
    gate.add_permits(100);
}

#[tokio::test]
async fn a_job_cancelled_while_its_last_read_fails_shows_cancelled() {
    let gcs = gcs(Vehicle::with(&[("logs/fc.bin", LOG)])).await;
    let gate = gcs.companion.pace();
    let (_, job) = gcs.start(None).await;
    let id = job["id"].as_i64().unwrap();
    gate.add_permits(1);
    gcs.until(&job["id"], "the first chunk lands", |job| {
        job["received_bytes"] == CHUNK
    })
    .await;

    let (status, cancelled) = gcs
        .call("POST", &format!("/retrievals/{id}/cancel"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    // The task's own end write fails: its prune deletes an expired row and the trigger refuses.
    let expired = JobRow {
        sortie: SECOND_SORTIE.to_owned(),
        updated_at_ms: now_ms() - 100 * DAY_MS,
        ..JobRow::new("landing", "verified", None)
    };
    gcs.store
        .write(Durability::Normal, move |tx| {
            insert_row(tx, &expired)?;
            tx.execute_batch(
                "CREATE TRIGGER no_prune BEFORE DELETE ON retrieval_jobs
                 BEGIN SELECT RAISE(ABORT, 'prune refused'); END;",
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    let mut book = gcs.retrievals.subscribe();
    book.borrow_and_update();
    *gcs.companion.fail_at.lock().unwrap() = Some(0);
    gate.add_permits(1);

    tokio::time::timeout(Duration::from_secs(5), book.changed())
        .await
        .expect("the task publishes how its job ended")
        .unwrap();
    let shown = book.borrow().get(&id).cloned().unwrap();
    assert_eq!(
        (shown.state, shown.reason),
        (RetrievalState::Cancelled, None),
        "the stored cancel stands, never task_failed"
    );
    assert_eq!(gcs.stored(id).await.state, "cancelled");
}

#[tokio::test]
async fn a_manual_start_repairs_an_archive_marked_bad() {
    let gcs = gcs(Vehicle::with(&[
        ("logs/fc.bin", LOG),
        ("channels/position.jsonl", TRACK),
    ]))
    .await;
    let (_, first) = gcs.start(None).await;
    gcs.until_state(&first["id"], "verified").await;

    let dir = gcs.generation_dir(1);
    std::fs::write(dir.join("channels/position.jsonl"), b"{\"lat\":9}\n").unwrap();
    std::fs::remove_file(dir.join("logs/fc.bin")).unwrap();
    gcs.store
        .write(Durability::Normal, |tx| {
            tx.execute("UPDATE sorties SET archive_state = 'hash_mismatch'", [])?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    assert_eq!(
        gcs.held().await.unwrap().row.archive,
        ArchiveState::HashMismatch
    );
    gcs.companion.fetched.lock().unwrap().clear();

    let (status, repair) = gcs.start(None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{repair}");
    assert_eq!(repair["generation"], 1);
    gcs.until_state(&repair["id"], "verified").await;
    assert_eq!(gcs.companion.offsets("logs/fc.bin")[0], 0);
    assert_eq!(gcs.companion.offsets("channels/position.jsonl")[0], 0);
    assert_eq!(gcs.held().await.unwrap().row.archive, ArchiveState::Ok);
    assert_eq!(gcs.archived("logs/fc.bin").await.as_deref(), Some(LOG));
    assert_eq!(
        gcs.archived("channels/position.jsonl").await.as_deref(),
        Some(TRACK)
    );
    gcs.assert_index_matches_disk().await;
}

#[tokio::test]
async fn a_job_after_a_prune_at_open_never_takes_a_pruned_id() {
    let dir = TempDir::new().unwrap();
    let store = open_store(dir.path()).await;
    let old = now_ms() - 100 * DAY_MS;
    let seeded = store
        .write(Durability::Normal, move |tx| {
            (0..3)
                .map(|_| {
                    let row = JobRow {
                        updated_at_ms: old,
                        ..JobRow::new("landing", "verified", None)
                    };
                    insert_row(tx, &row)
                })
                .collect::<Result<Vec<i64>, _>>()
        })
        .await
        .unwrap();

    let gcs = gcs_on(dir, store, Vehicle::with(&[("logs/fc.bin", LOG)])).await;
    let (status, page) = gcs.call("GET", "/retrievals", None).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["jobs"], json!([]), "open prunes every seeded row");

    let (status, job) = gcs.start(None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    let id = job["id"].as_i64().unwrap();
    let top = seeded.iter().copied().max().unwrap();
    assert!(
        id > top,
        "the new job's id {id} is above every id the seeds took {seeded:?}"
    );
    let audit = gcs.audit_params().await;
    assert_eq!(audit.len(), 1, "{audit:?}");
    assert_eq!(audit[0].0, "records.retrieval_start");
    assert_eq!(audit[0].1["job_id"], job["id"]);
}

/// `ops_records` as it stood before `0007`.
const THROUGH_0006: simi_store::MigrationSet = {
    const MIGRATIONS: &[simi_store::Migration] = &[
        simi_store::Migration::new(
            "0001_gcs_events",
            include_str!("../migrations/0001_gcs_events.sql"),
        ),
        simi_store::Migration::new(
            "0002_message_log",
            include_str!("../migrations/0002_message_log.sql"),
        ),
        simi_store::Migration::new(
            "0003_event_origin",
            include_str!("../migrations/0003_event_origin.sql"),
        ),
        simi_store::Migration::new(
            "0004_sortie_index",
            include_str!("../migrations/0004_sortie_index.sql"),
        ),
        simi_store::Migration::new(
            "0005_retrieval_jobs",
            include_str!("../migrations/0005_retrieval_jobs.sql"),
        ),
        simi_store::Migration::new(
            "0006_auto_release",
            include_str!("../migrations/0006_auto_release.sql"),
        ),
    ];
    simi_store::MigrationSet::new("ops_records", MIGRATIONS)
};

/// `ops_records` through `0007`, so the migration test sees `0007` alone after later ones exist.
const THROUGH_0007: simi_store::MigrationSet = simi_store::migrations!(
    "ops_records",
    [
        "0001_gcs_events",
        "0002_message_log",
        "0003_event_origin",
        "0004_sortie_index",
        "0005_retrieval_jobs",
        "0006_auto_release",
        "0007_retrieval_job_ids"
    ]
);

type Row = BTreeMap<String, simi_store::rusqlite::types::Value>;

/// A store migrated through `0006`, holding jobs 3 (a `verified` landing), 7 (a `failed` manual)
/// and 9 (a `cancelled` landing), each with its own value in every column.
async fn store_at_0006(dir: &Path) -> Store {
    let store = Store::open(&dir.join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, THROUGH_0006])
        .await
        .unwrap();
    store
        .write(Durability::Normal, |tx| {
            tx.execute_batch(
                "INSERT INTO retrieval_jobs (id, device_id, sortie_id, sysid, generation, origin,
                     armed_at_ms, disarmed_at_ms, end_reason, holding, files_json, total_bytes,
                     received_bytes, state, reason, created_at_ms, updated_at_ms, trigger)
                 VALUES
                     (3, 'dx-0123456789ABCDEF', '3-20261101T000000Z', 3, 1, 'real', 101, 102,
                         'disarm', 'some', '[{\"path\":\"a\"}]', 30, 30, 'verified', NULL,
                         103, 104, 'landing'),
                     (7, 'dx-0123456789ABCDEF', '3-20261102T000000Z', 7, 2, 'sim', NULL, 202,
                         'disarm_unseen', 'all', '[]', 70, 12, 'failed', 'companion_failed',
                         203, 204, 'manual'),
                     (9, 'dx-FEDCBA9876543210', '9-20261103T000000Z', 9, 3, 'real', 301, NULL,
                         'unknown', 'all', '[{\"path\":\"c\"}]', 90, 0, 'cancelled', NULL,
                         303, 304, 'landing');",
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    store
}

async fn every_job(store: &Store) -> Vec<Row> {
    store
        .read(|conn| {
            let mut statement = conn.prepare("SELECT * FROM retrieval_jobs ORDER BY id")?;
            let names: Vec<String> = statement.column_names().map(str::to_owned).collect();
            let rows = statement
                .query_map([], |row| {
                    names
                        .iter()
                        .enumerate()
                        .map(|(i, name)| Ok((name.clone(), row.get(i)?)))
                        .collect::<Result<Row, _>>()
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok::<_, StoreError>(rows)
        })
        .await
        .unwrap()
}

/// Inserts a running manual job of a new sortie with SQL and returns the id SQLite gave it.
async fn insert_new_job(store: &Store, sortie: &'static str) -> i64 {
    store
        .write(Durability::Normal, move |tx| {
            let id = tx.query_row(
                "INSERT INTO retrieval_jobs (device_id, sortie_id, sysid, generation, origin,
                     end_reason, holding, files_json, total_bytes, state, created_at_ms,
                     updated_at_ms)
                 VALUES ('dx-0123456789ABCDEF', ?1, 3, 1, 'real', 'disarm', 'all', '[]', 0,
                     'running', 1, 1)
                 RETURNING id",
                [sortie],
                |row| row.get(0),
            )?;
            Ok::<_, StoreError>(id)
        })
        .await
        .unwrap()
}

async fn delete_job(store: &Store, id: i64) {
    store
        .write(Durability::Normal, move |tx| {
            tx.execute("DELETE FROM retrieval_jobs WHERE id = ?1", [id])?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn migration_0007_keeps_every_job_under_its_id() {
    let dir = TempDir::new().unwrap();
    let store = store_at_0006(dir.path()).await;
    let before = every_job(&store).await;
    assert_eq!(before.len(), 3);

    let applied = store
        .migrate(&[simi_http::MIGRATIONS, THROUGH_0007])
        .await
        .unwrap();
    assert_eq!(
        applied,
        [simi_store::Applied {
            domain: "ops_records",
            name: "0007_retrieval_job_ids",
        }]
    );
    assert_eq!(
        every_job(&store).await,
        before,
        "every row and every column stays under its id"
    );

    let indexes = store
        .read(|conn| {
            let mut statement = conn.prepare(
                "SELECT name FROM sqlite_master WHERE type = 'index'
                     AND tbl_name = 'retrieval_jobs' AND sql IS NOT NULL ORDER BY name",
            )?;
            let names = statement
                .query_map([], |row| row.get(0))?
                .collect::<Result<Vec<String>, _>>()?;
            Ok::<_, StoreError>(names)
        })
        .await
        .unwrap();
    assert_eq!(indexes, ["retrieval_jobs_by_sysid", "retrieval_jobs_open"]);

    let second_open = store
        .write(Durability::Normal, |tx| {
            tx.execute(
                "INSERT INTO retrieval_jobs (device_id, sortie_id, sysid, generation, origin,
                     end_reason, holding, files_json, total_bytes, state, created_at_ms,
                     updated_at_ms)
                 VALUES ('dx-0123456789ABCDEF', '3-20261102T000000Z', 7, 3, 'real', 'disarm',
                     'all', '[]', 0, 'running', 1, 1)",
                [],
            )?;
            Ok::<_, StoreError>(())
        })
        .await;
    assert!(
        second_open.is_err(),
        "retrieval_jobs_open refuses a second open job for the failed row's sortie"
    );

    let bad_sysid = store
        .write(Durability::Normal, |tx| {
            tx.execute(
                "INSERT INTO retrieval_jobs (device_id, sortie_id, sysid, generation, origin,
                     end_reason, holding, files_json, total_bytes, state, created_at_ms,
                     updated_at_ms)
                 VALUES ('dx-0123456789ABCDEF', '3-20261104T000000Z', 0, 1, 'real', 'disarm',
                     'all', '[]', 0, 'verified', 1, 1)",
                [],
            )?;
            Ok::<_, StoreError>(())
        })
        .await;
    assert!(bad_sysid.is_err(), "the sysid CHECK stays");

    let id = insert_new_job(&store, "3-20261105T000000Z").await;
    let trigger = store
        .read(move |conn| {
            conn.query_row(
                "SELECT trigger FROM retrieval_jobs WHERE id = ?1",
                [id],
                |row| row.get::<_, String>(0),
            )
            .map_err(StoreError::from)
        })
        .await
        .unwrap();
    assert_eq!(trigger, "manual", "a row written without trigger is manual");
}

#[tokio::test]
async fn after_migration_0007_a_deleted_top_id_is_never_given_again() {
    let dir = TempDir::new().unwrap();
    let store = store_at_0006(dir.path()).await;
    store
        .migrate(&[simi_http::MIGRATIONS, ops_records::MIGRATIONS])
        .await
        .unwrap();

    delete_job(&store, 9).await;
    let first = insert_new_job(&store, "3-20261105T000000Z").await;
    assert!(first > 9, "id {first} is above the deleted top id 9");
    delete_job(&store, first).await;
    let second = insert_new_job(&store, "3-20261106T000000Z").await;
    assert!(
        second > first,
        "id {second} is above the deleted top id {first}"
    );
}

/// A full or quick check of the whole archive over this GCS, run to its end.
async fn run_check(
    gcs: &Gcs,
    depth: CheckDepth,
    startup: bool,
) -> ops_records::check::ArchiveCheck {
    let recorder = Recorder::spawn(gcs.store.clone());
    let checks = ArchiveChecks::new(CheckParts {
        retrievals: gcs.retrievals.clone(),
        guard: ArmedGuard::new(gcs.fleet.clone(), Arc::new(SystemClock)),
        registered: Arc::new(Vec::new),
        recorder: recorder.clone(),
        hash_guard_every: ops_records::check::HASH_GUARD_EVERY,
        defer_recheck: Duration::from_millis(50),
    });
    if startup {
        checks.spawn_startup();
    } else {
        let admin = Actor::User {
            id: 7,
            username: "admin".to_owned(),
            role: Role::Admin,
        };
        checks
            .start(
                &admin,
                ArchiveCheckRequest {
                    depth: Some(depth),
                    keys: None,
                },
            )
            .await
            .unwrap();
    }
    for _ in 0..500 {
        if let Some(check) = checks.latest()
            && !matches!(check.state, CheckState::Running | CheckState::Deferred)
        {
            recorder.flush().await;
            return check;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the check never ended");
}

async fn archive_events(store: &Store) -> i64 {
    store
        .read(|conn| {
            Ok::<_, StoreError>(conn.query_row(
                "SELECT COUNT(*) FROM gcs_events WHERE kind = 'archive_problems_found'",
                [],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap()
}

fn orphan_paths(check: &ops_records::check::ArchiveCheck) -> Vec<String> {
    check
        .orphans
        .iter()
        .map(|orphan| orphan.path.clone())
        .collect()
}

/// Waits for job `id` to end verified in the book, which the task publishes after its
/// post-commit cleanup.
async fn until_published_verified(gcs: &Gcs, id: i64) {
    let mut book = gcs.retrievals.subscribe();
    tokio::time::timeout(
        Duration::from_secs(5),
        book.wait_for(|book| {
            book.get(&id)
                .is_some_and(|job| job.state == RetrievalState::Verified)
        }),
    )
    .await
    .expect("the task ends")
    .unwrap();
}

#[tokio::test]
async fn retrieving_again_repairs_a_damaged_sortie() {
    let gcs = gcs(Vehicle::with(&[
        ("logs/fc.bin", LOG),
        ("channels/position.jsonl", TRACK),
    ]))
    .await;
    let (_, first) = gcs.start(None).await;
    gcs.until_state(&first["id"], "verified").await;
    std::fs::write(
        gcs.generation_dir(1).join("channels/position.jsonl"),
        b"{\"lat\":9}\n",
    )
    .unwrap();
    gcs.store
        .write(Durability::Normal, |tx| {
            tx.execute("UPDATE sorties SET archive_state = 'hash_mismatch'", [])?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    gcs.companion.fetched.lock().unwrap().clear();

    let (status, repair) = gcs.start(None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{repair}");
    gcs.until_state(&repair["id"], "verified").await;
    assert!(
        gcs.companion.offsets("logs/fc.bin").is_empty(),
        "a held file that verifies is not fetched again"
    );
    assert_eq!(gcs.companion.offsets("channels/position.jsonl")[0], 0);
    assert_eq!(gcs.held().await.unwrap().row.archive, ArchiveState::Ok);
    gcs.assert_index_matches_disk().await;
}

#[tokio::test]
async fn a_restart_removes_empty_sortie_directories() {
    for marker in [false, true] {
        let vehicle = Vehicle::with(&[("logs/fc.bin", LOG)]);
        let gcs = gcs(vehicle.clone()).await;
        let root = gcs.archive.root().to_owned();
        let empty_sortie = root.join(DEVICE).join(SECOND_SORTIE);
        let empty_device = root.join("dx-FEDCBA9876543210");
        std::fs::create_dir_all(&empty_sortie).unwrap();
        std::fs::create_dir_all(&empty_device).unwrap();
        if marker {
            std::fs::write(root.join(".restored"), b"").unwrap();
        }
        let Gcs { store, dir, .. } = gcs;

        let gcs = gcs_on(dir, store, vehicle).await;
        assert!(
            !empty_sortie.exists(),
            "marker {marker}: the empty sortie directory goes"
        );
        assert!(
            !empty_device.exists(),
            "marker {marker}: the empty device directory goes"
        );
        let check = run_check(&gcs, CheckDepth::Quick, true).await;
        assert!(
            check.orphans.is_empty(),
            "marker {marker}: {:?}",
            check.orphans
        );
        assert_eq!(
            archive_events(&gcs.store).await,
            0,
            "marker {marker}: no event"
        );
    }
}

#[tokio::test]
async fn a_clock_stepped_back_never_prunes_a_new_finished_job() {
    let vehicle = Vehicle::with(&[("logs/fc.bin", LOG)]);
    let gcs = gcs(vehicle.clone()).await;
    let ahead = now_ms() + 365 * DAY_MS;
    gcs.store
        .write(Durability::Normal, move |tx| {
            for i in 0..1000 {
                insert_row(
                    tx,
                    &JobRow {
                        sortie: format!("4-{i:05}"),
                        updated_at_ms: ahead,
                        ..JobRow::new("landing", "verified", None)
                    },
                )?;
            }
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    let id = gcs
        .insert_job(JobRow {
            files: vehicle.listed.clone(),
            ..JobRow::new("landing", "interrupted", Some("gcs_restarted"))
        })
        .await;
    let (auto, _signals) = gcs.watch_landings();
    gcs.until_book(id, "the landing job verifies", |book| {
        book.get(&id)
            .is_some_and(|job| job.state == RetrievalState::Verified)
    })
    .await;
    auto.stop().await;
    assert!(
        gcs.stored_ids().await.contains(&id),
        "the newest job by id stays under the cap"
    );
    let Gcs { store, dir, .. } = gcs;

    let gcs = gcs_on(dir, store, vehicle).await;
    assert!(
        gcs.stored_ids().await.contains(&id),
        "and after the prune at open"
    );
    assert_eq!(gcs.job(&json!(id)).await["state"], "verified");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_sortie_counts_as_person_owned() {
    let vehicle = Vehicle::with(&[("channels/position.jsonl", TRACK)]);
    let gcs = gcs(vehicle.clone()).await;
    let id = gcs
        .insert_job(JobRow {
            files: vehicle.listed.clone(),
            ..JobRow::new("landing", "interrupted", Some("gcs_restarted"))
        })
        .await;
    gcs.store
        .write(Durability::Normal, |tx| {
            tx.execute(
                "INSERT INTO sortie_deletions (device_id, sortie_id, generation, sysid, origin,
                     file_count, bytes, reason, deleted_by, deleted_at_ms)
                 VALUES (?1, ?2, 1, 3, 'real', 1, 10, '시험 비행', 'user:7', 0)",
                params![DEVICE, SORTIE],
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    let _gate = gcs.companion.pace();
    let (held, release) = gcs.vehicles.hold();
    let (auto, _signals) = gcs.watch_landings();
    tokio::task::spawn_blocking(move || held.recv())
        .await
        .unwrap()
        .expect("the watcher's start reached the sortie's slot");
    release.send(()).unwrap();

    let (status, started) = gcs.start(None).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "the watcher left the sortie, so a person's start takes the slot: {started}"
    );
    assert_eq!(started["id"], id, "the person resumes the open job");
    assert_eq!(gcs.stored(id).await.trigger, "manual");
    auto.stop().await;
}

#[tokio::test]
async fn a_commit_removes_only_the_generation_it_replaced() {
    for marker in [false, true] {
        let gcs = gcs(Vehicle::with(&[("logs/fc.bin", LOG)])).await;
        let (_, first) = gcs.start(None).await;
        gcs.until_state(&first["id"], "verified").await;
        let g2 = gcs.generation_dir(2);
        std::fs::create_dir_all(&g2).unwrap();
        std::fs::write(g2.join("logs.bin"), b"restored").unwrap();
        if marker {
            std::fs::write(gcs.archive.root().join(".restored"), b"").unwrap();
        }
        gcs.companion.vehicle.lock().unwrap().generation = 3;

        let (status, job) = gcs.start(None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "marker {marker}: {job}");
        let id = job["id"].as_i64().unwrap();
        until_published_verified(&gcs, id).await;
        assert!(
            !gcs.generation_dir(1).exists(),
            "marker {marker}: g1 was replaced"
        );
        assert!(g2.join("logs.bin").is_file(), "marker {marker}: g2 stays");
        let check = run_check(&gcs, CheckDepth::Full, false).await;
        assert!(
            orphan_paths(&check).contains(&format!("{DEVICE}/{SORTIE}/g2")),
            "marker {marker}: {:?}",
            check.orphans
        );
    }
}

#[tokio::test]
async fn a_commit_removes_the_superseded_generation_only_without_the_marker() {
    for marker in [false, true] {
        let vehicle = Vehicle::with(&[("logs/fc.bin", LOG)]);
        let gcs = gcs(vehicle.clone()).await;
        let files = vehicle.listed.clone();
        let old = gcs
            .store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "INSERT INTO retrieval_jobs (device_id, sortie_id, sysid, generation, origin,
                         end_reason, holding, files_json, total_bytes, state, reason, trigger,
                         created_at_ms, updated_at_ms)
                     VALUES (?1, ?2, 3, 2, 'real', 'disarm', 'all', ?3, ?4, 'failed',
                         'archive_write_failed', 'manual', 0, 0)",
                    params![
                        DEVICE,
                        SORTIE,
                        serde_json::to_string(&files).unwrap(),
                        LOG.len() as i64
                    ],
                )?;
                Ok::<_, StoreError>(tx.last_insert_rowid())
            })
            .await
            .unwrap();
        let g2 = gcs.generation_dir(2);
        std::fs::create_dir_all(g2.join("logs")).unwrap();
        std::fs::write(g2.join("logs/fc.bin"), LOG).unwrap();
        if marker {
            std::fs::write(gcs.archive.root().join(".restored"), b"").unwrap();
        }
        gcs.companion.vehicle.lock().unwrap().generation = 3;

        let (status, job) = gcs.start(None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "marker {marker}: {job}");
        let id = job["id"].as_i64().unwrap();
        assert_ne!(id, old);
        until_published_verified(&gcs, id).await;
        assert_eq!(gcs.stored(old).await.state, "superseded");
        if marker {
            assert!(g2.join("logs/fc.bin").is_file(), "with the marker g2 stays");
            let check = run_check(&gcs, CheckDepth::Full, false).await;
            assert!(
                orphan_paths(&check).contains(&format!("{DEVICE}/{SORTIE}/g2")),
                "{:?}",
                check.orphans
            );
        } else {
            assert!(
                !g2.exists(),
                "without the marker the superseded job's generation goes"
            );
        }
    }
}
