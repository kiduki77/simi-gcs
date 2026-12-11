//! Auto retrieval after landing (spec REC-19): how the watcher sees a landing, when it lists the
//! companion, what it takes, and how it yields to a person, to a release and to a stop.
//!
//! Most tests run on tokio's paused clock with auto-advance held off for the whole test (`freeze`).
//! The store writes on its own thread, which tokio does not count as work, so auto-advance would
//! jump to the watcher's next check while a write is still in flight. Here time moves only through
//! `Gcs::advance_to`, and a check runs at the exact instant the test moves the clock to.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use ops_api::{
    Armed, ArmedBasis, ArmedGuard, Availabilities, Availability, BoardId, FleetSnapshot, Fresh,
    IdentityState, LinkEpoch, LinkId, LinkState, Priority, RouteSummary, Stamp, Sysid, SystemClock,
    VehicleOrigin, VehicleSnapshot, VehicleStates,
};
use ops_records::RecordOrigin;
use ops_records::auto::{ArmedSignal, AutoParts, AutoRetrieval, JUDGMENT_ROLES, LandingRetrieval};
use ops_records::index::{
    self, Archive, ArchiveState, DeviceId, EndReason, Holding, IndexedSortie, SortieFile, SortieId,
    SortieIndexRow, SortieKey,
};
use ops_records::listing::{
    CompanionListing, CompanionSortiesPort, ListingError, OfferRejection, OfferState,
    OfferedSortie, OfferedSorties, RejectedOffer,
};
use ops_records::release::{
    CompanionReleasePort, ReleaseAnswer, ReleaseCallError, SortieReleaseVehicleReason,
};
use ops_records::retrieval::{
    ChunkError, ChunkRequest, CompanionFilesPort, RetrievalBook, RetrievalParts, RetrievalState,
    RetrievalTrigger, Retrievals,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::rusqlite::params;
use simi_store::{Durability, Store, StoreError};
use tempfile::TempDir;
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::time::Instant;
use tower::ServiceExt;

const PREFIX: &str = "/api/ops/v1";
const DEVICE: &str = "dx-0123456789ABCDEF";
const OTHER_DEVICE: &str = "dx-FEDCBA9876543210";
const CHUNK: u64 = 4;
/// Seconds after the landing at which the watcher lists the companion (design section 5).
const SCHEDULE: [u64; 10] = [5, 15, 30, 60, 120, 240, 480, 900, 1500, 2100];
/// Seconds after the landing, well past the last check.
const AFTER: u64 = 2400;
/// Listed bytes no archive volume has free.
const HUGE: u64 = 1 << 60;

/// On the vehicle before the flight.
const OLD: &str = "3-20261207T090000Z";
const S1: &str = "3-20261208T101500Z";
const S2: &str = "3-20261208T111500Z";
const S3: &str = "3-20261208T121500Z";

const JUDGMENT: [(&str, &str); 6] = [
    ("events.jsonl", "events"),
    ("channels/position.jsonl", "channel"),
    ("channels/position.idx", "channel_index"),
    ("photo_metrics.jsonl", "photo_metrics"),
    ("thumbs/0001.jpg", "thumbnail"),
    ("detections.jsonl", "detections"),
];
const OTHERS: [(&str, &str); 5] = [
    ("photos/0001.jpg", "capture"),
    ("video/0001.mp4", "video"),
    ("logs/fc.bin", "fc_flight_log"),
    ("logs/flight.tlog", "tlog"),
    ("raw/imu.bin", "raw_sensor"),
];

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

fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn sysid() -> Sysid {
    Sysid::new(3).unwrap()
}

fn key(sortie: &str) -> SortieKey {
    SortieKey {
        device: DeviceId::parse(DEVICE).unwrap(),
        sortie: SortieId::parse(sortie).unwrap(),
    }
}

fn secs(list: &[u64]) -> Vec<Duration> {
    list.iter().map(|s| Duration::from_secs(*s)).collect()
}

fn sec(s: u64) -> Duration {
    Duration::from_secs(s)
}

/// A file the vehicle lists and the bytes it serves for it.
#[derive(Clone)]
struct File {
    path: String,
    role: String,
    bytes: Vec<u8>,
    /// The size the listing claims, when it is not the served size.
    listed_bytes: Option<u64>,
}

impl File {
    fn listed(&self) -> SortieFile {
        SortieFile {
            path: self.path.clone(),
            role: self.role.clone(),
            sha256: sha_hex(&self.bytes),
            bytes: self.listed_bytes.unwrap_or(self.bytes.len() as u64),
        }
    }
}

fn file(path: &str, role: &str, content: &str) -> File {
    File {
        path: path.to_owned(),
        role: role.to_owned(),
        bytes: content.as_bytes().to_vec(),
        listed_bytes: None,
    }
}

fn judgment(tag: &str) -> Vec<File> {
    JUDGMENT
        .iter()
        .map(|(path, role)| file(path, role, &format!("{tag} {path}")))
        .collect()
}

fn others(tag: &str) -> Vec<File> {
    OTHERS
        .iter()
        .map(|(path, role)| file(path, role, &format!("{tag} {path}")))
        .collect()
}

/// One judgment file, several chunks long.
fn events(tag: &str) -> Vec<File> {
    vec![file(
        "events.jsonl",
        "events",
        &format!("{tag} events, several chunks long"),
    )]
}

fn capture(tag: &str) -> Vec<File> {
    vec![file("photos/0001.jpg", "capture", &format!("{tag} jpeg"))]
}

/// A judgment file whose listed size no volume can hold, so every take of it is refused for space.
fn huge_events(tag: &str) -> Vec<File> {
    let mut files = events(tag);
    files[0].listed_bytes = Some(HUGE);
    files
}

fn judgment_paths() -> Vec<String> {
    let mut paths: Vec<String> = JUDGMENT
        .iter()
        .map(|(path, _)| (*path).to_owned())
        .collect();
    paths.sort();
    paths
}

#[derive(Clone)]
struct Offer {
    sortie: String,
    generation: u64,
    state: OfferState,
    files: Vec<File>,
}

fn offer(sortie: &str, generation: u64, state: OfferState, files: Vec<File>) -> Offer {
    Offer {
        sortie: sortie.to_owned(),
        generation,
        state,
        files,
    }
}

impl Offer {
    fn offered(&self) -> OfferedSortie {
        OfferedSortie {
            sortie: SortieId::parse(&self.sortie).unwrap(),
            generation: NonZeroU64::new(self.generation).unwrap(),
            state: self.state,
            end: EndReason::Disarm,
            armed_at_ms: None,
            disarmed_at_ms: None,
            files: self.files.iter().map(File::listed).collect(),
        }
    }
}

#[derive(Clone)]
enum Pairing {
    Paired(&'static str),
    NotPaired,
    /// Paired to [`DEVICE`], and its listing does not read.
    Failing(ListingError),
}

/// What the companion offers.
#[derive(Clone)]
struct Shelf {
    pairing: Pairing,
    offers: Vec<Offer>,
    rejected: Vec<RejectedOffer>,
}

impl Shelf {
    fn with(offers: Vec<Offer>) -> Self {
        Shelf {
            pairing: Pairing::Paired(DEVICE),
            offers,
            rejected: Vec::new(),
        }
    }

    fn old() -> Self {
        Shelf::with(vec![offer(OLD, 1, OfferState::Complete, events("old"))])
    }

    /// Puts `offer` in place of the sortie's current one, or adds it.
    fn put(&mut self, offer: Offer) {
        match self.offers.iter_mut().find(|o| o.sortie == offer.sortie) {
            Some(slot) => *slot = offer,
            None => self.offers.push(offer),
        }
    }

    fn remove(&mut self, sortie: &str) {
        self.offers.retain(|o| o.sortie != sortie);
    }
}

type Gate = Arc<Mutex<Option<Arc<Semaphore>>>>;

/// The companion as the listing, chunk and release ports see it. The watcher's listings and the
/// retrievals' listings (manual starts and releases) are logged and gated apart.
#[derive(Clone)]
struct Companion {
    shelf: Arc<Mutex<Shelf>>,
    /// When the watcher asked for each listing.
    auto_calls: Arc<Mutex<Vec<Instant>>>,
    auto_gate: Gate,
    gcs_calls: Arc<AtomicUsize>,
    gcs_gate: Gate,
    /// `(sortie, path, offset)` of every chunk asked for.
    fetched: Arc<Mutex<Vec<(String, String, u64)>>>,
    paced: Gate,
    /// Fails one chunk of the path at or past the offset as unreachable.
    fail: Arc<Mutex<Option<(String, u64)>>>,
}

impl Companion {
    fn new(shelf: Shelf) -> Self {
        Companion {
            shelf: Arc::new(Mutex::new(shelf)),
            auto_calls: Arc::default(),
            auto_gate: Arc::default(),
            gcs_calls: Arc::default(),
            gcs_gate: Arc::default(),
            fetched: Arc::default(),
            paced: Arc::default(),
            fail: Arc::default(),
        }
    }

    fn listing(&self) -> CompanionListing {
        let shelf = self.shelf.lock().unwrap().clone();
        match shelf.pairing {
            Pairing::NotPaired => CompanionListing::NotPaired,
            Pairing::Failing(error) => CompanionListing::Paired {
                device: DeviceId::parse(DEVICE).unwrap(),
                listing: Err(error),
            },
            Pairing::Paired(device) => CompanionListing::Paired {
                device: DeviceId::parse(device).unwrap(),
                listing: Ok(OfferedSorties {
                    sorties: shelf.offers.iter().map(Offer::offered).collect(),
                    rejected: shelf.rejected,
                }),
            },
        }
    }

    fn gate(gate: &Gate) -> Arc<Semaphore> {
        let semaphore = Arc::new(Semaphore::new(0));
        *gate.lock().unwrap() = Some(Arc::clone(&semaphore));
        semaphore
    }

    /// Every chunk waits for a permit of the returned semaphore.
    fn pace(&self) -> Arc<Semaphore> {
        Companion::gate(&self.paced)
    }

    fn fail_at(&self, path: &str, offset: u64) {
        *self.fail.lock().unwrap() = Some((path.to_owned(), offset));
    }

    fn offsets(&self, sortie: &str, path: &str) -> Vec<u64> {
        self.fetched
            .lock()
            .unwrap()
            .iter()
            .filter(|(s, p, _)| s == sortie && p == path)
            .map(|(_, _, offset)| *offset)
            .collect()
    }
}

struct Listings {
    companion: Companion,
    watcher: bool,
}

impl CompanionSortiesPort for Listings {
    fn list(&self, _: Sysid) -> BoxFuture<'_, CompanionListing> {
        let listing = self.companion.listing();
        let gate = if self.watcher {
            self.companion
                .auto_calls
                .lock()
                .unwrap()
                .push(Instant::now());
            self.companion.auto_gate.lock().unwrap().clone()
        } else {
            self.companion.gcs_calls.fetch_add(1, Ordering::SeqCst);
            self.companion.gcs_gate.lock().unwrap().clone()
        };
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.acquire().await.unwrap().forget();
            }
            listing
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
            self.fetched.lock().unwrap().push((
                chunk.sortie.as_str().to_owned(),
                chunk.path.clone(),
                chunk.offset,
            ));
            {
                let mut fail = self.fail.lock().unwrap();
                if fail
                    .as_ref()
                    .is_some_and(|(path, at)| *path == chunk.path && chunk.offset >= *at)
                {
                    *fail = None;
                    return Err(ChunkError::Unreachable);
                }
            }
            let shelf = self.shelf.lock().unwrap().clone();
            let served = shelf
                .offers
                .iter()
                .filter(|offer| offer.sortie == chunk.sortie.as_str())
                .flat_map(|offer| offer.files.iter())
                .find(|file| file.path == chunk.path && sha_hex(&file.bytes) == chunk.sha256);
            let Some(file) = served else {
                return Err(ChunkError::SortieChanged);
            };
            let start = usize::try_from(chunk.offset).unwrap().min(file.bytes.len());
            let end = (start + usize::try_from(chunk.len).unwrap()).min(file.bytes.len());
            Ok(file.bytes[start..end].to_vec())
        })
    }
}

/// The drone's release: it deletes only the generation it offers in a final state.
impl CompanionReleasePort for Companion {
    fn paired_sysid(&self, _: &DeviceId) -> Option<Sysid> {
        match self.shelf.lock().unwrap().pairing {
            Pairing::NotPaired => None,
            _ => Some(sysid()),
        }
    }

