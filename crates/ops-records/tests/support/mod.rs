//! One GCS archive for the deletion, archive check, cache, sortie archive and file tests (G6-10a,
//! G6-11, G6-06): vehicle 3's companion listing the sorties a test gives it, the retrieval,
//! release, deletion, check, cache, export, import and file routes under one session whose role a
//! test switches or signs out, a clock a test moves, and helpers that seed and read the store.

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use ops_api::{
    Armed, ArmedBasis, ArmedGuard, Availabilities, Availability, Clock, FleetSnapshot, Fresh,
    IdentityState, LinkId, LinkState, Priority, RouteSummary, Stamp, Sysid, SystemClock,
    VehicleOrigin, VehicleSnapshot, VehicleStates,
};
use ops_records::archive_io::{
    ArchiveHooks, ArchiveParts, ArchiveSigner, ContextPort, FlownPlanAnswer, SortieArchives,
    TransferLimits,
};
use ops_records::auto::LandingBook;
use ops_records::cache::{
    CACHE_FILE, CacheWrite, DeriveError, DerivedStep, Filler, FillerTask, SortieCache,
};
use ops_records::check::{ArchiveChecks, CheckParts, HASH_GUARD_EVERY};
use ops_records::delete::{AfterCommit, DeletionParts, Deletions};
use ops_records::files::Files;
use ops_records::index::{
    self, Archive, ArchiveState, DeviceId, EndReason, Holding, IndexedSortie, RESTORED_MARKER,
    SortieFile, SortieId, SortieIndexRow, SortieKey,
};
use ops_records::listing::{
    CompanionListing, CompanionSortiesPort, ListingError, OfferState, OfferedSortie, OfferedSorties,
};
use ops_records::release::{CompanionReleasePort, ReleaseAnswer, ReleaseCallError};
use ops_records::retrieval::{
    ChunkError, ChunkRequest, CompanionFilesPort, RetrievalParts, Retrievals,
};
use ops_records::{RecordOrigin, Recorder, Sorties};
use record_api::archive::ArchivedCamera;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use simi_http::{Actor, Api, ApiContext, ApiError, AssistantClass, Authenticator, BoxFuture, Role};
use simi_identity::{GcsIdentity, RecordDomain};
use simi_store::rusqlite::{Transaction, params};
use simi_store::{Durability, Store, StoreError};
use tempfile::TempDir;
use tokio::sync::{Semaphore, oneshot, watch};
use tokio::task::JoinHandle;
use tower::ServiceExt;

pub mod captures;
pub mod judgment;

pub const PREFIX: &str = "/api/ops/v1";
pub const DEVICE: &str = "dx-0123456789ABCDEF";
pub const S1: &str = "3-20261208T101500Z";
pub const S2: &str = "3-20261208T111500Z";
pub const S3: &str = "3-20261208T121500Z";
pub const S4: &str = "3-20261208T131500Z";
pub const S5: &str = "3-20261208T141500Z";
pub const CHUNK: u64 = 4;
pub const DAY_MS: i64 = 24 * 60 * 60 * 1000;
pub const ARMED_AT: i64 = 1_765_000_000_000;
pub const DISARMED_AT: i64 = 1_765_000_600_000;

pub const LOG: &[u8] = b"flight log bytes, many chunks long";
pub const TRACK: &[u8] = b"{\"lat\":1}\n{\"lat\":2}\n";
pub const PHOTO: &[u8] = b"jpeg bytes";

pub fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn now_ms() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

pub fn key(sortie: &str) -> SortieKey {
    key_of(DEVICE, sortie)
}

pub fn key_of(device: &str, sortie: &str) -> SortieKey {
    SortieKey {
        device: DeviceId::parse(device).unwrap(),
        sortie: SortieId::parse(sortie).unwrap(),
    }
}

pub fn generation(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).unwrap()
}

pub fn sortie_file(path: &str, bytes: &[u8]) -> SortieFile {
    SortieFile {
        path: path.to_owned(),
        role: "channel".to_owned(),
        sha256: sha_hex(bytes),
        bytes: bytes.len() as u64,
    }
}

/// The three files most tests hold: 3 files, sysid 3.
pub fn three_files() -> Vec<(&'static str, &'static [u8])> {
    vec![
        ("logs/fc.bin", LOG),
        ("channels/position.jsonl", TRACK),
        ("photos/0001.jpg", PHOTO),
    ]
}

pub fn bytes_of(files: &[(&str, &[u8])]) -> u64 {
    files.iter().map(|(_, bytes)| bytes.len() as u64).sum()
}

/// The session every request carries. Tests switch its role, or sign it out so requests carry none.
#[derive(Clone)]
pub struct Session {
    role: Arc<Mutex<Role>>,
    signed_in: Arc<AtomicBool>,
}

impl Authenticator for Session {
    fn identify<'a>(&'a self, _: &'a HeaderMap) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let role = *self.role.lock().unwrap();
        let signed_in = self.signed_in.load(Ordering::SeqCst);
        Box::pin(async move {
            if !signed_in {
                return Ok(None);
            }
            Ok(Some(Actor::User {
                id: 7,
                username: match role {
                    Role::Admin => "admin".to_owned(),
                    _ => "operator".to_owned(),
                },
                role,
            }))
        })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

pub fn admin() -> Actor {
    Actor::User {
        id: 7,
        username: "admin".to_owned(),
        role: Role::Admin,
    }
}

/// A clock that stands still until a test moves it, for the file tickets.
pub struct TestClock {
    start: Stamp,
    moved: Mutex<Duration>,
}

impl Default for TestClock {
    fn default() -> TestClock {
        TestClock {
            start: Stamp::now(),
            moved: Mutex::new(Duration::ZERO),
        }
    }
}

impl TestClock {
    pub fn advance(&self, by: Duration) {
        *self.moved.lock().unwrap() += by;
    }

