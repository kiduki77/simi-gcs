//! Vehicle readiness (spec OPS-12): the pre-flight checks the GCS can judge, each `pass`, `fail`
//! or `unknown` with a reason code. Readiness is guidance, not a gate: the vehicle actor and the
//! flight controller decide arming.
//!
//! A value the GCS cannot read now is `unknown`, never `pass`. The cause says what to do about
//! it: `unreachable` (no link to the vehicle), `unreadable` (reached, but the value is missing,
//! stale or untrusted) or `not_configured` (nothing to judge against). A vehicle the link manager
//! lost is `unknown` as a whole, whatever its checks last said.
//!
//! Five checks are built in. Other areas add theirs through [`ReadinessCheckPort`], which the
//! assembly wires in. Nothing is stored: each read judges again.

pub mod failsafe;
pub mod http;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ops_api::link::BoxFuture;
use ops_api::{
    Clock, FixType, Hdop, LinkControl, LinkState, Profile, SensorState, Sysid, VehicleClass,
    VehicleSnapshot, VehicleStates,
};
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;

use crate::fence::{Fences, OnboardFences};
use crate::fresh::fresh_value;
use failsafe::{FailsafeParams, FailsafeReading};

/// How often the published readiness of every vehicle is judged again.
pub const PUBLISH_EVERY: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnknownCause {
    /// No link reaches the vehicle.
    Unreachable,
    /// The vehicle is reached, but the value is missing, stale, untrusted or could not be read.
    Unreadable,
    /// Nothing to judge against: the setting the check needs does not exist.
    NotConfigured,
}

/// A failed or unknown outcome always says why.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Outcome {
    Pass,
    Fail {
        reason: &'static str,
    },
    Unknown {
        cause: UnknownCause,
        reason: &'static str,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Check {
    /// Snake case, unique within one readiness.
    pub id: &'static str,
    pub outcome: Outcome,
    /// What the operator can do next, when there is one thing to do.
    pub hint_code: Option<&'static str>,
}

impl Check {
    const fn new(id: &'static str, outcome: Outcome) -> Self {
        Self {
            id,
            outcome,
            hint_code: None,
        }
    }

    const fn hint(self, hint_code: &'static str) -> Self {
        Self {
            hint_code: Some(hint_code),
            ..self
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReadinessStatus {
    /// Every check passed.
    Ready,
    /// A check failed.
    NotReady,
    /// The vehicle is unreachable, or no check failed but some could not be judged.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Readiness {
    pub sysid: Sysid,
    pub status: ReadinessStatus,
    pub checks: Vec<Check>,
}

/// How long one port may take to answer for one vehicle.
pub const PORT_TIMEOUT: Duration = Duration::from_millis(250);

/// How another area adds checks. The assembly wires each port in.
pub trait ReadinessCheckPort: Send + Sync {
    /// The ids of this area's checks, which no other area uses.
    fn ids(&self) -> &'static [&'static str];

    /// This area's checks for one vehicle. Past [`PORT_TIMEOUT`] each of [`Self::ids`] is unknown.
    fn checks(&self, sysid: Sysid) -> BoxFuture<'_, Vec<Check>>;
}

/// The pass lines. The defaults are the old GCS's pre-flight checklist (battery at least 90 %,
/// at least 12 satellites, HDOP at most 1.2).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Thresholds {
    pub min_battery_pct: f64,
    pub min_satellites: u8,
    pub max_hdop: Hdop,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            min_battery_pct: 90.0,
            min_satellites: 12,
            max_hdop: Hdop::from_eph(120).expect("1.2 is a known HDOP"),
        }
    }
}

/// Where the vehicle's onboard fence stands against the GCS's record (spec OPS-17).
///
/// Verified means the GCS uploaded these fences, read the items back with a matching hash and
/// read the breach action and enable parameters back as set (ArduPilot `FENCE_ENABLE` with the
/// polygon bit of `FENCE_TYPE`, PX4 `GF_ACTION`) in the vehicle's current link epoch, and that
/// the registry would still upload the same items. It says nothing about the altitude and circle
/// fences (the other `FENCE_TYPE` bits, `FENCE_ALT_MAX`, `FENCE_RADIUS`), `FENCE_MARGIN`, or PX4
/// `GF_MAX_*`, and the vehicle is not read again: only an operator's verify reads it back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FenceStanding {
    Verified,
    /// A record exists, but the registry would upload different items now, or a fence is gone.
    Outdated,
    NotVerified,
    /// The record matches, but the vehicle was not read back since its link epoch began: the
    /// board answering now may not be the one that was verified.
    UnverifiedSinceReconnect,
    /// No registered fence applies to this vehicle.
    NoneApply,
    /// Onboard fences go only to ArduPilot and PX4 multicopters.
    Unsupported,
    RegistryUnread,
    StorageUnavailable,
}

