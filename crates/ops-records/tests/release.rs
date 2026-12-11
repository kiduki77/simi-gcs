//! Releasing a sortie's originals on the companion: `POST /sorties/{device_id}/{sortie_id}/release`
//! (spec REC-20, appendix B `SortieRelease`).
//!
//! The guard is asked at three points. Tests that arm the vehicle between them do it without
//! counting the guard's reads where they can: the check right before the DELETE (G20) is reached by
//! arming inside the precondition listing call, which comes after the hash check and before the
//! intent. Only the check after hashing (F23) has no port call before it, so that one test arms the
//! vehicle on the guard's second fleet read.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use ops_api::{
    Armed, ArmedBasis, ArmedGuard, Availabilities, Availability, BlockReason, Blocker, Clock,
    FleetSnapshot, Fresh, GuardDecision, GuardScope, GuardSite, IdentityState, LinkId, LinkState,
    Priority, RouteSummary, Stamp, Sysid, SysidSet, VehicleOrigin, VehicleSnapshot, VehicleStates,
};
use ops_records::RecordOrigin;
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
    ChunkError, ChunkRequest, CompanionFilesPort, RetrievalParts, Retrievals,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::rusqlite::params;
use simi_store::{Durability, Store, StoreError};
use tempfile::TempDir;
use tokio::sync::{Notify, Semaphore, mpsc, watch};
use tokio::task::JoinHandle;
use tower::ServiceExt;

const PREFIX: &str = "/api/ops/v1";
const DEVICE: &str = "dx-0123456789ABCDEF";
const OTHER_DEVICE: &str = "dx-FEDCBA9876543210";
const SORTIE: &str = "3-20261208T101500Z";
const JSON: &str = "application/json";
const CHUNK: u64 = 4;
/// A safety net for waits on a gate. Never used to order events.
const WAIT: Duration = Duration::from_secs(10);
const ROLE_HEADER: &str = "x-test-role";

const A: &[u8] = b"aaaa";
const B: &[u8] = b"bbbbbbbb";
const FILES: [(&str, &[u8]); 2] = [("a.bin", A), ("d/b.bin", B)];
const FILES_BYTES: i64 = 12;

/// An admin, or an operator when the request carries `x-test-role: operator`.
struct People;

impl Authenticator for People {
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let operator = headers
            .get(ROLE_HEADER)
            .is_some_and(|role| role.as_bytes() == b"operator");
        Box::pin(async move {
            Ok(Some(if operator {
                Actor::User {
                    id: 2,
                    username: "operator".to_owned(),
                    role: Role::Operator,
                }
            } else {
                Actor::User {
                    id: 1,
                    username: "admin".to_owned(),
                    role: Role::Admin,
                }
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

fn file(path: &str, bytes: &[u8]) -> SortieFile {
    SortieFile {
        path: path.to_owned(),
        role: "channel".to_owned(),
        sha256: sha_hex(bytes),
        bytes: bytes.len() as u64,
    }
}

fn key() -> SortieKey {
    SortieKey {
        device: DeviceId::parse(DEVICE).unwrap(),
        sortie: SortieId::parse(SORTIE).unwrap(),
    }
}

/// The guard's clock. Frozen, so a sample stamped at the test's start stays fresh however slow the
/// machine is, and one stamped a minute before it is stale.
struct Frozen(Stamp);

impl Clock for Frozen {
    fn now(&self) -> Stamp {
        self.0
    }
}

fn before(now: Stamp, by: Duration) -> Stamp {
    Stamp {
        wall: now.wall.checked_sub(by).unwrap_or(SystemTime::UNIX_EPOCH),
        mono: now
            .mono
            .checked_sub(by)
            .expect("the clock has run a minute"),
    }
}

fn route() -> RouteSummary {
    RouteSummary {
        link: LinkId::new(1),
        autopilot_component: 1,
        priority: Priority(10),
        signed: false,
    }
}

fn seen(armed: Armed, at: Stamp) -> Fresh<(Armed, ArmedBasis)> {
    Fresh::observed((armed, ArmedBasis::Telemetry), at)
}

fn vehicle(
    sysid: u8,
    link: LinkState,
    armed: Fresh<(Armed, ArmedBasis)>,
    identity: IdentityState,
    now: Stamp,
) -> VehicleSnapshot {
    VehicleSnapshot {
        armed,
        ..VehicleSnapshot::unobserved(
            Sysid::new(sysid).unwrap(),
            VehicleOrigin::Real,
            link,
            identity,
            Availabilities::from_fn(|_| Availability::Allowed),
            now,
        )
    }
}

struct Fleet {
    sender: watch::Sender<FleetSnapshot>,
    /// The frozen instant the guard reads.
    now: Stamp,
}

impl Fleet {
    fn alive(&self) -> LinkState {
        LinkState::Alive {
            route: route(),
            last_heartbeat: self.now,
        }
    }

    fn lost(&self) -> LinkState {
        LinkState::Lost {
            since: before(self.now, Duration::from_secs(60)),
            last_route: route(),
        }
    }

    fn long_ago(&self) -> Stamp {
        before(self.now, Duration::from_secs(60))
    }

    fn set(&self, snapshot: VehicleSnapshot) {
        self.sender.send_modify(|fleet| {
            let mut next = (**fleet).clone();
            next.insert(snapshot.sysid, Arc::new(snapshot));
            *fleet = Arc::new(next);
        });
    }

    /// `sysid` on a live link, seen `armed` at the guard's instant.
    fn put(&self, sysid: u8, armed: Armed) {
        self.set(vehicle(
            sysid,
            self.alive(),
            seen(armed, self.now),
            IdentityState::Ok,
            self.now,
        ));
    }

    fn forget(&self, sysid: u8) {
        self.sender.send_modify(|fleet| {
            let mut next = (**fleet).clone();
            next.remove(&Sysid::new(sysid).unwrap());
            *fleet = Arc::new(next);
        });
    }
}

impl VehicleStates for Fleet {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.sender.borrow().get(&sysid).cloned()
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.sender.subscribe()
    }
}

/// The fleet as the guard alone reads it: `ArmedGuard::check` subscribes once per check. It can
/// arm vehicle 3 on the Nth check from now.
struct GuardFleet {
    fleet: Arc<Fleet>,
    reads: AtomicUsize,
    arm_from: Mutex<Option<usize>>,
}

impl GuardFleet {
    fn arm_on_read(&self, nth: usize) {
        *self.arm_from.lock().unwrap() = Some(self.reads.load(Ordering::SeqCst) + nth);
    }
}

impl VehicleStates for GuardFleet {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.fleet.snapshot(sysid)
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        let read = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
        if self
            .arm_from
            .lock()
            .unwrap()
            .is_some_and(|from| read >= from)
        {
            self.fleet.put(3, Armed::Armed);
        }
        self.fleet.subscribe()
    }
}

/// Holds a fake port's call until the test opens it.
struct Gate {
    reached: mpsc::UnboundedSender<()>,
    open: Arc<Semaphore>,
}

impl Gate {
    async fn pass(self) {
        let _ = self.reached.send(());
        if let Ok(permit) = self.open.acquire().await {
            permit.forget();
        }
    }
}

struct Held {
    reached: mpsc::UnboundedReceiver<()>,
    open: Arc<Semaphore>,
}

fn gate() -> (Gate, Held) {
    let (reached, waiting) = mpsc::unbounded_channel();
    let open = Arc::new(Semaphore::new(0));
    (
        Gate {
            reached,
            open: Arc::clone(&open),
        },
        Held {
            reached: waiting,
            open,
        },
    )
}

impl Held {
    /// Waits until the held call is made, or fails with the answer `request` gave instead.
    async fn reached(&mut self, request: &mut JoinHandle<(StatusCode, Value)>) {
        tokio::time::timeout(WAIT, async {
            tokio::select! {
                got = self.reached.recv() => assert!(got.is_some(), "the gate was dropped"),
                answer = &mut *request => panic!("answered before reaching the gate: {answer:?}"),
            }
        })
        .await
        .expect("the held call is made");
    }

    fn open(&self) {
        self.open.add_permits(1);
    }
}

/// One listing the fake companion answers.
#[derive(Clone)]
enum Listed {
    NotPaired,
    Paired {
        device: String,
        listing: Result<OfferedSorties, ListingError>,
    },
}

impl Listed {
    fn answer(self) -> CompanionListing {
        match self {
            Listed::NotPaired => CompanionListing::NotPaired,
            Listed::Paired { device, listing } => CompanionListing::Paired {
                device: DeviceId::parse(&device).unwrap(),
                listing,
            },
        }
    }
}

fn rejection(index: u32) -> RejectedOffer {
    RejectedOffer {
        index,
        reason: OfferRejection::Invalid,
        detail: "manifest unreadable".to_owned(),
    }
}

/// A listing from the key's device offering `sorties`, with `rejected` refused entries.
fn listed(sorties: Vec<OfferedSortie>, rejected: u32) -> Listed {
    listed_by(DEVICE, sorties, rejected)
}

fn listed_by(device: &str, sorties: Vec<OfferedSortie>, rejected: u32) -> Listed {
    Listed::Paired {
        device: device.to_owned(),
        listing: Ok(OfferedSorties {
            sorties,
            rejected: (0..rejected).map(rejection).collect(),
        }),
    }
}

fn absent() -> Listed {
    listed(Vec::new(), 0)
}

fn unreadable(error: ListingError) -> Listed {
    Listed::Paired {
        device: DEVICE.to_owned(),
        listing: Err(error),
    }
}

fn offer(generation: u64, state: OfferState, files: &[SortieFile]) -> OfferedSortie {
    offer_of(SORTIE, generation, state, files)
}

fn offer_of(
    sortie: &str,
    generation: u64,
    state: OfferState,
    files: &[SortieFile],
) -> OfferedSortie {
    OfferedSortie {
        sortie: SortieId::parse(sortie).unwrap(),
        generation: NonZeroU64::new(generation).unwrap(),
        state,
        end: EndReason::Disarm,
        armed_at_ms: Some(1_765_000_000_000),
        disarmed_at_ms: Some(1_765_000_600_000),
        files: files.to_vec(),
    }
}

/// The vehicle offering the sortie at `generation` with `files`, complete.
fn offering(generation: u64, files: &[SortieFile]) -> Listed {
    listed(vec![offer(generation, OfferState::Complete, files)], 0)
}

type Hook = Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>;

#[derive(Default)]
struct ListingsState {
    script: VecDeque<Listed>,
    fallback: Option<Listed>,
    calls: Vec<u8>,
    hook: Option<Hook>,
    gate: Option<Gate>,
}

/// The companion's listing: scripted answers in call order, then a fallback. Records the sysid of
/// every call.
#[derive(Clone, Default)]
struct Listings(Arc<Mutex<ListingsState>>);

impl Listings {
    fn next(&self, listed: Listed) {
        self.0.lock().unwrap().script.push_back(listed);
    }

    fn then(&self, listed: Listed) {
        self.0.lock().unwrap().fallback = Some(listed);
    }

    /// Runs `hook` inside the next call, before it answers.
    fn on_next_call(&self, hook: impl FnOnce() -> BoxFuture<'static, ()> + Send + 'static) {
        self.0.lock().unwrap().hook = Some(Box::new(hook));
    }

    fn hold_next_call(&self) -> Held {
        let (gate, held) = gate();
        self.0.lock().unwrap().gate = Some(gate);
        held
    }

    fn calls(&self) -> Vec<u8> {
        self.0.lock().unwrap().calls.clone()
    }
}

impl CompanionSortiesPort for Listings {
    fn list(&self, sysid: Sysid) -> BoxFuture<'_, CompanionListing> {
        let (answer, hook, gate) = {
            let mut state = self.0.lock().unwrap();
            state.calls.push(sysid.get());
            let answer = state
                .script
                .pop_front()
                .or_else(|| state.fallback.clone())
                .expect("a listing is scripted");
            (answer, state.hook.take(), state.gate.take())
        };
        Box::pin(async move {
            if let Some(hook) = hook {
                hook().await;
            }
            if let Some(gate) = gate {
                gate.pass().await;
            }
            answer.answer()
        })
    }
}

type Call = (u8, String, String, u64);

fn call(sysid: u8, generation: u64) -> Call {
    (sysid, DEVICE.to_owned(), SORTIE.to_owned(), generation)
}

enum Reply {
    Answer(Result<ReleaseAnswer, ReleaseCallError>),
    Panic,
}

fn released(generation: u64) -> Reply {
    Reply::Answer(Ok(ReleaseAnswer::Released {
        generation: NonZeroU64::new(generation),
        already: false,
        reason: SortieReleaseVehicleReason::ReleasedByGcs,
    }))
}

fn tombstone(generation: Option<u64>, reason: SortieReleaseVehicleReason) -> Reply {
    Reply::Answer(Ok(ReleaseAnswer::Released {
        generation: generation.and_then(NonZeroU64::new),
        already: true,
        reason,
    }))
}

type PairingHook = Box<dyn FnOnce(&mut HashMap<String, u8>) + Send>;

#[derive(Default)]
struct ReleasesState {
    /// Device id to the sysid it is paired to, as the registry holds it.
    paired: HashMap<String, u8>,
    /// Every call of `release`.
    asked: Vec<Call>,
    /// The calls that passed the pairing check: the DELETEs that left.
    sent: Vec<Call>,
    script: VecDeque<Reply>,
    gate: Option<Gate>,
    on_call: Option<PairingHook>,
}

/// The companion's release call. It reads the pairing when called, as the assembly's port does,
/// and answers `NotPaired` without sending unless `sysid` is still paired to `device`. Unscripted
/// calls answer a signed 200 for the generation asked.
#[derive(Clone, Default)]
struct Releases(Arc<Mutex<ReleasesState>>);

impl Releases {
    fn pair(&self, device: &str, sysid: u8) {
        self.0
            .lock()
            .unwrap()
            .paired
            .insert(device.to_owned(), sysid);
    }

    fn unpair(&self, device: &str) {
        self.0.lock().unwrap().paired.remove(device);
    }

    fn reply(&self, reply: Reply) {
        self.0.lock().unwrap().script.push_back(reply);
    }

    /// Changes the pairing when `release` is next called, before it checks the pairing.
    fn on_call(&self, hook: impl FnOnce(&mut HashMap<String, u8>) + Send + 'static) {
        self.0.lock().unwrap().on_call = Some(Box::new(hook));
    }

    fn hold_next_call(&self) -> Held {
        let (gate, held) = gate();
        self.0.lock().unwrap().gate = Some(gate);
        held
    }

    fn asked(&self) -> Vec<Call> {
        self.0.lock().unwrap().asked.clone()
    }

    fn sent(&self) -> Vec<Call> {
        self.0.lock().unwrap().sent.clone()
    }
}

impl CompanionReleasePort for Releases {
    fn paired_sysid(&self, device: &DeviceId) -> Option<Sysid> {
        self.0
            .lock()
            .unwrap()
            .paired
            .get(device.as_str())
            .and_then(|sysid| Sysid::new(*sysid))
    }

    fn release(
        &self,
        sysid: Sysid,
        device: &DeviceId,
        sortie: &SortieId,
        generation: NonZeroU64,
    ) -> BoxFuture<'_, Result<ReleaseAnswer, ReleaseCallError>> {
        let mut state = self.0.lock().unwrap();
        let made = (
            sysid.get(),
            device.to_string(),
            sortie.to_string(),
            generation.get(),
        );
        state.asked.push(made.clone());
        if let Some(hook) = state.on_call.take() {
            hook(&mut state.paired);
        }
        if state.paired.get(device.as_str()) != Some(&sysid.get()) {
            return Box::pin(async { Err(ReleaseCallError::NotPaired) });
        }
        state.sent.push(made);
        let reply = state
            .script
            .pop_front()
            .unwrap_or_else(|| released(generation.get()));
        let gate = state.gate.take();
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.pass().await;
            }
            match reply {
                Reply::Answer(answer) => answer,
                Reply::Panic => panic!("the companion call panicked"),
            }
        })
    }
}