    /// The wall time now, in Unix milliseconds.
    pub fn wall_ms(&self) -> i64 {
        let wall = self
            .now()
            .wall
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap();
        i64::try_from(wall.as_millis()).unwrap()
    }
}

impl Clock for TestClock {
    fn now(&self) -> Stamp {
        let moved = *self.moved.lock().unwrap();
        Stamp {
            wall: self.start.wall + moved,
            mono: self.start.mono + moved,
        }
    }
}

/// One sortie as the vehicle lists it.
#[derive(Clone)]
pub struct Listed {
    pub sortie: String,
    pub generation: u64,
    pub files: Vec<(String, Vec<u8>)>,
}

impl Listed {
    pub fn new(sortie: &str, generation: u64, files: &[(&str, &[u8])]) -> Self {
        Listed {
            sortie: sortie.to_owned(),
            generation,
            files: files
                .iter()
                .map(|(path, bytes)| ((*path).to_owned(), bytes.to_vec()))
                .collect(),
        }
    }

    fn offer(&self) -> OfferedSortie {
        let mut files: Vec<SortieFile> = self
            .files
            .iter()
            .map(|(path, bytes)| sortie_file(path, bytes))
            .collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        OfferedSortie {
            sortie: SortieId::parse(&self.sortie).unwrap(),
            generation: generation(self.generation),
            state: OfferState::Complete,
            end: EndReason::Disarm,
            armed_at_ms: Some(ARMED_AT),
            disarmed_at_ms: Some(DISARMED_AT),
            files,
        }
    }
}

/// Vehicle 3's companion. Each fetch first takes a permit when `paced` is set. A release waits on
/// `release_gate` and then answers released. `lists` counts the listings asked for.
#[derive(Clone)]
pub struct Companion {
    pub listed: Arc<Mutex<Vec<Listed>>>,
    pub lists: Arc<AtomicUsize>,
    pub paced: Arc<Mutex<Option<Arc<Semaphore>>>>,
    pub fail_at: Arc<Mutex<Option<u64>>>,
    pub fetched: Arc<Mutex<Vec<(String, u64)>>>,
    pub release_gate: Arc<Semaphore>,
}

impl Default for Companion {
    fn default() -> Self {
        Companion {
            listed: Arc::default(),
            lists: Arc::default(),
            paced: Arc::default(),
            fail_at: Arc::default(),
            fetched: Arc::default(),
            release_gate: Arc::new(Semaphore::new(0)),
        }
    }
}

impl Companion {
    pub fn list(&self, sorties: Vec<Listed>) {
        *self.listed.lock().unwrap() = sorties;
    }

    pub fn pace(&self) -> Arc<Semaphore> {
        let gate = Arc::new(Semaphore::new(0));
        *self.paced.lock().unwrap() = Some(Arc::clone(&gate));
        gate
    }

    pub fn unpace(&self) {
        let gate = self.paced.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.add_permits(1 << 20);
        }
    }

    pub fn fetched_paths(&self) -> Vec<String> {
        let mut paths: Vec<String> = self
            .fetched
            .lock()
            .unwrap()
            .iter()
            .map(|(path, _)| path.clone())
            .collect();
        paths.dedup();
        paths
    }
}

impl CompanionSortiesPort for Companion {
    fn list(&self, sysid: Sysid) -> BoxFuture<'_, CompanionListing> {
        self.lists.fetch_add(1, Ordering::SeqCst);
        let listed = self.listed.lock().unwrap().clone();
        Box::pin(async move {
            if sysid.get() != 3 {
                return CompanionListing::NotPaired;
            }
            let listing: Result<OfferedSorties, ListingError> = Ok(OfferedSorties {
                sorties: listed.iter().map(Listed::offer).collect(),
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
            {
                let mut fail_at = self.fail_at.lock().unwrap();
                if fail_at.is_some_and(|at| chunk.offset >= at) {
                    *fail_at = None;
                    return Err(ChunkError::Unreachable);
                }
            }
            self.fetched
                .lock()
                .unwrap()
                .push((chunk.path.clone(), chunk.offset));
            let listed = self.listed.lock().unwrap().clone();
            let bytes = listed
                .iter()
                .filter(|sortie| sortie.sortie == chunk.sortie.as_str())
                .flat_map(|sortie| sortie.files.iter())
                .find(|(path, bytes)| *path == chunk.path && sha_hex(bytes) == chunk.sha256)
                .map(|(_, bytes)| bytes.clone())
                .ok_or(ChunkError::SortieChanged)?;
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
        generation: NonZeroU64,
    ) -> BoxFuture<'_, Result<ReleaseAnswer, ReleaseCallError>> {
        Box::pin(async move {
            self.release_gate.acquire().await.unwrap().forget();
            Ok(ReleaseAnswer::Released {
                generation: Some(generation),
                already: false,
                reason: ops_records::release::SortieReleaseVehicleReason::ReleasedByGcs,
            })
        })
    }
}

pub struct Fleet(watch::Sender<FleetSnapshot>);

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
    /// Stamps every armed sample with the time of this read, as the vehicle actor keeps publishing.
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

    /// Each vehicle on a live link, last seen as given just now.
    pub fn put(&self, vehicles: &[(u8, Armed)]) {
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

/// The fleet as a job's start reads the vehicle's origin, which a test can hold mid-start.
pub struct StartHold {
    fleet: Arc<Fleet>,
    hold: Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
}

impl StartHold {
    /// Holds the next start after it took the sortie's slot, until the returned sender releases
    /// it. The start blocks its worker thread, so the test runs on a multi-thread runtime.
    pub fn hold(&self) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (reached, held) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        *self.hold.lock().unwrap() = Some((reached, released));
        (held, release)
    }
}

impl VehicleStates for StartHold {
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

/// The fleet as the archive check's guard reads it: the GCS fleet, except that from the
/// `block_from`-th guard ask on, until `clear()`, vehicle 3 reads armed. Only the check asks it.
pub struct CheckFleet {
    fleet: Arc<Fleet>,
    armed: Fleet,
    asks: AtomicUsize,
    block_from: Option<usize>,
    cleared: AtomicBool,
}

impl CheckFleet {
    /// How many times the check asked the guard.
    pub fn asks(&self) -> usize {
        self.asks.load(Ordering::SeqCst)
    }

    pub fn clear(&self) {
        self.cleared.store(true, Ordering::SeqCst);
    }
}

impl VehicleStates for CheckFleet {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.fleet.snapshot(sysid)
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        let ask = self.asks.fetch_add(1, Ordering::SeqCst) + 1;
        let blocked =
            self.block_from.is_some_and(|from| ask >= from) && !self.cleared.load(Ordering::SeqCst);
        if blocked {
            self.armed.put(&[(3, Armed::Armed)]);
            self.armed.subscribe()
        } else {
            self.fleet.subscribe()
        }
    }
}

/// Copies each line of the sortie's `channels/position.jsonl` into `lines`, and counts derives.
pub struct Lines {
    pub derives: Arc<Mutex<Vec<(String, u64)>>>,
}

impl DerivedStep for Lines {
    fn name(&self) -> &'static str {
        "lines"
    }

    fn version(&self) -> u32 {
        1
    }

    fn schema(&self) -> &'static str {
        "CREATE TABLE lines (device_id TEXT, sortie_id TEXT, generation INTEGER, n INTEGER, line TEXT)"
    }