/// Everything the built-in checks read, gathered at one moment.
#[derive(Debug, Clone)]
pub struct Facts<'a> {
    pub vehicle: &'a VehicleSnapshot,
    pub now: Instant,
    pub fence: FenceStanding,
    pub failsafe: Option<&'a FailsafeReading>,
    pub thresholds: &'a Thresholds,
}

/// The built-in checks: battery, GPS, EKF, onboard fence, failsafe parameters.
pub fn built_in_checks(facts: &Facts<'_>) -> Vec<Check> {
    vec![
        battery(facts),
        gps(facts),
        ekf(facts),
        onboard_fence(facts),
        failsafe::check(facts.vehicle, facts.failsafe),
    ]
}

/// The status of a vehicle with these checks.
pub fn summarize(vehicle: &VehicleSnapshot, checks: Vec<Check>) -> Readiness {
    let reachable = matches!(vehicle.link, LinkState::Alive { .. });
    let failed = checks
        .iter()
        .any(|check| matches!(check.outcome, Outcome::Fail { .. }));
    let unknown = checks
        .iter()
        .any(|check| matches!(check.outcome, Outcome::Unknown { .. }));
    let status = match (reachable, failed, unknown) {
        (false, _, _) => ReadinessStatus::Unknown,
        (true, true, _) => ReadinessStatus::NotReady,
        (true, false, true) => ReadinessStatus::Unknown,
        (true, false, false) => ReadinessStatus::Ready,
    };
    Readiness {
        sysid: vehicle.sysid,
        status,
        checks,
    }
}

/// The outcome for a value that cannot be read live, or `None` when it can.
fn not_live(vehicle: &VehicleSnapshot) -> Option<Outcome> {
    if !matches!(vehicle.link, LinkState::Alive { .. }) {
        return Some(Outcome::Unknown {
            cause: UnknownCause::Unreachable,
            reason: "vehicle_unreachable",
        });
    }
    (!vehicle.identity.observations_trusted()).then_some(Outcome::Unknown {
        cause: UnknownCause::Unreadable,
        reason: "identity_unverified",
    })
}

const NOT_REPORTED: Outcome = Outcome::Unknown {
    cause: UnknownCause::Unreadable,
    reason: "not_reported",
};

fn battery(facts: &Facts<'_>) -> Check {
    const ID: &str = "battery";
    if let Some(outcome) = not_live(facts.vehicle) {
        return Check::new(ID, outcome);
    }
    let Some(battery) = fresh_value(&facts.vehicle.battery, facts.now) else {
        return Check::new(ID, NOT_REPORTED);
    };
    match battery.remaining_pct {
        None => Check::new(
            ID,
            Outcome::Unknown {
                cause: UnknownCause::Unreadable,
                reason: "battery_remaining_unreported",
            },
        ),
        Some(pct) if pct < facts.thresholds.min_battery_pct => Check::new(
            ID,
            Outcome::Fail {
                reason: "battery_low",
            },
        )
        .hint("charge_battery"),
        Some(_) => Check::new(ID, Outcome::Pass),
    }
}

