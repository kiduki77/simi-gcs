//! Each vehicle's parameter list and its fetch (spec FLT-28). A fetch runs as a task beside the
//! link manager, which does the MAVLink work. Progress is counted from the PARAM_VALUE frames the
//! manager passes on and published at most every [`PROGRESS_EVERY`].
//!
//! A list belongs to one link epoch: a fact read from the vehicle in one epoch says nothing about
//! the next, because another board may answer on the sysid by then. A new epoch drops the list,
//! and once the vehicle is connected again the book fetches it by itself, once per epoch.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime};

use ops_api::{
    FleetSnapshot, LinkControl, LinkEpoch, LinkState, LinkUnavailable, MavlinkFrame, ParamError,
    ParamName, ParamReading, Sysid, VehicleSnapshot, VehicleStates,
};
use simi_mavlink::mavlink::dialects::ardupilotmega::MavMessage;
use simi_mavlink::{Firmware, FirmwareBuild, FirmwareVersion, ParamType, ParamValue, Profile};
use tokio::sync::{broadcast, watch};
use tokio::time::MissedTickBehavior;

pub const PROGRESS_EVERY: Duration = Duration::from_millis(250);
/// How long an automatic fetch the route was not ready for waits before it tries again.
pub const AUTO_RETRY_AFTER: Duration = Duration::from_secs(2);

/// Every vehicle the fleet holds.
#[derive(Debug, Clone, Default)]
pub struct Book {
    pub vehicles: BTreeMap<Sysid, VehicleParams>,
}

#[derive(Debug, Clone)]
pub struct VehicleParams {
    epoch: LinkEpoch,
    pub fetch: FetchState,
    /// The newest list fetched in this epoch. A failed fetch leaves it in place.
    pub list: Option<Arc<ParamList>>,
    /// An automatic fetch the route was not ready for starts again no sooner than this.
    auto_retry_at: Option<Instant>,
    /// The firmware version and build the autopilot last reported in this epoch, from one
    /// AUTOPILOT_VERSION frame.
    version: Option<(FirmwareVersion, FirmwareBuild)>,
}

impl VehicleParams {
    fn new(epoch: LinkEpoch) -> VehicleParams {
        VehicleParams {
            epoch,
            fetch: FetchState::NotFetched,
            list: None,
            auto_retry_at: None,
            version: None,
        }
    }
}

impl Book {
    /// The vehicle's entry for `epoch`, a fresh one when the entry belongs to another epoch.
    fn entry(&mut self, sysid: Sysid, epoch: LinkEpoch) -> &mut VehicleParams {
        let entry = self
            .vehicles
            .entry(sysid)
            .or_insert_with(|| VehicleParams::new(epoch));
        if entry.epoch != epoch {
            *entry = VehicleParams::new(epoch);
        }
        entry
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchState {
    NotFetched,
    Fetching {
        started: SystemTime,
        received: u16,
        /// `None` until the vehicle sends its first PARAM_VALUE.
        count: Option<u16>,
    },
    Fetched {
        at: SystemTime,
        count: u16,
    },
    Failed {
        at: SystemTime,
        failure: FetchFailure,
    },
}

/// Why a fetch that started did not end with a list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchFailure {
    Link(LinkUnavailable),
    /// Another full fetch of this vehicle is still running in the link manager.
    Busy,
    ProfileUnresolved,
    /// Not a multirotor. Simi shows such a vehicle and never works on it.
    VehicleUnsupported {
        mav_type: u8,
    },
    NoResponse,
    Incomplete {
        received: u16,
        count: u16,
    },
}

impl FetchFailure {
    fn of(error: &ParamError) -> FetchFailure {
        match error {
            ParamError::LinkUnavailable(unavailable) => FetchFailure::Link(*unavailable),
            ParamError::RequestInFlight => FetchFailure::Busy,
            ParamError::ProfileUnresolved => FetchFailure::ProfileUnresolved,
            ParamError::VehicleUnsupported { mav_type } => FetchFailure::VehicleUnsupported {
                mav_type: *mav_type,
            },
            ParamError::Incomplete { received, count } => FetchFailure::Incomplete {
                received: *received,
                count: *count,
            },
            ParamError::NoResponse | ParamError::Encode(_) | ParamError::Rejected { .. } => {
                FetchFailure::NoResponse
            }
        }
    }