    fn release(
        &self,
        _: Sysid,
        _: &DeviceId,
        sortie: &SortieId,
        generation: NonZeroU64,
    ) -> BoxFuture<'_, Result<ReleaseAnswer, ReleaseCallError>> {
        let mut shelf = self.shelf.lock().unwrap();
        let found = shelf
            .offers
            .iter()
            .position(|offer| offer.sortie == sortie.as_str());
        let answer = match found {
            None => ReleaseAnswer::NotFound,
            Some(i) if shelf.offers[i].generation != generation.get() => {
                ReleaseAnswer::GenerationMismatch {
                    vehicle_generation: NonZeroU64::new(shelf.offers[i].generation).unwrap(),
                }
            }
            Some(i) if shelf.offers[i].state == OfferState::Closed => ReleaseAnswer::LogPending,
            Some(i) => {
                shelf.offers.remove(i);
                ReleaseAnswer::Released {
                    generation: Some(generation),
                    already: false,
                    reason: SortieReleaseVehicleReason::ReleasedByGcs,
                }
            }
        };
        Box::pin(async move { Ok(answer) })
    }
}

/// What the core last heard from vehicle 3.
#[derive(Clone)]
struct Seen {
    armed: Option<(Armed, ArmedBasis)>,
    /// The armed sample is 10 s old.
    stale: bool,
    alive: bool,
    identity: IdentityState,
    origin: VehicleOrigin,
    epoch: LinkEpoch,
}

fn snapshot_of(seen: &Seen) -> FleetSnapshot {
    let now = Stamp::now();
    let route = RouteSummary {
        link: LinkId::new(1),
        autopilot_component: 1,
        priority: Priority(10),
        signed: false,
    };
    let link = if seen.alive {
        LinkState::Alive {
            route,
            last_heartbeat: now,
        }
    } else {
        LinkState::Lost {
            since: now,
            last_route: route,
        }
    };
    let at = if seen.stale {
        Stamp {
            wall: now.wall - sec(10),
            mono: now.mono.checked_sub(sec(10)).unwrap(),
        }
    } else {
        now
    };
    let mut snapshot = VehicleSnapshot::unobserved(
        sysid(),
        seen.origin.clone(),
        link,
        seen.identity.clone(),
        Availabilities::from_fn(|_| Availability::Allowed),
        now,
    );
    snapshot.armed = match seen.armed {
        Some(armed) => Fresh::observed(armed, at),
        None => Fresh::unknown(),
    };
    snapshot.link_epoch = seen.epoch;
    Arc::new(BTreeMap::from([(sysid(), Arc::new(snapshot))]))
}

/// The fleet as the vehicle actor publishes it. Freshness is read on the wall clock, which the
/// paused tokio clock does not move, so a thread restamps the published snapshot every 200 ms
/// without waking anyone. `set` publishes a change and wakes every subscriber.
struct Fleet {
    seen: Mutex<Seen>,
    published: watch::Sender<FleetSnapshot>,
}

impl Fleet {
    fn new() -> Arc<Fleet> {
        let seen = Seen {
            armed: Some((Armed::Disarmed, ArmedBasis::Telemetry)),
            stale: false,
            alive: true,
            identity: IdentityState::Ok,
            origin: VehicleOrigin::Real,
            epoch: LinkEpoch::fresh(),
        };
        let fleet = Arc::new(Fleet {
            published: watch::channel(snapshot_of(&seen)).0,
            seen: Mutex::new(seen),
        });
        let weak = Arc::downgrade(&fleet);
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(200));
                let Some(fleet) = weak.upgrade() else {
                    return;
                };
                let seen = fleet.seen.lock().unwrap();
                let snapshot = snapshot_of(&seen);
                fleet.published.send_if_modified(|published| {
                    *published = snapshot;
                    false
                });
            }
        });
        fleet
    }

    fn set(&self, change: impl FnOnce(&mut Seen)) {
        let mut seen = self.seen.lock().unwrap();
        change(&mut seen);
        self.published.send_replace(snapshot_of(&seen));
    }
}

impl VehicleStates for Fleet {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.published.borrow().get(&sysid).cloned()
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.published.subscribe()
    }
}

/// The fleet as a job's start reads the vehicle's origin, which a test can hold mid-start: the
/// start has taken the sortie's slot by then.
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
    /// Holds the next start that reads the origin, until the returned sender releases it.
    fn hold(&self) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (reached, held) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        *self.hold.lock().unwrap() = Some((reached, released));
        (held, release)
    }
}

/// Holds off tokio's auto-advance while it lives: a blocking task in flight does that.
struct Freeze {
    _thaw: std::sync::mpsc::Sender<()>,
}

fn freeze() -> Freeze {
    let (thaw, thawed) = std::sync::mpsc::channel::<()>();
    tokio::task::spawn_blocking(move || {
        let _ = thawed.recv();
    });
    Freeze { _thaw: thaw }
}

/// Lets every task that can run, run, including work another thread finishes in that time.
async fn settle() {
    let started = std::time::Instant::now();
    let mut turns = 0;
    while turns < 200 || started.elapsed() < Duration::from_millis(10) {
        tokio::task::yield_now().await;
        turns += 1;
    }
}

/// Waits, on the wall clock, for `probe` to find what it looks for.
async fn until<T>(what: &str, mut probe: impl AsyncFnMut() -> Option<T>) -> T {
    let started = std::time::Instant::now();
    loop {
        if let Some(found) = probe().await {
            return found;
        }
        assert!(started.elapsed() < Duration::from_secs(20), "{what}");
        tokio::task::yield_now().await;
    }
}

/// Runs `work` on its own task and waits for it on the wall clock, so a hang fails the test.
async fn bounded<T: Send + 'static>(
    what: &str,
    work: impl Future<Output = T> + Send + 'static,
) -> T {
    let task = tokio::spawn(work);
    until(what, async || task.is_finished().then_some(())).await;
    task.await.unwrap()
}

async fn call(
    router: &Router,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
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
    let response = router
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

/// A `retrieval_jobs` row.
#[derive(Debug, Clone, PartialEq)]
struct Job {
    id: i64,
    sortie: String,
    generation: u64,
    trigger: String,
    state: String,
    reason: Option<String>,
    paths: Vec<String>,
    origin: String,
    updated_at_ms: i64,
}

fn sorties(jobs: &[Job]) -> Vec<&str> {
    jobs.iter().map(|job| job.sortie.as_str()).collect()
}

fn of<'a>(jobs: &'a [Job], sortie: &str) -> Vec<&'a Job> {
    jobs.iter().filter(|job| job.sortie == sortie).collect()
}

/// The store and archive before the retrievals open, where a test seeds what a past run left.
struct Setup {
    dir: TempDir,
    store: Store,
    archive: Archive,
    frozen: Option<Freeze>,
}

async fn setup_on(frozen: Option<Freeze>) -> Setup {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, ops_records::MIGRATIONS])
        .await
        .unwrap();
    let archive = Archive::new(dir.path().join("sorties"));
    Setup {
        dir,
        store,
        archive,
        frozen,
    }
}

/// For `start_paused` tests: the clock moves only when the test moves it.
async fn setup() -> Setup {
    setup_on(Some(freeze())).await
}

/// For multi-thread tests, whose clock runs.
async fn setup_threaded() -> Setup {
    setup_on(None).await
}

async fn gcs(shelf: Shelf) -> Gcs {
    setup().await.open(shelf).await
}

async fn seed_job(
    store: &Store,
    sortie: &str,
    generation: u64,
    files: &[File],
    trigger: &str,
    state: &str,
    reason: Option<&str>,
) -> i64 {
    let listed: Vec<SortieFile> = files.iter().map(File::listed).collect();
    let total: i64 = listed.iter().map(|file| file.bytes as i64).sum();
    let files_json = serde_json::to_string(&listed).unwrap();
    let (sortie, trigger, state) = (sortie.to_owned(), trigger.to_owned(), state.to_owned());
    let reason = reason.map(str::to_owned);
    store
        .write(Durability::Normal, move |tx| {
            tx.execute(
                "INSERT INTO retrieval_jobs (device_id, sortie_id, sysid, generation, origin,
                     end_reason, holding, files_json, total_bytes, state, reason, trigger,
                     created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, 3, ?3, 'real', 'disarm', 'some', ?4, ?5, ?6, ?7, ?8, 1, 1)",
                params![
                    DEVICE,
                    sortie,
                    generation as i64,
                    files_json,
                    total,
                    state,
                    reason,
                    trigger
                ],
            )?;
            Ok::<_, StoreError>(tx.last_insert_rowid())
        })
        .await
        .unwrap()
}

impl Setup {
    /// A job row as a past run left it.
    async fn seed_job(
        &self,
        sortie: &str,
        generation: u64,
        files: &[File],
        trigger: &str,
        state: &str,
        reason: Option<&str>,
    ) -> i64 {
        seed_job(
            &self.store,
            sortie,
            generation,
            files,
            trigger,
            state,
            reason,
        )
        .await
    }

    /// The archive holds `files` of the sortie at `generation`, verified.
    async fn hold(&self, sortie: &str, generation: u64, files: &[File]) {
        let key = key(sortie);
        let generation = NonZeroU64::new(generation).unwrap();
        let dir = self.archive.generation_dir(&key, generation);
        for file in files {
            let path = dir.join(&file.path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, &file.bytes).unwrap();
        }
        let held = IndexedSortie {
            row: SortieIndexRow {
                key,
                generation,
                origin: RecordOrigin::Real,
                sysid: Some(sysid()),
                armed_at_ms: None,
                disarmed_at_ms: None,
                end: EndReason::Disarm,
                holding: Holding::Some,
                archive: ArchiveState::Ok,
            },
            files: files.iter().map(File::listed).collect(),
        };
        self.store
            .write(Durability::Normal, move |tx| index::put(tx, &held, 0))
            .await
            .unwrap();
    }

    async fn open(self, shelf: Shelf) -> Gcs {
        self.open_with(Companion::new(shelf), Fleet::new()).await
    }

    async fn open_with(self, companion: Companion, fleet: Arc<Fleet>) -> Gcs {
        let vehicles = Arc::new(Vehicles {
            fleet: fleet.clone(),
            hold: Mutex::new(None),
        });
        let retrievals = Retrievals::open(RetrievalParts {
            store: self.store.clone(),
            archive: self.archive.clone(),
            guard: ArmedGuard::new(fleet.clone(), Arc::new(SystemClock)),
            vehicles: vehicles.clone(),
            listings: Arc::new(Listings {
                companion: companion.clone(),
                watcher: false,
            }),
            files: Arc::new(companion.clone()),
            releases: Arc::new(companion.clone()),
            on_indexed: Arc::new(|| {}),
            on_deleted: Arc::new(|| {}),
            chunk_bytes: CHUNK,
        })
        .await
        .unwrap();
        let api = Api::new(ApiContext::new(self.store.clone(), Arc::new(Admin)))
            .nest(PREFIX, ops_records::retrieval_routes(retrievals.clone()))
            .nest(PREFIX, ops_records::release_routes(retrievals.clone()));
        let (router, _) = api.into_parts();
        let (signals, receiver) = mpsc::channel(256);
        Gcs {
            router,
            store: self.store,
            archive: self.archive,
            dir: self.dir,
            frozen: self.frozen,
            fleet,
            vehicles,
            companion,
            retrievals,
            signals,
            receiver: Mutex::new(Some(receiver)),
            auto: Mutex::new(None),
        }
    }
}

struct Gcs {
    router: Router,
    store: Store,
    archive: Archive,
    dir: TempDir,
    frozen: Option<Freeze>,
    fleet: Arc<Fleet>,
    vehicles: Arc<Vehicles>,
    companion: Companion,
    retrievals: Retrievals,
    signals: mpsc::Sender<ArmedSignal>,
    receiver: Mutex<Option<mpsc::Receiver<ArmedSignal>>>,
    auto: Mutex<Option<Arc<AutoRetrieval>>>,
}

impl Gcs {
    fn watch(&self) {
        let signals = self.receiver.lock().unwrap().take().expect("one watcher");
        let auto = AutoRetrieval::spawn(AutoParts {
            retrievals: self.retrievals.clone(),
            vehicles: self.fleet.clone(),
            guard: ArmedGuard::new(self.fleet.clone(), Arc::new(SystemClock)),
            listings: Arc::new(Listings {
                companion: self.companion.clone(),
                watcher: true,
            }),
            signals,
        });
        *self.auto.lock().unwrap() = Some(Arc::new(auto));
    }

