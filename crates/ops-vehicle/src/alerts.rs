//! Vehicle alerts (spec OPS-11). The server judges every alert from the fleet snapshot and from
//! the conditions other areas report through [`AlertPort`], so the screens and the assistant read
//! one list.
//!
//! An alert stands while its condition holds. Acknowledging one records who saw it and changes
//! nothing else: it stays listed until the condition clears. A condition that clears and comes
//! back is a new alert with a new id, so an old acknowledgement never covers it.
//!
//! Low battery and GPS loss clear only past a margin, so a value hovering at the threshold does
//! not flap. A value the vehicle stopped reporting, one gone stale, or a GPS fix type that names no
//! dimension neither raises nor clears either alert: an unknown value is never taken as recovered.
//! Each such value also ends a run of 3D fixes, so the GPS clear waits again from the next one.

pub mod http;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ops_api::{
    Clock, FixType, FleetSnapshot, IdentityState, LinkState, Source, Stamp, SwitchReason, Sysid,
    VehicleSnapshot, VehicleStates,
};
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;

use crate::fresh::fresh_value;

/// Low battery rises below this remaining charge. The old GCS's default.
pub const LOW_BATTERY_BELOW_PCT: f64 = 20.0;
/// And clears at or above this one.
pub const LOW_BATTERY_CLEAR_PCT: f64 = 25.0;
/// GPS loss rises on a fix worse than 3D, as in the old GCS.
pub const GPS_MIN_FIX: u8 = 3;
/// And clears once a 3D fix has held this long.
pub const GPS_CLEAR_AFTER: Duration = Duration::from_secs(5);
/// How often ports are asked again, and how often time alone is judged.
pub const PORT_EVERY: Duration = Duration::from_secs(1);

/// Unique across server runs, so a screen left open over a restart never acknowledges another
/// alert: see [`AlertBook::for_run`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AlertId(u64);

impl AlertId {
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AlertKind {
    /// Two boards answer as this sysid, or the kept board is heard on no trusted link (spec A-15).
    IdentityConflict,
    /// The link manager lost the vehicle (spec A-20).
    LinkLoss,
    LowBattery,
    GpsLoss,
    /// The companion computer went quiet and MAVLink leads (spec OPS-03).
    SourceFallback,
    /// The companion computer's signed answers failed or its key changed (spec OPS-14). Raised
    /// only through an [`AlertPort`].
    DeviceIdentity,
    /// MAVLink signing toward the vehicle needs an admin: its key is missing while it enforces,
    /// a rotation waits for leave to send a key in the clear, or our signing clock ran out (spec
    /// A-16). Raised only through an [`AlertPort`].
    Signing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Critical,
    Warning,
}

impl AlertKind {
    /// The one severity table. Screens draw it as given.
    pub const fn severity(self) -> Severity {
        match self {
            Self::IdentityConflict
            | Self::LinkLoss
            | Self::LowBattery
            | Self::DeviceIdentity
            | Self::Signing => Severity::Critical,
            Self::GpsLoss | Self::SourceFallback => Severity::Warning,
        }
    }