    /// The route was not ready yet, as it often is just after the vehicle is heard.
    fn route_not_ready(self) -> bool {
        matches!(
            self,
            FetchFailure::Link(
                LinkUnavailable::NoRoute
                    | LinkUnavailable::SigningPending
                    | LinkUnavailable::Congested
            )
        )
    }
}

/// One fetched list. Writes encode by `ty`, so the list is what they check a name against.
#[derive(Debug, Clone, PartialEq)]
pub struct ParamList {
    /// Names this list among every list fetched since the server started. A write names the list
    /// its value was chosen from.
    pub revision: u64,
    pub firmware: Firmware,
    /// AUTOPILOT_VERSION as of the end of the fetch.
    pub version: Option<FirmwareVersion>,
    pub fetched_at: SystemTime,
    pub params: BTreeMap<ParamName, Param>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Param {
    pub value: ParamValue,
    pub ty: ParamType,
    pub index: u16,
}

/// What started the fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trigger {
    Connected,
    Admin,
}

/// Why a fetch did not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchRefusal {
    UnknownVehicle,
    ProfileUnresolved,
    VehicleUnsupported { mav_type: u8 },
    LinkDown,
    IdentityUnverified,
    Busy,
}

/// The parameter book. Clones share it.
#[derive(Clone)]
pub struct Params {
    inner: Arc<Inner>,
}

struct Inner {
    book: watch::Sender<Book>,
    link: Arc<dyn LinkControl>,
    states: Arc<dyn VehicleStates>,
    frames: broadcast::Receiver<MavlinkFrame>,
}

impl Params {
    /// Starts following the fleet. `frames` is the link manager's frame feed.
    pub fn spawn(
        link: Arc<dyn LinkControl>,
        states: Arc<dyn VehicleStates>,
        frames: broadcast::Receiver<MavlinkFrame>,
    ) -> Params {
        let fleet = states.subscribe();
        let watcher_frames = frames.resubscribe();
        let inner = Arc::new(Inner {
            book: watch::Sender::new(Book::default()),
            link,
            states,
            frames,
        });
        tokio::spawn(follow_fleet(Arc::downgrade(&inner), fleet, watcher_frames));
        Params { inner }
    }

    pub fn subscribe(&self) -> watch::Receiver<Book> {
        self.inner.book.subscribe()
    }