    /// Starts the watcher on a vehicle known on the ground, and waits for its baseline read.
    async fn watch_ground(&self) {
        self.watch();
        self.until_calls(1).await;
    }

    fn auto(&self) -> Arc<AutoRetrieval> {
        Arc::clone(self.auto.lock().unwrap().as_ref().expect("watching"))
    }

    /// Stops the watcher and the retrievals, then opens both again on the same store, archive,
    /// companion and fleet, as a GCS restart does.
    async fn restart(self) -> Gcs {
        let auto = self.auto.lock().unwrap().take();
        if let Some(auto) = auto {
            bounded("the watcher stops", async move { auto.stop().await }).await;
        }
        let retrievals = self.retrievals.clone();
        bounded(
            "the retrievals stop",
            async move { retrievals.stop().await },
        )
        .await;
        let Gcs {
            dir,
            store,
            archive,
            frozen,
            companion,
            fleet,
            ..
        } = self;
        Setup {
            dir,
            store,
            archive,
            frozen,
        }
        .open_with(companion, fleet)
        .await
    }

    fn shelf(&self, change: impl FnOnce(&mut Shelf)) {
        change(&mut self.companion.shelf.lock().unwrap());
    }

    async fn advance_to(&self, at: Instant) {
        assert!(self.frozen.is_some(), "only a paused clock is moved");
        let now = Instant::now();
        assert!(at >= now, "time only moves forward");
        if at > now {
            tokio::time::advance(at - now).await;
        }
        settle().await;
    }

    async fn advance_by(&self, by: Duration) {
        self.advance_to(Instant::now() + by).await;
    }

    async fn signal(&self, signal: ArmedSignal) {
        self.signals.send(signal).await.unwrap();
        until("the watcher takes the signal", async || {
            (self.signals.capacity() == self.signals.max_capacity()).then_some(())
        })
        .await;
        settle().await;
    }

    async fn arm(&self) {
        self.advance_by(sec(1)).await;
        self.fleet
            .set(|seen| seen.armed = Some((Armed::Armed, ArmedBasis::Telemetry)));
        self.signal(ArmedSignal::Changed {
            sysid: sysid(),
            armed: Armed::Armed,
        })
        .await;
    }

    async fn land(&self) -> Instant {
        self.land_by(ArmedBasis::Telemetry).await
    }

    async fn land_by(&self, basis: ArmedBasis) -> Instant {
        self.advance_by(sec(1)).await;
        self.fleet
            .set(|seen| seen.armed = Some((Armed::Disarmed, basis)));
        let landed = Instant::now();
        self.signal(ArmedSignal::Changed {
            sysid: sysid(),
            armed: Armed::Disarmed,
        })
        .await;
        landed
    }

    fn landing(&self) -> Option<LandingRetrieval> {
        self.auto().landing().borrow().get(&sysid()).copied()
    }

    async fn until_landing(&self, expected: Option<LandingRetrieval>, what: &str) {
        let found = until(what, async || (self.landing() == expected).then_some(()));
        found.await;
    }

    fn call_count(&self) -> usize {
        self.companion.auto_calls.lock().unwrap().len()
    }

    /// When the watcher listed, from `from` on.
    fn calls_since(&self, from: Instant) -> Vec<Duration> {
        self.companion
            .auto_calls
            .lock()
            .unwrap()
            .iter()
            .filter(|at| **at >= from)
            .map(|at| *at - from)
            .collect()
    }

    async fn until_calls(&self, count: usize) {
        until(&format!("the watcher lists {count} times"), async || {
            (self.call_count() >= count).then_some(())
        })
        .await;
        settle().await;
    }

    /// Moves the clock to `landed + s` and waits for the watcher's listing at that instant.
    async fn listing_at(&self, landed: Instant, s: u64) {
        let at = landed + sec(s);
        self.advance_to(at).await;
        until(
            &format!("the check at {s} s lists the companion"),
            async || {
                self.companion
                    .auto_calls
                    .lock()
                    .unwrap()
                    .contains(&at)
                    .then_some(())
            },
        )
        .await;
        settle().await;
    }

    /// Moves the clock through every check left of the landing's schedule, and past it.
    async fn run_out(&self, landed: Instant) {
        for s in SCHEDULE {
            let at = landed + sec(s);
            if at > Instant::now() {
                self.advance_to(at).await;
            }
        }
        self.advance_to(landed + sec(AFTER)).await;
    }

    async fn jobs(&self) -> Vec<Job> {
        self.store
            .read(|conn| {
                let mut statement = conn.prepare(
                    "SELECT id, sortie_id, generation, trigger, state, reason, files_json, origin,
                         updated_at_ms FROM retrieval_jobs ORDER BY id",
                )?;
                let rows = statement
                    .query_map([], |row| {
                        let files: String = row.get(6)?;
                        let mut paths: Vec<String> =
                            serde_json::from_str::<Vec<SortieFile>>(&files)
                                .unwrap()
                                .into_iter()
                                .map(|file| file.path)
                                .collect();
                        paths.sort();
                        Ok(Job {
                            id: row.get(0)?,
                            sortie: row.get(1)?,
                            generation: row.get::<_, i64>(2)? as u64,
                            trigger: row.get(3)?,
                            state: row.get(4)?,
                            reason: row.get(5)?,
                            paths,
                            origin: row.get(7)?,
                            updated_at_ms: row.get(8)?,
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
    }

    async fn until_jobs(&self, what: &str, done: impl Fn(&[Job]) -> bool) -> Vec<Job> {
        let started = std::time::Instant::now();
        loop {
            let jobs = self.jobs().await;
            if done(&jobs) {
                return jobs;
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "{what}: last {jobs:#?}"
            );
            tokio::task::yield_now().await;
        }
    }

    async fn until_job_state(&self, id: i64, state: &str) -> Job {
        let jobs = self
            .until_jobs(&format!("job {id} reaches {state}"), |jobs| {
                jobs.iter().any(|job| job.id == id && job.state == state)
            })
            .await;
        jobs.into_iter().find(|job| job.id == id).unwrap()
    }

    /// The first job of the sortie, once there is one.
    async fn until_job_of(&self, sortie: &str) -> Job {
        let jobs = self
            .until_jobs(&format!("a job of {sortie}"), |jobs| {
                jobs.iter().any(|job| job.sortie == sortie)
            })
            .await;
        jobs.into_iter().find(|job| job.sortie == sortie).unwrap()
    }

    fn received(&self, id: i64) -> Option<u64> {
        self.retrievals
            .subscribe()
            .borrow()
            .get(&id)
            .map(|job| job.received_bytes)
    }

    async fn until_received(&self, id: i64, bytes: u64) {
        until(&format!("job {id} receives {bytes} bytes"), async || {
            (self.received(id) == Some(bytes)).then_some(())
        })
        .await;
    }

    fn partial_dir(&self, id: i64) -> PathBuf {
        self.archive.root().join(".partial").join(id.to_string())
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        call(&self.router, method, path, body).await
    }

    async fn manual_start(&self, sortie: &str, files: Option<&[&str]>) -> (StatusCode, Value) {
        let body = match files {
            Some(files) => json!({"sortie_id": sortie, "files": files}),
            None => json!({"sortie_id": sortie}),
        };
        self.call("POST", "/vehicles/3/retrievals", Some(body))
            .await
    }

    /// A person's start, asked again while a task of the sortie is still running.
    async fn manual_start_once_free(&self, sortie: &str) -> (StatusCode, Value) {
        until(&format!("the slot of {sortie} is free"), async || {
            let (status, body) = self.manual_start(sortie, None).await;
            (body["code"] != "retrieval_in_progress").then_some((status, body))
        })
        .await
    }

    async fn cancel(&self, id: i64) -> (StatusCode, Value) {
        self.call("POST", &format!("/retrievals/{id}/cancel"), None)
            .await
    }

    async fn listed_jobs(&self) -> Vec<Value> {
        let (status, page) = self.call("GET", "/retrievals", None).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        page["jobs"].as_array().unwrap().clone()
    }

    async fn audit_kinds(&self) -> Vec<(String, Value)> {
        self.store
            .read(|conn| {
                let mut rows =
                    conn.prepare("SELECT kind, params_json FROM audit_events ORDER BY id")?;
                let read = rows
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(read)
            })
            .await
            .unwrap()
            .into_iter()
            .map(|(kind, params)| (kind, serde_json::from_str(&params).unwrap()))
            .collect()
    }

    async fn sql(&self, sql: &'static str) {
        self.store
            .write(Durability::Normal, move |tx| {
                tx.execute_batch(sql)?;
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_disarm_after_a_seen_arm_is_a_landing() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Complete, events("s1"))));
    let landed = gcs.land().await;
    assert_eq!(
        gcs.landing(),
        Some(LandingRetrieval::Closing),
        "the landing starts the watch"
    );

    gcs.advance_to(landed + Duration::from_millis(4_999)).await;
    assert_eq!(
        gcs.calls_since(landed),
        secs(&[]),
        "nothing is listed before the first check"
    );
    gcs.listing_at(landed, 5).await;
    assert_eq!(gcs.calls_since(landed), secs(&[5]), "first check at 5 s");
    let job = gcs.until_job_of(S1).await;
    assert_eq!(job.trigger, "landing");
}

#[tokio::test(start_paused = true)]
async fn a_first_disarm_observation_is_not_a_landing() {
    let mut shelf = Shelf::old();
    shelf.put(offer(S1, 1, OfferState::Complete, events("s1")));
    let gcs = gcs(shelf).await;
    gcs.fleet.set(|seen| seen.armed = None);
    gcs.watch();
    settle().await;

    gcs.advance_by(sec(1)).await;
    gcs.fleet
        .set(|seen| seen.armed = Some((Armed::Disarmed, ArmedBasis::Telemetry)));
    let observed = Instant::now();
    gcs.signal(ArmedSignal::Changed {
        sysid: sysid(),
        armed: Armed::Disarmed,
    })
    .await;
    for s in [0, 5, 15, 30, 60, 120, 240] {
        gcs.advance_to(observed + sec(s)).await;
        assert_eq!(
            gcs.landing(),
            None,
            "no landing, {s} s after the first disarm"
        );
    }
    assert_eq!(gcs.jobs().await, Vec::<Job>::new(), "nothing is taken");

    gcs.arm().await;
    gcs.shelf(|shelf| shelf.put(offer(S2, 1, OfferState::Complete, events("s2"))));
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    let jobs = gcs
        .until_jobs("the next flight is watched from the ground", |jobs| {
            !jobs.is_empty()
        })
        .await;
    assert_eq!(
        sorties(&jobs),
        [S2],
        "the sorties seen on the ground are the baseline"
    );
}

#[tokio::test(start_paused = true)]
async fn a_gcs_started_mid_flight_lands_undetermined() {
    let setup = setup().await;
    let open = setup
        .seed_job(
            S2,
            1,
            &events("s2"),
            "landing",
            "interrupted",
            Some("gcs_restarted"),
        )
        .await;
    let mut shelf = Shelf::old();
    shelf.put(offer(S2, 1, OfferState::Complete, events("s2")));
    let gcs = setup.open(shelf).await;
    gcs.fleet
        .set(|seen| seen.armed = Some((Armed::Armed, ArmedBasis::Telemetry)));
    gcs.watch();
    settle().await;

    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Complete, events("s1"))));
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    gcs.until_landing(
        Some(LandingRetrieval::Undetermined),
        "a landing without a baseline is undetermined",
    )
    .await;
    let resumed = gcs.until_job_state(open, "verified").await;
    assert_eq!(
        resumed.trigger, "landing",
        "an open landing job still resumes"
    );

    gcs.run_out(landed).await;
    assert_eq!(
        sorties(&gcs.jobs().await),
        [S2],
        "no sortie is taken as new without a baseline"
    );
}

#[tokio::test(start_paused = true)]
async fn a_landing_seen_only_after_the_link_returns_counts() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    gcs.advance_by(sec(1)).await;
    gcs.fleet.set(|seen| seen.alive = false);
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Complete, events("s1"))));
    gcs.advance_by(sec(300)).await;

    gcs.fleet.set(|seen| {
        seen.alive = true;
        seen.epoch = LinkEpoch::fresh();
        seen.armed = Some((Armed::Disarmed, ArmedBasis::Telemetry));
    });
    let landed = Instant::now();
    gcs.signal(ArmedSignal::Changed {
        sysid: sysid(),
        armed: Armed::Disarmed,
    })
    .await;
    gcs.listing_at(landed, 5).await;
    let jobs = gcs
        .until_jobs("the sortie flown during the loss is taken", |jobs| {
            !jobs.is_empty()
        })
        .await;
    assert_eq!(
        sorties(&jobs),
        [S1],
        "the baseline from before the arm is used"
    );
    assert_eq!(jobs[0].trigger, "landing");
}

