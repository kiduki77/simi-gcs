//! Auto retrieval after landing (spec REC-19): when a vehicle this GCS watched fly lands, the
//! judgment files of its new sorties are retrieved, and landing jobs an arm, a link loss or a
//! restart stopped are resumed.
//!
//! One task watches every vehicle. A vehicle is on the ground, flying once the watcher saw it arm
//! while its identity was trusted, or watched after it disarmed from flying and is known on the
//! ground. On the ground the companion is listed once per link epoch for the baseline: the sorties
//! that were there before the next flight. A watched vehicle is listed on a fixed schedule after
//! its landing, and each listed sortie the baseline lacks is new. Every listing that reads also
//! takes the device's open landing jobs: it resumes those a retry can cure, and closes those whose
//! sortie the vehicle no longer offers.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ops_api::{
    Armed, ArmedGuard, Freshness, GuardDecision, GuardScope, GuardSite, LinkEpoch, LinkState,
    Sysid, SysidSet, VehicleSnapshot, VehicleStates,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior};
use utoipa::ToSchema;

use crate::RecordsError;
use crate::index::{self, DeviceId, SortieId, SortieKey};
use crate::listing::{
    CompanionListing, CompanionSortiesPort, ListingError, OfferState, OfferedSortie, OfferedSorties,
};
use crate::retrieval::{LandingClose, OpenLandingJob, Retrievals, Starter, Taken, chosen_files};

/// The file roles a landing job takes. Every other role waits for a person.
pub const JUDGMENT_ROLES: &[&str] = &[
    "events",
    "channel",
    "channel_index",
    "photo_metrics",
    "thumbnail",
    "detections",
];

/// When a watched vehicle is listed, after its landing. The last check covers the drone's 30 min
/// FC log deadline, during which its sortie stays `closed`.
const SCHEDULE: [Duration; 10] = [
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(240),
    Duration::from_secs(480),
    Duration::from_secs(900),
    Duration::from_secs(1500),
    Duration::from_secs(2100),
];
/// How often a ground baseline that is missing, or from another link epoch, is read.
const BASELINE_RETRY: Duration = Duration::from_secs(30);
/// How long after a landing a missing sortie is called late.
const LATE_AFTER: Duration = Duration::from_secs(120);

/// What the watcher hears from the vehicle actor's broadcast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArmedSignal {
    Changed {
        sysid: Sysid,
        armed: Armed,
    },
    /// The receiver lagged by this many events.
    Missed(u64),
}

/// Why the last landing's sortie was not taken, for the vehicle sortie list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LandingRetrieval {
    Closing,
    LateCompanionUnreachable,
    LateListingUnreadable,
    LateSortieNotOffered,
    StorageInsufficient,
    Undetermined,
}

pub type LandingBook = BTreeMap<Sysid, LandingRetrieval>;

/// What [`AutoRetrieval::spawn`] needs.
pub struct AutoParts {
    pub retrievals: Retrievals,
    pub vehicles: Arc<dyn VehicleStates>,
    pub guard: ArmedGuard,
    pub listings: Arc<dyn CompanionSortiesPort>,
    pub signals: mpsc::Receiver<ArmedSignal>,
}

/// The running watcher.
pub struct AutoRetrieval {
    landing: watch::Receiver<LandingBook>,
    task: Mutex<Option<JoinHandle<()>>>,
    stopping: Arc<AtomicBool>,
}

impl AutoRetrieval {
    pub fn spawn(parts: AutoParts) -> Self {
        let AutoParts {
            retrievals,
            vehicles,
            guard,
            listings,
            signals,
        } = parts;
        let (book, landing) = watch::channel(LandingBook::new());
        let stopping = Arc::new(AtomicBool::new(false));
        let watcher = Watcher {
            ports: Ports {
                retrievals,
                vehicles,
                guard,
                listings,
                stopping: Arc::clone(&stopping),
            },
            phases: BTreeMap::new(),
            book,
        };
        let task = tokio::spawn(watcher.run(signals));
        Self {
            landing,
            task: Mutex::new(Some(task)),
            stopping,
        }
    }

    pub fn landing(&self) -> watch::Receiver<LandingBook> {
        self.landing.clone()
    }

    /// Stops the watcher, including a start it is in the middle of. The start's slot is freed; a
    /// job row it wrote anyway resumes at the next start.
    pub async fn stop(&self) {
        // Before the abort: a start that is past its last wait when the abort lands spawns nothing.
        self.stopping.store(true, Ordering::SeqCst);
        let task = self
            .task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }
}