    pub fn book(&self) -> watch::Ref<'_, Book> {
        self.inner.book.borrow()
    }

    /// Starts a full fetch of the vehicle's parameters. The answer comes on the book.
    pub fn fetch(&self, sysid: Sysid) -> Result<(), FetchRefusal> {
        start(&self.inner, sysid, Trigger::Admin)
    }

    /// The list of the epoch the fleet shows now, with that epoch. Refused while a fetch replaces
    /// it.
    pub fn list_now(&self, sysid: Sysid) -> Result<(LinkEpoch, Arc<ParamList>), NoCurrentList> {
        self.current(sysid)
            .map(|current| (current.epoch, current.list))
    }

    /// The version and build the autopilot last reported in the epoch the fleet shows now, with
    /// that epoch. They are there before a list is fetched, and gone once the epoch ends.
    pub fn firmware_version(
        &self,
        sysid: Sysid,
    ) -> Option<(LinkEpoch, FirmwareVersion, FirmwareBuild)> {
        let vehicle = self.inner.states.snapshot(sysid)?;
        let book = self.inner.book.borrow();
        let entry = book.vehicles.get(&sysid)?;
        if entry.epoch != vehicle.link_epoch {
            return None;
        }
        let (version, build) = entry.version?;
        Some((entry.epoch, version, build))
    }

    pub(crate) fn link(&self) -> &Arc<dyn LinkControl> {
        &self.inner.link
    }

    pub(crate) fn states(&self) -> &Arc<dyn VehicleStates> {
        &self.inner.states
    }

    /// The vehicle's list, when it belongs to the epoch the fleet shows now and no fetch is
    /// replacing it.
    pub(crate) fn current(&self, sysid: Sysid) -> Result<Current, NoCurrentList> {
        let vehicle = self
            .inner
            .states
            .snapshot(sysid)
            .ok_or(NoCurrentList::UnknownVehicle)?;
        let book = self.inner.book.borrow();
        let entry = book
            .vehicles
            .get(&sysid)
            .filter(|entry| entry.epoch == vehicle.link_epoch)
            .ok_or(NoCurrentList::NotLoaded)?;
        if matches!(entry.fetch, FetchState::Fetching { .. }) {
            return Err(NoCurrentList::Fetching);
        }
        let list = entry.list.clone().ok_or(NoCurrentList::NotLoaded)?;
        Ok(Current {
            epoch: entry.epoch,
            list,
        })
    }

    /// Puts a value read from the vehicle into its list, when the list is still `epoch`'s. Only
    /// that item changes.
    pub(crate) fn note_value(&self, sysid: Sysid, epoch: LinkEpoch, reading: &ParamReading) {
        self.inner.book.send_if_modified(|book| {
            let Some(entry) = book.vehicles.get_mut(&sysid) else {
                return false;
            };
            if entry.epoch != epoch {
                return false;
            }
            let Some(list) = entry.list.as_mut() else {
                return false;
            };
            let Some(param) = Arc::make_mut(list).params.get_mut(&reading.name) else {
                return false;
            };
            let changed = param.value != reading.value || param.ty != reading.ty;
            param.value = reading.value;
            param.ty = reading.ty;
            changed
        });
    }

    /// Drops the vehicle's list of `epoch` because its autopilot was told to reboot, and holds the
    /// automatic fetch until `hold_until`: until the vehicle shows it restarted, a fetch would read
    /// the values from before the reboot.
    pub(crate) fn forget(&self, sysid: Sysid, epoch: LinkEpoch, hold_until: Instant) {
        self.inner.book.send_if_modified(|book| {
            let Some(entry) = book.vehicles.get_mut(&sysid) else {
                return false;
            };
            if entry.epoch != epoch {
                return false;
            }
            entry.list = None;
            entry.fetch = FetchState::NotFetched;
            entry.auto_retry_at = Some(hold_until);
            true
        });
    }
}