    fn derive(&self, sortie: &IndexedSortie, dir: &Path) -> Result<CacheWrite, DeriveError> {
        let text = std::fs::read_to_string(dir.join("channels/position.jsonl"))
            .map_err(|error| DeriveError(error.to_string()))?;
        let lines: Vec<String> = text.lines().map(str::to_owned).collect();
        let key = sortie.row.key.clone();
        let at = sortie.row.generation.get();
        self.derives
            .lock()
            .unwrap()
            .push((key.sortie.as_str().to_owned(), at));
        Ok(Box::new(move |tx| {
            let (device, id) = (key.device.as_str(), key.sortie.as_str());
            tx.execute(
                "DELETE FROM lines WHERE device_id = ?1 AND sortie_id = ?2",
                params![device, id],
            )?;
            for (n, line) in lines.iter().enumerate() {
                tx.execute(
                    "INSERT INTO lines VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![device, id, at as i64, n as i64, line],
                )?;
            }
            Ok(())
        }))
    }

    fn forget(&self, tx: &Transaction<'_>, key: &SortieKey) -> Result<(), StoreError> {
        tx.execute(
            "DELETE FROM lines WHERE device_id = ?1 AND sortie_id = ?2",
            params![key.device.as_str(), key.sortie.as_str()],
        )?;
        Ok(())
    }
}

/// A pause the delete task meets right after its transaction committed.
struct Pause {
    reached: oneshot::Sender<SortieKey>,
    release: oneshot::Receiver<()>,
}

type PauseSlot = Arc<Mutex<Option<Pause>>>;

fn after_commit(slot: PauseSlot) -> AfterCommit {
    Arc::new(move |key| {
        let pause = slot.lock().unwrap().take();
        Box::pin(async move {
            if let Some(pause) = pause {
                let _ = pause.reached.send(key);
                let _ = pause.release.await;
            }
        })
    })
}

/// How a GCS starts.
#[derive(Clone)]
pub struct Options {
    pub hash_guard_every: u64,
    /// Registered sysids for the background guard.
    pub registered: Vec<u8>,
    /// Starts the cache filler.
    pub filler: bool,
    /// The check's guard blocks from this ask on (see [`CheckFleet`]).
    pub check_blocks_from: Option<usize>,
    /// The seed of this GCS's key, which signs its exports.
    pub seed: [u8; 32],
}

impl Default for Options {
    fn default() -> Self {
        Options {
            hash_guard_every: HASH_GUARD_EVERY,
            registered: Vec::new(),
            filler: true,
            check_blocks_from: None,
            seed: SEED_A,
        }
    }
}

pub struct Gcs {
    pub router: Router,
    pub store: Store,
    pub archive: Archive,
    pub fleet: Arc<Fleet>,
    /// What the retrievals read the vehicles through.
    pub vehicles: Arc<StartHold>,
    pub companion: Companion,
    pub retrievals: Retrievals,
    pub deletions: Deletions,
    pub checks: ArchiveChecks,
    pub filler: Option<FillerTask>,
    pub cache: SortieCache,
    pub recorder: Recorder,
    pub check_fleet: Arc<CheckFleet>,
    pub archives: SortieArchives,
    pub signer: Arc<TestSigner>,
    pub context: Arc<TestContext>,
    pub hooks: Arc<Hooks>,
    pub files: Files,
    /// The file tickets' clock.
    pub clock: Arc<TestClock>,
    /// `var/sortie-imports` of this GCS.
    pub staging: PathBuf,
    /// The free bytes every volume reports, 1 PiB until a test sets it.
    pub free_bytes: Arc<Mutex<u64>>,
    pub derives: Arc<Mutex<Vec<(String, u64)>>>,
    /// How many times `on_deleted` ran.
    pub deleted: watch::Receiver<usize>,
    /// `(method, path, assistant class)` of every mounted route.
    pub route_specs: Vec<(String, String, AssistantClass)>,
    role: Arc<Mutex<Role>>,
    signed_in: Arc<AtomicBool>,
    pause: PauseSlot,
    options: Options,
    pub dir: TempDir,
}

pub async fn open_store(dir: &Path) -> Store {
    let store = Store::open(&dir.join("gcs.db")).unwrap();
    store
        .migrate(&[
            simi_http::MIGRATIONS,
            ops_records::MIGRATIONS,
            simi_store::lineage::MIGRATIONS,
        ])
        .await
        .unwrap();
    store
}

pub async fn gcs() -> Gcs {
    gcs_with(Options::default()).await
}

pub async fn gcs_with(options: Options) -> Gcs {
    let dir = TempDir::new().unwrap();
    let store = open_store(dir.path()).await;
    open(dir, store, Companion::default(), options).await
}