#[tokio::test(start_paused = true)]
async fn a_flight_unseen_during_link_loss_is_not_auto_retrieved() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.advance_by(sec(1)).await;
    gcs.fleet.set(|seen| seen.alive = false);
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Complete, events("s1"))));
    gcs.advance_by(sec(120)).await;
    assert_eq!(
        gcs.call_count(),
        1,
        "nothing is read while the link is lost"
    );

    gcs.fleet.set(|seen| {
        seen.alive = true;
        seen.epoch = LinkEpoch::fresh();
    });
    let back = Instant::now();
    gcs.advance_to(back + sec(30)).await;
    gcs.until_calls(2).await;
    assert_eq!(
        gcs.call_count(),
        2,
        "the ground baseline is read again once in the new link epoch"
    );
    assert_eq!(gcs.landing(), None, "no landing was seen");
    assert_eq!(gcs.jobs().await, Vec::<Job>::new());

    gcs.arm().await;
    gcs.shelf(|shelf| shelf.put(offer(S2, 1, OfferState::Complete, events("s2"))));
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    gcs.until_job_of(S2).await;
    gcs.run_out(landed).await;
    assert_eq!(
        sorties(&gcs.jobs().await),
        [S2],
        "the sortie of the unseen flight joined the baseline"
    );
}

#[tokio::test(start_paused = true)]
async fn an_untrusted_disarm_is_not_a_landing() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    let untrusted = [
        (
            "an identity conflict",
            S1,
            IdentityState::Conflict {
                links: vec![LinkId::new(1), LinkId::new(2)],
            },
        ),
        (
            "a kept board heard on no link",
            S2,
            IdentityState::Restricted {
                kept: BoardId::Uid(7),
                routable: Vec::new(),
            },
        ),
    ];
    for (case, sortie, identity) in untrusted {
        gcs.arm().await;
        gcs.shelf(|shelf| shelf.put(offer(sortie, 1, OfferState::Complete, events(sortie))));
        gcs.advance_by(sec(1)).await;
        gcs.fleet.set(|seen| {
            seen.identity = identity;
            seen.armed = Some((Armed::Disarmed, ArmedBasis::Telemetry));
        });
        let disarmed = Instant::now();
        gcs.signal(ArmedSignal::Changed {
            sysid: sysid(),
            armed: Armed::Disarmed,
        })
        .await;
        assert_eq!(gcs.landing(), None, "{case}: no landing");
        gcs.advance_to(disarmed + sec(15)).await;
        assert_eq!(gcs.landing(), None, "{case}: no landing");
        assert_eq!(
            gcs.jobs().await,
            Vec::<Job>::new(),
            "{case}: nothing is taken"
        );

        let before = gcs.call_count();
        gcs.fleet.set(|seen| {
            seen.identity = IdentityState::Ok;
            seen.epoch = LinkEpoch::fresh();
        });
        let trusted = Instant::now();
        gcs.advance_to(trusted + sec(30)).await;
        gcs.until_calls(before + 1).await;
    }

    gcs.arm().await;
    gcs.shelf(|shelf| shelf.put(offer(S3, 1, OfferState::Complete, events("s3"))));
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    gcs.until_job_of(S3).await;
    gcs.run_out(landed).await;
    assert_eq!(
        sorties(&gcs.jobs().await),
        [S3],
        "the baseline was cleared and read again, so the sorties of the untrusted landings are not new"
    );
}

#[tokio::test(start_paused = true)]
async fn a_disarm_ack_counts_as_a_landing() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Complete, events("s1"))));
    let landed = gcs.land_by(ArmedBasis::CommandAck).await;
    assert_eq!(gcs.landing(), Some(LandingRetrieval::Closing));
    gcs.listing_at(landed, 5).await;
    let job = gcs.until_job_of(S1).await;
    assert_eq!(job.trigger, "landing");
}

#[tokio::test(start_paused = true)]
async fn missed_events_resync_from_the_snapshot() {
    let gcs = gcs(Shelf::old()).await;
    let started = Instant::now();
    gcs.watch_ground().await;
    gcs.advance_to(started + sec(5)).await;
    assert_eq!(
        gcs.landing(),
        None,
        "the start resync never makes a landing"
    );
    assert_eq!(gcs.call_count(), 1, "only the ground baseline was read");

    gcs.advance_by(sec(1)).await;
    gcs.fleet
        .set(|seen| seen.armed = Some((Armed::Armed, ArmedBasis::Telemetry)));
    gcs.signal(ArmedSignal::Missed(1)).await;
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Complete, events("s1"))));

    gcs.advance_by(sec(1)).await;
    gcs.fleet
        .set(|seen| seen.armed = Some((Armed::Disarmed, ArmedBasis::Telemetry)));
    let landed = Instant::now();
    gcs.signal(ArmedSignal::Missed(4)).await;
    assert_eq!(
        gcs.landing(),
        Some(LandingRetrieval::Closing),
        "flying, then disarmed and known on the ground: a landing"
    );
    gcs.listing_at(landed, 5).await;
    let jobs = gcs
        .until_jobs("the landing takes S1", |jobs| !jobs.is_empty())
        .await;
    assert_eq!(
        sorties(&jobs),
        [S1],
        "the baseline from the ground was kept through both resyncs"
    );
}

#[tokio::test(start_paused = true)]
async fn the_ground_baseline_is_read_once_per_link_epoch() {
    let mut shelf = Shelf::old();
    shelf.pairing = Pairing::Failing(ListingError::Unreachable);
    let gcs = gcs(shelf).await;
    let started = Instant::now();
    gcs.watch();
    gcs.until_calls(1).await;
    for (count, at) in [(2, 30), (3, 60)] {
        gcs.advance_to(started + sec(at)).await;
        gcs.until_calls(count).await;
    }
    gcs.shelf(|shelf| shelf.pairing = Pairing::Paired(DEVICE));
    gcs.advance_to(started + sec(90)).await;
    gcs.until_calls(4).await;
    for at in (120..=300).step_by(30) {
        gcs.advance_to(started + sec(at)).await;
    }
    assert_eq!(
        gcs.calls_since(started),
        secs(&[0, 30, 60, 90]),
        "a failed read retries every 30 s; a read that worked holds for the link epoch"
    );

    gcs.fleet.set(|seen| seen.alive = false);
    gcs.advance_to(started + sec(330)).await;
    assert_eq!(
        gcs.call_count(),
        4,
        "never read while not known on the ground"
    );
    gcs.advance_to(started + sec(340)).await;
    gcs.fleet.set(|seen| {
        seen.alive = true;
        seen.epoch = LinkEpoch::fresh();
    });
    gcs.advance_to(started + sec(360)).await;
    gcs.until_calls(5).await;
    for at in (390..=600).step_by(30) {
        gcs.advance_to(started + sec(at)).await;
    }
    let calls = gcs.calls_since(started);
    assert_eq!(calls.len(), 5, "one read in the new epoch: {calls:?}");
    assert!(
        calls[4] >= sec(340) && calls[4] <= sec(360),
        "read again by the first 30 s tick after the link returned: {calls:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn an_arm_in_another_epoch_than_the_baseline_drops_it() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.advance_by(sec(5)).await;
    gcs.fleet.set(|seen| seen.alive = false);
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Complete, events("s1"))));
    gcs.advance_by(sec(5)).await;
    gcs.fleet.set(|seen| {
        seen.alive = true;
        seen.epoch = LinkEpoch::fresh();
        seen.armed = Some((Armed::Armed, ArmedBasis::Telemetry));
    });
    gcs.signal(ArmedSignal::Changed {
        sysid: sysid(),
        armed: Armed::Armed,
    })
    .await;

    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    gcs.until_landing(
        Some(LandingRetrieval::Undetermined),
        "the baseline from the older epoch was dropped at the arm",
    )
    .await;
    gcs.run_out(landed).await;
    assert_eq!(
        gcs.jobs().await,
        Vec::<Job>::new(),
        "the sortie that appeared during the ground link loss is not taken"
    );
}

#[tokio::test(start_paused = true)]
async fn an_unpaired_vehicle_is_watched_but_never_listed() {
    let mut shelf = Shelf::old();
    shelf.pairing = Pairing::NotPaired;
    let gcs = gcs(shelf).await;
    let started = Instant::now();
    gcs.watch();
    gcs.until_calls(1).await;
    for (count, at) in [(2, 30), (3, 60)] {
        gcs.advance_to(started + sec(at)).await;
        gcs.until_calls(count).await;
    }
    assert_eq!(
        gcs.calls_since(started),
        secs(&[0, 30, 60]),
        "re-checked at the 30 s baseline tick"
    );
    assert_eq!(gcs.jobs().await, Vec::<Job>::new());

    gcs.advance_to(started + sec(70)).await;
    gcs.shelf(|shelf| shelf.pairing = Pairing::Paired(DEVICE));
    gcs.advance_to(started + sec(90)).await;
    gcs.until_calls(4).await;
    gcs.advance_to(started + sec(150)).await;
    assert_eq!(
        gcs.calls_since(started),
        secs(&[0, 30, 60, 90]),
        "once paired, the baseline is read at the next tick and then holds"
    );

    gcs.arm().await;
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Complete, events("s1"))));
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    let jobs = gcs
        .until_jobs("the first flight after pairing", |jobs| !jobs.is_empty())
        .await;
    assert_eq!(sorties(&jobs), [S1]);
}

#[tokio::test(start_paused = true)]
async fn a_device_change_drops_the_baseline() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    gcs.shelf(|shelf| {
        *shelf = Shelf::with(vec![
            offer(
                "3-20261201T080000Z",
                1,
                OfferState::Complete,
                events("other"),
            ),
            offer(S1, 1, OfferState::Complete, events("s1")),
        ]);
        shelf.pairing = Pairing::Paired(OTHER_DEVICE);
    });
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    gcs.until_landing(
        Some(LandingRetrieval::Undetermined),
        "another device answers: the landing is undetermined",
    )
    .await;
    gcs.run_out(landed).await;
    assert_eq!(
        gcs.jobs().await,
        Vec::<Job>::new(),
        "nothing of the other device is taken as new"
    );
}

#[tokio::test(start_paused = true)]
async fn a_short_arm_cycle_is_a_landing() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Complete, events("s1"))));
    let landed = gcs.land().await;
    assert_eq!(gcs.landing(), Some(LandingRetrieval::Closing));
    gcs.listing_at(landed, 5).await;
    let jobs = gcs
        .until_jobs("the sortie the arm opened is taken", |jobs| {
            !jobs.is_empty()
        })
        .await;
    assert_eq!(sorties(&jobs), [S1]);
    assert_eq!(jobs[0].trigger, "landing");
}

#[tokio::test(start_paused = true)]
async fn a_sim_vehicle_auto_retrieves_with_sim_origin() {
    let gcs = gcs(Shelf::old()).await;
    gcs.fleet.set(|seen| {
        seen.origin = VehicleOrigin::Sim {
            studio: "studio-1".to_owned(),
            run_id: "run-7".to_owned(),
        };
    });
    gcs.watch_ground().await;
    gcs.arm().await;
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Complete, events("s1"))));
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    let job = gcs.until_job_of(S1).await;
    assert_eq!(job.origin, "sim");
    assert_eq!(job.trigger, "landing");
    gcs.until_job_state(job.id, "verified").await;
    let held = gcs
        .store
        .read(|conn| index::get(conn, &key(S1)))
        .await
        .unwrap()
        .expect("indexed");
    assert_eq!(held.row.origin, RecordOrigin::Sim);
}