fn gps(facts: &Facts<'_>) -> Check {
    const ID: &str = "gps";
    if let Some(outcome) = not_live(facts.vehicle) {
        return Check::new(ID, outcome);
    }
    let Some(gps) = fresh_value(&facts.vehicle.gps, facts.now) else {
        return Check::new(ID, NOT_REPORTED);
    };
    let has_3d = match gps.fix {
        FixType::NoGps | FixType::NoFix | FixType::Fix2d => false,
        FixType::Fix3d | FixType::Dgps | FixType::RtkFloat | FixType::RtkFixed | FixType::Ppp => {
            true
        }
        FixType::Static | FixType::Other(_) => {
            return Check::new(
                ID,
                Outcome::Unknown {
                    cause: UnknownCause::Unreadable,
                    reason: "gps_fix_unrecognized",
                },
            );
        }
    };
    let thresholds = facts.thresholds;
    let fail = if !has_3d {
        Some("gps_no_3d_fix")
    } else if gps
        .satellites
        .is_some_and(|n| n < thresholds.min_satellites)
    {
        Some("gps_few_satellites")
    } else if gps.hdop.is_some_and(|hdop| hdop > thresholds.max_hdop) {
        Some("gps_hdop_high")
    } else {
        None
    };
    let unreported = if gps.satellites.is_none() {
        Some("gps_satellites_unreported")
    } else if gps.hdop.is_none() {
        Some("gps_hdop_unreported")
    } else {
        None
    };
    match (fail, unreported) {
        (Some(reason), _) => Check::new(ID, Outcome::Fail { reason }).hint("wait_for_gps"),
        (None, Some(reason)) => Check::new(
            ID,
            Outcome::Unknown {
                cause: UnknownCause::Unreadable,
                reason,
            },
        ),
        (None, None) => Check::new(ID, Outcome::Pass),
    }
}

/// The estimator's health (SYS_STATUS AHRS bit) and the compass it leans on.
fn ekf(facts: &Facts<'_>) -> Check {
    const ID: &str = "ekf";
    if let Some(outcome) = not_live(facts.vehicle) {
        return Check::new(ID, outcome);
    }
    let Some(sensors) = fresh_value(&facts.vehicle.sensors, facts.now) else {
        return Check::new(ID, NOT_REPORTED);
    };
    match (sensors.ekf, sensors.mag) {
        (SensorState::Fail, _) => Check::new(
            ID,
            Outcome::Fail {
                reason: "ekf_unhealthy",
            },
        ),
        (_, SensorState::Fail) => Check::new(
            ID,
            Outcome::Fail {
                reason: "compass_unhealthy",
            },
        )
        .hint("calibrate_compass"),
        (SensorState::Ok, _) => Check::new(ID, Outcome::Pass),
        (SensorState::Absent | SensorState::Disabled, _) => Check::new(
            ID,
            Outcome::Unknown {
                cause: UnknownCause::Unreadable,
                reason: "ekf_not_reported",
            },
        ),
    }
}

fn onboard_fence(facts: &Facts<'_>) -> Check {
    const ID: &str = "onboard_fence";
    if let Some(outcome) = not_live(facts.vehicle) {
        return Check::new(ID, outcome);
    }
    let unreadable = |reason| Outcome::Unknown {
        cause: UnknownCause::Unreadable,
        reason,
    };
    let not_configured = |reason| Outcome::Unknown {
        cause: UnknownCause::NotConfigured,
        reason,
    };
    match facts.fence {
        FenceStanding::Verified => Check::new(ID, Outcome::Pass),
        FenceStanding::Outdated => Check::new(
            ID,
            Outcome::Fail {
                reason: "onboard_fence_outdated",
            },
        )
        .hint("upload_onboard_fence"),
        FenceStanding::NotVerified => Check::new(
            ID,
            Outcome::Fail {
                reason: "onboard_fence_not_verified",
            },
        )
        .hint("upload_onboard_fence"),
        FenceStanding::UnverifiedSinceReconnect => {
            Check::new(ID, unreadable("fence_unverified_since_reconnect"))
                .hint("verify_onboard_fence")
        }
        FenceStanding::NoneApply => {
            Check::new(ID, not_configured("no_fence_for_vehicle")).hint("register_fence")
        }
        FenceStanding::Unsupported => Check::new(ID, not_configured("onboard_fence_unsupported")),
        FenceStanding::RegistryUnread => Check::new(ID, unreadable("geofence_unknown")),
        FenceStanding::StorageUnavailable => Check::new(ID, unreadable("storage_unavailable")),
    }
}

pub type ReadinessBook = Arc<BTreeMap<Sysid, Readiness>>;

/// Judges readiness on request, and publishes every vehicle's readiness when it changes.
/// Clones share one judge.
#[derive(Clone)]
pub struct ReadinessJudge {
    inner: Arc<Inner>,
}

struct Inner {
    states: Arc<dyn VehicleStates>,
    onboard: OnboardFences,
    fences: watch::Receiver<Fences>,
    failsafe: FailsafeParams,
    ports: Vec<Arc<dyn ReadinessCheckPort>>,
    clock: Arc<dyn Clock>,
    thresholds: Thresholds,
    book: watch::Sender<ReadinessBook>,
}

