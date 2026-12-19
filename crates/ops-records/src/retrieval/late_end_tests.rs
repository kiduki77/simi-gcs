//! A job's task frees its sortie's slot inside the write that stores how it ended, and publishes
//! that end to the book after the write returns. A start that takes the freed slot in between
//! resumes the same job. These tests hold the old task at that point.

use std::sync::atomic::AtomicUsize;

use ops_api::{
    Armed, ArmedBasis, Availabilities, Availability, FleetSnapshot, Fresh, IdentityState, LinkId,
    LinkState, Priority, RouteSummary, Stamp, SystemClock, VehicleSnapshot,
};
use sha2::Digest as _;
use simi_http::Role;
use tokio::sync::oneshot;

use super::*;
use crate::listing::OfferState;
use crate::release::{ReleaseAnswer, ReleaseCallError};

/// Where [`Inner::hold_end`] says it reached the end publish, what lets it go on, and where it says
/// the publish ran.
pub(super) struct EndHold {
    pub(super) reached: oneshot::Sender<()>,
    pub(super) release: oneshot::Receiver<()>,
    pub(super) published: oneshot::Sender<()>,
}

const DEVICE: &str = "dx-0123456789ABCDEF";
const SORTIE: &str = "3-20261208T101500Z";
const BYTES: &[u8] = b"abcd";

/// Vehicle 3, disarmed on a live link. The companion fails the first chunk with 500 and never
/// answers a later one, unless a test armed `panic_next`.
struct Ports {
    fleet: watch::Sender<FleetSnapshot>,
    fetches: AtomicUsize,
    /// The next chunk says it was asked for, waits to be let go, then panics.
    panic_next: std::sync::Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
}

impl Ports {
    fn new() -> Self {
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
            armed: Fresh::observed((Armed::Disarmed, ArmedBasis::Telemetry), now),
            ..VehicleSnapshot::unobserved(
                sysid,
                VehicleOrigin::Real,
                link,
                IdentityState::Ok,
                Availabilities::from_fn(|_| Availability::Allowed),
                now,
            )
        };
        let fleet = BTreeMap::from([(sysid, Arc::new(snapshot))]);
        Self {
            fleet: watch::channel(Arc::new(fleet)).0,
            fetches: AtomicUsize::new(0),
            panic_next: std::sync::Mutex::new(None),
        }
    }
}

impl VehicleStates for Ports {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.fleet.borrow().get(&sysid).cloned()
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.fleet.subscribe()
    }
}

impl CompanionFilesPort for Ports {
    fn fetch(&self, _: Sysid, _: ChunkRequest) -> BoxFuture<'_, Result<Vec<u8>, ChunkError>> {
        if let Some((asked, go)) = self.panic_next.lock().unwrap().take() {
            return Box::pin(async move {
                asked.send(()).unwrap();
                go.await.unwrap();
                panic!("the companion port panics, as a test asked");
            });
        }
        let first = self.fetches.fetch_add(1, Ordering::SeqCst) == 0;
        Box::pin(async move {
            if first {
                Err(ChunkError::CompanionFailed { status: 500 })
            } else {
                std::future::pending().await
            }
        })
    }
}

impl CompanionSortiesPort for Ports {
    fn list(&self, _: Sysid) -> BoxFuture<'_, CompanionListing> {
        Box::pin(async { CompanionListing::NotPaired })
    }
}

impl CompanionReleasePort for Ports {
    fn paired_sysid(&self, _: &DeviceId) -> Option<Sysid> {
        None
    }

    fn release(
        &self,
        _: Sysid,
        _: &DeviceId,
        _: &SortieId,
        _: NonZeroU64,
    ) -> BoxFuture<'_, Result<ReleaseAnswer, ReleaseCallError>> {
        Box::pin(async { Err(ReleaseCallError::NotPaired) })
    }
}