#[tokio::test(start_paused = true)]
async fn checks_follow_the_landing_schedule() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    let landed = gcs.land().await;
    for s in SCHEDULE {
        gcs.listing_at(landed, s).await;
    }
    gcs.advance_to(landed + sec(2700)).await;
    gcs.advance_to(landed + sec(3000)).await;
    assert_eq!(
        gcs.calls_since(landed),
        secs(&SCHEDULE),
        "one listing at each check, none after the last"
    );
    assert_eq!(gcs.jobs().await, Vec::<Job>::new());
}

#[tokio::test(start_paused = true)]
async fn a_new_sortie_starts_a_landing_job_for_judgment_files_only() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    let mut files = judgment("s1");
    files.extend(others("s1"));
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Complete, files)));
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;

    let job = gcs.until_job_of(S1).await;
    assert_eq!(job.trigger, "landing");
    assert_eq!(job.generation, 1);
    assert_eq!(
        job.paths,
        judgment_paths(),
        "the judgment files and nothing else"
    );
    let listed = gcs.listed_jobs().await;
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0]["trigger"], "landing");
    assert_eq!(listed[0]["sortie_id"], S1);
    assert_eq!(listed[0]["file_count"], JUDGMENT.len());

    gcs.until_job_state(job.id, "verified").await;
    let held = gcs
        .store
        .read(|conn| index::get(conn, &key(S1)))
        .await
        .unwrap()
        .expect("indexed");
    assert_eq!(held.row.holding, Holding::Some);
    let mut held_paths: Vec<String> = held.files.into_iter().map(|file| file.path).collect();
    held_paths.sort();
    assert_eq!(held_paths, judgment_paths());
}

#[tokio::test(start_paused = true)]
async fn photos_video_and_logs_are_never_auto_retrieved() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    let with = |judgment_tag: &str, channel_tag: &str, others_tag: &str| {
        let mut files = judgment(judgment_tag);
        files[1] = file(
            "channels/position.jsonl",
            "channel",
            &format!("{channel_tag} position"),
        );
        files.extend(others(others_tag));
        files
    };
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Closed, with("a", "a", "a"))));
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    let first = gcs.until_job_of(S1).await;
    gcs.until_job_state(first.id, "verified").await;

    gcs.shelf(|shelf| shelf.put(offer(S1, 2, OfferState::Closed, with("a", "a", "b"))));
    gcs.listing_at(landed, 15).await;
    gcs.shelf(|shelf| shelf.put(offer(S1, 3, OfferState::Closed, with("a", "c", "c"))));
    gcs.listing_at(landed, 30).await;
    gcs.until_jobs("the changed channel is fetched", |jobs| {
        jobs.iter()
            .any(|job| job.generation == 3 && job.state == "verified")
    })
    .await;
    gcs.shelf(|shelf| shelf.put(offer(S1, 4, OfferState::Complete, with("a", "c", "d"))));
    gcs.run_out(landed).await;

    let roles: BTreeMap<&str, &str> = JUDGMENT.iter().chain(OTHERS.iter()).copied().collect();
    let fetched: BTreeSet<String> = gcs
        .companion
        .fetched
        .lock()
        .unwrap()
        .iter()
        .map(|(_, path, _)| path.clone())
        .collect();
    assert!(!fetched.is_empty());
    for path in &fetched {
        assert!(
            JUDGMENT_ROLES.contains(&roles[path.as_str()]),
            "{path} ({}) was fetched",
            roles[path.as_str()]
        );
    }
    for job in gcs.jobs().await {
        for path in &job.paths {
            assert!(
                JUDGMENT_ROLES.contains(&roles[path.as_str()]),
                "job {} holds {path}",
                job.id
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_sortie_without_judgment_files_settles_without_a_job() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    let mut files = capture("s1");
    files.push(file("video/0001.mp4", "video", "mp4"));
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Closed, files.clone())));
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    gcs.listing_at(landed, 15).await;
    files.push(file("logs/fc.bin", "fc_flight_log", "pulled"));
    gcs.shelf(|shelf| shelf.put(offer(S1, 2, OfferState::Complete, files)));
    gcs.listing_at(landed, 30).await;
    gcs.run_out(landed).await;
    assert_eq!(
        gcs.calls_since(landed),
        secs(&[5, 15, 30]),
        "closed keeps the watch going; complete settles it and the watch ends"
    );
    assert_eq!(gcs.jobs().await, Vec::<Job>::new());
}

#[tokio::test(start_paused = true)]
async fn a_closed_sortie_is_taken_again_until_it_is_final() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Closed, events("v1"))));
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    let first = gcs.until_job_of(S1).await;
    gcs.until_job_state(first.id, "verified").await;

    gcs.shelf(|shelf| shelf.put(offer(S1, 2, OfferState::Closed, events("v2"))));
    gcs.listing_at(landed, 15).await;
    let jobs = gcs
        .until_jobs(
            "the closed sortie is taken again at its new generation",
            |jobs| {
                jobs.iter()
                    .any(|job| job.generation == 2 && job.state == "verified")
            },
        )
        .await;
    assert_eq!(jobs.len(), 2, "{jobs:#?}");
    assert!(jobs.iter().all(|job| job.trigger == "landing"));

    gcs.shelf(|shelf| shelf.put(offer(S1, 2, OfferState::Incomplete, events("v2"))));
    gcs.listing_at(landed, 30).await;
    gcs.run_out(landed).await;
    assert_eq!(
        gcs.calls_since(landed),
        secs(&[5, 15, 30]),
        "taken while closed, settled once final"
    );
    assert_eq!(gcs.jobs().await.len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_generation_that_only_grew_other_files_is_not_refetched() {
    let setup = setup().await;
    let held = events("s2");
    setup.hold(S2, 1, &held).await;
    let open = setup
        .seed_job(
            S2,
            1,
            &held,
            "landing",
            "interrupted",
            Some("companion_unreachable"),
        )
        .await;
    let mut grown = held.clone();
    grown.push(file("logs/fc.bin", "fc_flight_log", "pulled after landing"));
    let mut shelf = Shelf::old();
    shelf.put(offer(S2, 2, OfferState::Closed, grown));
    let gcs = setup.open(shelf).await;
    gcs.watch_ground().await;
    gcs.arm().await;

    let mut s1 = events("s1");
    s1.extend(capture("s1"));
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Closed, s1.clone())));
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    let first = gcs.until_job_of(S1).await;
    gcs.until_job_state(first.id, "verified").await;
    let closed = gcs.until_job_state(open, "superseded").await;
    assert_eq!(
        closed.reason.as_deref(),
        Some("newer_generation"),
        "the open landing job of the older generation is closed, not resumed"
    );
    assert_eq!(of(&gcs.jobs().await, S2).len(), 1, "no new job for S2");
    let fetched = gcs.companion.fetched.lock().unwrap().clone();
    assert!(
        fetched.iter().all(|(sortie, _, _)| sortie == S1),
        "S2's judgment files are held: {fetched:?}"
    );

    s1.push(file("logs/fc.bin", "fc_flight_log", "pulled after landing"));
    gcs.shelf(|shelf| shelf.put(offer(S1, 2, OfferState::Closed, s1)));
    gcs.listing_at(landed, 15).await;
    assert_eq!(of(&gcs.jobs().await, S1).len(), 1, "no new job for S1");
    assert_eq!(
        gcs.companion.fetched.lock().unwrap().len(),
        fetched.len(),
        "nothing is fetched again"
    );
}

#[tokio::test(start_paused = true)]
async fn a_changed_judgment_file_is_fetched_at_the_new_generation() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Closed, events("v1"))));
    gcs.companion.fail_at("events.jsonl", 0);
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    let first = gcs.until_job_of(S1).await;
    gcs.until_job_state(first.id, "interrupted").await;

    let revised = events("v2");
    gcs.shelf(|shelf| shelf.put(offer(S1, 2, OfferState::Closed, revised.clone())));
    gcs.listing_at(landed, 15).await;
    let jobs = gcs
        .until_jobs("a landing job of generation 2 verifies", |jobs| {
            jobs.iter().any(|job| {
                job.generation == 2 && job.trigger == "landing" && job.state == "verified"
            })
        })
        .await;
    let old = jobs.iter().find(|job| job.id == first.id).unwrap();
    assert_eq!(old.state, "superseded");
    assert_eq!(old.reason.as_deref(), Some("newer_generation"));
    let bytes = std::fs::read(
        gcs.archive
            .generation_dir(&key(S1), NonZeroU64::new(2).unwrap())
            .join("events.jsonl"),
    )
    .unwrap();
    assert_eq!(bytes, revised[0].bytes);
}

#[tokio::test(start_paused = true)]
async fn a_rejected_offer_is_never_taken() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    gcs.shelf(|shelf| {
        shelf.rejected.push(RejectedOffer {
            index: 1,
            reason: OfferRejection::Invalid,
            detail: "generation missing".to_owned(),
        });
    });
    let landed = gcs.land().await;
    for s in SCHEDULE {
        gcs.listing_at(landed, s).await;
        if s == 120 {
            gcs.until_landing(
                Some(LandingRetrieval::LateSortieNotOffered),
                "a rejected entry is not an offered sortie",
            )
            .await;
        }
    }
    assert_eq!(gcs.jobs().await, Vec::<Job>::new());
    assert!(gcs.companion.fetched.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn watching_ends_when_settled_and_keeps_untaken_sorties_new() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;

    gcs.arm().await;
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Complete, capture("s1"))));
    let first = gcs.land().await;
    gcs.listing_at(first, 5).await;
    gcs.run_out(first).await;
    assert_eq!(
        gcs.calls_since(first),
        secs(&[5]),
        "a new sortie was found and every taken sortie settled"
    );

    gcs.arm().await;
    gcs.shelf(|shelf| shelf.put(offer(S2, 1, OfferState::Complete, huge_events("s2"))));
    let second = gcs.land().await;
    for s in SCHEDULE {
        gcs.listing_at(second, s).await;
    }
    gcs.advance_to(second + sec(AFTER)).await;
    assert_eq!(
        gcs.calls_since(second),
        secs(&SCHEDULE),
        "a sortie whose take is refused never settles; the watch ends after the last check"
    );
    assert_eq!(gcs.jobs().await, Vec::<Job>::new());

    gcs.arm().await;
    gcs.shelf(|shelf| shelf.put(offer(S2, 2, OfferState::Complete, events("s2"))));
    let third = gcs.land().await;
    gcs.listing_at(third, 5).await;
    let jobs = gcs
        .until_jobs("the untaken sortie is still new", |jobs| !jobs.is_empty())
        .await;
    assert_eq!(sorties(&jobs), [S2]);
    assert_eq!(jobs[0].generation, 2);
}