async fn open(dir: TempDir, store: Store, companion: Companion, options: Options) -> Gcs {
    let archive = Archive::new(dir.path().join("sorties"));
    let fleet = Arc::new(Fleet(watch::channel(Arc::new(BTreeMap::new())).0));
    fleet.put(&[(3, Armed::Disarmed)]);
    let guard = ArmedGuard::new(fleet.clone(), Arc::new(SystemClock));
    let (counted, deleted) = watch::channel(0);
    let derives = Arc::new(Mutex::new(Vec::new()));
    let steps: Vec<Arc<dyn DerivedStep>> = vec![Arc::new(Lines {
        derives: Arc::clone(&derives),
    })];
    let cache = SortieCache::open(&dir.path().join(CACHE_FILE), &steps)
        .await
        .unwrap();
    let registered_ids: Vec<Sysid> = options
        .registered
        .iter()
        .map(|id| Sysid::new(*id).unwrap())
        .collect();
    let registered: ops_records::cache::Registered = Arc::new(move || registered_ids.clone());
    let filler = Filler {
        cache: cache.clone(),
        index: store.clone(),
        archive: archive.clone(),
        guard: guard.clone(),
        registered: Arc::clone(&registered),
        steps,
    }
    .spawn();
    let waker = filler.waker();
    let on_deleted_waker = filler.waker();
    let vehicles = Arc::new(StartHold {
        fleet: fleet.clone(),
        hold: Mutex::new(None),
    });
    let retrievals = Retrievals::open(RetrievalParts {
        store: store.clone(),
        archive: archive.clone(),
        guard: guard.clone(),
        vehicles: vehicles.clone(),
        listings: Arc::new(companion.clone()),
        files: Arc::new(companion.clone()),
        releases: Arc::new(companion.clone()),
        on_indexed: waker,
        on_deleted: Arc::new(move || {
            counted.send_modify(|count| *count += 1);
            on_deleted_waker();
        }),
        chunk_bytes: CHUNK,
    })
    .await
    .unwrap();
    let pause: PauseSlot = Arc::default();
    let deletions = Deletions::new(DeletionParts {
        retrievals: retrievals.clone(),
        release_readers: None,
        after_commit: Some(after_commit(Arc::clone(&pause))),
    });
    let recorder = Recorder::spawn(store.clone());
    let check_fleet = Arc::new(CheckFleet {
        fleet: fleet.clone(),
        armed: Fleet(watch::channel(Arc::new(BTreeMap::new())).0),
        asks: AtomicUsize::new(0),
        block_from: options.check_blocks_from,
        cleared: AtomicBool::new(false),
    });
    drop(guard);
    let checks = ArchiveChecks::new(CheckParts {
        retrievals: retrievals.clone(),
        guard: ArmedGuard::new(check_fleet.clone(), Arc::new(SystemClock)),
        registered,
        recorder: recorder.clone(),
        hash_guard_every: options.hash_guard_every,
        defer_recheck: Duration::from_millis(50),
    });
    let signer = Arc::new(TestSigner::from_seed(options.seed));
    let context = Arc::new(TestContext::default());
    let hooks = Arc::new(Hooks::default());
    let staging = dir.path().join(ops_records::archive_io::STAGING_DIR);
    let free_bytes = Arc::new(Mutex::new(1u64 << 50));
    let free = Arc::clone(&free_bytes);
    let archives = SortieArchives::open(ArchiveParts {
        retrievals: retrievals.clone(),
        signer: signer.clone(),
        context: context.clone(),
        staging: staging.clone(),
        software_version: "test".to_owned(),
        limits: TransferLimits::default(),
        free_space: Some(Arc::new(move |_: &Path| Some(*free.lock().unwrap()))),
        hooks: Some(hooks.clone()),
    })
    .await
    .unwrap();
    let (_, landing) = watch::channel(LandingBook::new());
    let sorties = Sorties::new(store.clone(), Arc::new(companion.clone()), landing);
    let clock = Arc::new(TestClock::default());
    let files = Files::new(store.clone(), archive.clone(), clock.clone());
    let role = Arc::new(Mutex::new(Role::Admin));
    let signed_in = Arc::new(AtomicBool::new(true));
    let api = Api::new(ApiContext::new(
        store.clone(),
        Arc::new(Session {
            role: Arc::clone(&role),
            signed_in: Arc::clone(&signed_in),
        }),
    ))
    .nest(PREFIX, ops_records::retrieval_routes(retrievals.clone()))
    .nest(PREFIX, ops_records::release_routes(retrievals.clone()))
    .nest(PREFIX, ops_records::sortie_routes(sorties))
    .nest(PREFIX, ops_records::deletion_routes(deletions.clone()))
    .nest(PREFIX, ops_records::archive_check_routes(checks.clone()))
    .nest(PREFIX, ops_records::cache_routes(filler.handle()))
    .nest(PREFIX, ops_records::archive_routes(archives.clone()))
    .nest(
        PREFIX,
        ops_records::lineage_routes(store.clone(), context.clone()),
    )
    .nest(PREFIX, ops_records::routes(store.clone()))
    .nest(PREFIX, ops_records::file_routes(files.clone()));
    let route_specs = api
        .routes()
        .map(|info| (info.method.to_string(), info.path.clone(), info.assistant))
        .collect();
    let (router, _) = api.into_parts();
    let filler = if options.filler {
        Some(filler)
    } else {
        filler.stop().await;
        None
    };
    Gcs {
        router,
        store,
        archive,
        fleet,
        vehicles,
        companion,
        retrievals,
        deletions,
        checks,
        filler,
        cache,
        recorder,
        check_fleet,
        archives,
        signer,
        context,
        hooks,
        files,
        clock,
        staging,
        free_bytes,
        derives,
        deleted,
        route_specs,
        role,
        signed_in,
        pause,
        options,
        dir,
    }
}

impl Gcs {
    /// Stops every task as a shutdown does, then opens the GCS again on the same store and archive.
    pub async fn restart(self) -> Gcs {
        self.retrievals.stop().await;
        if let Some(filler) = self.filler {
            filler.stop().await;
        }
        self.recorder.flush().await;
        self.cache.clone().close().await.unwrap();
        open(self.dir, self.store, self.companion, self.options).await
    }

    pub fn act_as(&self, role: Role) {
        *self.role.lock().unwrap() = role;
    }

    /// Requests carry no session until `sign_in`.
    pub fn sign_out(&self) {
        self.signed_in.store(false, Ordering::SeqCst);
    }

    pub fn sign_in(&self) {
        self.signed_in.store(true, Ordering::SeqCst);
    }

    /// Arms a pause for the next delete task after its commit. The first receiver resolves when
    /// the task reached it; sending on the second lets it go on.
    pub fn pause_after_commit(&self) -> (oneshot::Receiver<SortieKey>, oneshot::Sender<()>) {
        let (reached, at) = oneshot::channel();
        let (release, released) = oneshot::channel();
        *self.pause.lock().unwrap() = Some(Pause {
            reached,
            release: released,
        });
        (at, release)
    }