/// What the judge reads.
pub struct Sources {
    pub states: Arc<dyn VehicleStates>,
    pub link: Arc<dyn LinkControl>,
    pub onboard: OnboardFences,
    pub fences: watch::Receiver<Fences>,
    pub ports: Vec<Arc<dyn ReadinessCheckPort>>,
    pub clock: Arc<dyn Clock>,
    pub thresholds: Thresholds,
}

impl ReadinessJudge {
    /// Starts the failsafe parameter reader and the publisher on the current tokio runtime.
    pub fn spawn(sources: Sources) -> Self {
        let failsafe = FailsafeParams::spawn(
            Arc::clone(&sources.states),
            sources.link,
            Arc::clone(&sources.clock),
        );
        let judge = Self {
            inner: Arc::new(Inner {
                states: sources.states,
                onboard: sources.onboard,
                fences: sources.fences,
                failsafe,
                ports: sources.ports,
                clock: sources.clock,
                thresholds: sources.thresholds,
                book: watch::Sender::new(ReadinessBook::default()),
            }),
        };
        tokio::spawn(publish(judge.clone()));
        judge
    }

    /// `None` for a vehicle the fleet does not know.
    pub async fn of(&self, sysid: Sysid) -> Option<Readiness> {
        let vehicle = self.inner.states.snapshot(sysid)?;
        Some(self.judge(&vehicle).await)
    }

    pub fn subscribe(&self) -> watch::Receiver<ReadinessBook> {
        self.inner.book.subscribe()
    }

    async fn judge(&self, vehicle: &VehicleSnapshot) -> Readiness {
        let inner = &self.inner;
        let fence = self.fence_standing(vehicle).await;
        let failsafe = inner.failsafe.reading(vehicle.sysid);
        let facts = Facts {
            vehicle,
            now: inner.clock.now().mono,
            fence,
            failsafe: failsafe.as_ref(),
            thresholds: &inner.thresholds,
        };
        let mut checks = built_in_checks(&facts);
        for port in &inner.ports {
            match tokio::time::timeout(PORT_TIMEOUT, port.checks(vehicle.sysid)).await {
                Ok(answered) => checks.extend(answered),
                Err(_) => checks.extend(port.ids().iter().map(|id| {
                    Check::new(
                        id,
                        Outcome::Unknown {
                            cause: UnknownCause::Unreadable,
                            reason: "check_timed_out",
                        },
                    )
                })),
            }
        }
        summarize(vehicle, checks)
    }

    async fn fence_standing(&self, vehicle: &VehicleSnapshot) -> FenceStanding {
        let onboard = &self.inner.onboard;
        let Ok(record) = onboard.record(vehicle.sysid).await else {
            return FenceStanding::StorageUnavailable;
        };
        if let Some(record) = record {
            let this_epoch = onboard.read_back_in(vehicle.sysid) == Some(vehicle.link_epoch);
            return match (onboard.registry_matches(&record), this_epoch) {
                (None, _) => FenceStanding::RegistryUnread,
                (Some(false), _) => FenceStanding::Outdated,
                (Some(true), true) => FenceStanding::Verified,
                (Some(true), false) => FenceStanding::UnverifiedSinceReconnect,
            };
        }
        let none_apply = match &*self.inner.fences.borrow() {
            Fences::NotLoaded => return FenceStanding::RegistryUnread,
            Fences::Loaded(set) => set.applying_to(vehicle.sysid).next().is_none(),
        };
        let supported = match vehicle.profile {
            Profile::Resolved { class, .. } => class == VehicleClass::Multicopter,
            Profile::Unresolved => true,
        };
        match (none_apply, supported) {
            (true, _) => FenceStanding::NoneApply,
            (false, false) => FenceStanding::Unsupported,
            (false, true) => FenceStanding::NotVerified,
        }
    }
}

async fn publish(judge: ReadinessJudge) {
    let mut ticks = tokio::time::interval(PUBLISH_EVERY);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        ticks.tick().await;
        if judge.inner.book.is_closed() && Arc::strong_count(&judge.inner) == 1 {
            return;
        }
        let fleet = judge.inner.states.subscribe().borrow().clone();
        let mut book = BTreeMap::new();
        for vehicle in fleet.values() {
            book.insert(vehicle.sysid, judge.judge(vehicle).await);
        }
        judge.inner.book.send_if_modified(|current| {
            if **current == book {
                return false;
            }
            *current = Arc::new(book);
            true
        });
    }
}