#[tokio::test(start_paused = true)]
async fn many_new_sorties_each_get_a_job() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    let ids: Vec<String> = (0..100)
        .map(|i| format!("3-20261208T12{:02}{:02}Z", i / 60, i % 60))
        .collect();
    gcs.shelf(|shelf| {
        for id in &ids {
            shelf.put(offer(id, 1, OfferState::Complete, events(id)));
        }
    });
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    let jobs = gcs
        .until_jobs("one landing job per new sortie", |jobs| jobs.len() == 100)
        .await;
    assert_eq!(
        gcs.calls_since(landed),
        secs(&[5]),
        "all within the first check"
    );
    let taken: BTreeSet<&str> = sorties(&jobs).into_iter().collect();
    assert_eq!(taken, ids.iter().map(String::as_str).collect());
    assert!(jobs.iter().all(|job| job.trigger == "landing"));
    gcs.until_jobs("every landing job verifies", |jobs| {
        jobs.iter().all(|job| job.state == "verified")
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_listing_waits_for_the_next_check() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    gcs.shelf(|shelf| {
        shelf.put(offer(S1, 1, OfferState::Complete, events("s1")));
        shelf.pairing = Pairing::Failing(ListingError::Unreachable);
    });
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    assert_eq!(gcs.jobs().await, Vec::<Job>::new());
    assert_eq!(gcs.landing(), Some(LandingRetrieval::Closing));

    gcs.shelf(|shelf| shelf.pairing = Pairing::Paired(DEVICE));
    gcs.listing_at(landed, 15).await;
    let jobs = gcs
        .until_jobs("the next check takes S1", |jobs| !jobs.is_empty())
        .await;
    assert_eq!(sorties(&jobs), [S1]);
}

#[tokio::test(start_paused = true)]
async fn landing_retrieval_names_why_the_landing_sortie_is_missing() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    assert_eq!(gcs.landing(), None, "nothing to say before a landing");
    let flights = [
        (
            Pairing::Paired(DEVICE),
            LandingRetrieval::LateSortieNotOffered,
        ),
        (
            Pairing::Failing(ListingError::Unreachable),
            LandingRetrieval::LateCompanionUnreachable,
        ),
        (
            Pairing::Failing(ListingError::ListingInvalid),
            LandingRetrieval::LateListingUnreadable,
        ),
    ];
    for (pairing, late) in flights {
        gcs.arm().await;
        gcs.until_landing(None, "cleared at the arm").await;
        gcs.shelf(|shelf| shelf.pairing = pairing);
        let landed = gcs.land().await;
        assert_eq!(gcs.landing(), Some(LandingRetrieval::Closing));
        for s in [5, 15, 30, 60] {
            gcs.listing_at(landed, s).await;
            assert_eq!(
                gcs.landing(),
                Some(LandingRetrieval::Closing),
                "closing for the first 120 s ({late:?})"
            );
        }
        gcs.listing_at(landed, 120).await;
        gcs.until_landing(Some(late), "late after 120 s with no new sortie")
            .await;
    }

    gcs.arm().await;
    gcs.until_landing(None, "cleared at the arm").await;
    gcs.shelf(|shelf| {
        shelf.pairing = Pairing::Paired(DEVICE);
        shelf.put(offer(S1, 1, OfferState::Complete, events("s1")));
    });
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    gcs.until_job_of(S1).await;
    gcs.until_landing(None, "nothing is missing once a new sortie is taken")
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_check_is_skipped_while_the_vehicle_is_not_ground_known() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    let landed = gcs.land().await;

    gcs.advance_to(landed + sec(1)).await;
    gcs.fleet.set(|seen| seen.alive = false);
    gcs.advance_to(landed + sec(5)).await;
    gcs.advance_to(landed + sec(15)).await;
    gcs.advance_to(landed + sec(20)).await;
    gcs.fleet.set(|seen| {
        seen.alive = true;
        seen.epoch = LinkEpoch::fresh();
    });
    gcs.listing_at(landed, 30).await;

    gcs.advance_to(landed + sec(40)).await;
    gcs.fleet.set(|seen| seen.stale = true);
    gcs.advance_to(landed + sec(60)).await;
    gcs.advance_to(landed + sec(100)).await;
    gcs.fleet.set(|seen| {
        seen.stale = false;
        seen.armed = None;
    });
    gcs.advance_to(landed + sec(120)).await;
    gcs.advance_to(landed + sec(200)).await;
    gcs.fleet
        .set(|seen| seen.armed = Some((Armed::Disarmed, ArmedBasis::Telemetry)));
    for s in [240, 480, 900, 1500, 2100] {
        gcs.listing_at(landed, s).await;
    }
    gcs.advance_to(landed + sec(AFTER)).await;
    assert_eq!(
        gcs.calls_since(landed),
        secs(&[30, 240, 480, 900, 1500, 2100]),
        "no listing while the link is lost, the armed sample stale or unknown; the schedule goes on"
    );
}

#[tokio::test(start_paused = true)]
async fn an_unarchivable_listing_starts_no_landing_job() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    gcs.shelf(|shelf| {
        shelf.put(offer(
            S1,
            1,
            OfferState::Complete,
            vec![
                file("../escape", "events", "outside the sortie"),
                file("channels/position.jsonl", "channel", "position"),
            ],
        ));
    });
    let landed = gcs.land().await;
    for s in SCHEDULE {
        gcs.listing_at(landed, s).await;
        if s < 120 {
            assert_eq!(gcs.landing(), Some(LandingRetrieval::Closing));
        } else {
            gcs.until_landing(
                Some(LandingRetrieval::LateListingUnreadable),
                "an unarchivable listing reads as unreadable after 120 s",
            )
            .await;
        }
    }
    assert_eq!(
        gcs.calls_since(landed),
        secs(&SCHEDULE),
        "the sortie never settles"
    );
    assert_eq!(gcs.jobs().await, Vec::<Job>::new());
    assert!(gcs.companion.fetched.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_landing_job_whose_sortie_left_the_vehicle_is_superseded() {
    let mut shelf = Shelf::old();
    shelf.put(offer(S2, 1, OfferState::Complete, events("s2")));
    let gcs = gcs(shelf).await;
    gcs.watch_ground().await;
    gcs.companion.fail_at("events.jsonl", CHUNK);
    let (status, manual) = gcs.manual_start(S2, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{manual}");
    let manual = manual["id"].as_i64().unwrap();
    gcs.until_job_state(manual, "interrupted").await;

    gcs.arm().await;
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Closed, events("s1"))));
    gcs.companion.fail_at("events.jsonl", CHUNK);
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    let landing = gcs.until_job_of(S1).await;
    gcs.until_job_state(landing.id, "interrupted").await;
    assert!(gcs.partial_dir(landing.id).is_dir(), "a chunk is staged");

    gcs.shelf(|shelf| shelf.pairing = Pairing::Failing(ListingError::Unreachable));
    gcs.listing_at(landed, 15).await;
    let jobs = gcs.jobs().await;
    assert_eq!(
        of(&jobs, S1)[0].state,
        "interrupted",
        "a failed listing closes nothing"
    );
    assert!(gcs.partial_dir(landing.id).is_dir());

    gcs.shelf(|shelf| {
        shelf.pairing = Pairing::Paired(DEVICE);
        shelf.remove(S1);
        shelf.remove(S2);
    });
    gcs.listing_at(landed, 30).await;
    let closed = gcs.until_job_state(landing.id, "superseded").await;
    assert_eq!(closed.reason.as_deref(), Some("not_on_vehicle"));
    until("the landing job's partial files are removed", async || {
        (!gcs.partial_dir(landing.id).exists()).then_some(())
    })
    .await;
    let jobs = gcs.jobs().await;
    let person = jobs.iter().find(|job| job.id == manual).unwrap();
    assert_eq!(
        (person.state.as_str(), person.trigger.as_str()),
        ("interrupted", "manual"),
        "a person's job is never touched"
    );
    assert!(gcs.partial_dir(manual).is_dir());
}

#[tokio::test(start_paused = true)]
async fn auto_resumes_only_failures_a_retry_can_cure() {
    let allowlist = [
        ("paused_armed", "armed", true),
        ("paused_armed", "armed_unknown", true),
        ("paused_armed", "stale", true),
        ("paused_armed", "link_lost", true),
        ("interrupted", "gcs_restarted", true),
        ("interrupted", "companion_unreachable", true),
        ("failed", "archive_write_failed", true),
        ("failed", "companion_failed", true),
        ("failed", "chunk_invalid", true),
        ("failed", "device_changed", true),
        ("failed", "hash_mismatch", false),
        ("failed", "response_forged", false),
        ("failed", "newer_generation", false),
    ];
    let setup = setup().await;
    let mut shelf = Shelf::old();
    let mut seeded = Vec::new();
    for (i, (state, reason, resumes)) in allowlist.iter().enumerate() {
        let sortie = format!("3-20261208T13{i:02}00Z");
        let files = events(&sortie);
        let id = setup
            .seed_job(&sortie, 1, &files, "landing", state, Some(reason))
            .await;
        shelf.put(offer(&sortie, 1, OfferState::Complete, files));
        seeded.push((id, *state, *reason, *resumes));
    }
    let gcs = setup.open(shelf).await;
    let before = gcs.jobs().await;
    gcs.watch_ground().await;
    gcs.arm().await;
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    gcs.until_jobs("every curable landing job resumes and verifies", |jobs| {
        seeded.iter().filter(|seed| seed.3).all(|seed| {
            jobs.iter()
                .any(|job| job.id == seed.0 && job.state == "verified")
        })
    })
    .await;
    gcs.advance_to(landed + sec(15)).await;

    let after = gcs.jobs().await;
    assert_eq!(
        after.len(),
        allowlist.len(),
        "no job is started beside them: {after:#?}"
    );
    for (id, state, reason, resumes) in seeded {
        let job = after.iter().find(|job| job.id == id).unwrap();
        if resumes {
            assert_eq!(job.state, "verified", "{state} {reason} resumes");
            assert_eq!(job.trigger, "landing");
        } else {
            let was = before.iter().find(|job| job.id == id).unwrap();
            assert_eq!(job, was, "{state} {reason} waits for a person");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn auto_resumes_a_running_landing_job_that_has_no_task() {
    let gcs = gcs(Shelf::with(vec![
        offer(OLD, 1, OfferState::Complete, events("old")),
        offer(S1, 1, OfferState::Complete, events("s1")),
    ]))
    .await;
    let leftover = seed_job(&gcs.store, S1, 1, &events("s1"), "landing", "running", None).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    let done = gcs.until_job_state(leftover, "verified").await;
    assert_eq!(done.trigger, "landing");
    assert_eq!(
        gcs.jobs().await.len(),
        1,
        "the leftover row is resumed, not doubled"
    );
}

#[tokio::test(start_paused = true)]
async fn a_running_manual_job_makes_the_sortie_operator_owned() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    let mut files = events("s1");
    files.extend(capture("s1"));
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Complete, files)));
    let landed = gcs.land().await;
    let gate = gcs.companion.pace();
    let (status, manual) = gcs.manual_start(S1, Some(&["photos/0001.jpg"])).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{manual}");
    let manual = manual["id"].as_i64().unwrap();

    gcs.listing_at(landed, 5).await;
    let jobs = gcs.jobs().await;
    assert_eq!(
        jobs.iter().map(|job| job.id).collect::<Vec<_>>(),
        [manual],
        "the take skipped while the person's job held the slot, and wrote nothing"
    );
    gate.add_permits(1000);
    gcs.until_job_state(manual, "verified").await;

    gcs.listing_at(landed, 15).await;
    gcs.run_out(landed).await;
    assert_eq!(
        gcs.calls_since(landed),
        secs(&[5, 15]),
        "the next check settles the sortie as the person's"
    );
    let jobs = gcs.jobs().await;
    assert_eq!(jobs.len(), 1, "{jobs:#?}");
    assert_eq!(jobs[0].trigger, "manual");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn simultaneous_auto_and_manual_starts_make_one_job() {
    {
        let setup = setup_threaded().await;
        let files = events("s1");
        let open = setup
            .seed_job(
                S1,
                1,
                &files,
                "landing",
                "interrupted",
                Some("gcs_restarted"),
            )
            .await;
        let gcs = setup
            .open(Shelf::with(vec![offer(S1, 1, OfferState::Complete, files)]))
            .await;
        let (held, release) = gcs.vehicles.hold();
        gcs.watch();
        tokio::task::spawn_blocking(move || {
            held.recv_timeout(Duration::from_secs(20))
                .expect("a start reaches the hold after taking the slot");
        })
        .await
        .unwrap();
        let (status, refused) = gcs.manual_start(S1, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(
            refused["code"], "retrieval_in_progress",
            "the auto start holds the slot"
        );
        release.send(()).unwrap();
        let done = gcs.until_job_state(open, "verified").await;
        assert_eq!(done.trigger, "landing");
        assert_eq!(gcs.jobs().await.len(), 1, "never two jobs");
    }
    {
        let setup = setup_threaded().await;
        let files = events("s1");
        let open = setup
            .seed_job(
                S1,
                1,
                &files,
                "landing",
                "interrupted",
                Some("gcs_restarted"),
            )
            .await;
        let gcs = Arc::new(
            setup
                .open(Shelf::with(vec![offer(S1, 1, OfferState::Complete, files)]))
                .await,
        );
        let (held, release) = gcs.vehicles.hold();
        let starting = tokio::spawn({
            let gcs = Arc::clone(&gcs);
            async move { gcs.manual_start(S1, None).await }
        });
        tokio::task::spawn_blocking(move || {
            held.recv_timeout(Duration::from_secs(20))
                .expect("a start reaches the hold after taking the slot");
        })
        .await
        .unwrap();
        gcs.watch();
        gcs.until_calls(1).await;
        release.send(()).unwrap();
        let (status, resumed) = tokio::time::timeout(Duration::from_secs(20), starting)
            .await
            .expect("the person's start answers")
            .unwrap();
        assert_eq!(status, StatusCode::ACCEPTED, "{resumed}");
        assert_eq!(
            resumed["id"], open,
            "the person's start resumes the landing job"
        );
        let done = gcs.until_job_state(open, "verified").await;
        assert_eq!(done.trigger, "manual", "and owns it; the auto take skipped");
        assert_eq!(gcs.jobs().await.len(), 1, "never two jobs");
    }
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_or_manual_sortie_is_never_auto_taken() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    let mut s2 = events("s2");
    s2.extend(capture("s2"));
    gcs.shelf(|shelf| {
        shelf.put(offer(S1, 1, OfferState::Closed, events("s1")));
        shelf.put(offer(S2, 1, OfferState::Complete, s2));
    });
    let landed = gcs.land().await;
    let (status, manual) = gcs.manual_start(S2, Some(&["photos/0001.jpg"])).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{manual}");
    let manual = manual["id"].as_i64().unwrap();
    gcs.until_job_state(manual, "verified").await;

    gcs.companion.fail_at("events.jsonl", 0);
    gcs.listing_at(landed, 5).await;
    let landing = gcs.until_job_of(S1).await;
    gcs.until_job_state(landing.id, "interrupted").await;

    let gate = Companion::gate(&gcs.companion.auto_gate);
    gcs.listing_at(landed, 15).await;
    let (status, cancelled) = gcs.cancel(landing.id).await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    gate.add_permits(1000);
    settle().await;

    gcs.shelf(|shelf| shelf.put(offer(S1, 2, OfferState::Closed, events("s1 revised"))));
    gcs.run_out(landed).await;
    let jobs = gcs.jobs().await;
    assert_eq!(
        jobs.iter()
            .map(|job| (job.id, job.state.as_str(), job.trigger.as_str()))
            .collect::<Vec<_>>(),
        [
            (manual, "verified", "manual"),
            (landing.id, "cancelled", "landing")
        ],
        "a cancel committed during the listing wins, and a person's sortie is never taken"
    );
}

#[tokio::test(start_paused = true)]
async fn cancelling_a_landing_job_stops_auto_for_that_sortie() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Closed, events("s1"))));
    let gate = gcs.companion.pace();
    gate.add_permits(1);
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    let job = gcs.until_job_of(S1).await;
    gcs.until_received(job.id, CHUNK).await;

    let (status, cancelled) = gcs.cancel(job.id).await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["state"], "cancelled");
    gate.add_permits(1000);
    gcs.until_job_state(job.id, "cancelled").await;

    gcs.shelf(|shelf| shelf.put(offer(S1, 2, OfferState::Closed, events("s1 revised"))));
    gcs.run_out(landed).await;
    let jobs = gcs.jobs().await;
    assert_eq!(
        jobs.len(),
        1,
        "auto never takes the sortie again: {jobs:#?}"
    );
    assert_eq!(jobs[0].state, "cancelled");
}