/// A vehicle's list in the epoch it was fetched in, which is the fleet's epoch now.
pub(crate) struct Current {
    pub epoch: LinkEpoch,
    pub list: Arc<ParamList>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoCurrentList {
    UnknownVehicle,
    NotLoaded,
    Fetching,
}

/// The vehicle's firmware, when a fetch can start now.
fn fetchable(vehicle: &VehicleSnapshot) -> Result<Firmware, FetchRefusal> {
    let firmware = match vehicle.profile {
        Profile::Resolved { firmware } => firmware,
        Profile::Unsupported { mav_type } => {
            return Err(FetchRefusal::VehicleUnsupported { mav_type });
        }
        Profile::Unresolved => return Err(FetchRefusal::ProfileUnresolved),
    };
    if !matches!(vehicle.link, LinkState::Alive { .. }) {
        return Err(FetchRefusal::LinkDown);
    }
    if !vehicle.identity.observations_trusted() {
        return Err(FetchRefusal::IdentityUnverified);
    }
    Ok(firmware)
}

fn start(inner: &Arc<Inner>, sysid: Sysid, trigger: Trigger) -> Result<(), FetchRefusal> {
    let vehicle = inner
        .states
        .snapshot(sysid)
        .ok_or(FetchRefusal::UnknownVehicle)?;
    let firmware = fetchable(&vehicle)?;
    let epoch = vehicle.link_epoch;
    let mut refusal = None;
    inner.book.send_if_modified(|book| {
        let entry = book.entry(sysid, epoch);
        if matches!(entry.fetch, FetchState::Fetching { .. }) {
            refusal = Some(FetchRefusal::Busy);
            return false;
        }
        entry.fetch = FetchState::Fetching {
            started: SystemTime::now(),
            received: 0,
            count: None,
        };
        entry.auto_retry_at = None;
        true
    });
    if let Some(refusal) = refusal {
        return Err(refusal);
    }
    tokio::spawn(run(Arc::clone(inner), sysid, epoch, firmware, trigger));
    Ok(())
}

/// The PARAM_VALUE indexes seen during one fetch.
#[derive(Default)]
struct Progress {
    seen: BTreeSet<u16>,
    count: Option<u16>,
}

impl Progress {
    fn note(&mut self, sysid: Sysid, frame: &MavlinkFrame) {
        if let MavMessage::PARAM_VALUE(value) = &frame.message
            && frame.header.system_id == u32::from(sysid.get())
            && value.param_count > 0
            && value.param_index < value.param_count
        {
            self.count = Some(value.param_count);
            self.seen.insert(value.param_index);
        }
    }