/// The companion's files, for the manual starts some tests run. Each fetch first takes a permit
/// when `paced` is set, and fails as unreachable at `fail_at` bytes into a file.
#[derive(Clone, Default)]
struct Files {
    served: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    fail_at: Arc<Mutex<Option<u64>>>,
    paced: Arc<Mutex<Option<Arc<Semaphore>>>>,
}

impl Files {
    fn serve(&self, path: &str, bytes: &[u8]) {
        self.served
            .lock()
            .unwrap()
            .insert(path.to_owned(), bytes.to_vec());
    }

    fn pace(&self) -> Arc<Semaphore> {
        let gate = Arc::new(Semaphore::new(0));
        *self.paced.lock().unwrap() = Some(Arc::clone(&gate));
        gate
    }
}

impl CompanionFilesPort for Files {
    fn fetch(&self, _: Sysid, chunk: ChunkRequest) -> BoxFuture<'_, Result<Vec<u8>, ChunkError>> {
        Box::pin(async move {
            let gate = self.paced.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.acquire().await.unwrap().forget();
            }
            if self
                .fail_at
                .lock()
                .unwrap()
                .is_some_and(|at| chunk.offset >= at)
            {
                return Err(ChunkError::Unreachable);
            }
            let served = self.served.lock().unwrap();
            let bytes = served.get(&chunk.path).ok_or(ChunkError::SortieChanged)?;
            let start = usize::try_from(chunk.offset).unwrap().min(bytes.len());
            let end = (start + usize::try_from(chunk.len).unwrap()).min(bytes.len());
            Ok(bytes[start..end].to_vec())
        })
    }
}

/// A stored release row.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    id: i64,
    device_id: String,
    sortie_id: String,
    generation: i64,
    sysid: i64,
    state: String,
    reason: Option<String>,
    vehicle_reason: Option<String>,
    vehicle_generation: Option<i64>,
    file_count: i64,
    total_bytes: i64,
    attempt: i64,
    requested_by: String,
    requested_at_ms: i64,
    answered_at_ms: Option<i64>,
}

impl Row {
    /// Generation, state, reason and attempt.
    fn brief(&self) -> (i64, &str, Option<&str>, i64) {
        (
            self.generation,
            self.state.as_str(),
            self.reason.as_deref(),
            self.attempt,
        )
    }
}

fn briefs(rows: &[Row]) -> Vec<(i64, &str, Option<&str>, i64)> {
    rows.iter().map(Row::brief).collect()
}

#[track_caller]
fn assert_body_is_row(body: &Value, row: &Row) {
    assert_eq!(
        body,
        &json!({
            "release_id": row.id,
            "device_id": row.device_id,
            "sortie_id": row.sortie_id,
            "generation": row.generation,
            "state": row.state,
            "reason": row.reason,
            "vehicle_reason": row.vehicle_reason,
            "vehicle_generation": row.vehicle_generation,
            "sysid": row.sysid,
            "file_count": row.file_count,
            "total_bytes": row.total_bytes,
            "attempt": row.attempt,
            "requested_by": row.requested_by,
            "requested_at_ms": row.requested_at_ms,
            "answered_at_ms": row.answered_at_ms,
        }),
        "the answer is the stored row"
    );
}

#[track_caller]
fn assert_error(answer: &(StatusCode, Value), status: StatusCode, code: &str, params: &Value) {
    assert_eq!(answer.0, status, "{}", answer.1);
    assert_eq!(answer.1["code"], code, "{}", answer.1);
    assert_eq!(&answer.1["params"], params, "{}", answer.1);
}

fn request(method: &str, path: &str, content_type: Option<&str>, body: &str) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(format!("{PREFIX}{path}"))
        .header("host", "localhost");
    if let Some(content_type) = content_type {
        builder = builder.header("content-type", content_type);
    }
    builder.body(Body::from(body.to_owned())).unwrap()
}

fn release_path(device: &str, sortie: &str) -> String {
    format!("/sorties/{device}/{sortie}/release")
}

fn release_request(sortie: &str, generation: u64) -> Request<Body> {
    request(
        "POST",
        &release_path(DEVICE, sortie),
        Some(JSON),
        &json!({ "generation": generation }).to_string(),
    )
}

async fn send(router: Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    (status, value)
}

struct Gcs {
    router: Router,
    store: Store,
    archive: Archive,
    fleet: Arc<Fleet>,
    guard_fleet: Arc<GuardFleet>,
    guard: ArmedGuard,
    listings: Listings,
    releases: Releases,
    files: Files,
    retrievals: Retrievals,
    _dir: TempDir,
}

/// Vehicle 3, disarmed on a live link, its companion `DEVICE` paired, listing nothing unless a
/// test scripts it.
async fn gcs() -> Gcs {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, ops_records::MIGRATIONS])
        .await
        .unwrap();
    let now = Stamp::now();
    let fleet = Arc::new(Fleet {
        sender: watch::channel(Arc::new(BTreeMap::new())).0,
        now,
    });
    fleet.put(3, Armed::Disarmed);
    let guard_fleet = Arc::new(GuardFleet {
        fleet: Arc::clone(&fleet),
        reads: AtomicUsize::new(0),
        arm_from: Mutex::new(None),
    });
    let guard = ArmedGuard::new(guard_fleet.clone(), Arc::new(Frozen(now)));
    let listings = Listings::default();
    listings.then(absent());
    let releases = Releases::default();
    releases.pair(DEVICE, 3);
    let files = Files::default();
    let archive = Archive::new(dir.path().join("sorties"));
    let fakes = Fakes {
        store,
        archive,
        guard,
        fleet,
        listings,
        releases,
        files,
    };
    let (retrievals, router) = fakes.serve().await;
    let Fakes {
        store,
        archive,
        guard,
        fleet,
        listings,
        releases,
        files,
    } = fakes;
    Gcs {
        router,
        store,
        archive,
        fleet,
        guard_fleet,
        guard,
        listings,
        releases,
        files,
        retrievals,
        _dir: dir,
    }
}

/// What a GCS process is built over, kept across a restart.
struct Fakes {
    store: Store,
    archive: Archive,
    guard: ArmedGuard,
    fleet: Arc<Fleet>,
    listings: Listings,
    releases: Releases,
    files: Files,
}

impl Fakes {
    async fn serve(&self) -> (Retrievals, Router) {
        let retrievals = Retrievals::open(RetrievalParts {
            store: self.store.clone(),
            archive: self.archive.clone(),
            guard: self.guard.clone(),
            vehicles: self.fleet.clone(),
            listings: Arc::new(self.listings.clone()),
            files: Arc::new(self.files.clone()),
            releases: Arc::new(self.releases.clone()),
            on_indexed: Arc::new(|| {}),
            on_deleted: Arc::new(|| {}),
            chunk_bytes: CHUNK,
        })
        .await
        .unwrap();
        let api = Api::new(ApiContext::new(self.store.clone(), Arc::new(People)))
            .nest(PREFIX, ops_records::release_routes(retrievals.clone()))
            .nest(PREFIX, ops_records::retrieval_routes(retrievals.clone()));
        (retrievals, api.into_parts().0)
    }
}

impl Gcs {
    /// The GCS stopped and started again on the same store, archive and companion.
    async fn restarted(mut self) -> Gcs {
        self.retrievals.stop().await;
        let fakes = Fakes {
            store: self.store.clone(),
            archive: self.archive.clone(),
            guard: self.guard.clone(),
            fleet: Arc::clone(&self.fleet),
            listings: self.listings.clone(),
            releases: self.releases.clone(),
            files: self.files.clone(),
        };
        let (retrievals, router) = fakes.serve().await;
        self.retrievals = retrievals;
        self.router = router;
        self
    }

    async fn call(&self, request: Request<Body>) -> (StatusCode, Value) {
        send(self.router.clone(), request).await
    }

    async fn release(&self, generation: u64) -> (StatusCode, Value) {
        self.call(release_request(SORTIE, generation)).await
    }