#[tokio::test(start_paused = true)]
async fn a_release_in_progress_defers_the_auto_take() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    let v1 = vec![
        file("events.jsonl", "events", "s1 events"),
        file("channels/position.jsonl", "channel", "s1 position v1"),
    ];
    gcs.shelf(|shelf| {
        shelf.put(offer(S1, 1, OfferState::Complete, v1.clone()));
        shelf.put(offer(S3, 1, OfferState::Closed, capture("s3")));
    });
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    let first = gcs.until_job_of(S1).await;
    gcs.until_job_state(first.id, "verified").await;

    let gate = Companion::gate(&gcs.companion.gcs_gate);
    let releasing = tokio::spawn({
        let router = gcs.router.clone();
        async move {
            call(
                &router,
                "POST",
                &format!("/sorties/{DEVICE}/{S1}/release"),
                Some(json!({"generation": 1})),
            )
            .await
        }
    });
    until(
        "the release holds the slot and waits on its listing",
        async || (gcs.companion.gcs_calls.load(Ordering::SeqCst) >= 1).then_some(()),
    )
    .await;
    let mut v2 = v1;
    v2[1] = file("channels/position.jsonl", "channel", "s1 position v2");
    gcs.shelf(|shelf| shelf.put(offer(S1, 2, OfferState::Complete, v2)));
    gcs.listing_at(landed, 15).await;
    assert_eq!(
        of(&gcs.jobs().await, S1).len(),
        1,
        "the take skipped while the release held the slot"
    );

    gate.add_permits(1000);
    until("the release answers", async || {
        releasing.is_finished().then_some(())
    })
    .await;
    let (status, refused) = releasing.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "release_refused_newer_generation");
    gcs.listing_at(landed, 30).await;
    let jobs = gcs
        .until_jobs(
            "the skipped take was not settled; the next check takes it",
            |jobs| {
                jobs.iter()
                    .any(|job| job.sortie == S1 && job.generation == 2 && job.trigger == "landing")
            },
        )
        .await;
    assert_eq!(of(&jobs, S1).len(), 2, "{jobs:#?}");
}

#[tokio::test(start_paused = true)]
async fn an_auto_start_writes_no_audit_row_and_shows_its_trigger() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Complete, events("s1"))));
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    let auto = gcs.until_job_of(S1).await;
    gcs.until_job_state(auto.id, "verified").await;
    assert_eq!(
        gcs.audit_kinds().await,
        Vec::<(String, Value)>::new(),
        "no person acted"
    );

    let (status, manual) = gcs.manual_start(OLD, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{manual}");
    gcs.until_job_state(manual["id"].as_i64().unwrap(), "verified")
        .await;
    let audit = gcs.audit_kinds().await;
    assert_eq!(
        audit
            .iter()
            .map(|(kind, _)| kind.as_str())
            .collect::<Vec<_>>(),
        ["records.retrieval_start"],
        "only the person's start is audited"
    );
    assert_eq!(audit[0].1["sortie_id"], OLD);

    let listed = gcs.listed_jobs().await;
    let trigger_of = |sortie: &str| {
        listed
            .iter()
            .find(|job| job["sortie_id"] == sortie)
            .unwrap_or_else(|| panic!("{sortie} listed in {listed:?}"))["trigger"]
            .clone()
    };
    assert_eq!(trigger_of(S1), "landing");
    assert_eq!(trigger_of(OLD), "manual");
    let book = gcs.retrievals.subscribe().borrow().clone();
    assert_eq!(
        book[&auto.id].trigger,
        RetrievalTrigger::Landing,
        "the stream shows it too"
    );
}

#[tokio::test(start_paused = true)]
async fn a_takeoff_mid_download_pauses_and_stops_watching() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    gcs.shelf(|shelf| {
        shelf.put(offer(S1, 1, OfferState::Closed, events("s1")));
        shelf.put(offer(S2, 1, OfferState::Complete, huge_events("s2")));
        shelf.put(offer(S3, 1, OfferState::Complete, capture("s3")));
    });
    let gate = gcs.companion.pace();
    gate.add_permits(1);
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    let job = gcs.until_job_of(S1).await;
    gcs.until_received(job.id, CHUNK).await;

    gcs.arm().await;
    let paused = gcs.until_job_state(job.id, "paused_armed").await;
    assert_eq!(paused.reason.as_deref(), Some("armed"));
    assert_eq!(
        gcs.received(job.id),
        Some(CHUNK),
        "the chunk in flight at the arm was dropped"
    );
    gcs.until_landing(None, "cleared at the arm").await;
    gcs.run_out(landed).await;
    assert_eq!(
        gcs.calls_since(landed),
        secs(&[5]),
        "the pending checks were dropped"
    );

    gate.add_permits(1000);
    gcs.shelf(|shelf| {
        shelf.put(offer(S2, 2, OfferState::Complete, events("s2")));
        let mut s3 = capture("s3");
        s3.extend(events("s3"));
        shelf.put(offer(S3, 2, OfferState::Complete, s3));
    });
    let again = gcs.land().await;
    gcs.listing_at(again, 5).await;
    let jobs = gcs
        .until_jobs("S1 resumes and S2 is taken", |jobs| {
            jobs.iter().any(|j| j.id == job.id && j.state == "verified")
                && jobs.iter().any(|j| j.sortie == S2 && j.state == "verified")
        })
        .await;
    assert_eq!(
        of(&jobs, S3).len(),
        0,
        "a sortie settled before the arm went into the baseline"
    );
    assert_eq!(
        of(&jobs, S2).len(),
        1,
        "an unsettled sortie without a job stayed new"
    );
}

#[tokio::test(start_paused = true)]
async fn a_paused_landing_job_resumes_at_the_next_landing() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    let files = events("s1");
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Closed, files.clone())));
    let gate = gcs.companion.pace();
    gate.add_permits(1);
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    let job = gcs.until_job_of(S1).await;
    gcs.until_received(job.id, CHUNK).await;
    gcs.arm().await;
    gcs.until_job_state(job.id, "paused_armed").await;

    gate.add_permits(1000);
    let again = gcs.land().await;
    gcs.listing_at(again, 5).await;
    gcs.until_job_state(job.id, "verified").await;
    assert_eq!(gcs.jobs().await.len(), 1, "resumed, not doubled");
    assert_eq!(
        gcs.companion.offsets(S1, "events.jsonl"),
        (0..files[0].bytes.len() as u64)
            .step_by(CHUNK as usize)
            .collect::<Vec<_>>(),
        "the resumed job starts where its partial file ends"
    );
}

#[tokio::test(start_paused = true)]
async fn a_paused_manual_job_is_never_auto_resumed() {
    let setup = setup().await;
    let landing = setup
        .seed_job(
            S1,
            1,
            &events("s1"),
            "landing",
            "paused_armed",
            Some("armed"),
        )
        .await;
    let manual = setup
        .seed_job(
            S2,
            1,
            &events("s2"),
            "manual",
            "paused_armed",
            Some("armed"),
        )
        .await;
    let mut shelf = Shelf::old();
    shelf.put(offer(S1, 1, OfferState::Complete, events("s1")));
    shelf.put(offer(S2, 1, OfferState::Complete, events("s2")));
    let gcs = setup.open(shelf).await;
    let before = gcs.jobs().await;
    gcs.fleet
        .set(|seen| seen.armed = Some((Armed::Armed, ArmedBasis::Telemetry)));
    gcs.watch();
    settle().await;

    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    gcs.until_job_state(landing, "verified").await;
    gcs.run_out(landed).await;
    let after = gcs.jobs().await;
    assert_eq!(
        after.iter().find(|job| job.id == manual),
        before.iter().find(|job| job.id == manual),
        "a person's paused job waits for the person"
    );
    assert_eq!(after.len(), 2);
}

#[tokio::test(start_paused = true)]
async fn an_auto_take_without_space_waits_and_says_so() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    let mut files = huge_events("s1");
    files.push(file("channels/position.jsonl", "channel", "position"));
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Complete, files)));
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    gcs.until_landing(
        Some(LandingRetrieval::StorageInsufficient),
        "the take was refused for space",
    )
    .await;
    assert_eq!(gcs.jobs().await, Vec::<Job>::new());
    gcs.listing_at(landed, 15).await;
    assert_eq!(gcs.landing(), Some(LandingRetrieval::StorageInsufficient));
    assert_eq!(
        gcs.jobs().await,
        Vec::<Job>::new(),
        "retried, refused again"
    );

    gcs.shelf(|shelf| {
        let mut files = events("s1");
        files.push(file("channels/position.jsonl", "channel", "position"));
        shelf.put(offer(S1, 2, OfferState::Complete, files));
    });
    gcs.listing_at(landed, 30).await;
    let job = gcs.until_job_of(S1).await;
    assert_eq!((job.generation, job.trigger.as_str()), (2, "landing"));
    gcs.until_landing(None, "taken, nothing is missing").await;
}

#[tokio::test(start_paused = true)]
async fn a_landing_job_that_hit_a_full_disk_resumes_at_the_next_check() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Closed, events("s1"))));
    gcs.sql(
        "CREATE TRIGGER no_index BEFORE INSERT ON sorties
         BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
    )
    .await;
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    let job = gcs.until_job_of(S1).await;
    let failed = gcs.until_job_state(job.id, "failed").await;
    assert_eq!(failed.reason.as_deref(), Some("archive_write_failed"));

    gcs.sql("DROP TRIGGER no_index;").await;
    gcs.listing_at(landed, 15).await;
    gcs.until_job_state(job.id, "verified").await;
    assert_eq!(gcs.jobs().await.len(), 1, "resumed, not doubled");
}