    pub async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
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
        let bytes = axum::body::to_bytes(response.into_body(), 64 << 20)
            .await
            .unwrap();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)))
        };
        (status, value)
    }

    /// The request on its own task, so a test can drop it midway or run it beside another.
    pub fn call_detached(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> JoinHandle<(StatusCode, Value)> {
        let router = self.router.clone();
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
        let request = request.body(body).unwrap();
        tokio::spawn(async move {
            let response = router.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 64 << 20)
                .await
                .unwrap();
            (
                status,
                serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            )
        })
    }

    /// The assistant class of the route at `method` and `path`.
    pub fn assistant_class(&self, method: &str, path: &str) -> AssistantClass {
        self.route_specs
            .iter()
            .find(|(m, p, _)| m.eq_ignore_ascii_case(method) && p.ends_with(path))
            .map(|(_, _, class)| *class)
            .unwrap_or_else(|| panic!("{method} {path} mounted: {:?}", self.route_specs))
    }

    /// `DELETE /sorties/{DEVICE}/{sortie}` with `body`.
    pub async fn delete(&self, sortie: &str, body: Value) -> (StatusCode, Value) {
        self.call("DELETE", &format!("/sorties/{DEVICE}/{sortie}"), Some(body))
            .await
    }

    pub async fn delete_batch(&self, body: Value) -> (StatusCode, Value) {
        self.call("POST", "/sorties/delete", Some(body)).await
    }

    pub fn generation_dir(&self, key: &SortieKey, at: u64) -> PathBuf {
        self.archive.generation_dir(key, generation(at))
    }

    pub fn sortie_dir(&self, key: &SortieKey) -> PathBuf {
        self.archive.sortie_dir(key)
    }

    pub fn mark_restored(&self) {
        std::fs::create_dir_all(self.archive.root()).unwrap();
        std::fs::write(self.archive.root().join(RESTORED_MARKER), b"").unwrap();
    }

    /// Writes `files` into the sortie's generation directory and indexes them there for sysid 3,
    /// as a retrieval commit would.
    pub async fn hold(&self, sortie: &str, at: u64, files: &[(&str, &[u8])]) -> SortieKey {
        let key = key(sortie);
        self.hold_row(key.clone(), at, files, |row| row).await;
        key
    }

    /// As [`Gcs::hold`], with the row changed by `edit` before it is written.
    pub async fn hold_row(
        &self,
        key: SortieKey,
        at: u64,
        files: &[(&str, &[u8])],
        edit: impl FnOnce(SortieIndexRow) -> SortieIndexRow,
    ) {
        self.write_files(&key, at, files);
        let mut indexed: Vec<SortieFile> = files
            .iter()
            .map(|(path, bytes)| sortie_file(path, bytes))
            .collect();
        indexed.sort_by(|a, b| a.path.cmp(&b.path));
        let sortie = IndexedSortie {
            row: edit(SortieIndexRow {
                key,
                generation: generation(at),
                origin: RecordOrigin::Real,
                sysid: Sysid::new(3),
                armed_at_ms: Some(ARMED_AT),
                disarmed_at_ms: Some(DISARMED_AT),
                end: EndReason::Disarm,
                holding: Holding::All,
                archive: ArchiveState::Ok,
            }),
            files: indexed,
        };
        self.put_row(sortie, now_ms()).await;
    }

    /// Indexes `sortie` as written at `indexed_at`, without touching the files.
    pub async fn put_row(&self, sortie: IndexedSortie, indexed_at: i64) {
        self.store
            .write(Durability::Normal, move |tx| {
                index::put(tx, &sortie, indexed_at)
            })
            .await
            .unwrap();
    }

    pub fn write_files(&self, key: &SortieKey, at: u64, files: &[(&str, &[u8])]) {
        let dir = self.generation_dir(key, at);
        for (path, bytes) in files {
            let file = dir.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, bytes).unwrap();
        }
    }

    pub async fn held(&self, key: &SortieKey) -> Option<IndexedSortie> {
        let key = key.clone();
        self.store
            .read(move |conn| index::get(conn, &key))
            .await
            .unwrap()
    }

    pub async fn file_rows(&self, key: &SortieKey) -> i64 {
        let key = key.clone();
        self.store
            .read(move |conn| {
                Ok::<_, StoreError>(conn.query_row(
                    "SELECT COUNT(*) FROM sortie_files WHERE device_id = ?1 AND sortie_id = ?2",
                    params![key.device.as_str(), key.sortie.as_str()],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap()
    }

    /// The key's tombstones, oldest first, as JSON objects of their columns.
    pub async fn tombstones(&self, key: &SortieKey) -> Vec<Value> {
        let key = key.clone();
        self.store
            .read(move |conn| {
                let mut rows = conn.prepare(
                    "SELECT generation, sysid, origin, file_count, bytes, release_state,
                         last_copy_confirmed, cancelled_jobs_json, reason, deleted_by, deleted_at_ms
                     FROM sortie_deletions WHERE device_id = ?1 AND sortie_id = ?2 ORDER BY id",
                )?;
                let read = rows
                    .query_map(params![key.device.as_str(), key.sortie.as_str()], |row| {
                        Ok(json!({
                            "generation": row.get::<_, i64>(0)?,
                            "sysid": row.get::<_, Option<i64>>(1)?,
                            "origin": row.get::<_, String>(2)?,
                            "file_count": row.get::<_, i64>(3)?,
                            "bytes": row.get::<_, i64>(4)?,
                            "release_state": row.get::<_, Option<String>>(5)?,
                            "last_copy_confirmed": row.get::<_, i64>(6)?,
                            "cancelled_jobs": serde_json::from_str::<Value>(&row.get::<_, String>(7)?).unwrap(),
                            "reason": row.get::<_, String>(8)?,
                            "deleted_by": row.get::<_, String>(9)?,
                            "deleted_at_ms": row.get::<_, i64>(10)?,
                        }))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(read)
            })
            .await
            .unwrap()
    }

    /// `result` of every audit row of `kind`, oldest first.
    pub async fn audit_results(&self, kind: &str) -> Vec<String> {
        let kind = kind.to_owned();
        self.store
            .read(move |conn| {
                let mut rows =
                    conn.prepare("SELECT result FROM audit_events WHERE kind = ?1 ORDER BY id")?;
                let read = rows
                    .query_map([kind], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<String>, _>>()?;
                Ok::<_, StoreError>(read)
            })
            .await
            .unwrap()
    }

    pub async fn all_tombstones(&self) -> i64 {
        self.store
            .read(|conn| {
                Ok::<_, StoreError>(conn.query_row(
                    "SELECT COUNT(*) FROM sortie_deletions",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap()
    }

    /// `(kind, params)` of every audit row of `kind`, oldest first.
    pub async fn audits(&self, kind: &str) -> Vec<Value> {
        let kind = kind.to_owned();
        self.store
            .read(move |conn| {
                let mut rows = conn
                    .prepare("SELECT params_json FROM audit_events WHERE kind = ?1 ORDER BY id")?;
                let read = rows
                    .query_map([kind], |row| row.get::<_, String>(0))?
                    .map(|row| row.map(|text| serde_json::from_str(&text).unwrap()))
                    .collect::<Result<Vec<Value>, _>>()?;
                Ok::<_, StoreError>(read)
            })
            .await
            .unwrap()
    }

    pub async fn audit_count(&self) -> i64 {
        self.store
            .read(|conn| {
                Ok::<_, StoreError>(conn.query_row(
                    "SELECT COUNT(*) FROM audit_events",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap()
    }

    /// Inserts a job row of `sortie` for vehicle 3 at `at` in `state`, with `files` as its list.
    pub async fn insert_job(
        &self,
        sortie: &str,
        at: u64,
        state: &'static str,
        reason: Option<&'static str>,
        files: &[(&str, &[u8])],
    ) -> i64 {
        let sortie = sortie.to_owned();
        let files: Vec<SortieFile> = files
            .iter()
            .map(|(path, bytes)| sortie_file(path, bytes))
            .collect();
        let now = now_ms();
        self.store
            .write(Durability::Normal, move |tx| {
                let total: u64 = files.iter().map(|file| file.bytes).sum();
                tx.execute(
                    "INSERT INTO retrieval_jobs (device_id, sortie_id, sysid, generation, origin,
                         end_reason, holding, files_json, total_bytes, state, reason, trigger,
                         created_at_ms, updated_at_ms)
                     VALUES (?1, ?2, 3, ?3, 'real', 'disarm', 'all', ?4, ?5, ?6, ?7, 'manual', ?8, ?8)",
                    params![
                        DEVICE,
                        sortie,
                        at as i64,
                        serde_json::to_string(&files).unwrap(),
                        total as i64,
                        state,
                        reason,
                        now,
                    ],
                )?;
                Ok::<_, StoreError>(tx.last_insert_rowid())
            })
            .await
            .unwrap()
    }

    /// `(state, reason)` of a stored job.
    pub async fn job_state(&self, id: i64) -> (String, Option<String>) {
        self.store
            .read(move |conn| {
                Ok::<_, StoreError>(conn.query_row(
                    "SELECT state, reason FROM retrieval_jobs WHERE id = ?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?)
            })
            .await
            .unwrap()
    }

    /// The job as `GET /retrievals` lists it.
    pub async fn listed_job(&self, id: i64) -> Value {
        let (status, page) = self.call("GET", "/retrievals", None).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        page["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|job| job["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("job {id} listed in {page}"))
    }

    /// A release row of the sortie at `at` in `state`, as an earlier attempt left it.
    pub async fn insert_release(&self, sortie: &str, at: u64, state: &'static str) {
        let sortie = sortie.to_owned();
        let now = now_ms();
        self.store
            .write(Durability::Normal, move |tx| {
                let attempt: i64 = tx.query_row(
                    "SELECT COUNT(*) + 1 FROM sortie_releases
                         WHERE device_id = ?1 AND sortie_id = ?2 AND generation = ?3",
                    params![DEVICE, sortie, at as i64],
                    |row| row.get(0),
                )?;
                let reason = match state {
                    "unknown" => Some("answer_lost"),
                    "refused" => Some("log_pending"),
                    _ => None,
                };
                let vehicle_reason = (state == "released").then_some("released_by_gcs");
                tx.execute(
                    "INSERT INTO sortie_releases (device_id, sortie_id, generation, sysid, state,
                         reason, vehicle_reason, file_count, total_bytes, attempt, requested_by,
                         requested_at_ms, answered_at_ms)
                     VALUES (?1, ?2, ?3, 3, ?4, ?5, ?6, 3, 10, ?7, 'user:7', ?8, ?8)",
                    params![
                        DEVICE,
                        sortie,
                        at as i64,
                        state,
                        reason,
                        vehicle_reason,
                        attempt,
                        now
                    ],
                )?;
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
    }

    /// A start of `sortie` by the session, retried while the sortie's last task finishes.
    pub async fn start(&self, sortie: &str) -> (StatusCode, Value) {
        for _ in 0..500 {
            let (status, body) = self
                .call(
                    "POST",
                    "/vehicles/3/retrievals",
                    Some(json!({"sortie_id": sortie})),
                )
                .await;
            if body["code"] != "retrieval_in_progress" {
                return (status, body);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the sortie's last task never finished");
    }

    /// Polls `GET /retrievals` until job `id` is in `state`.
    pub async fn until_job(&self, id: i64, state: &str) -> Value {
        let mut last = Value::Null;
        for _ in 0..500 {
            last = self.listed_job(id).await;
            if last["state"] == state {
                return last;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("job {id} never reached {state}: {last}");
    }

    /// Polls until `path` no longer exists.
    pub async fn until_gone(&self, path: &Path) {
        for _ in 0..500 {
            if !path.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{} was never removed", path.display());
    }

    /// `on_deleted` ran at least `count` times.
    pub async fn until_deleted(&self, count: usize) {
        let mut deleted = self.deleted.clone();
        tokio::time::timeout(
            Duration::from_secs(5),
            deleted.wait_for(|seen| *seen >= count),
        )
        .await
        .expect("on_deleted never ran")
        .expect("the retrievals hold the sender");
    }

    /// Polls `GET /archive/check` until the check is no longer running or deferred.
    pub async fn until_check_ends(&self) -> Value {
        let mut last = Value::Null;
        for _ in 0..1000 {
            let (status, view) = self.call("GET", "/archive/check", None).await;
            assert_eq!(status, StatusCode::OK, "{view}");
            last = view["check"].clone();
            if !last.is_null() && last["state"] != "running" && last["state"] != "deferred" {
                return last;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the check never ended: {last}");
    }

    /// Starts a check with `body` and waits for its end.
    pub async fn check(&self, body: Value) -> Value {
        let (status, started) = self.call("POST", "/archive/check", Some(body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{started}");
        self.until_check_ends().await
    }

    pub async fn full_check(&self) -> Value {
        self.check(json!({"depth": "full"})).await
    }

    /// The sortie's `archive_state` as stored.
    pub async fn archive_state(&self, key: &SortieKey) -> Option<ArchiveState> {
        self.held(key).await.map(|held| held.row.archive)
    }

    /// `(sortie, line)` of every cached line, in key and line order.
    pub async fn cached_lines(&self) -> Vec<(String, i64, String)> {
        self.cache
            .store()
            .read(|conn| {
                let mut rows = conn.prepare(
                    "SELECT sortie_id, generation, line FROM lines ORDER BY device_id, sortie_id, n",
                )?;
                let read = rows
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(read)
            })
            .await
            .unwrap()
    }

    /// Polls the cache until `done` holds for its lines.
    pub async fn until_cached(
        &self,
        what: &str,
        done: impl Fn(&[(String, i64, String)]) -> bool,
    ) -> Vec<(String, i64, String)> {
        let mut last = Vec::new();
        for _ in 0..1000 {
            last = self.cached_lines().await;
            if done(&last) {
                return last;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{what}: lines {last:?}");
    }

    /// Every gcs_events row of `kind`, as params.
    pub async fn events(&self, kind: &str) -> Vec<Value> {
        self.recorder.flush().await;
        let kind = kind.to_owned();
        self.store
            .read(move |conn| {
                let mut rows =
                    conn.prepare("SELECT params_json FROM gcs_events WHERE kind = ?1 ORDER BY id")?;
                let read = rows
                    .query_map([kind], |row| row.get::<_, String>(0))?
                    .map(|row| row.map(|text| serde_json::from_str(&text).unwrap()))
                    .collect::<Result<Vec<Value>, _>>()?;
                Ok::<_, StoreError>(read)
            })
            .await
            .unwrap()
    }

    /// Runs `sql` in a write, as a test trigger or a seeded bad row.
    pub async fn exec(&self, sql: &'static str) {
        self.store
            .write(Durability::Normal, move |tx| {
                tx.execute_batch(sql)?;
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
    }

    /// Seeds a `holding` value this build cannot read on the sortie's row.
    pub async fn corrupt_holding(&self, sortie: &str) {
        let sortie = sortie.to_owned();
        self.store
            .write(Durability::Normal, move |tx| {
                tx.execute_batch("PRAGMA ignore_check_constraints = ON")?;
                tx.execute(
                    "UPDATE sorties SET holding = 'most' WHERE device_id = ?1 AND sortie_id = ?2",
                    params![DEVICE, sortie],
                )?;
                tx.execute_batch("PRAGMA ignore_check_constraints = OFF")?;
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
    }
}

/// The key of the GCS most tests start, and of another GCS.
pub const SEED_A: [u8; 32] = [0xa1; 32];
pub const SEED_B: [u8; 32] = [0xb2; 32];

/// A GCS key loaded from a seed, signing through `GcsIdentity::sign_record` as the product does.
pub struct TestSigner {
    pub identity: GcsIdentity,
    pub certificate: Vec<u8>,
    _dir: TempDir,
}

impl TestSigner {
    pub fn from_seed(seed: [u8; 32]) -> TestSigner {
        use base64::Engine as _;
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("gcs-identity.key");
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(seed);
        std::fs::write(&path, format!("{encoded}\n")).unwrap();
        let (identity, _) = GcsIdentity::load_or_create(&path).unwrap();
        let certificate = identity.tls_certificate().as_ref().to_vec();
        TestSigner {
            identity,
            certificate,
            _dir: dir,
        }
    }

    /// sha256 of the certificate DER, lowercase hex.
    pub fn fingerprint(&self) -> String {
        sha_hex(&self.certificate)
    }
}

impl ArchiveSigner for TestSigner {
    fn gcs_id(&self) -> String {
        self.identity.gcs_id().to_owned()
    }

    fn certificate_der(&self) -> Vec<u8> {
        self.certificate.clone()
    }

    fn sign_manifest(&self, manifest: &[u8]) -> [u8; 64] {
        self.identity
            .sign_record(RecordDomain::SortieArchiveV1, manifest)
    }
}

/// The cameras and flown plan this GCS's fleet knows, as a test sets them.
pub struct TestContext {
    pub cameras: Mutex<Option<Vec<ArchivedCamera>>>,
    /// The flown plan of any window `plans` does not name.
    pub plan: Mutex<FlownPlanAnswer>,
    /// The flown plan of one `(sysid, armed_at_ms, disarmed_at_ms)` window.
    pub plans: Mutex<HashMap<(u8, i64, i64), FlownPlanAnswer>>,
    /// Every window `flown_plan` was asked about, in order.
    pub asked: Mutex<Vec<(u8, i64, i64)>>,
}

impl Default for TestContext {
    fn default() -> Self {
        TestContext {
            cameras: Mutex::new(Some(vec![ArchivedCamera {
                station: "gimbal-1".to_owned(),
                component: 100,
                part_id: "sony__ilx-lr1".to_owned(),
                revision: 1,
                spec: json!({"kind": "camera"}),
            }])),
            plan: Mutex::new(FlownPlanAnswer::Unavailable),
            plans: Mutex::new(HashMap::new()),
            asked: Mutex::new(Vec::new()),
        }
    }
}

impl ContextPort for TestContext {
    fn cameras(&self, _: Sysid) -> BoxFuture<'_, Option<Vec<ArchivedCamera>>> {
        let cameras = self.cameras.lock().unwrap().clone();
        Box::pin(async move { cameras })
    }

    fn flown_plan(
        &self,
        sysid: Sysid,
        armed: i64,
        disarmed: i64,
    ) -> BoxFuture<'_, FlownPlanAnswer> {
        let window = (sysid.get(), armed, disarmed);
        self.asked.lock().unwrap().push(window);
        let plan = match self.plans.lock().unwrap().get(&window) {
            Some(plan) => plan.clone(),
            None => self.plan.lock().unwrap().clone(),
        };
        Box::pin(async move { plan })
    }
}

/// How a held point lets go: when the test sends, or never, as a process that died there.
pub enum Release {
    Gate(oneshot::Receiver<()>),
    Never,
}

/// One armed pause: the first sender resolves when the task reached it.
pub struct Hold {
    reached: oneshot::Sender<()>,
    release: Release,
}

impl Hold {
    fn wait(self) -> BoxFuture<'static, ()> {
        let _ = self.reached.send(());
        Box::pin(async move {
            match self.release {
                Release::Gate(release) => {
                    let _ = release.await;
                }
                Release::Never => std::future::pending::<()>().await,
            }
        })
    }
}

/// The archive test points. Each armed pause is taken by the first task that meets it.
pub struct Hooks {
    /// A pause before the export entry whose name ends with the string.
    export_pause: Mutex<Option<(String, Hold)>>,
    exports_ended: watch::Sender<usize>,
    upload_pause: Mutex<Option<Hold>>,
    commit_pause: Mutex<Option<Hold>>,
    /// Staging writes of entries whose name ends with the string fail as on a full disk.
    failing_write: Mutex<Option<String>>,
}

impl Default for Hooks {
    fn default() -> Self {
        Hooks {
            export_pause: Mutex::default(),
            exports_ended: watch::channel(0).0,
            upload_pause: Mutex::default(),
            commit_pause: Mutex::default(),
            failing_write: Mutex::default(),
        }
    }
}

fn hold(release: Release) -> (Hold, oneshot::Receiver<()>) {
    let (reached, at) = oneshot::channel();
    (Hold { reached, release }, at)
}

impl Hooks {
    /// Pauses the next export before the entry whose name ends with `suffix`. The receiver
    /// resolves when it got there; sending on the sender lets it go on.
    pub fn pause_export_at(&self, suffix: &str) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (release, released) = oneshot::channel();
        let (held, at) = hold(Release::Gate(released));
        *self.export_pause.lock().unwrap() = Some((suffix.to_owned(), held));
        (at, release)
    }

    /// Waits until `count` export streams ended.
    pub async fn until_exports_ended(&self, count: usize) {
        let mut ended = self.exports_ended.subscribe();
        ended
            .wait_for(|seen| *seen >= count)
            .await
            .expect("the hooks hold the sender");
    }

    pub fn exports_ended(&self) -> usize {
        *self.exports_ended.borrow()
    }

    /// The next import stops for good once its upload is in staging, as a process that died.
    pub fn die_after_upload(&self) -> oneshot::Receiver<()> {
        let (held, at) = hold(Release::Never);
        *self.upload_pause.lock().unwrap() = Some(held);
        at
    }

    /// The next import stops for good after its first sortie's files moved, before that commit.
    pub fn die_before_commit(&self) -> oneshot::Receiver<()> {
        let (held, at) = hold(Release::Never);
        *self.commit_pause.lock().unwrap() = Some(held);
        at
    }

    pub fn fail_staging_writes_of(&self, suffix: &str) {
        *self.failing_write.lock().unwrap() = Some(suffix.to_owned());
    }
}

impl ArchiveHooks for Hooks {
    fn before_export_entry(&self, name: &str) -> BoxFuture<'static, ()> {
        let mut pause = self.export_pause.lock().unwrap();
        match pause.take() {
            Some((suffix, held)) if name.ends_with(&suffix) => held.wait(),
            other => {
                *pause = other;
                Box::pin(async {})
            }
        }
    }

    fn export_ended(&self) {
        self.exports_ended.send_modify(|count| *count += 1);
    }

    fn after_upload(&self) -> BoxFuture<'static, ()> {
        match self.upload_pause.lock().unwrap().take() {
            Some(held) => held.wait(),
            None => Box::pin(async {}),
        }
    }

    fn before_import_commit(&self, _: &SortieKey) -> BoxFuture<'static, ()> {
        match self.commit_pause.lock().unwrap().take() {
            Some(held) => held.wait(),
            None => Box::pin(async {}),
        }
    }

    fn staging_write(&self, name: &str) -> std::io::Result<()> {
        match self.failing_write.lock().unwrap().as_deref() {
            Some(suffix) if name.ends_with(suffix) => Err(std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                "the test filled the disk",
            )),
            _ => Ok(()),
        }
    }
}

/// Every path under `dir`, relative and `/`-separated, sorted. Empty when `dir` is missing.
pub fn tree(dir: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, found: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            found.push(relative);
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                walk(root, &path, found);
            }
        }
    }
    let mut found = Vec::new();
    walk(dir, dir, &mut found);
    found.sort();
    found
}

/// The paths of a check's orphans, sorted.
pub fn orphan_paths(check: &Value) -> Vec<String> {
    let mut paths: Vec<String> = check["orphans"]
        .as_array()
        .unwrap_or_else(|| panic!("orphans in {check}"))
        .iter()
        .map(|orphan| orphan["path"].as_str().unwrap().to_owned())
        .collect();
    paths.sort();
    paths
}

/// The orphan entry at `path` in a check.
pub fn orphan<'a>(check: &'a Value, path: &str) -> &'a Value {
    check["orphans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|orphan| orphan["path"] == path)
        .unwrap_or_else(|| panic!("{path} listed as an orphan in {check}"))
}

/// The problem entry for `sortie` in a check.
pub fn problem<'a>(check: &'a Value, sortie: &str) -> &'a Value {
    check["problems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|problem| problem["sortie_id"] == sortie)
        .unwrap_or_else(|| panic!("{sortie} listed as a problem in {check}"))
}

/// The relative archive path of a sortie's generation directory.
pub fn generation_path(sortie: &str, at: u64) -> String {
    format!("{DEVICE}/{sortie}/g{at}")
}