/// The sorties a vehicle had before its flight, as a listing of one device read them in one link
/// epoch.
#[derive(Debug)]
struct Baseline {
    device: DeviceId,
    epoch: LinkEpoch,
    sorties: BTreeSet<SortieId>,
}

enum Phase {
    Ground(Option<Baseline>),
    Flying(Option<Baseline>),
    Watching(Watch),
}

impl Phase {
    /// The vehicle armed with a trusted identity. A baseline read in another link epoch is
    /// dropped, as a ground link loss came between, so the coming landing is undetermined. A
    /// watched vehicle flies with the baseline its watch would end with.
    fn armed(self, epoch: LinkEpoch) -> Phase {
        let baseline = match self {
            Phase::Ground(baseline) | Phase::Flying(baseline) => baseline,
            Phase::Watching(watch) => watch.ended(),
        };
        Phase::Flying(baseline.filter(|baseline| baseline.epoch == epoch))
    }
}

/// A landing being watched, from the disarm to its last check.
struct Watch {
    /// `None` when the landing has no baseline (undetermined): only open landing jobs are taken.
    baseline: Option<Baseline>,
    landed_at: Instant,
    /// The next check, as an index into [`SCHEDULE`].
    next: usize,
    /// A new sortie was taken.
    found: bool,
    /// The last listing that read had a take refused for space.
    space_refused: bool,
    last_read: Option<Read>,
    /// The baseline the last listing that read gives when the watch ends.
    after: Option<Baseline>,
}

impl Watch {
    fn new(baseline: Option<Baseline>) -> Self {
        Watch {
            baseline,
            landed_at: Instant::now(),
            next: 0,
            found: false,
            space_refused: false,
            last_read: None,
            after: None,
        }
    }

    fn due(&self) -> Option<Instant> {
        SCHEDULE.get(self.next).map(|after| self.landed_at + *after)
    }

    fn landing(&self, now: Instant) -> Option<LandingRetrieval> {
        if self.baseline.is_none() {
            return Some(LandingRetrieval::Undetermined);
        }
        if self.space_refused {
            return Some(LandingRetrieval::StorageInsufficient);
        }
        if self.found {
            return None;
        }
        match self.last_read {
            Some(read) if now - self.landed_at >= LATE_AFTER => Some(read.late()),
            _ => Some(LandingRetrieval::Closing),
        }
    }

    /// The ground baseline after the watch: the baseline plus every sortie of the last listing
    /// that is settled, a person's or has a landing job. Unsettled sorties without a job stay new.
    fn ended(self) -> Option<Baseline> {
        self.after.or(self.baseline)
    }
}

/// How the last listing of a watch went.
#[derive(Debug, Clone, Copy)]
enum Read {
    Unreachable,
    Unreadable,
    Listed,
}

impl Read {
    fn late(self) -> LandingRetrieval {
        match self {
            Read::Unreachable => LandingRetrieval::LateCompanionUnreachable,
            Read::Unreadable => LandingRetrieval::LateListingUnreadable,
            Read::Listed => LandingRetrieval::LateSortieNotOffered,
        }
    }
}

/// What taking one listed sortie did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Take {
    /// A landing job was started or resumed.
    Started,
    /// The archive holds every judgment file, or there are none.
    Held,
    PersonOwned,
    /// Its landing job of this generation stopped for a reason a retry does not cure.
    NotResumable,
    NoSpace,
    /// A listed path the archive cannot hold.
    Unarchivable,
    /// Not now: the slot is held, the guard blocked, or the start failed.
    Deferred,
}

impl Take {
    /// A closed sortie's generation will rise, so it settles only when it is a person's or its
    /// landing job waits for a person.
    fn settled(self, state: OfferState) -> bool {
        match self {
            Take::PersonOwned | Take::NotResumable => true,
            Take::Started | Take::Held => state != OfferState::Closed,
            Take::NoSpace | Take::Unarchivable | Take::Deferred => false,
        }
    }

    fn refused(self) -> bool {
        matches!(self, Take::NoSpace | Take::Unarchivable | Take::Deferred)
    }
}

struct Outcome {
    sortie: SortieId,
    state: OfferState,
    new: bool,
    landing_job: bool,
    take: Take,
}

impl Outcome {
    fn settled(&self) -> bool {
        self.take.settled(self.state)
    }
}

struct Ports {
    retrievals: Retrievals,
    vehicles: Arc<dyn VehicleStates>,
    guard: ArmedGuard,
    listings: Arc<dyn CompanionSortiesPort>,
    stopping: Arc<AtomicBool>,
}