    /// Kinds the fleet snapshot decides. The rest come from ports.
    const fn judged_here(self) -> bool {
        !matches!(self, Self::DeviceIdentity | Self::Signing)
    }
}

/// One argument for the screen's message. Codes and arguments only; the screen writes the words.
#[derive(Debug, Clone, PartialEq)]
pub enum AlertParam {
    Number(f64),
    Text(String),
}

pub type AlertParams = Vec<(&'static str, AlertParam)>;

/// A condition one area holds about one vehicle. Listed is raised; missing is cleared.
#[derive(Debug, Clone, PartialEq)]
pub struct Condition {
    pub sysid: Sysid,
    pub kind: AlertKind,
    pub detail_code: &'static str,
    pub params: AlertParams,
}

/// How another area raises alerts. The assembly wires each port in.
pub trait AlertPort: Send + Sync {
    /// Every condition this area holds now. Asked about once a [`PORT_EVERY`]; must not block.
    fn conditions(&self) -> Vec<Condition>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Acknowledgement {
    pub by: String,
    pub at: Stamp,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Alert {
    pub id: AlertId,
    pub sysid: Sysid,
    pub kind: AlertKind,
    pub severity: Severity,
    pub detail_code: &'static str,
    /// As they were when the alert rose.
    pub params: AlertParams,
    pub raised: Stamp,
    /// The first acknowledgement. Later ones change nothing.
    pub acknowledged: Option<Acknowledgement>,
}

/// Every standing alert, by vehicle and then kind.
pub type AlertList = Arc<[Alert]>;

#[derive(Debug, Clone, PartialEq)]
enum Verdict {
    Raise(&'static str, AlertParams),
    Hold,
    Clear,
}

/// The standing alerts and the memory hysteresis needs. Pure: the caller brings the time.
#[derive(Debug, Default)]
pub struct AlertBook {
    next: u64,
    active: BTreeMap<(Sysid, AlertKind), Alert>,
    /// When each vehicle's current run of 3D fixes began.
    gps_good_since: BTreeMap<Sysid, Stamp>,
}

impl AlertBook {
    /// A book whose ids start above every id of a run that started at least a second earlier:
    /// the start second times 2^20. Below 2^53 until the year 2242, so a JSON number holds it.
    pub fn for_run(started: SystemTime) -> Self {
        let second = started
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        Self {
            next: second << 20,
            ..Self::default()
        }
    }

    /// Judges every vehicle of `fleet` and every port condition at `now`. A port condition of a
    /// kind the fleet decides is ignored. `true` when the list changed.
    pub fn judge(&mut self, fleet: &FleetSnapshot, conditions: &[Condition], now: Stamp) -> bool {
        let mut verdicts: BTreeMap<(Sysid, AlertKind), Verdict> = BTreeMap::new();
        for vehicle in fleet.values() {
            for (kind, verdict) in self.vehicle_verdicts(vehicle, now) {
                verdicts.insert((vehicle.sysid, kind), verdict);
            }
        }
        self.gps_good_since
            .retain(|sysid, _| fleet.contains_key(sysid));
        for condition in conditions.iter().filter(|c| !c.kind.judged_here()) {
            verdicts.insert(
                (condition.sysid, condition.kind),
                Verdict::Raise(condition.detail_code, condition.params.clone()),
            );
        }
        let mut changed = false;
        let gone: Vec<_> = self
            .active
            .keys()
            .filter(|key| !verdicts.contains_key(key))
            .copied()
            .collect();
        for key in gone {
            self.active.remove(&key);
            changed = true;
        }
        for (key, verdict) in verdicts {
            changed |= self.apply(key, verdict, now);
        }
        changed
    }

    pub fn list(&self) -> AlertList {
        self.active.values().cloned().collect()
    }

    /// Records the first acknowledgement of a standing alert. The condition is not touched.
    pub fn acknowledge(&mut self, id: AlertId, by: &str, at: Stamp) -> Result<Alert, UnknownAlert> {
        let alert = self
            .active
            .values_mut()
            .find(|alert| alert.id == id)
            .ok_or(UnknownAlert(id))?;
        alert.acknowledged.get_or_insert_with(|| Acknowledgement {
            by: by.to_owned(),
            at,
        });
        Ok(alert.clone())
    }

    fn apply(&mut self, key: (Sysid, AlertKind), verdict: Verdict, now: Stamp) -> bool {
        match verdict {
            Verdict::Hold => false,
            Verdict::Clear => self.active.remove(&key).is_some(),
            Verdict::Raise(detail_code, params) => {
                if self
                    .active
                    .get(&key)
                    .is_some_and(|alert| alert.detail_code == detail_code)
                {
                    return false;
                }
                self.next += 1;
                let (sysid, kind) = key;
                self.active.insert(
                    key,
                    Alert {
                        id: AlertId(self.next),
                        sysid,
                        kind,
                        severity: kind.severity(),
                        detail_code,
                        params,
                        raised: now,
                        acknowledged: None,
                    },
                );
                true
            }
        }
    }

    fn vehicle_verdicts(
        &mut self,
        vehicle: &VehicleSnapshot,
        now: Stamp,
    ) -> [(AlertKind, Verdict); 5] {
        [
            (AlertKind::IdentityConflict, identity(vehicle)),
            (AlertKind::LinkLoss, link_loss(vehicle)),
            (AlertKind::LowBattery, low_battery(vehicle, now)),
            (AlertKind::GpsLoss, self.gps_loss(vehicle, now)),
            (AlertKind::SourceFallback, source_fallback(vehicle)),
        ]
    }

    fn gps_loss(&mut self, vehicle: &VehicleSnapshot, now: Stamp) -> Verdict {
        let Some(gps) = fresh_value(&vehicle.gps, now.mono)
            .filter(|gps| !matches!(gps.fix, FixType::Static | FixType::Other(_)))
        else {
            self.gps_good_since.remove(&vehicle.sysid);
            return Verdict::Hold;
        };
        let fix = gps.fix.to_mavlink();
        if fix < GPS_MIN_FIX {
            self.gps_good_since.remove(&vehicle.sysid);
            return Verdict::Raise("fix_below_3d", vec![("fix", fix_param(gps.fix))]);
        }
        let observed = vehicle.gps.at().unwrap_or(now);
        let since = *self.gps_good_since.entry(vehicle.sysid).or_insert(observed);
        if now.mono.saturating_duration_since(since.mono) >= GPS_CLEAR_AFTER {
            Verdict::Clear
        } else {
            Verdict::Hold
        }
    }
}

fn identity(vehicle: &VehicleSnapshot) -> Verdict {
    match &vehicle.identity {
        IdentityState::Conflict { links } => Verdict::Raise(
            "two_boards",
            vec![("links", AlertParam::Number(links.len() as f64))],
        ),
        IdentityState::Restricted { routable, .. } if routable.is_empty() => {
            Verdict::Raise("kept_board_unheard", Vec::new())
        }
        IdentityState::Ok | IdentityState::Restricted { .. } => Verdict::Clear,
    }
}

fn link_loss(vehicle: &VehicleSnapshot) -> Verdict {
    match vehicle.link {
        LinkState::Lost { .. } => Verdict::Raise("vehicle_silent", Vec::new()),
        LinkState::NeverSeen | LinkState::Alive { .. } => Verdict::Clear,
    }
}

fn low_battery(vehicle: &VehicleSnapshot, now: Stamp) -> Verdict {
    let remaining = fresh_value(&vehicle.battery, now.mono).and_then(|b| b.remaining_pct);
    match remaining {
        Some(pct) if pct < LOW_BATTERY_BELOW_PCT => Verdict::Raise(
            "remaining_below",
            vec![
                ("remaining_pct", AlertParam::Number(pct)),
                ("threshold_pct", AlertParam::Number(LOW_BATTERY_BELOW_PCT)),
            ],
        ),
        Some(pct) if pct >= LOW_BATTERY_CLEAR_PCT => Verdict::Clear,
        _ => Verdict::Hold,
    }
}

fn source_fallback(vehicle: &VehicleSnapshot) -> Verdict {
    let fell_back = vehicle.source.current == Source::Mavlink
        && vehicle
            .source
            .switched
            .is_some_and(|switch| switch.reason == SwitchReason::CompanionSilent);
    if fell_back {
        Verdict::Raise("companion_silent", Vec::new())
    } else {
        Verdict::Clear
    }
}

fn fix_param(fix: FixType) -> AlertParam {
    let name = match fix {
        FixType::NoGps => "no_gps",
        FixType::NoFix => "no_fix",
        FixType::Fix2d => "fix_2d",
        FixType::Fix3d => "fix_3d",
        FixType::Dgps => "dgps",
        FixType::RtkFloat => "rtk_float",
        FixType::RtkFixed => "rtk_fixed",
        FixType::Static => "static",
        FixType::Ppp => "ppp",
        FixType::Other(_) => "other",
    };
    AlertParam::Text(name.to_owned())
}

/// No standing alert has this id: it never existed or its condition cleared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownAlert(pub AlertId);

/// The alert book, judged by one task. Clones share it.
#[derive(Clone)]
pub struct Alerts {
    shared: Arc<Shared>,
}

struct Shared {
    book: Mutex<AlertBook>,
    list: watch::Sender<AlertList>,
    clock: Arc<dyn Clock>,
}

impl Alerts {
    /// Starts judging on the current tokio runtime: on every fleet change, and every
    /// [`PORT_EVERY`] with fresh port conditions. Stops when the fleet stops.
    pub fn spawn(
        states: &dyn VehicleStates,
        ports: Vec<Arc<dyn AlertPort>>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let shared = Arc::new(Shared {
            book: Mutex::new(AlertBook::for_run(clock.now().wall)),
            list: watch::Sender::new(AlertList::from([])),
            clock,
        });
        tokio::spawn(run(Arc::clone(&shared), states.subscribe(), ports));
        Self { shared }
    }

    pub fn subscribe(&self) -> watch::Receiver<AlertList> {
        self.shared.list.subscribe()
    }

    pub fn list(&self) -> AlertList {
        self.shared.list.borrow().clone()
    }

    pub fn acknowledge(&self, id: AlertId, by: &str) -> Result<Alert, UnknownAlert> {
        let mut book = lock(&self.shared.book);
        let alert = book.acknowledge(id, by, self.shared.clock.now())?;
        self.shared.list.send_replace(book.list());
        Ok(alert)
    }
}

fn lock(book: &Mutex<AlertBook>) -> std::sync::MutexGuard<'_, AlertBook> {
    book.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn run(
    shared: Arc<Shared>,
    mut fleet: watch::Receiver<FleetSnapshot>,
    ports: Vec<Arc<dyn AlertPort>>,
) {
    let mut ticks = tokio::time::interval(PORT_EVERY);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut conditions = Vec::new();
    loop {
        tokio::select! {
            changed = fleet.changed() => if changed.is_err() {
                return;
            },
            _ = ticks.tick() => {
                conditions = ports.iter().flat_map(|port| port.conditions()).collect();
            }
        }
        let snapshot = fleet.borrow_and_update().clone();
        let mut book = lock(&shared.book);
        if book.judge(&snapshot, &conditions, shared.clock.now()) {
            shared.list.send_replace(book.list());
        }
    }
}