    fn spawn_release(&self, generation: u64) -> JoinHandle<(StatusCode, Value)> {
        tokio::spawn(send(
            self.router.clone(),
            release_request(SORTIE, generation),
        ))
    }

    async fn start_once(&self) -> (StatusCode, Value) {
        self.call(request(
            "POST",
            "/vehicles/3/retrievals",
            Some(JSON),
            &json!({ "sortie_id": SORTIE }).to_string(),
        ))
        .await
    }

    async fn until_job(&self, id: &Value, state: &str) -> Value {
        let mut last = Value::Null;
        for _ in 0..500 {
            let (status, page) = self.call(request("GET", "/retrievals", None, "")).await;
            assert_eq!(status, StatusCode::OK, "{page}");
            if let Some(job) = page["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .find(|job| job["id"] == *id)
            {
                if job["state"] == state {
                    return job.clone();
                }
                last = job.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("job {id} never reached {state}: last {last}");
    }

    fn generation_dir(&self, key: &SortieKey, generation: u64) -> PathBuf {
        self.archive
            .generation_dir(key, NonZeroU64::new(generation).unwrap())
    }

    fn path(&self, generation: u64, path: &str) -> PathBuf {
        self.generation_dir(&key(), generation).join(path)
    }

    fn write_file(&self, key: &SortieKey, generation: u64, path: &str, bytes: &[u8]) {
        let target = self.generation_dir(key, generation).join(path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(target, bytes).unwrap();
    }

    async fn index(
        &self,
        key: SortieKey,
        generation: u64,
        mut files: Vec<SortieFile>,
        holding: Holding,
        archive: ArchiveState,
    ) {
        files.sort_by(|a, b| a.path.cmp(&b.path));
        let sortie = IndexedSortie {
            row: SortieIndexRow {
                key,
                generation: NonZeroU64::new(generation).unwrap(),
                origin: RecordOrigin::Real,
                sysid: Sysid::new(3),
                armed_at_ms: Some(1_765_000_000_000),
                disarmed_at_ms: Some(1_765_000_600_000),
                end: EndReason::Disarm,
                holding,
                archive,
            },
            files,
        };
        self.store
            .write(Durability::Normal, move |tx| index::put(tx, &sortie, 0))
            .await
            .unwrap();
    }

    /// The sortie held at `generation`, as a verified retrieval leaves it: its generation
    /// directory holds each file and the index names them.
    async fn hold(&self, generation: u64, files: &[(&str, &[u8])]) -> Vec<SortieFile> {
        self.hold_as(key(), generation, files, Holding::All, ArchiveState::Ok)
            .await
    }

    async fn hold_as(
        &self,
        key: SortieKey,
        generation: u64,
        files: &[(&str, &[u8])],
        holding: Holding,
        archive: ArchiveState,
    ) -> Vec<SortieFile> {
        std::fs::create_dir_all(self.generation_dir(&key, generation)).unwrap();
        let mut listed = Vec::new();
        for (path, bytes) in files {
            self.write_file(&key, generation, path, bytes);
            listed.push(file(path, bytes));
        }
        listed.sort_by(|a, b| a.path.cmp(&b.path));
        self.index(key, generation, listed.clone(), holding, archive)
            .await;
        listed
    }

    async fn held_of(&self, key: SortieKey) -> Option<IndexedSortie> {
        self.store
            .read(move |conn| index::get(conn, &key))
            .await
            .unwrap()
    }

    async fn held(&self) -> IndexedSortie {
        self.held_of(key()).await.expect("held")
    }

    async fn rows(&self) -> Vec<Row> {
        self.store
            .read(|conn| {
                let mut statement = conn.prepare(
                    "SELECT id, device_id, sortie_id, generation, sysid, state, reason,
                         vehicle_reason, vehicle_generation, file_count, total_bytes, attempt,
                         requested_by, requested_at_ms, answered_at_ms
                     FROM sortie_releases ORDER BY id",
                )?;
                let rows = statement
                    .query_map([], |row| {
                        Ok(Row {
                            id: row.get(0)?,
                            device_id: row.get(1)?,
                            sortie_id: row.get(2)?,
                            generation: row.get(3)?,
                            sysid: row.get(4)?,
                            state: row.get(5)?,
                            reason: row.get(6)?,
                            vehicle_reason: row.get(7)?,
                            vehicle_generation: row.get(8)?,
                            file_count: row.get(9)?,
                            total_bytes: row.get(10)?,
                            attempt: row.get(11)?,
                            requested_by: row.get(12)?,
                            requested_at_ms: row.get(13)?,
                            answered_at_ms: row.get(14)?,
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
    }

    async fn until_rows(&self, what: &str, done: impl Fn(&[Row]) -> bool) -> Vec<Row> {
        let mut last = Vec::new();
        for _ in 0..500 {
            last = self.rows().await;
            if done(&last) {
                return last;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{what}: last {last:?}");
    }

    /// A row as an earlier process or attempt left it.
    async fn insert_row(
        &self,
        generation: i64,
        state: &'static str,
        reason: Option<&'static str>,
        attempt: i64,
    ) {
        self.store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "INSERT INTO sortie_releases (device_id, sortie_id, generation, sysid, state,
                         reason, file_count, total_bytes, attempt, requested_by, requested_at_ms)
                     VALUES (?1, ?2, ?3, 3, ?4, ?5, 2, ?6, ?7, 'user:admin', 1765000000000)",
                    params![
                        DEVICE,
                        SORTIE,
                        generation,
                        state,
                        reason,
                        FILES_BYTES,
                        attempt
                    ],
                )?;
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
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

    /// The params of every `records.sortie_release` audit row, in order.
    async fn audits(&self) -> Vec<Value> {
        self.store
            .read(|conn| {
                let mut statement = conn.prepare(
                    "SELECT params_json FROM audit_events WHERE kind = 'records.sortie_release'
                     ORDER BY id",
                )?;
                let rows = statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
            .iter()
            .map(|params| serde_json::from_str(params).unwrap())
            .collect()
    }

    /// No release row, no audit row, and the companion never asked to release.
    async fn assert_nothing_written_or_sent(&self) {
        let rows = self.rows().await;
        assert!(rows.is_empty(), "no release row: {rows:?}");
        let audits = self.audits().await;
        assert!(audits.is_empty(), "no audit row: {audits:?}");
        assert_eq!(
            self.releases.asked(),
            Vec::<Call>::new(),
            "the companion was never asked to release"
        );
    }

    async fn archive_state(&self, key: SortieKey) -> ArchiveState {
        self.held_of(key).await.expect("held").row.archive
    }
}

/// A sortie held at `generation` with [`FILES`], which the vehicle lists as held for the next
/// listing and no longer lists after it.
async fn held_and_listed(generation: u64) -> (Gcs, Vec<SortieFile>) {
    let gcs = gcs().await;
    let files = gcs.hold(generation, &FILES).await;
    gcs.listings.next(offering(generation, &files));
    (gcs, files)
}

/// A first attempt whose answer was lost: one `unknown answer_lost` row for `generation`.
async fn lost_first_attempt(generation: u64) -> (Gcs, Vec<SortieFile>) {
    let (gcs, files) = held_and_listed(generation).await;
    gcs.releases
        .reply(Reply::Answer(Err(ReleaseCallError::Lost)));
    let answer = gcs.release(generation).await;
    assert_eq!(answer.0, StatusCode::BAD_GATEWAY, "{}", answer.1);
    assert_eq!(
        briefs(&gcs.rows().await),
        [(generation as i64, "unknown", Some("answer_lost"), 1)],
        "the first attempt's answer was lost"
    );
    (gcs, files)
}

/// Clears the read-only attribute it set when dropped, so a failed test leaves a removable tree.
struct ReadOnly(PathBuf);

impl ReadOnly {
    fn set(path: PathBuf) -> Self {
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions).unwrap();
        Self(path)
    }
}

impl Drop for ReadOnly {
    fn drop(&mut self) {
        writable(&self.0);
    }
}

#[allow(clippy::permissions_set_readonly_false)]
fn writable(path: &Path) {
    let Ok(metadata) = std::fs::metadata(path) else {
        return;
    };
    let mut permissions = metadata.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        permissions.set_mode(0o644);
    }
    #[cfg(not(unix))]
    permissions.set_readonly(false);
    let _ = std::fs::set_permissions(path, permissions);
}

/// Wakes a hand-polled future's waiter.
#[derive(Default)]
struct Woken(Notify);

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.notify_one();
    }
}

// ---------------------------------------------------------------------------------------------
// F. Preconditions: nothing sent.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn release_is_admin_only() {
    let (gcs, _) = held_and_listed(1).await;
    let mut operator = release_request(SORTIE, 1);
    operator
        .headers_mut()
        .insert(ROLE_HEADER, "operator".parse().unwrap());
    let answer = gcs.call(operator).await;
    assert_error(&answer, StatusCode::FORBIDDEN, "forbidden", &json!({}));
    assert_eq!(gcs.listings.calls(), Vec::<u8>::new(), "nothing read");
    gcs.assert_nothing_written_or_sent().await;
}

#[tokio::test]
async fn a_bad_release_body_is_refused_before_anything() {
    let (gcs, _) = held_and_listed(1).await;
    let path = release_path(DEVICE, SORTIE);
    let cases = [
        (
            Some(JSON),
            "{not json",
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            Some("text/plain"),
            r#"{"generation":1}"#,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
        ),
        (
            None,
            r#"{"generation":1}"#,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
        ),
        (
            Some(JSON),
            "{}",
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_error",
        ),
        (
            Some(JSON),
            r#"{"generation":"one"}"#,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_error",
        ),
        (
            Some(JSON),
            r#"{"generation":0}"#,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_error",
        ),
        (
            Some(JSON),
            r#"{"generation":-1}"#,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_error",
        ),
    ];
    for (content_type, body, status, code) in cases {
        let answer = gcs.call(request("POST", &path, content_type, body)).await;
        assert_eq!(answer.0, status, "{body}: {}", answer.1);
        assert_eq!(answer.1["code"], code, "{body}: {}", answer.1);
    }
    assert_eq!(gcs.listings.calls(), Vec::<u8>::new(), "nothing read");
    gcs.assert_nothing_written_or_sent().await;
}

#[tokio::test]
async fn an_unparseable_key_is_not_held() {
    let (gcs, _) = held_and_listed(1).await;
    let long = "a".repeat(65);
    let paths = [
        release_path("dx.0123456789ABCDEF", SORTIE),
        release_path(DEVICE, "3-2026.1208"),
        release_path(DEVICE, "con"),
        release_path(DEVICE, &long),
    ];
    for path in paths {
        let answer = gcs
            .call(request("POST", &path, Some(JSON), r#"{"generation":1}"#))
            .await;
        assert_error(
            &answer,
            StatusCode::NOT_FOUND,
            "sortie_not_held",
            &json!({}),
        );
    }
    assert_eq!(gcs.listings.calls(), Vec::<u8>::new());
    gcs.assert_nothing_written_or_sent().await;
}

#[tokio::test]
async fn releasing_a_released_generation_again_sends_nothing() {
    let (gcs, _) = held_and_listed(1).await;
    let first = gcs.release(1).await;
    assert_eq!(first.0, StatusCode::OK, "{}", first.1);
    let rows = gcs.rows().await;
    assert_eq!(briefs(&rows), [(1, "released", None, 1)]);

    let again = gcs.release(1).await;
    assert_eq!(again.0, StatusCode::OK, "{}", again.1);
    assert_body_is_row(&again.1, &rows[0]);
    assert_eq!(gcs.releases.sent(), [call(3, 1)], "one DELETE");
    assert_eq!(
        gcs.listings.calls(),
        [3, 3],
        "the second request read nothing"
    );

    let newer = file("c.bin", b"cccc");
    gcs.files.serve("c.bin", b"cccc");
    let _gate = gcs.files.pace();
    gcs.listings.next(offering(2, std::slice::from_ref(&newer)));
    let (status, job) = gcs.start_once().await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    let while_held = gcs.release(1).await;
    assert_eq!(
        while_held.0,
        StatusCode::OK,
        "a released generation answers while a retrieval holds the slot: {}",
        while_held.1
    );
    assert_body_is_row(&while_held.1, &rows[0]);
    assert_eq!(gcs.releases.sent(), [call(3, 1)]);
    assert_eq!(gcs.rows().await, rows);
}

/// The second request is polled by hand: its first wait is its read of the released rows, made
/// before the first release records `released`. It is polled again only after the first release
/// answered, so it reserves the slot the first one freed.
#[tokio::test]
async fn a_release_that_waited_for_another_answers_its_released_row() {
    let (gcs, _) = held_and_listed(1).await;
    let mut held = gcs.releases.hold_next_call();
    let mut first = gcs.spawn_release(1);
    held.reached(&mut first).await;

    let (rows_before, audits_before, asked_before) =
        (gcs.rows().await, gcs.audits().await, gcs.releases.asked());
    let mut tries = 0;
    let (woken, second) = loop {
        tries += 1;
        assert!(
            tries <= 100,
            "the second request never waited on its read of the released rows"
        );
        let woken = Arc::new(Woken::default());
        let waker = Waker::from(Arc::clone(&woken));
        let mut second: Pin<Box<dyn Future<Output = (StatusCode, Value)> + Send>> =
            Box::pin(send(gcs.router.clone(), release_request(SORTIE, 1)));
        match second.as_mut().poll(&mut Context::from_waker(&waker)) {
            Poll::Pending => break (woken, second),
            // Its read ended within the first poll, so it found the first release's slot held.
            Poll::Ready(answer) => {
                assert_error(
                    &answer,
                    StatusCode::CONFLICT,
                    "release_in_progress",
                    &json!({}),
                );
                assert_eq!(
                    gcs.rows().await,
                    rows_before,
                    "the refused request wrote no row"
                );
                assert_eq!(gcs.audits().await, audits_before, "and no audit row");
                assert_eq!(gcs.releases.asked(), asked_before, "and sent nothing");
            }
        }
    };
    tokio::time::timeout(WAIT, woken.0.notified())
        .await
        .expect("the second request's read ends");

    held.open();
    let first = first.await.unwrap();
    assert_eq!(first.0, StatusCode::OK, "{}", first.1);
    let second = second.await;
    assert_eq!(second.0, StatusCode::OK, "{}", second.1);
    let rows = gcs.rows().await;
    assert_eq!(briefs(&rows), [(1, "released", None, 1)]);
    assert_body_is_row(&second.1, &rows[0]);
    assert_eq!(gcs.releases.sent(), [call(3, 1)], "one DELETE");
}

#[tokio::test]
async fn a_held_slot_refuses_the_release() {
    let gcs = gcs().await;
    gcs.hold(1, &FILES).await;
    let newer = file("c.bin", b"cccc");
    gcs.files.serve("c.bin", b"cccc");
    let _gate = gcs.files.pace();
    gcs.listings.next(offering(2, std::slice::from_ref(&newer)));
    let (status, job) = gcs.start_once().await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    let answer = gcs.release(1).await;
    assert_error(
        &answer,
        StatusCode::CONFLICT,
        "retrieval_in_progress",
        &json!({}),
    );
    assert_eq!(gcs.held().await.row.generation.get(), 1);
    gcs.assert_nothing_written_or_sent().await;

    let (gcs, _) = held_and_listed(1).await;
    let mut held = gcs.releases.hold_next_call();
    let mut first = gcs.spawn_release(1);
    held.reached(&mut first).await;
    let second = gcs.release(1).await;
    assert_error(
        &second,
        StatusCode::CONFLICT,
        "release_in_progress",
        &json!({}),
    );
    gcs.files.serve("c.bin", b"cccc");
    gcs.listings.next(offering(2, std::slice::from_ref(&newer)));
    let start = gcs.start_once().await;
    assert_error(
        &start,
        StatusCode::CONFLICT,
        "release_in_progress",
        &json!({}),
    );
    held.open();
    let first = first.await.unwrap();
    assert_eq!(first.0, StatusCode::OK, "{}", first.1);
    assert_eq!(
        gcs.held().await.row.generation.get(),
        1,
        "no newer generation landed"
    );
    assert_eq!(gcs.releases.sent(), [call(3, 1)]);

    let (gcs, _) = held_and_listed(1).await;
    gcs.retrievals.stop().await;
    let closed = gcs.release(1).await;
    assert_error(
        &closed,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_error",
        &json!({}),
    );
    gcs.assert_nothing_written_or_sent().await;
}

#[tokio::test]
async fn a_sortie_the_archive_does_not_hold_is_refused() {
    let gcs = gcs().await;
    gcs.listings.next(offering(1, &[file("a.bin", A)]));
    let answer = gcs.release(1).await;
    assert_error(
        &answer,
        StatusCode::NOT_FOUND,
        "sortie_not_held",
        &json!({}),
    );
    assert_eq!(gcs.listings.calls(), Vec::<u8>::new());
    gcs.assert_nothing_written_or_sent().await;
}

#[tokio::test]
async fn a_stale_requested_generation_is_refused() {
    let (gcs, _) = held_and_listed(2).await;
    let newer = gcs.release(3).await;
    assert_error(
        &newer,
        StatusCode::CONFLICT,
        "release_generation_stale",
        &json!({ "held_generation": 2, "requested_generation": 3 }),
    );
    let older = gcs.release(1).await;
    assert_error(
        &older,
        StatusCode::CONFLICT,
        "release_generation_stale",
        &json!({ "held_generation": 2, "requested_generation": 1 }),
    );
    assert_eq!(gcs.listings.calls(), Vec::<u8>::new());
    gcs.assert_nothing_written_or_sent().await;
}

#[tokio::test]
async fn release_requires_every_file() {
    let gcs = gcs().await;
    let files = gcs
        .hold_as(key(), 1, &FILES[..1], Holding::Some, ArchiveState::Ok)
        .await;
    gcs.listings.next(offering(1, &files));
    let answer = gcs.release(1).await;
    assert_error(
        &answer,
        StatusCode::CONFLICT,
        "sortie_partially_downloaded",
        &json!({}),
    );
    assert_eq!(gcs.listings.calls(), Vec::<u8>::new());
    gcs.assert_nothing_written_or_sent().await;
}

#[tokio::test]
async fn an_archive_marked_bad_is_not_released() {
    for state in [ArchiveState::FilesMissing, ArchiveState::HashMismatch] {
        let gcs = gcs().await;
        let files = gcs.hold_as(key(), 1, &FILES, Holding::All, state).await;
        gcs.listings.next(offering(1, &files));
        let answer = gcs.release(1).await;
        assert_error(
            &answer,
            StatusCode::CONFLICT,
            "sortie_not_verified",
            &json!({ "problem": "archive_state" }),
        );
        assert_eq!(gcs.listings.calls(), Vec::<u8>::new());
        gcs.assert_nothing_written_or_sent().await;
    }
}

#[tokio::test]
async fn an_open_retrieval_job_refuses_the_release() {
    let gcs = gcs().await;
    gcs.hold(1, &FILES).await;
    gcs.files.serve("c.bin", b"cccc");
    *gcs.files.fail_at.lock().unwrap() = Some(0);
    gcs.listings.next(offering(2, &[file("c.bin", b"cccc")]));
    let (status, job) = gcs.start_once().await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    gcs.until_job(&job["id"], "interrupted").await;

    let answer = gcs.release(1).await;
    assert_error(
        &answer,
        StatusCode::CONFLICT,
        "retrieval_in_progress",
        &json!({}),
    );
    assert_eq!(gcs.listings.calls(), [3], "only the start listed");
    gcs.assert_nothing_written_or_sent().await;
}

#[tokio::test]
async fn an_unpaired_device_cannot_release() {
    let (gcs, _) = held_and_listed(1).await;
    gcs.releases.unpair(DEVICE);
    let answer = gcs.release(1).await;
    assert_error(
        &answer,
        StatusCode::NOT_FOUND,
        "device_not_paired",
        &json!({}),
    );
    assert_eq!(gcs.listings.calls(), Vec::<u8>::new());
    gcs.assert_nothing_written_or_sent().await;
}

/// A file the hash would refuse shows the guard is asked first: every blocked vehicle answers
/// `vehicle_armed`, and only the cleared one reaches the hash.
#[tokio::test]
async fn release_refuses_a_vehicle_not_known_on_the_ground() {
    let (gcs, _) = held_and_listed(1).await;
    std::fs::write(gcs.path(1, "a.bin"), b"AAAA").unwrap();
    let now = gcs.fleet.now;
    let long_ago = gcs.fleet.long_ago();
    let conflict = IdentityState::Conflict {
        links: vec![LinkId::new(1), LinkId::new(2)],
    };
    let cases = [
        (
            "armed",
            gcs.fleet.alive(),
            seen(Armed::Armed, now),
            IdentityState::Ok,
            "armed",
        ),
        (
            "armed long ago",
            gcs.fleet.alive(),
            seen(Armed::Armed, long_ago),
            IdentityState::Ok,
            "armed",
        ),
        (
            "disarmed long ago",
            gcs.fleet.alive(),
            seen(Armed::Disarmed, long_ago),
            IdentityState::Ok,
            "stale",
        ),
        (
            "never observed",
            gcs.fleet.alive(),
            Fresh::unknown(),
            IdentityState::Ok,
            "armed_unknown",
        ),
        (
            "link lost",
            gcs.fleet.lost(),
            seen(Armed::Disarmed, now),
            IdentityState::Ok,
            "link_lost",
        ),
        (
            "identity conflict",
            gcs.fleet.alive(),
            seen(Armed::Disarmed, now),
            conflict,
            "armed_unknown",
        ),
    ];
    for (what, link, armed, identity, reason) in cases {
        gcs.fleet.set(vehicle(3, link, armed, identity, now));
        let answer = gcs.release(1).await;
        assert_eq!(answer.0, StatusCode::CONFLICT, "{what}: {}", answer.1);
        assert_eq!(answer.1["code"], "vehicle_armed", "{what}: {}", answer.1);
        assert_eq!(answer.1["params"], json!({ "reason": reason }), "{what}");
    }
    gcs.fleet.forget(3);
    let answer = gcs.release(1).await;
    assert_error(
        &answer,
        StatusCode::CONFLICT,
        "vehicle_armed",
        &json!({ "reason": "armed_unknown" }),
    );
    assert_eq!(
        gcs.archive_state(key()).await,
        ArchiveState::Ok,
        "nothing hashed"
    );
    assert_eq!(
        gcs.listings.calls(),
        Vec::<u8>::new(),
        "the companion was never asked"
    );
    gcs.assert_nothing_written_or_sent().await;

    gcs.fleet.put(3, Armed::Disarmed);
    let answer = gcs.release(1).await;
    assert_error(
        &answer,
        StatusCode::CONFLICT,
        "sortie_not_verified",
        &json!({ "path": "a.bin", "problem": "hash" }),
    );
}

#[tokio::test]
async fn release_requires_verified_hash() {
    let cases = [
        (
            "d/b.bin",
            None,
            "missing",
            "files missing",
            ArchiveState::FilesMissing,
        ),
        (
            "a.bin",
            Some(&b"aaaaa"[..]),
            "size",
            "another length",
            ArchiveState::HashMismatch,
        ),
        (
            "a.bin",
            Some(&b"aaab"[..]),
            "hash",
            "other bytes",
            ArchiveState::HashMismatch,
        ),
    ];
    for (path, bytes, problem, what, marked) in cases {
        let (gcs, _) = held_and_listed(1).await;
        match bytes {
            Some(bytes) => std::fs::write(gcs.path(1, path), bytes).unwrap(),
            None => std::fs::remove_file(gcs.path(1, path)).unwrap(),
        }
        let answer = gcs.release(1).await;
        assert_eq!(answer.0, StatusCode::CONFLICT, "{what}: {}", answer.1);
        assert_eq!(
            answer.1["code"], "sortie_not_verified",
            "{what}: {}",
            answer.1
        );
        assert_eq!(
            answer.1["params"],
            json!({ "path": path, "problem": problem }),
            "{what}"
        );
        let held = gcs.held().await;
        assert_eq!(
            held.row.archive, marked,
            "{what}: the index records what the hash found"
        );
        assert_eq!(held.row.generation.get(), 1);
        assert_eq!(
            gcs.listings.calls(),
            Vec::<u8>::new(),
            "{what}: the companion was never asked"
        );
        gcs.assert_nothing_written_or_sent().await;
    }
}

#[tokio::test]
async fn a_file_that_cannot_be_synced_is_not_released() {
    let (gcs, _) = held_and_listed(1).await;
    let _read_only = ReadOnly::set(gcs.path(1, "a.bin"));
    let answer = gcs.release(1).await;
    assert_error(
        &answer,
        StatusCode::CONFLICT,
        "sortie_not_verified",
        &json!({ "path": "a.bin", "problem": "unsyncable" }),
    );
    assert_eq!(gcs.listings.calls(), Vec::<u8>::new());
    gcs.assert_nothing_written_or_sent().await;
}

/// The vehicle arms on the guard's second fleet read: the check after the hash.
#[tokio::test]
async fn a_vehicle_that_arms_while_files_hash_is_refused() {
    let (gcs, _) = held_and_listed(1).await;
    gcs.guard_fleet.arm_on_read(2);
    let answer = gcs.release(1).await;
    assert_error(
        &answer,
        StatusCode::CONFLICT,
        "vehicle_armed",
        &json!({ "reason": "armed" }),
    );
    assert_eq!(gcs.listings.calls(), Vec::<u8>::new(), "no listing");
    gcs.assert_nothing_written_or_sent().await;
}

#[tokio::test]
async fn release_needs_a_fresh_listing() {
    let gcs = gcs().await;
    gcs.hold(1, &FILES).await;
    gcs.listings.next(unreadable(ListingError::Unreachable));
    gcs.listings.next(unreadable(ListingError::ResponseForged));
    gcs.listings
        .next(unreadable(ListingError::CompanionFailed { status: 500 }));
    let unreachable = gcs.release(1).await;
    assert_error(
        &unreachable,
        StatusCode::SERVICE_UNAVAILABLE,
        "companion_unreachable",
        &json!({}),
    );
    for _ in 0..2 {
        let failed = gcs.release(1).await;
        assert_error(
            &failed,
            StatusCode::BAD_GATEWAY,
            "companion_listing_failed",
            &json!({}),
        );
    }
    assert_eq!(
        gcs.listings.calls(),
        [3, 3, 3],
        "each request read the companion"
    );
    gcs.assert_nothing_written_or_sent().await;
}

#[tokio::test]
async fn a_re_pair_during_the_release_is_not_paired() {
    let gcs = gcs().await;
    let files = gcs.hold(1, &FILES).await;
    gcs.listings.next(Listed::NotPaired);
    gcs.listings.next(listed_by(
        OTHER_DEVICE,
        vec![offer(1, OfferState::Complete, &files)],
        0,
    ));
    for _ in 0..2 {
        let answer = gcs.release(1).await;
        assert_error(
            &answer,
            StatusCode::NOT_FOUND,
            "device_not_paired",
            &json!({}),
        );
    }
    assert_eq!(gcs.listings.calls(), [3, 3]);
    gcs.assert_nothing_written_or_sent().await;
}

#[tokio::test]
async fn a_newer_vehicle_generation_refuses_the_release() {
    let gcs = gcs().await;
    let files = gcs.hold(2, &FILES).await;
    gcs.listings.next(offering(3, &files));
    let answer = gcs.release(2).await;
    assert_error(
        &answer,
        StatusCode::CONFLICT,
        "release_refused_newer_generation",
        &json!({ "held_generation": 2, "vehicle_generation": 3 }),
    );
    gcs.assert_nothing_written_or_sent().await;
}

#[tokio::test]
async fn an_older_vehicle_generation_refuses_the_release() {
    let gcs = gcs().await;
    let files = gcs.hold(2, &FILES).await;
    gcs.listings.next(offering(1, &files));
    let answer = gcs.release(2).await;
    assert_eq!(answer.0, StatusCode::CONFLICT, "{}", answer.1);
    assert_eq!(answer.1["code"], "release_generation_stale", "{}", answer.1);
    gcs.assert_nothing_written_or_sent().await;
}

#[tokio::test]
async fn a_closed_sortie_is_log_pending() {
    let gcs = gcs().await;
    let files = gcs.hold(1, &FILES).await;
    gcs.listings
        .next(listed(vec![offer(1, OfferState::Closed, &files)], 0));
    let answer = gcs.release(1).await;
    assert_error(
        &answer,
        StatusCode::CONFLICT,
        "sortie_log_pending",
        &json!({}),
    );
    gcs.assert_nothing_written_or_sent().await;
}

#[tokio::test]
async fn the_listed_files_must_equal_the_held_files() {
    let gcs = gcs().await;
    let held = gcs.hold(1, &FILES).await;
    let mut extra = held.clone();
    extra.push(file("photo.jpg", b"jpeg"));
    let fewer = held[..1].to_vec();
    let mut other_sha = held.clone();
    other_sha[0].sha256 = sha_hex(b"AAAA");
    let mut other_size = held.clone();
    other_size[0].bytes += 1;
    let cases = [
        ("a file the archive does not hold", extra),
        ("a held file the vehicle no longer lists", fewer),
        ("another sha256", other_sha),
        ("another size", other_size),
    ];
    for (what, files) in cases {
        gcs.listings.next(offering(1, &files));
        let answer = gcs.release(1).await;
        assert_eq!(answer.0, StatusCode::CONFLICT, "{what}: {}", answer.1);
        assert_eq!(
            answer.1["code"], "sortie_partially_downloaded",
            "{what}: {}",
            answer.1
        );
    }
    gcs.assert_nothing_written_or_sent().await;
}

#[tokio::test]
async fn a_sortie_the_vehicle_no_longer_lists_is_not_released() {
    let gcs = gcs().await;
    gcs.hold(2, &FILES).await;
    gcs.insert_row(1, "unknown", Some("answer_lost"), 1).await;
    gcs.insert_row(2, "refused", Some("not_on_vehicle"), 1)
        .await;
    let before = gcs.rows().await;
    gcs.listings.next(absent());
    gcs.listings.next(listed(Vec::new(), 1));
    for what in ["absent", "only a rejected entry"] {
        let answer = gcs.release(2).await;
        assert_eq!(answer.0, StatusCode::NOT_FOUND, "{what}: {}", answer.1);
        assert_eq!(
            answer.1["code"], "sortie_not_on_vehicle",
            "{what}: {}",
            answer.1
        );
    }
    assert_eq!(
        gcs.rows().await,
        before,
        "rows of other generations and settled rows stay"
    );
    assert_eq!(gcs.releases.asked(), Vec::<Call>::new());
    assert!(gcs.audits().await.is_empty());
}

/// The index changes inside the precondition listing call, which comes after the hash and before
/// the intent.
#[tokio::test]
async fn an_index_change_after_the_hash_refuses_the_release() {
    for what in [
        "a newer generation indexed",
        "a file of the generation replaced",
    ] {
        let (gcs, _) = held_and_listed(1).await;
        let mut changed = gcs.held().await;
        if what == "a newer generation indexed" {
            changed.row.generation = NonZeroU64::new(2).unwrap();
        } else {
            changed.files[0] = file("a.bin", b"AAAA");
        }
        let store = gcs.store.clone();
        gcs.listings.on_next_call(move || {
            Box::pin(async move {
                store
                    .write(Durability::Normal, move |tx| index::put(tx, &changed, 0))
                    .await
                    .unwrap();
            })
        });
        let answer = gcs.release(1).await;
        assert_eq!(answer.0, StatusCode::CONFLICT, "{what}: {}", answer.1);
        assert_eq!(answer.1["code"], "sortie_changed", "{what}: {}", answer.1);
        assert_eq!(answer.1["params"], json!({}), "{what}");
        gcs.assert_nothing_written_or_sent().await;
    }
}

#[tokio::test]
async fn a_failed_intent_write_sends_nothing() {
    let (gcs, files) = held_and_listed(1).await;
    gcs.sql(
        "CREATE TRIGGER no_intent BEFORE INSERT ON sortie_releases
         BEGIN SELECT RAISE(ABORT, 'intent refused'); END;",
    )
    .await;
    let answer = gcs.release(1).await;
    assert_error(
        &answer,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_error",
        &json!({}),
    );
    gcs.assert_nothing_written_or_sent().await;

    gcs.sql("DROP TRIGGER no_intent;").await;
    gcs.listings.next(offering(1, &files));
    let answer = gcs.release(1).await;
    assert_eq!(answer.0, StatusCode::OK, "the slot was freed: {}", answer.1);
}

#[tokio::test]
async fn an_empty_sortie_can_be_released() {
    let gcs = gcs().await;
    gcs.hold(1, &[]).await;
    gcs.listings.next(offering(1, &[]));
    let answer = gcs.release(1).await;
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    let rows = gcs.rows().await;
    assert_eq!(briefs(&rows), [(1, "released", None, 1)]);
    assert_eq!((rows[0].file_count, rows[0].total_bytes), (0, 0));
    assert_body_is_row(&answer.1, &rows[0]);
    assert_eq!(gcs.releases.sent(), [call(3, 1)]);
}

#[tokio::test]
async fn b_site_sortie_release() {
    let (gcs, _) = held_and_listed(1).await;
    let long_ago = gcs.fleet.long_ago();
    gcs.fleet.set(vehicle(
        3,
        gcs.fleet.lost(),
        seen(Armed::Armed, long_ago),
        IdentityState::Ok,
        gcs.fleet.now,
    ));
    let scope = GuardScope::Vehicles(SysidSet::one(Sysid::new(3).unwrap()));
    assert_eq!(
        gcs.guard.check(GuardSite::FlightLogRetrieval, &scope),
        GuardDecision::Clear,
        "GroundRetrieval clears a lost link once the armed sample is stale"
    );
    assert_eq!(
        gcs.guard.check(GuardSite::SortieRelease, &scope),
        GuardDecision::Blocked(vec![Blocker {
            sysid: Sysid::new(3).unwrap(),
            reason: BlockReason::Armed,
        }]),
        "SortieRelease is Maintenance"
    );
    let answer = gcs.release(1).await;
    assert_error(
        &answer,
        StatusCode::CONFLICT,
        "vehicle_armed",
        &json!({ "reason": "armed" }),
    );
    assert_eq!(gcs.listings.calls(), Vec::<u8>::new());
    gcs.assert_nothing_written_or_sent().await;

    gcs.fleet.put(3, Armed::Disarmed);
    let answer = gcs.release(1).await;
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    assert_eq!(answer.1["state"], "released");
}

// ---------------------------------------------------------------------------------------------
// G. Outcomes: a DELETE sent.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_confirmed_release_is_released() {
    let (gcs, _) = held_and_listed(2).await;
    let answer = gcs.release(2).await;
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    let rows = gcs.rows().await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = &rows[0];
    assert_body_is_row(&answer.1, row);
    assert_eq!(
        (
            row.device_id.as_str(),
            row.sortie_id.as_str(),
            row.generation,
            row.sysid
        ),
        (DEVICE, SORTIE, 2, 3)
    );
    assert_eq!(
        (
            row.state.as_str(),
            row.reason.as_deref(),
            row.vehicle_reason.as_deref()
        ),
        ("released", None, Some("released_by_gcs"))
    );
    assert_eq!(
        (row.file_count, row.total_bytes, row.attempt),
        (2, FILES_BYTES, 1)
    );
    assert!(row.requested_at_ms > 0);
    assert!(row.answered_at_ms.is_some(), "{row:?}");
    assert_eq!(gcs.releases.sent(), [call(3, 2)]);
    assert_eq!(
        gcs.listings.calls(),
        [3, 3],
        "a fresh listing before the DELETE and one to confirm it"
    );
    assert!(gcs.path(2, "a.bin").is_file(), "the archive keeps its copy");
}

#[tokio::test]
async fn an_acknowledged_release_the_vehicle_did_not_apply_is_not_released() {
    let (gcs, files) = held_and_listed(1).await;
    gcs.listings.then(offering(1, &files));
    let answer = gcs.release(1).await;
    let rows = gcs.rows().await;
    assert_eq!(
        briefs(&rows),
        [(1, "unknown", Some("vehicle_still_lists"), 1)]
    );
    assert_error(
        &answer,
        StatusCode::BAD_GATEWAY,
        "release_not_applied",
        &json!({ "release_id": rows[0].id }),
    );
    assert_eq!(gcs.releases.sent(), [call(3, 1)]);
}

#[tokio::test]
async fn an_unconfirmed_release_is_unknown() {
    let cases = [
        (
            "the listing is unreachable",
            unreadable(ListingError::Unreachable),
        ),
        (
            "the listing is invalid",
            unreadable(ListingError::ListingInvalid),
        ),
        ("no device is paired", Listed::NotPaired),
    ];
    for (what, confirming) in cases {
        let (gcs, _) = held_and_listed(1).await;
        gcs.listings.then(confirming);
        let answer = gcs.release(1).await;
        let rows = gcs.rows().await;
        assert_eq!(
            briefs(&rows),
            [(1, "unknown", Some("unconfirmed"), 1)],
            "{what}"
        );
        assert_eq!(answer.0, StatusCode::BAD_GATEWAY, "{what}: {}", answer.1);
        assert_eq!(answer.1["code"], "release_unknown", "{what}");
        assert_eq!(
            answer.1["params"],
            json!({ "release_id": rows[0].id, "reason": "unconfirmed" }),
            "{what}"
        );
        assert_eq!(gcs.releases.sent(), [call(3, 1)], "{what}");
    }
}

#[tokio::test]
async fn an_earlier_release_of_the_same_generation_is_released() {
    let reasons = [
        (SortieReleaseVehicleReason::ReleasedByGcs, "released_by_gcs"),
        (SortieReleaseVehicleReason::DiskFloor, "disk_floor"),
        (SortieReleaseVehicleReason::Unknown, "unknown"),
    ];
    for (reason, stored) in reasons {
        let (gcs, _) = held_and_listed(1).await;
        gcs.releases.reply(tombstone(Some(1), reason));
        let answer = gcs.release(1).await;
        assert_eq!(answer.0, StatusCode::OK, "{stored}: {}", answer.1);
        let rows = gcs.rows().await;
        assert_eq!(briefs(&rows), [(1, "released", None, 1)], "{stored}");
        assert_eq!(rows[0].vehicle_reason.as_deref(), Some(stored));
        assert_body_is_row(&answer.1, &rows[0]);
    }

    let (gcs, files) = held_and_listed(1).await;
    gcs.releases.reply(tombstone(
        Some(1),
        SortieReleaseVehicleReason::ReleasedByGcs,
    ));
    gcs.listings.then(offering(1, &files));
    let answer = gcs.release(1).await;
    let rows = gcs.rows().await;
    assert_eq!(
        briefs(&rows),
        [(1, "unknown", Some("vehicle_still_lists"), 1)],
        "a tombstone whose sortie is still listed is not released"
    );
    assert_error(
        &answer,
        StatusCode::BAD_GATEWAY,
        "release_not_applied",
        &json!({ "release_id": rows[0].id }),
    );
}

#[tokio::test]
async fn a_tombstone_of_another_generation_is_not_our_release() {
    let cases = [
        (Some(2), json!({ "vehicle_generation": 2 }), Some(2)),
        (None, json!({}), None),
    ];
    for (generation, params, stored) in cases {
        let (gcs, _) = held_and_listed(1).await;
        gcs.releases.reply(tombstone(
            generation,
            SortieReleaseVehicleReason::ReleasedByGcs,
        ));
        let answer = gcs.release(1).await;
        assert_error(
            &answer,
            StatusCode::CONFLICT,
            "sortie_released_elsewhere",
            &params,
        );
        let rows = gcs.rows().await;
        assert_eq!(
            briefs(&rows),
            [(1, "refused", Some("released_elsewhere"), 1)]
        );
        assert_eq!(rows[0].vehicle_generation, stored);
    }
}

#[tokio::test]
async fn a_malformed_release_answer_is_unknown() {
    let (gcs, _) = held_and_listed(1).await;
    gcs.releases
        .reply(Reply::Answer(Err(ReleaseCallError::Invalid)));
    let answer = gcs.release(1).await;
    let rows = gcs.rows().await;
    assert_eq!(briefs(&rows), [(1, "unknown", Some("answer_invalid"), 1)]);
    assert_error(
        &answer,
        StatusCode::BAD_GATEWAY,
        "release_unknown",
        &json!({ "release_id": rows[0].id, "reason": "answer_invalid" }),
    );
}

#[tokio::test]
async fn a_drone_generation_mismatch_refuses() {
    let (gcs, _) = held_and_listed(1).await;
    gcs.releases
        .reply(Reply::Answer(Ok(ReleaseAnswer::GenerationMismatch {
            vehicle_generation: NonZeroU64::new(2).unwrap(),
        })));
    let answer = gcs.release(1).await;
    assert_error(
        &answer,
        StatusCode::CONFLICT,
        "release_refused_newer_generation",
        &json!({ "held_generation": 1, "vehicle_generation": 2 }),
    );
    assert_eq!(
        briefs(&gcs.rows().await),
        [(1, "refused", Some("newer_generation"), 1)]
    );
}

#[tokio::test]
async fn a_drone_log_pending_refuses_and_can_be_retried() {
    let (gcs, files) = held_and_listed(1).await;
    gcs.releases
        .reply(Reply::Answer(Ok(ReleaseAnswer::LogPending)));
    let answer = gcs.release(1).await;
    assert_error(
        &answer,
        StatusCode::CONFLICT,
        "sortie_log_pending",
        &json!({}),
    );
    assert_eq!(
        briefs(&gcs.rows().await),
        [(1, "refused", Some("log_pending"), 1)]
    );

    gcs.listings.next(offering(1, &files));
    let later = gcs.release(1).await;
    assert_eq!(later.0, StatusCode::OK, "{}", later.1);
    let rows = gcs.rows().await;
    assert_eq!(
        briefs(&rows),
        [
            (1, "refused", Some("log_pending"), 1),
            (1, "released", None, 2)
        ]
    );
    assert_body_is_row(&later.1, &rows[1]);
}

#[tokio::test]
async fn a_drone_not_found_refuses() {
    let (gcs, _) = held_and_listed(1).await;
    gcs.releases
        .reply(Reply::Answer(Ok(ReleaseAnswer::NotFound)));
    let answer = gcs.release(1).await;
    assert_error(
        &answer,
        StatusCode::NOT_FOUND,
        "sortie_not_on_vehicle",
        &json!({}),
    );
    assert_eq!(
        briefs(&gcs.rows().await),
        [(1, "refused", Some("not_on_vehicle"), 1)]
    );
}

#[tokio::test]
async fn a_lost_release_answer_is_unknown() {
    let (gcs, _) = held_and_listed(1).await;
    gcs.releases
        .reply(Reply::Answer(Err(ReleaseCallError::Lost)));
    let answer = gcs.release(1).await;
    let rows = gcs.rows().await;
    assert_eq!(briefs(&rows), [(1, "unknown", Some("answer_lost"), 1)]);
    assert_error(
        &answer,
        StatusCode::BAD_GATEWAY,
        "release_unknown",
        &json!({ "release_id": rows[0].id, "reason": "answer_lost" }),
    );
    assert_eq!(gcs.releases.sent(), [call(3, 1)]);
}

#[tokio::test]
async fn a_device_unpaired_before_the_delete_is_refused_and_recorded() {
    let (gcs, _) = held_and_listed(1).await;
    gcs.releases.on_call(|paired| {
        paired.remove(DEVICE);
    });
    let answer = gcs.release(1).await;
    assert_error(
        &answer,
        StatusCode::NOT_FOUND,
        "device_not_paired",
        &json!({}),
    );
    assert_eq!(
        briefs(&gcs.rows().await),
        [(1, "refused", Some("not_paired"), 1)]
    );
    assert_eq!(gcs.releases.asked(), [call(3, 1)]);
    assert_eq!(gcs.releases.sent(), Vec::<Call>::new(), "nothing sent");
}

#[tokio::test]
async fn a_device_re_enrolled_under_another_sysid_before_the_delete_is_refused() {
    let (gcs, _) = held_and_listed(1).await;
    gcs.fleet.put(4, Armed::Armed);
    gcs.releases.on_call(|paired| {
        paired.insert(DEVICE.to_owned(), 4);
    });
    let answer = gcs.release(1).await;
    assert_error(
        &answer,
        StatusCode::NOT_FOUND,
        "device_not_paired",
        &json!({}),
    );
    let rows = gcs.rows().await;
    assert_eq!(briefs(&rows), [(1, "refused", Some("not_paired"), 1)]);
    assert_eq!(
        rows[0].sysid, 3,
        "the row keeps the sysid the guard checked"
    );
    assert_eq!(
        gcs.releases.asked(),
        [call(3, 1)],
        "the call names the checked sysid, never the new one"
    );
    assert_eq!(gcs.releases.sent(), Vec::<Call>::new(), "nothing sent");
}

#[tokio::test]
async fn an_unsaved_outcome_is_reported_unknown() {
    let no_outcome = "CREATE TRIGGER no_outcome BEFORE UPDATE ON sortie_releases
                      BEGIN SELECT RAISE(ABORT, 'outcome refused'); END;";

    let (gcs, _) = held_and_listed(1).await;
    gcs.sql(no_outcome).await;
    let answer = gcs.release(1).await;
    let rows = gcs.rows().await;
    assert_eq!(
        briefs(&rows),
        [(1, "pending", None, 1)],
        "the attempt row stays pending"
    );
    assert_eq!(answer.0, StatusCode::BAD_GATEWAY, "{}", answer.1);
    assert_eq!(answer.1["code"], "release_unknown", "{}", answer.1);
    assert_eq!(answer.1["params"]["release_id"], rows[0].id);
    assert_eq!(gcs.releases.sent(), [call(3, 1)]);
    gcs.sql("DROP TRIGGER no_outcome;").await;
    let gcs = gcs.restarted().await;
    assert_eq!(
        briefs(&gcs.rows().await),
        [(1, "unknown", Some("gcs_restarted"), 1)]
    );

    let (gcs, _) = held_and_listed(1).await;
    gcs.sql(no_outcome).await;
    gcs.releases.on_call(|paired| {
        paired.remove(DEVICE);
    });
    let answer = gcs.release(1).await;
    let rows = gcs.rows().await;
    assert_eq!(
        briefs(&rows),
        [(1, "pending", None, 1)],
        "an answer that sent nothing is still unknown when its outcome is not saved"
    );
    assert_eq!(answer.0, StatusCode::BAD_GATEWAY, "{}", answer.1);
    assert_eq!(answer.1["code"], "release_unknown", "{}", answer.1);
    assert_eq!(answer.1["params"]["release_id"], rows[0].id);
}

#[tokio::test]
async fn a_retry_after_a_lost_answer_settles_by_tombstone() {
    let (gcs, _) = lost_first_attempt(1).await;
    gcs.fleet.put(3, Armed::Armed);
    let armed = gcs.release(1).await;
    assert_error(
        &armed,
        StatusCode::CONFLICT,
        "vehicle_armed",
        &json!({ "reason": "armed" }),
    );
    gcs.fleet.put(3, Armed::Disarmed);

    gcs.listings.next(absent());
    gcs.releases.reply(tombstone(
        Some(1),
        SortieReleaseVehicleReason::ReleasedByGcs,
    ));
    let answer = gcs.release(1).await;
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    let rows = gcs.rows().await;
    assert_eq!(
        briefs(&rows),
        [
            (1, "unknown", Some("answer_lost"), 1),
            (1, "released", None, 2)
        ]
    );
    assert_eq!(rows[1].vehicle_reason.as_deref(), Some("released_by_gcs"));
    assert_body_is_row(&answer.1, &rows[1]);
    assert_eq!(
        gcs.releases.sent(),
        [call(3, 1), call(3, 1)],
        "the retry asks for the same generation"
    );
}

#[tokio::test]
async fn a_retry_while_the_entry_is_rejected_sends_the_generation_and_settles() {
    let (gcs, _) = lost_first_attempt(1).await;
    gcs.listings.next(listed(Vec::new(), 1));
    gcs.listings.then(absent());
    gcs.releases.reply(tombstone(
        Some(1),
        SortieReleaseVehicleReason::ReleasedByGcs,
    ));
    let answer = gcs.release(1).await;
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    assert_eq!(
        briefs(&gcs.rows().await),
        [
            (1, "unknown", Some("answer_lost"), 1),
            (1, "released", None, 2)
        ]
    );
    assert_eq!(gcs.releases.sent(), [call(3, 1), call(3, 1)]);

    let (gcs, _) = lost_first_attempt(1).await;
    gcs.listings.next(listed(Vec::new(), 1));
    gcs.releases
        .reply(Reply::Answer(Ok(ReleaseAnswer::NotFound)));
    let answer = gcs.release(1).await;
    assert_error(
        &answer,
        StatusCode::NOT_FOUND,
        "sortie_not_on_vehicle",
        &json!({}),
    );
    assert_eq!(
        briefs(&gcs.rows().await),
        [
            (1, "unknown", Some("answer_lost"), 1),
            (1, "refused", Some("not_on_vehicle"), 2)
        ]
    );
    assert_eq!(gcs.releases.sent(), [call(3, 1), call(3, 1)]);
}

#[tokio::test]
async fn a_retry_while_still_listed_releases_normally() {
    let (gcs, files) = lost_first_attempt(1).await;
    gcs.listings.next(offering(1, &files));
    let answer = gcs.release(1).await;
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    let rows = gcs.rows().await;
    assert_eq!(
        briefs(&rows),
        [
            (1, "unknown", Some("answer_lost"), 1),
            (1, "released", None, 2)
        ]
    );
    assert_eq!(rows[1].vehicle_reason.as_deref(), Some("released_by_gcs"));
    assert_eq!(gcs.releases.sent(), [call(3, 1), call(3, 1)]);
}

#[tokio::test]
async fn a_retry_seeing_a_newer_generation_keeps_the_unknown_row() {
    let (gcs, files) = lost_first_attempt(1).await;
    let before = gcs.rows().await;
    gcs.listings.next(offering(2, &files));
    let answer = gcs.release(1).await;
    assert_error(
        &answer,
        StatusCode::CONFLICT,
        "release_refused_newer_generation",
        &json!({ "held_generation": 1, "vehicle_generation": 2 }),
    );
    assert_eq!(
        gcs.rows().await,
        before,
        "nothing written; the unknown row stays"
    );
    assert_eq!(gcs.releases.sent(), [call(3, 1)]);
}

#[tokio::test]
async fn a_leftover_pending_row_becomes_unknown_at_the_next_intent() {
    let (gcs, _) = held_and_listed(1).await;
    gcs.insert_row(1, "pending", None, 1).await;
    let answer = gcs.release(1).await;
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    let rows = gcs.rows().await;
    assert_eq!(
        briefs(&rows),
        [
            (1, "unknown", Some("outcome_unsaved"), 1),
            (1, "released", None, 2)
        ]
    );
    assert_body_is_row(&answer.1, &rows[1]);

    let (gcs, _) = held_and_listed(2).await;
    gcs.insert_row(1, "pending", None, 1).await;
    let answer = gcs.release(2).await;
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    assert_eq!(
        briefs(&gcs.rows().await),
        [
            (1, "unknown", Some("outcome_unsaved"), 1),
            (2, "released", None, 1)
        ],
        "a pending row of any generation of the key becomes unknown"
    );
}

/// The vehicle arms inside the precondition listing call, so the check before the DELETE sees it.
#[tokio::test]
async fn a_refusal_after_a_lost_answer_keeps_the_unknown_row() {
    let (gcs, _) = lost_first_attempt(1).await;

    gcs.listings.next(absent());
    let fleet = Arc::clone(&gcs.fleet);
    gcs.listings.on_next_call(move || {
        fleet.put(3, Armed::Armed);
        Box::pin(async {})
    });
    let armed = gcs.release(1).await;
    assert_error(
        &armed,
        StatusCode::CONFLICT,
        "vehicle_armed",
        &json!({ "reason": "armed" }),
    );
    gcs.fleet.put(3, Armed::Disarmed);
    assert_eq!(
        briefs(&gcs.rows().await),
        [
            (1, "unknown", Some("answer_lost"), 1),
            (1, "refused", Some("vehicle_armed"), 2)
        ]
    );

    gcs.listings.next(absent());
    gcs.releases
        .reply(Reply::Answer(Ok(ReleaseAnswer::NotFound)));
    let not_found = gcs.release(1).await;
    assert_error(
        &not_found,
        StatusCode::NOT_FOUND,
        "sortie_not_on_vehicle",
        &json!({}),
    );

    gcs.listings.next(absent());
    gcs.releases.reply(tombstone(
        Some(1),
        SortieReleaseVehicleReason::ReleasedByGcs,
    ));
    let answer = gcs.release(1).await;
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    assert_eq!(
        briefs(&gcs.rows().await),
        [
            (1, "unknown", Some("answer_lost"), 1),
            (1, "refused", Some("vehicle_armed"), 2),
            (1, "refused", Some("not_on_vehicle"), 3),
            (1, "released", None, 4),
        ]
    );
}

/// The vehicle arms inside the precondition listing call, so the check before the DELETE sees it.
#[tokio::test]
async fn a_vehicle_that_arms_after_the_intent_is_refused_and_recorded() {
    let (gcs, _) = held_and_listed(1).await;
    let fleet = Arc::clone(&gcs.fleet);
    gcs.listings.on_next_call(move || {
        fleet.put(3, Armed::Armed);
        Box::pin(async {})
    });
    let answer = gcs.release(1).await;
    assert_error(
        &answer,
        StatusCode::CONFLICT,
        "vehicle_armed",
        &json!({ "reason": "armed" }),
    );
    let rows = gcs.rows().await;
    assert_eq!(briefs(&rows), [(1, "refused", Some("vehicle_armed"), 1)]);
    assert_eq!(gcs.releases.asked(), Vec::<Call>::new(), "nothing sent");
    assert_eq!(gcs.audits().await.len(), 1, "the intent's audit row stays");
}

#[tokio::test]
async fn a_confirming_listing_from_another_device_is_unconfirmed() {
    let cases = [
        ("another device", listed_by(OTHER_DEVICE, Vec::new(), 0)),
        ("no device", Listed::NotPaired),
    ];
    for (what, confirming) in cases {
        let (gcs, _) = held_and_listed(1).await;
        gcs.listings.then(confirming);
        let answer = gcs.release(1).await;
        let rows = gcs.rows().await;
        assert_eq!(
            briefs(&rows),
            [(1, "unknown", Some("unconfirmed"), 1)],
            "{what}"
        );
        assert_error(
            &answer,
            StatusCode::BAD_GATEWAY,
            "release_unknown",
            &json!({ "release_id": rows[0].id, "reason": "unconfirmed" }),
        );
    }
}

#[tokio::test]
async fn a_confirming_listing_with_a_new_rejected_entry_is_unconfirmed() {
    let (gcs, _) = held_and_listed(1).await;
    gcs.listings.then(listed(Vec::new(), 1));
    let answer = gcs.release(1).await;
    let rows = gcs.rows().await;
    assert_eq!(briefs(&rows), [(1, "unknown", Some("unconfirmed"), 1)]);
    assert_error(
        &answer,
        StatusCode::BAD_GATEWAY,
        "release_unknown",
        &json!({ "release_id": rows[0].id, "reason": "unconfirmed" }),
    );

    let gcs = crate::gcs().await;
    let files = gcs.hold(1, &FILES).await;
    gcs.listings
        .next(listed(vec![offer(1, OfferState::Complete, &files)], 1));
    gcs.listings.then(listed(Vec::new(), 1));
    let answer = gcs.release(1).await;
    assert_eq!(
        answer.0,
        StatusCode::OK,
        "an entry rejected before the DELETE does not block confirmation: {}",
        answer.1
    );
    assert_eq!(briefs(&gcs.rows().await), [(1, "released", None, 1)]);
}

#[tokio::test]
async fn a_client_that_goes_away_does_not_abort_the_release() {
    for at in ["the listing", "the DELETE"] {
        let (gcs, _) = held_and_listed(1).await;
        let mut held = if at == "the listing" {
            gcs.listings.hold_next_call()
        } else {
            gcs.releases.hold_next_call()
        };
        let mut request = gcs.spawn_release(1);
        held.reached(&mut request).await;
        request.abort();
        let _ = request.await;
        held.open();
        let rows = gcs
            .until_rows(
                &format!("the release outlives a client gone during {at}"),
                |rows| rows.first().is_some_and(|row| row.state != "pending"),
            )
            .await;
        assert_eq!(briefs(&rows), [(1, "released", None, 1)], "{at}");
        assert_eq!(gcs.releases.sent(), [call(3, 1)], "{at}");
    }
}

/// The device is now paired to sysid 5, while the index row still names 3, whose vehicle is armed.
#[tokio::test]
async fn a_release_is_audited_with_the_sysid() {
    let gcs = gcs().await;
    gcs.hold(1, &FILES).await;
    gcs.releases.pair(DEVICE, 5);
    gcs.fleet.put(3, Armed::Armed);
    gcs.fleet.put(5, Armed::Disarmed);

    let files = gcs.held().await.files;
    gcs.listings.next(offering(1, &files));
    gcs.releases
        .reply(Reply::Answer(Err(ReleaseCallError::Lost)));
    let lost = gcs.release(1).await;
    assert_eq!(lost.0, StatusCode::BAD_GATEWAY, "{}", lost.1);

    let stale = gcs.release(2).await;
    assert_eq!(stale.1["code"], "release_generation_stale", "{}", stale.1);

    gcs.listings.next(absent());
    let fleet = Arc::clone(&gcs.fleet);
    gcs.listings.on_next_call(move || {
        fleet.put(5, Armed::Armed);
        Box::pin(async {})
    });
    let armed = gcs.release(1).await;
    assert_eq!(armed.1["code"], "vehicle_armed", "{}", armed.1);
    gcs.fleet.put(5, Armed::Disarmed);

    gcs.listings.next(absent());
    gcs.releases.reply(tombstone(
        Some(1),
        SortieReleaseVehicleReason::ReleasedByGcs,
    ));
    let answer = gcs.release(1).await;
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);

    let rows = gcs.rows().await;
    assert_eq!(
        briefs(&rows),
        [
            (1, "unknown", Some("answer_lost"), 1),
            (1, "refused", Some("vehicle_armed"), 2),
            (1, "released", None, 3),
        ]
    );
    assert!(rows.iter().all(|row| row.sysid == 5), "{rows:?}");
    let audits = gcs.audits().await;
    let expected: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "sysid": 5,
                "device_id": DEVICE,
                "sortie_id": SORTIE,
                "generation": 1,
                "file_count": 2,
                "total_bytes": FILES_BYTES,
                "release_id": row.id,
                "attempt": row.attempt,
            })
        })
        .collect();
    assert_eq!(
        audits, expected,
        "one audit row per intent, none for the stale request"
    );
    assert_eq!(gcs.releases.sent(), [call(5, 1), call(5, 1)]);
    assert!(
        gcs.listings.calls().iter().all(|sysid| *sysid == 5),
        "{:?}",
        gcs.listings.calls()
    );
}

#[tokio::test]
async fn two_simultaneous_releases_send_one_delete() {
    let (gcs, _) = held_and_listed(1).await;
    let mut held = gcs.releases.hold_next_call();
    let mut first = gcs.spawn_release(1);
    held.reached(&mut first).await;
    let second = gcs.release(1).await;
    assert_error(
        &second,
        StatusCode::CONFLICT,
        "release_in_progress",
        &json!({}),
    );
    held.open();
    let first = first.await.unwrap();
    assert_eq!(first.0, StatusCode::OK, "{}", first.1);
    assert_eq!(briefs(&gcs.rows().await), [(1, "released", None, 1)]);
    assert_eq!(gcs.releases.sent(), [call(3, 1)]);
}

#[tokio::test]
async fn a_start_during_a_release_is_refused() {
    let (gcs, files) = held_and_listed(1).await;
    gcs.listings.next(offering(1, &files));
    let mut held = gcs.releases.hold_next_call();
    let mut release = gcs.spawn_release(1);
    held.reached(&mut release).await;
    let start = gcs.start_once().await;
    assert_error(
        &start,
        StatusCode::CONFLICT,
        "release_in_progress",
        &json!({}),
    );
    held.open();
    let release = release.await.unwrap();
    assert_eq!(release.0, StatusCode::OK, "{}", release.1);
    let (_, page) = gcs.call(request("GET", "/retrievals", None, "")).await;
    assert_eq!(page["jobs"], json!([]), "the refused start wrote no job");
}

#[tokio::test]
async fn a_retry_whose_rejected_entry_stays_is_unconfirmed() {
    let cases = [
        ("a signed 200", released(1), 1, 1),
        (
            "a tombstone",
            tombstone(Some(1), SortieReleaseVehicleReason::ReleasedByGcs),
            1,
            1,
        ),
        ("more rejected entries after", released(1), 1, 2),
    ];
    for (what, reply, before, after) in cases {
        let (gcs, _) = lost_first_attempt(1).await;
        gcs.listings.next(listed(Vec::new(), before));
        gcs.listings.then(listed(Vec::new(), after));
        gcs.releases.reply(reply);
        let answer = gcs.release(1).await;
        let rows = gcs.rows().await;
        assert_eq!(
            briefs(&rows),
            [
                (1, "unknown", Some("answer_lost"), 1),
                (1, "unknown", Some("unconfirmed"), 2)
            ],
            "{what}"
        );
        assert_eq!(answer.0, StatusCode::BAD_GATEWAY, "{what}: {}", answer.1);
        assert_eq!(answer.1["code"], "release_unknown", "{what}");
        assert_eq!(
            answer.1["params"],
            json!({ "release_id": rows[1].id, "reason": "unconfirmed" }),
            "{what}"
        );
    }

    let (gcs, _) = lost_first_attempt(1).await;
    gcs.listings.next(listed(Vec::new(), 2));
    gcs.listings.then(listed(Vec::new(), 1));
    gcs.releases.reply(tombstone(
        Some(1),
        SortieReleaseVehicleReason::ReleasedByGcs,
    ));
    let answer = gcs.release(1).await;
    assert_eq!(
        answer.0,
        StatusCode::OK,
        "fewer rejected entries confirm the absence: {}",
        answer.1
    );
    assert_eq!(
        briefs(&gcs.rows().await),
        [
            (1, "unknown", Some("answer_lost"), 1),
            (1, "released", None, 2)
        ]
    );
}

/// A start made the moment the answer arrives must find the slot free. The start's listing still
/// offers the sortie so that it reaches the slot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_frees_the_slot_before_it_answers() {
    let (gcs, files) = held_and_listed(1).await;
    gcs.listings.next(absent());
    gcs.listings.next(offering(1, &files));
    for (path, bytes) in FILES {
        gcs.files.serve(path, bytes);
    }
    let answer = gcs.release(1).await;
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    let start = gcs.start_once().await;
    assert_eq!(
        start.0,
        StatusCode::ACCEPTED,
        "the slot was free: {}",
        start.1
    );
    let rows = gcs.rows().await;
    assert_eq!(briefs(&rows), [(1, "released", None, 1)]);
    assert_body_is_row(&answer.1, &rows[0]);
    let again = gcs.release(1).await;
    assert_eq!(again.0, StatusCode::OK, "{}", again.1);
    assert_eq!(gcs.releases.sent(), [call(3, 1)]);
}

// ---------------------------------------------------------------------------------------------
// H. Crash and durability. I. Generation changes.
// ---------------------------------------------------------------------------------------------

/// The GCS stops while the precondition listing is held: after the hash, before the intent.
#[tokio::test]
async fn a_crash_before_the_intent_leaves_no_trace() {
    let (gcs, files) = held_and_listed(1).await;
    let mut held = gcs.listings.hold_next_call();
    let mut request = gcs.spawn_release(1);
    held.reached(&mut request).await;
    gcs.retrievals.stop().await;
    let _ = request.await;
    held.open();
    let gcs = gcs.restarted().await;
    gcs.assert_nothing_written_or_sent().await;

    gcs.listings.next(offering(1, &files));
    let answer = gcs.release(1).await;
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    assert_eq!(briefs(&gcs.rows().await), [(1, "released", None, 1)]);
}

#[tokio::test]
async fn a_pending_release_becomes_unknown_after_a_restart() {
    let (gcs, _) = held_and_listed(1).await;
    gcs.insert_row(1, "pending", None, 1).await;
    let gcs = gcs.restarted().await;
    assert_eq!(
        briefs(&gcs.rows().await),
        [(1, "unknown", Some("gcs_restarted"), 1)]
    );

    let answer = gcs.release(1).await;
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    assert_eq!(
        briefs(&gcs.rows().await),
        [
            (1, "unknown", Some("gcs_restarted"), 1),
            (1, "released", None, 2)
        ]
    );
}

/// Each file is opened for writing to be synced, so a read-only file anywhere in the set, nested
/// or last, refuses the release.
#[tokio::test]
async fn release_syncs_each_file_it_hashed() {
    let gcs = gcs().await;
    let files = gcs
        .hold(1, &[("a.bin", A), ("d/e/f.bin", B), ("z.bin", b"zz")])
        .await;
    for path in ["z.bin", "d/e/f.bin"] {
        let read_only = ReadOnly::set(gcs.path(1, path));
        let answer = gcs.release(1).await;
        assert_error(
            &answer,
            StatusCode::CONFLICT,
            "sortie_not_verified",
            &json!({ "path": path, "problem": "unsyncable" }),
        );
        drop(read_only);
    }
    assert_eq!(gcs.listings.calls(), Vec::<u8>::new());
    gcs.assert_nothing_written_or_sent().await;

    gcs.listings.next(offering(1, &files));
    let answer = gcs.release(1).await;
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
}

/// On a volume that folds case the two keys share one directory. The other key's bytes are put at
/// its path on every OS, so the hash sees them either way.
#[tokio::test]
async fn a_case_variant_key_never_passes_another_sorties_bytes() {
    let gcs = gcs().await;
    let files = gcs.hold(1, &[("x.bin", b"aaaa")]).await;
    let lowered = SORTIE.to_ascii_lowercase();
    let variant = SortieKey {
        device: DeviceId::parse(DEVICE).unwrap(),
        sortie: SortieId::parse(&lowered).unwrap(),
    };
    gcs.index(
        variant.clone(),
        1,
        vec![file("x.bin", b"bbbb")],
        Holding::All,
        ArchiveState::Ok,
    )
    .await;
    gcs.write_file(&variant, 1, "x.bin", b"aaaa");

    gcs.listings.next(offering(1, &files));
    let mut held = gcs.releases.hold_next_call();
    let mut first = gcs.spawn_release(1);
    held.reached(&mut first).await;
    let busy = gcs.call(release_request(&lowered, 1)).await;
    assert_error(
        &busy,
        StatusCode::CONFLICT,
        "release_in_progress",
        &json!({}),
    );
    held.open();
    let first = first.await.unwrap();
    assert_eq!(first.0, StatusCode::OK, "{}", first.1);

    let other = gcs.call(release_request(&lowered, 1)).await;
    assert_error(
        &other,
        StatusCode::CONFLICT,
        "sortie_not_verified",
        &json!({ "path": "x.bin", "problem": "hash" }),
    );
    assert_eq!(gcs.archive_state(variant).await, ArchiveState::HashMismatch);
    assert_eq!(gcs.archive_state(key()).await, ArchiveState::Ok);
    assert_eq!(
        gcs.releases.sent(),
        [call(3, 1)],
        "only the first key's DELETE"
    );
}

#[tokio::test]
async fn stopping_mid_release_leaves_a_row_that_reopens_unknown() {
    let (gcs, _) = held_and_listed(1).await;
    let mut held = gcs.releases.hold_next_call();
    let mut request = gcs.spawn_release(1);
    held.reached(&mut request).await;
    gcs.retrievals.stop().await;
    let answer = request.await.unwrap();
    assert_error(
        &answer,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_error",
        &json!({}),
    );
    held.open();
    assert_eq!(briefs(&gcs.rows().await), [(1, "pending", None, 1)]);
    assert_eq!(gcs.releases.sent(), [call(3, 1)]);

    let gcs = gcs.restarted().await;
    assert_eq!(
        briefs(&gcs.rows().await),
        [(1, "unknown", Some("gcs_restarted"), 1)]
    );
}

#[tokio::test]
async fn a_panicking_release_frees_its_slot_and_leaves_a_pending_row() {
    let (gcs, files) = held_and_listed(1).await;
    gcs.releases.reply(Reply::Panic);
    let answer = gcs.release(1).await;
    assert_error(
        &answer,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_error",
        &json!({}),
    );
    assert_eq!(briefs(&gcs.rows().await), [(1, "pending", None, 1)]);
    assert_eq!(gcs.releases.sent(), [call(3, 1)]);

    gcs.listings.next(offering(1, &files));
    let next = gcs.release(1).await;
    assert_eq!(next.0, StatusCode::OK, "the slot was freed: {}", next.1);
    assert_eq!(
        briefs(&gcs.rows().await),
        [
            (1, "unknown", Some("outcome_unsaved"), 1),
            (1, "released", None, 2)
        ]
    );
}

#[tokio::test]
async fn an_unknown_row_of_an_older_generation_stays_unknown() {
    let (gcs, _) = lost_first_attempt(1).await;
    let files = gcs.hold(2, &[("a.bin", b"AAAA"), ("d/b.bin", B)]).await;
    gcs.listings.next(offering(2, &files));
    let answer = gcs.release(2).await;
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    let rows = gcs.rows().await;
    assert_eq!(
        briefs(&rows),
        [
            (1, "unknown", Some("answer_lost"), 1),
            (2, "released", None, 1)
        ]
    );
    assert_body_is_row(&answer.1, &rows[1]);
    assert_eq!(gcs.releases.sent(), [call(3, 1), call(3, 2)]);
}

/// A check's downgrade commits inside the precondition listing call, after the hash and before the
/// intent, as a check that hashed the same files a moment earlier and found one missing would.
#[tokio::test]
async fn a_check_downgrade_after_the_hash_refuses_the_release() {
    let (gcs, _) = held_and_listed(1).await;
    let store = gcs.store.clone();
    gcs.listings.on_next_call(move || {
        Box::pin(async move {
            store
                .write(Durability::Normal, |tx| {
                    tx.execute("UPDATE sorties SET archive_state = 'files_missing'", [])?;
                    Ok::<_, StoreError>(())
                })
                .await
                .unwrap();
        })
    });
    let answer = gcs.release(1).await;
    assert_eq!(answer.0, StatusCode::CONFLICT, "{}", answer.1);
    assert_eq!(answer.1["code"], "sortie_changed", "{}", answer.1);
    gcs.assert_nothing_written_or_sent().await;
}