struct Watcher {
    ports: Ports,
    phases: BTreeMap<Sysid, Phase>,
    book: watch::Sender<LandingBook>,
}

impl Watcher {
    async fn run(mut self, mut signals: mpsc::Receiver<ArmedSignal>) {
        self.resync();
        let mut ticks = tokio::time::interval(BASELINE_RETRY);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut listening = true;
        loop {
            let due = self
                .phases
                .values()
                .filter_map(|phase| match phase {
                    Phase::Watching(watch) => watch.due(),
                    _ => None,
                })
                .min();
            tokio::select! {
                biased;
                signal = signals.recv(), if listening => match signal {
                    Some(signal) => self.heard(signal),
                    None => listening = false,
                },
                () = sleep_until(due) => self.check_due().await,
                _ = ticks.tick() => self.read_baselines().await,
            }
        }
    }

    fn heard(&mut self, signal: ArmedSignal) {
        let ArmedSignal::Changed { sysid, armed } = signal else {
            self.resync();
            return;
        };
        let vehicle = self.ports.vehicles.snapshot(sysid);
        let phase = self.phases.remove(&sysid).unwrap_or(Phase::Ground(None));
        let next = match armed {
            Armed::Armed => {
                self.publish(sysid, None);
                match vehicle {
                    Some(vehicle) if vehicle.identity.observations_trusted() => {
                        phase.armed(vehicle.link_epoch)
                    }
                    _ => Phase::Ground(None),
                }
            }
            Armed::Disarmed => {
                let ground = vehicle.is_some_and(|vehicle| self.ports.ground_known(&vehicle));
                match phase {
                    Phase::Flying(baseline) if ground => self.landed(sysid, baseline),
                    Phase::Watching(watch) => Phase::Watching(watch),
                    Phase::Ground(baseline) if ground => Phase::Ground(baseline),
                    Phase::Flying(_) | Phase::Ground(_) => Phase::Ground(None),
                }
            }
        };
        self.phases.insert(sysid, next);
    }

    /// Reads every known vehicle's phase again from the snapshot, after missed events and at
    /// start. A landing needs a flight seen first, so the start never makes one.
    fn resync(&mut self) {
        let fleet = self.ports.vehicles.subscribe().borrow().clone();
        for (sysid, vehicle) in fleet.iter() {
            let phase = self.phases.remove(sysid).unwrap_or(Phase::Ground(None));
            let next = if armed_and_trusted(vehicle) {
                self.publish(*sysid, None);
                phase.armed(vehicle.link_epoch)
            } else {
                match phase {
                    Phase::Flying(baseline) if self.ports.ground_known(vehicle) => {
                        self.landed(*sysid, baseline)
                    }
                    // A lag does not end a watch: its checks skip while it is not known on the
                    // ground.
                    Phase::Watching(watch) => Phase::Watching(watch),
                    Phase::Flying(_) | Phase::Ground(_) => Phase::Ground(None),
                }
            };
            self.phases.insert(*sysid, next);
        }
    }

    fn landed(&self, sysid: Sysid, baseline: Option<Baseline>) -> Phase {
        let watch = Watch::new(baseline);
        self.publish(sysid, watch.landing(watch.landed_at));
        Phase::Watching(watch)
    }

    /// Reads the baseline of each vehicle on the ground that lacks one for its link epoch.
    async fn read_baselines(&mut self) {
        let fleet = self.ports.vehicles.subscribe().borrow().clone();
        for (sysid, vehicle) in fleet.iter() {
            let phase = self.phases.entry(*sysid).or_insert(Phase::Ground(None));
            let Phase::Ground(baseline) = phase else {
                continue;
            };
            let current = baseline
                .as_ref()
                .is_some_and(|baseline| baseline.epoch == vehicle.link_epoch);
            if current || !self.ports.ground_known(vehicle) {
                continue;
            }
            let CompanionListing::Paired {
                device,
                listing: Ok(listing),
            } = self.ports.listings.list(*sysid).await
            else {
                continue;
            };
            self.ports
                .take(*sysid, &device, &listing, &BTreeSet::new())
                .await;
            *baseline = Some(Baseline {
                device,
                epoch: vehicle.link_epoch,
                sorties: listing
                    .sorties
                    .into_iter()
                    .map(|offer| offer.sortie)
                    .collect(),
            });
        }
    }

