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
/// answers a later one.
struct Ports {
    fleet: watch::Sender<FleetSnapshot>,
    fetches: AtomicUsize,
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

async fn start(retrievals: &Retrievals) -> RetrievalJob {
    let operator = Starter::Person(Actor::User {
        id: 1,
        username: "operator".to_owned(),
        role: Role::Operator,
    });
    let (offer, chosen) = offer();
    match retrievals
        .start_offer(
            &operator,
            Sysid::new(3).unwrap(),
            DeviceId::parse(DEVICE).unwrap(),
            offer,
            chosen,
        )
        .await
    {
        Ok(Taken::Job(job)) => job,
        Ok(_) => panic!("a person's start of a free sortie runs a job"),
        Err(error) => panic!("the start was refused: {error:?}"),
    }
}

/// The old task's end publish comes after the resumed attempt published `running`. The book keeps
/// the resumed attempt, as the store does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_end_publish_does_not_cover_the_attempt_that_resumed_the_job() {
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

    let first = start(&retrievals).await;
    held.await
        .expect("the first attempt reaches its end publish");
    let id = first.id;
    let stored = store.read(move |conn| load(conn, id)).await.unwrap();
    assert_eq!(
        stored.map(|job| (job.state, job.reason)),
        Some((
            RetrievalState::Failed,
            Some(RetrievalReason::CompanionFailed)
        )),
        "the first attempt stored its end and freed the slot"
    );

    let second = start(&retrievals).await;
    assert_eq!(
        (second.id, second.state),
        (id, RetrievalState::Running),
        "the freed slot let a start resume the same job"
    );
    release.send(()).unwrap();
    ran.await.expect("the first attempt's end publish ran");

    let stored = store.read(move |conn| load(conn, id)).await.unwrap();
    assert_eq!(
        stored.map(|job| job.state),
        Some(RetrievalState::Running),
        "the store holds the resumed attempt"
    );
    let book = retrievals.subscribe().borrow().get(&id).cloned();
    assert_eq!(
        book.map(|job| (job.state, job.reason)),
        Some((RetrievalState::Running, None)),
        "the book shows the resumed attempt, not the first attempt's end"
    );
    retrievals.stop().await;
}