fn offer() -> (OfferedSortie, Vec<SortieFile>) {
    let file = SortieFile {
        path: "judgment/a.bin".to_owned(),
        role: "judgment".to_owned(),
        sha256: sha2::Sha256::digest(BYTES)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
        bytes: BYTES.len() as u64,
    };
    let offer = OfferedSortie {
        sortie: SortieId::parse(SORTIE).unwrap(),
        generation: NonZeroU64::new(1).unwrap(),
        state: OfferState::Complete,
        end: EndReason::Disarm,
        armed_at_ms: None,
        disarmed_at_ms: None,
        files: vec![file.clone()],
    };
    (offer, vec![file])
}

fn operator() -> Actor {
    Actor::User {
        id: 1,
        username: "operator".to_owned(),
        role: Role::Operator,
    }
}

fn key() -> SortieKey {
    SortieKey {
        device: DeviceId::parse(DEVICE).unwrap(),
        sortie: SortieId::parse(SORTIE).unwrap(),
    }
}

async fn start(retrievals: &Retrievals, starter: &Starter) -> RetrievalJob {
    let (offer, chosen) = offer();
    match retrievals
        .start_offer(
            starter,
            Sysid::new(3).unwrap(),
            DeviceId::parse(DEVICE).unwrap(),
            offer,
            chosen,
        )
        .await
    {
        Ok(Taken::Job(job)) => job,
        Ok(_) => panic!("a start of a free sortie runs a job"),
        Err(error) => panic!("the start was refused: {error:?}"),
    }
}

/// The jobs over a fresh store.
struct Gcs {
    _dir: tempfile::TempDir,
    store: Store,
    ports: Arc<Ports>,
    retrievals: Retrievals,
}

/// The next job task's end publish, held.
struct Hold {
    reached: oneshot::Receiver<()>,
    release: oneshot::Sender<()>,
    ran: oneshot::Receiver<()>,
}

impl Hold {
    /// Lets the held end publish run and waits until it did.
    async fn publish(self) {
        self.release.send(()).unwrap();
        self.ran.await.expect("the first attempt's end publish ran");
    }
}

async fn held() -> (Gcs, Hold) {
    let dir = tempfile::TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, crate::MIGRATIONS])
        .await
        .unwrap();
    let ports = Arc::new(Ports::new());
    let retrievals = Retrievals::open(RetrievalParts {
        store: store.clone(),
        archive: Archive::new(dir.path().join("sorties")),
        guard: ArmedGuard::new(ports.clone(), Arc::new(SystemClock)),
        vehicles: ports.clone(),
        listings: ports.clone(),
        files: ports.clone(),
        releases: ports.clone(),
        on_indexed: Arc::new(|| {}),
        on_deleted: Arc::new(|| {}),
        chunk_bytes: BYTES.len() as u64,
    })
    .await
    .unwrap();
    let (reached, held) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let (published, ran) = oneshot::channel();
    *retrievals.inner.end_hold.lock().unwrap() = Some(EndHold {
        reached,
        release: released,
        published,
    });
    let gcs = Gcs {
        _dir: dir,
        store,
        ports,
        retrievals,
    };
    let hold = Hold {
        reached: held,
        release,
        ran,
    };
    (gcs, hold)
}

impl Gcs {
    /// Starts the job, whose first chunk fails, and waits until its task stored `failed`, freed
    /// the slot and reached its held end publish.
    async fn first_attempt_ended(&self, starter: &Starter, hold: &mut Hold) -> i64 {
        let first = start(&self.retrievals, starter).await;
        (&mut hold.reached)
            .await
            .expect("the first attempt reaches its end publish");
        assert_eq!(
            self.stored(first.id).await,
            Some((
                RetrievalState::Failed,
                Some(RetrievalReason::CompanionFailed)
            )),
            "the first attempt stored its end and freed the slot"
        );
        first.id
    }

    async fn stored(&self, id: i64) -> Option<(RetrievalState, Option<RetrievalReason>)> {
        self.store
            .read(move |conn| load(conn, id))
            .await
            .unwrap()
            .map(|job| (job.state, job.reason))
    }

    fn booked(&self, id: i64) -> Option<(RetrievalState, Option<RetrievalReason>)> {
        self.retrievals
            .subscribe()
            .borrow()
            .get(&id)
            .map(|job| (job.state, job.reason))
    }
}