    /// Runs every check that is due. A check whose time passed while the watcher was busy runs at
    /// once, so every check of the schedule runs, in order.
    async fn check_due(&mut self) {
        let now = Instant::now();
        let due: Vec<Sysid> = self
            .phases
            .iter()
            .filter_map(|(sysid, phase)| match phase {
                Phase::Watching(watch) if watch.due().is_some_and(|at| at <= now) => Some(*sysid),
                _ => None,
            })
            .collect();
        for sysid in due {
            let Some(Phase::Watching(mut watch)) = self.phases.remove(&sysid) else {
                continue;
            };
            let settled = self.ports.check(sysid, &mut watch).await;
            watch.next += 1;
            self.publish(sysid, watch.landing(Instant::now()));
            let next = if settled || watch.due().is_none() {
                Phase::Ground(watch.ended())
            } else {
                Phase::Watching(watch)
            };
            self.phases.insert(sysid, next);
        }
    }

    fn publish(&self, sysid: Sysid, landing: Option<LandingRetrieval>) {
        self.book.send_if_modified(|book| match landing {
            Some(landing) => book.insert(sysid, landing) != Some(landing),
            None => book.remove(&sysid).is_some(),
        });
    }
}

impl Ports {
    /// Ground-known: the identity is trusted, the link alive, the armed sample a fresh disarm, and
    /// flight log retrieval is clear.
    fn ground_known(&self, vehicle: &VehicleSnapshot) -> bool {
        vehicle.identity.observations_trusted()
            && matches!(vehicle.link, LinkState::Alive { .. })
            && matches!(
                vehicle.armed.as_of(std::time::Instant::now()),
                Freshness::Fresh {
                    value: (Armed::Disarmed, _),
                    ..
                }
            )
            && matches!(
                self.guard.check(
                    GuardSite::FlightLogRetrieval,
                    &GuardScope::Vehicles(SysidSet::one(vehicle.sysid)),
                ),
                GuardDecision::Clear
            )
    }

    /// One check of a watched landing. Skipped while the vehicle is not known on the ground.
    /// `true` when a new sortie was found and every taken sortie settled, which ends the watch.
    async fn check(&self, sysid: Sysid, watch: &mut Watch) -> bool {
        let Some(vehicle) = self
            .vehicles
            .snapshot(sysid)
            .filter(|vehicle| self.ground_known(vehicle))
        else {
            return false;
        };
        let (device, listing) = match self.listings.list(sysid).await {
            CompanionListing::NotPaired
            | CompanionListing::Paired {
                listing: Err(ListingError::Unreachable),
                ..
            } => {
                watch.last_read = Some(Read::Unreachable);
                return false;
            }
            CompanionListing::Paired {
                listing: Err(_), ..
            } => {
                watch.last_read = Some(Read::Unreadable);
                return false;
            }
            CompanionListing::Paired {
                device,
                listing: Ok(listing),
            } => (device, listing),
        };
        if watch
            .baseline
            .as_ref()
            .is_some_and(|baseline| baseline.device != device)
        {
            watch.baseline = None;
        }
        let new: BTreeSet<SortieId> = match &watch.baseline {
            Some(baseline) => listing
                .sorties
                .iter()
                .map(|offer| &offer.sortie)
                .filter(|sortie| !baseline.sorties.contains(*sortie))
                .cloned()
                .collect(),
            None => BTreeSet::new(),
        };
        let outcomes = self.take(sysid, &device, &listing, &new).await;
        let unarchivable = outcomes.iter().any(|o| o.take == Take::Unarchivable);
        watch.last_read = Some(if unarchivable {
            Read::Unreadable
        } else {
            Read::Listed
        });
        watch.space_refused = outcomes.iter().any(|o| o.take == Take::NoSpace);
        watch.found |= outcomes.iter().any(|o| o.new && !o.take.refused());
        let sorties = match &watch.baseline {
            Some(baseline) => {
                let mut kept = baseline.sorties.clone();
                kept.extend(
                    outcomes
                        .iter()
                        .filter(|o| o.settled() || o.landing_job)
                        .map(|o| o.sortie.clone()),
                );
                kept
            }
            None => listing
                .sorties
                .iter()
                .map(|offer| offer.sortie.clone())
                .collect(),
        };
        watch.after = Some(Baseline {
            device,
            epoch: vehicle.link_epoch,
            sorties,
        });
        !new.is_empty() && outcomes.iter().all(Outcome::settled)
    }