#[tokio::test(start_paused = true)]
async fn an_interrupted_landing_job_resumes_at_the_first_ground_state() {
    let setup = setup().await;
    let files = events("s1");
    let running = setup
        .seed_job(S1, 1, &files, "landing", "running", None)
        .await;
    let mut shelf = Shelf::old();
    shelf.put(offer(S1, 1, OfferState::Complete, files));
    let gcs = setup.open(shelf).await;
    let restarted = gcs.jobs().await;
    assert_eq!(
        (restarted[0].state.as_str(), restarted[0].reason.as_deref()),
        ("interrupted", Some("gcs_restarted"))
    );

    let started = Instant::now();
    gcs.watch();
    let done = gcs.until_job_state(running, "verified").await;
    assert_eq!(done.trigger, "landing");
    assert_eq!(
        Instant::now(),
        started,
        "resumed at the first ground state, without a landing or a check"
    );
    assert_eq!(gcs.landing(), None);
}

#[tokio::test(start_paused = true)]
async fn a_restart_while_watching_keeps_only_open_landing_jobs() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Closed, events("s1"))));
    let gate = gcs.companion.pace();
    gate.add_permits(1);
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    let job = gcs.until_job_of(S1).await;
    gcs.until_received(job.id, CHUNK).await;
    gcs.shelf(|shelf| shelf.put(offer(S2, 1, OfferState::Complete, events("s2"))));

    let gcs = gcs.restart().await;
    gate.add_permits(1000);
    let reopened = gcs.until_job_state(job.id, "interrupted").await;
    assert_eq!(reopened.reason.as_deref(), Some("gcs_restarted"));
    gcs.watch();
    gcs.until_job_state(job.id, "verified").await;

    gcs.arm().await;
    gcs.shelf(|shelf| shelf.put(offer(S3, 1, OfferState::Complete, events("s3"))));
    let again = gcs.land().await;
    gcs.listing_at(again, 5).await;
    gcs.until_job_of(S3).await;
    gcs.run_out(again).await;
    let taken: BTreeSet<String> = gcs.jobs().await.into_iter().map(|job| job.sortie).collect();
    assert_eq!(
        taken,
        BTreeSet::from([S1.to_owned(), S3.to_owned()]),
        "the sortie left untaken by the restart joined the new baseline"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn stopping_the_watcher_mid_start_frees_the_slot() {
    let setup = setup_threaded().await;
    let files = events("s1");
    let open = setup
        .seed_job(
            S1,
            1,
            &files,
            "landing",
            "interrupted",
            Some("gcs_restarted"),
        )
        .await;
    let gcs = setup
        .open(Shelf::with(vec![offer(S1, 1, OfferState::Complete, files)]))
        .await;
    let (held, release) = gcs.vehicles.hold();
    gcs.watch();
    tokio::task::spawn_blocking(move || {
        held.recv_timeout(Duration::from_secs(20))
            .expect("a start reaches the hold after taking the slot");
    })
    .await
    .unwrap();

    let auto = gcs.auto();
    let mut stopping = Box::pin(async move { auto.stop().await });
    // One poll, so the stop is under way before the held start goes on.
    let stopped = tokio::select! {
        biased;
        () = &mut stopping => true,
        () = std::future::ready(()) => false,
    };
    release.send(()).unwrap();
    if !stopped {
        tokio::time::timeout(Duration::from_secs(20), stopping)
            .await
            .expect("the watcher stops");
    }

    let (status, resumed) = gcs.manual_start_once_free(S1).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{resumed}");
    assert_eq!(
        resumed["id"], open,
        "the row the stopped start left resumes later"
    );
    gcs.until_job_state(open, "verified").await;
}

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// Wall-clock milliseconds, the clock prune ranks and ages rows by.
fn wall_ms() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

fn shows(book: &RetrievalBook, id: i64, sortie: &str, state: RetrievalState) -> bool {
    book.get(&id)
        .is_some_and(|job| job.sortie_id == sortie && job.state == state)
}

impl Gcs {
    /// The book, as the app stream reads it, once `done` holds for it.
    async fn until_book(&self, what: &str, done: impl Fn(&RetrievalBook) -> bool) -> RetrievalBook {
        let book = self.retrievals.subscribe();
        until(what, async || {
            let seen = book.borrow();
            done(&seen).then(|| seen.clone())
        })
        .await
    }

    async fn set_updated_at(&self, id: i64, updated_at_ms: i64) {
        self.store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "UPDATE retrieval_jobs SET updated_at_ms = ?2 WHERE id = ?1",
                    params![id, updated_at_ms],
                )?;
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
    }

    /// The id `GET /retrievals` lists for the sortie's running job.
    async fn until_listed_running(&self, sortie: &str) -> i64 {
        until(
            &format!("a running job of {sortie} is listed"),
            async || {
                self.listed_jobs()
                    .await
                    .into_iter()
                    .find(|job| job["sortie_id"] == sortie && job["state"] == "running")
                    .map(|job| job["id"].as_i64().unwrap())
            },
        )
        .await
    }

    /// A landing that lists one new sortie. Its landing job is held running, and its id is the
    /// one `GET /retrievals` lists.
    async fn held_landing_job_of(&self, sortie: &str) -> (i64, Arc<Semaphore>) {
        let chunks = self.companion.pace();
        self.arm().await;
        self.shelf(|shelf| shelf.put(offer(sortie, 1, OfferState::Complete, events(sortie))));
        let landed = self.land().await;
        self.listing_at(landed, 5).await;
        (self.until_listed_running(sortie).await, chunks)
    }

    /// The book shows the held job running, then verified once its chunks flow.
    async fn book_shows_it_through(&self, id: i64, sortie: &str, chunks: Arc<Semaphore>) {
        self.until_book(
            &format!("the book shows job {id} running on {sortie}"),
            |book| shows(book, id, sortie, RetrievalState::Running),
        )
        .await;
        chunks.add_permits(1 << 20);
        self.until_book(
            &format!("the book shows job {id} verified on {sortie}"),
            |book| shows(book, id, sortie, RetrievalState::Verified),
        )
        .await;
    }
}

/// The verifier's probe of #127 (G6-03). A landing job N verifies and the book shows it. N is
/// backdated, and the cancel of a failed manual job M prunes it. A person then starts S3, which
/// lists no judgment files, so the watcher never took it. The new job's chunks wait.
struct PrunedUnderTheBook {
    gcs: Gcs,
    cancelled: i64,
    pruned: i64,
    new: i64,
}

async fn a_landing_job_pruned_under_the_book() -> PrunedUnderTheBook {
    let setup = setup().await;
    let cancelled = setup
        .seed_job(
            S1,
            1,
            &events("s1"),
            "manual",
            "failed",
            Some("companion_failed"),
        )
        .await;
    let gcs = setup.open(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    gcs.shelf(|shelf| {
        shelf.put(offer(S2, 1, OfferState::Complete, events("s2")));
        shelf.put(offer(S3, 1, OfferState::Complete, capture("s3")));
    });
    let landed = gcs.land().await;
    gcs.listing_at(landed, 5).await;
    let book = gcs
        .until_book("the book shows the landing job of S2 verified", |book| {
            book.values()
                .any(|job| job.sortie_id == S2 && job.state == RetrievalState::Verified)
        })
        .await;
    let pruned = book
        .values()
        .find(|job| job.sortie_id == S2)
        .map(|job| job.id)
        .unwrap();
    gcs.set_updated_at(pruned, wall_ms() - 100 * DAY_MS).await;

    let (status, body) = gcs.cancel(cancelled).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        gcs.listed_jobs()
            .await
            .iter()
            .all(|job| job["id"] != pruned),
        "the cancel's prune deletes N"
    );

    gcs.companion.pace();
    let (status, body) = gcs.manual_start(S3, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let new = body["id"].as_i64().unwrap();
    PrunedUnderTheBook {
        gcs,
        cancelled,
        pruned,
        new,
    }
}

#[tokio::test(start_paused = true)]
async fn a_job_pruned_while_the_book_shows_it_never_hides_a_new_job() {
    let PrunedUnderTheBook {
        gcs, pruned, new, ..
    } = a_landing_job_pruned_under_the_book().await;

    assert!(
        new > pruned,
        "the new job's id {new} is above the pruned job's {pruned}"
    );
    let book = gcs
        .until_book("the book holds the new job running on S3", |book| {
            shows(book, new, S3, RetrievalState::Running)
        })
        .await;
    assert!(
        shows(&book, pruned, S2, RetrievalState::Verified),
        "N's entry still shows verified on S2: {:?}",
        book.get(&pruned)
    );
    let listed = gcs.listed_jobs().await;
    let job = listed
        .iter()
        .find(|job| job["id"] == new)
        .unwrap_or_else(|| panic!("job {new} listed in {listed:?}"));
    assert_eq!(job["sortie_id"], S3);
    assert_eq!(
        job["state"], "running",
        "GET /retrievals and the book agree on the new job"
    );
}

#[tokio::test(start_paused = true)]
async fn a_clock_stepped_back_never_gives_a_landing_job_id_twice() {
    let setup = setup().await;
    let ahead = wall_ms() + 365 * DAY_MS;
    setup
        .store
        .write(Durability::Normal, move |tx| {
            for i in 0..1000_i64 {
                tx.execute(
                    "INSERT INTO retrieval_jobs (device_id, sortie_id, sysid, generation, origin,
                         end_reason, holding, files_json, total_bytes, state, trigger,
                         created_at_ms, updated_at_ms)
                     VALUES (?1, ?2, 3, 1, 'real', 'disarm', 'some', '[]', 0, 'verified',
                         'landing', ?3, ?3)",
                    params![
                        DEVICE,
                        format!("4-20261108T00{:02}{:02}Z", i / 60, i % 60),
                        ahead
                    ],
                )?;
            }
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    let gcs = setup.open(Shelf::old()).await;
    gcs.watch_ground().await;

    let (first, chunks) = gcs.held_landing_job_of(S1).await;
    gcs.book_shows_it_through(first, S1, chunks).await;
    let (second, chunks) = gcs.held_landing_job_of(S2).await;
    assert_ne!(first, second, "two landing jobs never share an id");
    assert!(second > first, "ids rise: {first} then {second}");
    gcs.book_shows_it_through(second, S2, chunks).await;
}

#[tokio::test(start_paused = true)]
async fn cancelling_a_pruned_job_id_never_cancels_another_job() {
    let PrunedUnderTheBook {
        gcs,
        cancelled,
        pruned,
        new,
    } = a_landing_job_pruned_under_the_book().await;

    let (status, body) = gcs.cancel(pruned).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "unknown_retrieval");

    let listed = gcs.listed_jobs().await;
    let job = listed
        .iter()
        .find(|job| job["id"] == new)
        .unwrap_or_else(|| panic!("job {new} listed in {listed:?}"));
    assert_eq!(job["state"], "running", "the new job is not cancelled");
    gcs.until_book("the book still shows the new job running", |book| {
        shows(book, new, S3, RetrievalState::Running)
    })
    .await;
    let cancels: Vec<Value> = gcs
        .audit_kinds()
        .await
        .into_iter()
        .filter(|(kind, _)| kind == "records.retrieval_cancel")
        .map(|(_, params)| params)
        .collect();
    assert_eq!(cancels.len(), 1, "only M's cancel is audited: {cancels:?}");
    assert_eq!(cancels[0]["job_id"], cancelled);
}

#[tokio::test(start_paused = true)]
async fn a_deleted_sortie_is_never_retrieved_by_the_landing_watcher() {
    let gcs = gcs(Shelf::old()).await;
    gcs.watch_ground().await;
    gcs.arm().await;
    let mut s1 = events("s1");
    s1.extend(capture("s1"));
    gcs.shelf(|shelf| shelf.put(offer(S1, 1, OfferState::Complete, s1)));
    gcs.store
        .write(Durability::Normal, |tx| {
            tx.execute(
                "INSERT INTO sortie_deletions (device_id, sortie_id, generation, sysid, origin,
                     file_count, bytes, reason, deleted_by, deleted_at_ms)
                 VALUES (?1, ?2, 1, 3, 'real', 2, 10, '시험 비행', 'user:7', 0)",
                params![DEVICE, S1],
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();

    let landed = gcs.land().await;
    gcs.run_out(landed).await;
    let jobs = gcs.jobs().await;
    assert!(
        jobs.is_empty(),
        "the landing sortie was deleted by a person, so no landing job is written: {:?}",
        jobs.iter()
            .map(|job| (&job.sortie, &job.state))
            .collect::<Vec<_>>()
    );
}