/// The old task's end publish comes after the resumed attempt published `running`. The book keeps
/// the resumed attempt, as the store does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_end_publish_does_not_cover_the_attempt_that_resumed_the_job() {
    let (gcs, mut hold) = held().await;
    let person = Starter::Person(operator());
    let id = gcs.first_attempt_ended(&person, &mut hold).await;

    let second = start(&gcs.retrievals, &person).await;
    assert_eq!(
        (second.id, second.state),
        (id, RetrievalState::Running),
        "the freed slot let a start resume the same job"
    );
    hold.publish().await;

    assert_eq!(
        gcs.stored(id).await,
        Some((RetrievalState::Running, None)),
        "the store holds the resumed attempt"
    );
    assert_eq!(
        gcs.booked(id),
        Some((RetrievalState::Running, None)),
        "the book shows the resumed attempt, not the first attempt's end"
    );
    gcs.retrievals.stop().await;
}

/// A person cancels the failed job before its task publishes the failure. The book keeps the
/// cancel, as the store does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_end_publish_does_not_cover_a_cancel() {
    let (gcs, mut hold) = held().await;
    let id = gcs
        .first_attempt_ended(&Starter::Person(operator()), &mut hold)
        .await;

    let cancelled = gcs
        .retrievals
        .cancel(&operator(), id)
        .await
        .expect("an open job is cancelled");
    assert_eq!(cancelled.state, RetrievalState::Cancelled);
    hold.publish().await;

    assert_eq!(
        gcs.stored(id).await,
        Some((RetrievalState::Cancelled, None)),
        "the store holds the cancel"
    );
    assert_eq!(
        gcs.booked(id),
        Some((RetrievalState::Cancelled, None)),
        "the book shows the cancel, not the first attempt's end"
    );
    gcs.retrievals.stop().await;
}

/// The watcher closes the failed landing job before its task publishes the failure. The book keeps
/// it `superseded`, as the store does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_end_publish_does_not_cover_a_closed_landing_job() {
    let (gcs, mut hold) = held().await;
    let landing = Starter::Landing {
        stopping: Arc::new(AtomicBool::new(false)),
    };
    let id = gcs.first_attempt_ended(&landing, &mut hold).await;

    gcs.retrievals
        .close_landing(&key(), id, LandingClose::NewerGeneration)
        .await
        .expect("the landing job is closed");
    let superseded = Some((
        RetrievalState::Superseded,
        Some(RetrievalReason::NewerGeneration),
    ));
    assert_eq!(
        gcs.stored(id).await,
        superseded,
        "the store holds the close"
    );
    hold.publish().await;

    assert_eq!(
        gcs.booked(id),
        superseded,
        "the book shows the close, not the first attempt's end"
    );
    gcs.retrievals.stop().await;
}

/// A person cancels the job while its task holds it, then the task panics. The book keeps the
/// cancel, as the store does: a panic never shows a finished job as `task_failed`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_after_a_cancel_leaves_the_job_cancelled() {
    let (gcs, _) = held().await;
    let (asked, fetching) = oneshot::channel();
    let (go, waiting) = oneshot::channel();
    *gcs.ports.panic_next.lock().unwrap() = Some((asked, waiting));
    let job = start(&gcs.retrievals, &Starter::Person(operator())).await;
    fetching.await.expect("the task asks for its first chunk");

    let cancelled = gcs
        .retrievals
        .cancel(&operator(), job.id)
        .await
        .expect("an open job is cancelled");
    assert_eq!(cancelled.state, RetrievalState::Cancelled);
    assert_eq!(
        gcs.booked(job.id),
        Some((RetrievalState::Cancelled, None)),
        "the book shows the cancel at once"
    );
    go.send(()).unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        gcs.retrievals.inner.panic_handled.notified(),
    )
    .await
    .expect("the panicking task's guard handled the book");

    assert_eq!(
        gcs.stored(job.id).await,
        Some((RetrievalState::Cancelled, None)),
        "the store holds the cancel"
    );
    assert_eq!(
        gcs.booked(job.id),
        Some((RetrievalState::Cancelled, None)),
        "the book shows the cancel, not task_failed"
    );
    gcs.retrievals.stop().await;
}