    /// Takes each listed sortie that is `new` or has an open landing job of the device, and
    /// closes the device's landing jobs whose sortie is not offered and that no task runs.
    async fn take(
        &self,
        sysid: Sysid,
        device: &DeviceId,
        listing: &OfferedSorties,
        new: &BTreeSet<SortieId>,
    ) -> Vec<Outcome> {
        let open = match self.retrievals.open_landing_jobs(device).await {
            Ok(open) => open,
            Err(error) => {
                tracing::warn!(%error, "open landing jobs not read");
                Vec::new()
            }
        };
        let offered: HashSet<&SortieId> =
            listing.sorties.iter().map(|offer| &offer.sortie).collect();
        for job in open
            .iter()
            .filter(|job| !job.running && !offered.contains(&job.sortie))
        {
            self.close(device, job, LandingClose::NotOnVehicle).await;
        }
        let mut outcomes = Vec::new();
        for offer in &listing.sorties {
            let job = open.iter().find(|job| job.sortie == offer.sortie);
            let is_new = new.contains(&offer.sortie);
            if !is_new && job.is_none() {
                continue;
            }
            let take = self.take_offer(sysid, device, offer, job).await;
            outcomes.push(Outcome {
                sortie: offer.sortie.clone(),
                state: offer.state,
                new: is_new,
                landing_job: job.is_some() || take == Take::Started,
                take,
            });
        }
        outcomes
    }

    /// Starts or resumes a landing job for the sortie's judgment files when the archive lacks one
    /// of them, or when its open landing job is of the listed generation. A landing job of an
    /// older generation whose judgment files are all held is closed instead.
    async fn take_offer(
        &self,
        sysid: Sysid,
        device: &DeviceId,
        offer: &OfferedSortie,
        open: Option<&OpenLandingJob>,
    ) -> Take {
        let key = SortieKey {
            device: device.clone(),
            sortie: offer.sortie.clone(),
        };
        let found = key.clone();
        let held = match self
            .retrievals
            .parts()
            .store
            .read(move |conn| index::get(conn, &found))
            .await
        {
            Ok(held) => held,
            Err(error) => {
                tracing::warn!(%error, sortie = %offer.sortie, "sortie index not read");
                return Take::Deferred;
            }
        };
        let held: HashSet<(String, String)> = held
            .map(|held| {
                held.files
                    .into_iter()
                    .map(|file| (file.path, file.sha256))
                    .collect()
            })
            .unwrap_or_default();
        let judgment: Vec<_> = offer
            .files
            .iter()
            .filter(|file| JUDGMENT_ROLES.contains(&file.role.as_str()))
            .collect();
        let missing = judgment
            .iter()
            .any(|file| !held.contains(&(file.path.clone(), file.sha256.clone())));
        let resumes = open.is_some_and(|job| job.generation == offer.generation);
        if judgment.is_empty() || !(missing || resumes) {
            if let Some(job) = open.filter(|job| job.generation < offer.generation) {
                self.close(device, job, LandingClose::NewerGeneration).await;
            }
            return Take::Held;
        }
        let paths: Vec<String> = judgment.iter().map(|file| file.path.clone()).collect();
        let Ok(chosen) = chosen_files(offer, Some(&paths)) else {
            return Take::Unarchivable;
        };
        match self
            .retrievals
            .start_offer(
                &Starter::Landing {
                    stopping: Arc::clone(&self.stopping),
                },
                sysid,
                device.clone(),
                offer.clone(),
                chosen,
            )
            .await
        {
            Ok(Taken::Job(_)) => Take::Started,
            Ok(Taken::PersonOwned) => Take::PersonOwned,
            Ok(Taken::NotResumable) => Take::NotResumable,
            Ok(Taken::Stopped) => Take::Deferred,
            Err(RecordsError::StorageInsufficient { .. }) => Take::NoSpace,
            Err(
                RecordsError::RetrievalInProgress
                | RecordsError::ReleaseInProgress
                | RecordsError::SortieDeletionInProgress,
            ) => Take::Deferred,
            Err(error) => {
                tracing::warn!(%error, sortie = %offer.sortie, "landing retrieval not started");
                Take::Deferred
            }
        }
    }

    async fn close(&self, device: &DeviceId, job: &OpenLandingJob, why: LandingClose) {
        let key = SortieKey {
            device: device.clone(),
            sortie: job.sortie.clone(),
        };
        if let Err(error) = self.retrievals.close_landing(&key, job.id, why).await {
            tracing::warn!(%error, sortie = %job.sortie, "landing job not closed");
        }
    }
}

fn armed_and_trusted(vehicle: &VehicleSnapshot) -> bool {
    vehicle.identity.observations_trusted()
        && matches!(
            vehicle.armed.as_of(std::time::Instant::now()),
            Freshness::Fresh {
                value: (Armed::Armed, _),
                ..
            }
        )
}

async fn sleep_until(due: Option<Instant>) {
    match due {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}