    fn received(&self) -> u16 {
        let seen = u16::try_from(self.seen.len()).unwrap_or(u16::MAX);
        self.count.map_or(seen, |count| seen.min(count))
    }
}

async fn run(
    inner: Arc<Inner>,
    sysid: Sysid,
    epoch: LinkEpoch,
    firmware: Firmware,
    trigger: Trigger,
) {
    let mut frames = inner.frames.resubscribe();
    let mut frames_open = true;
    let mut progress = Progress::default();
    let mut ticks = tokio::time::interval(PROGRESS_EVERY);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let fetch = inner.link.fetch_params(sysid);
    tokio::pin!(fetch);
    let result = loop {
        tokio::select! {
            result = &mut fetch => break result,
            frame = frames.recv(), if frames_open => match frame {
                Ok(frame) => progress.note(sysid, &frame),
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => frames_open = false,
            },
            _ = ticks.tick() => publish_progress(&inner, sysid, epoch, &progress),
        }
    };
    let now = SystemTime::now();
    inner.book.send_if_modified(|book| {
        let Some(entry) = book.vehicles.get_mut(&sysid) else {
            return false;
        };
        if entry.epoch != epoch {
            return false;
        }
        match result {
            Ok(readings) => {
                let version = entry.version.map(|(version, _)| version);
                let list = list(firmware, version, now, readings);
                entry.fetch = FetchState::Fetched {
                    at: now,
                    count: u16::try_from(list.params.len()).unwrap_or(u16::MAX),
                };
                entry.list = Some(Arc::new(list));
            }
            Err(error) => {
                let failure = FetchFailure::of(&error);
                tracing::warn!(
                    sysid = sysid.get(),
                    ?failure,
                    ?trigger,
                    "parameter fetch failed"
                );
                if trigger == Trigger::Connected && failure.route_not_ready() {
                    entry.fetch = FetchState::NotFetched;
                    entry.auto_retry_at = Some(Instant::now() + AUTO_RETRY_AFTER);
                } else {
                    entry.fetch = FetchState::Failed { at: now, failure };
                }
            }
        }
        true
    });
}

fn publish_progress(inner: &Inner, sysid: Sysid, epoch: LinkEpoch, progress: &Progress) {
    inner.book.send_if_modified(|book| {
        let Some(entry) = book.vehicles.get_mut(&sysid) else {
            return false;
        };
        let FetchState::Fetching {
            received, count, ..
        } = &mut entry.fetch
        else {
            return false;
        };
        if entry.epoch != epoch || (*received, *count) == (progress.received(), progress.count) {
            return false;
        }
        (*received, *count) = (progress.received(), progress.count);
        true
    });
}

fn list(
    firmware: Firmware,
    version: Option<FirmwareVersion>,
    fetched_at: SystemTime,
    readings: Vec<ParamReading>,
) -> ParamList {
    let params = readings
        .into_iter()
        .map(|reading| {
            let param = Param {
                value: reading.value,
                ty: reading.ty,
                index: reading.index,
            };
            (reading.name, param)
        })
        .collect();
    static NEXT: AtomicU64 = AtomicU64::new(1);
    ParamList {
        revision: NEXT.fetch_add(1, Ordering::Relaxed),
        firmware,
        version,
        fetched_at,
        params,
    }
}

/// Keeps the book in step with the fleet and the autopilots' versions until the book is dropped.
/// A version goes to the epoch the fleet shows when it arrives, so it never outlives that epoch.
async fn follow_fleet(
    inner: Weak<Inner>,
    mut fleet: watch::Receiver<FleetSnapshot>,
    mut frames: broadcast::Receiver<MavlinkFrame>,
) {
    fleet.mark_changed();
    let mut frames_open = true;
    loop {
        tokio::select! {
            changed = fleet.changed() => {
                if changed.is_err() {
                    return;
                }
                let snapshot = fleet.borrow_and_update().clone();
                let Some(inner) = inner.upgrade() else {
                    return;
                };
                reconcile(&inner, &snapshot);
            }
            frame = frames.recv(), if frames_open => match frame {
                Ok(frame) => {
                    let Some((sysid, version)) = autopilot_version(&frame) else {
                        continue;
                    };
                    let Some(inner) = inner.upgrade() else {
                        return;
                    };
                    let Some(vehicle) = inner.states.snapshot(sysid) else {
                        continue;
                    };
                    inner.book.send_if_modified(|book| {
                        let entry = book.entry(sysid, vehicle.link_epoch);
                        entry.version.replace(version) != Some(version)
                    });
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => frames_open = false,
            },
        }
    }
}

fn autopilot_version(frame: &MavlinkFrame) -> Option<(Sysid, (FirmwareVersion, FirmwareBuild))> {
    let MavMessage::AUTOPILOT_VERSION(data) = &frame.message else {
        return None;
    };
    if frame.header.component_id != 1 {
        return None;
    }
    let sysid = Sysid::new(u8::try_from(frame.header.system_id).ok()?)?;
    let version = FirmwareVersion::from_autopilot_version(data)?;
    let build = FirmwareBuild::from_autopilot_version(data)?;
    Some((sysid, (version, build)))
}

fn reconcile(inner: &Arc<Inner>, fleet: &FleetSnapshot) {
    let now = Instant::now();
    let mut due = Vec::new();
    inner.book.send_if_modified(|book| {
        let before = book.vehicles.len();
        book.vehicles.retain(|sysid, _| fleet.contains_key(sysid));
        let mut changed = book.vehicles.len() != before;
        for (sysid, vehicle) in fleet.iter() {
            let entry = book.vehicles.entry(*sysid).or_insert_with(|| {
                changed = true;
                VehicleParams::new(vehicle.link_epoch)
            });
            if entry.epoch != vehicle.link_epoch {
                *entry = VehicleParams::new(vehicle.link_epoch);
                changed = true;
            }
            if entry.fetch == FetchState::NotFetched
                && entry.list.is_none()
                && entry.auto_retry_at.is_none_or(|at| at <= now)
                && fetchable(vehicle).is_ok()
            {
                due.push(*sysid);
            }
        }
        changed
    });
    for sysid in due {
        let _ = start(inner, sysid, Trigger::Connected);
    }
}
