//! The failsafe parameter check: is the link-loss failsafe on, and the low-battery failsafe?
//!
//! Readiness is read twice a second by the app stream, so the parameters are not read per
//! request. One task reads them from each reachable vehicle when it becomes reachable, again
//! every [`REFRESH_AFTER`], and [`RETRY_AFTER`] after a failed read. A vehicle that is not
//! reachable has no reading: its values may change while nobody listens.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ops_api::{
    Clock, Firmware, LinkControl, LinkState, ParamError, ParamName, Profile, Stamp, Sysid,
    VehicleSnapshot, VehicleStates,
};
use simi_mavlink::ParamValue;
use tokio::time::MissedTickBehavior;

use super::{Check, Outcome, UnknownCause, not_live};

pub const REFRESH_AFTER: Duration = Duration::from_secs(60);
pub const RETRY_AFTER: Duration = Duration::from_secs(5);
const SCAN_EVERY: Duration = Duration::from_secs(1);

/// One failsafe parameter and the value that turns it off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rule {
    pub param: &'static str,
    pub off: i64,
    pub reason: &'static str,
}

/// The old GCS's setup wizard table: ArduPilot `FS_GCS_ENABLE` 0 is disabled and
/// `BATT_FS_LOW_ACT` 0 no action; PX4 `NAV_DLL_ACT` 0 is disabled and `COM_LOW_BAT_ACT` 0 only
/// warns. Any other value is an action, so the failsafe is on.
pub const fn rules(firmware: Firmware) -> [Rule; 2] {
    match firmware {
        Firmware::ArduPilot => [
            Rule {
                param: "FS_GCS_ENABLE",
                off: 0,
                reason: "gcs_failsafe_off",
            },
            Rule {
                param: "BATT_FS_LOW_ACT",
                off: 0,
                reason: "battery_failsafe_off",
            },
        ],
        Firmware::Px4 => [
            Rule {
                param: "NAV_DLL_ACT",
                off: 0,
                reason: "gcs_failsafe_off",
            },
            Rule {
                param: "COM_LOW_BAT_ACT",
                off: 0,
                reason: "battery_failsafe_off",
            },
        ],
    }
}

/// The values read from one vehicle, in [`rules`] order.
#[derive(Debug, Clone, PartialEq)]
pub struct FailsafeReading {
    pub firmware: Firmware,
    pub at: Stamp,
    pub values: Result<[i64; 2], ParamError>,
}

pub fn check(vehicle: &VehicleSnapshot, reading: Option<&FailsafeReading>) -> Check {
    const ID: &str = "failsafe";
    let unreadable = |reason| {
        Check::new(
            ID,
            Outcome::Unknown {
                cause: UnknownCause::Unreadable,
                reason,
            },
        )
    };
    if let Some(outcome) = not_live(vehicle) {
        return Check::new(ID, outcome);
    }
    let Profile::Resolved { firmware, .. } = vehicle.profile else {
        return unreadable("profile_unresolved");
    };
    let Some(reading) = reading.filter(|reading| reading.firmware == firmware) else {
        return unreadable("failsafe_not_read_yet");
    };
    let Ok(values) = reading.values else {
        return unreadable("failsafe_unreadable");
    };
    let off = rules(firmware)
        .into_iter()
        .zip(values)
        .find(|(rule, value)| rule.off == *value);
    match off {
        Some((rule, _)) => Check::new(
            ID,
            Outcome::Fail {
                reason: rule.reason,
            },
        )
        .hint("set_failsafe"),
        None => Check::new(ID, Outcome::Pass),
    }
}

/// The latest failsafe reading of each reachable vehicle. Clones share the readings.
#[derive(Clone)]
pub struct FailsafeParams {
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Book {
    readings: BTreeMap<Sysid, FailsafeReading>,
    reading_now: BTreeSet<Sysid>,
}

struct Shared {
    book: Mutex<Book>,
    link: Arc<dyn LinkControl>,
    clock: Arc<dyn Clock>,
}

impl FailsafeParams {
    pub fn spawn(
        states: Arc<dyn VehicleStates>,
        link: Arc<dyn LinkControl>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let params = Self {
            shared: Arc::new(Shared {
                book: Mutex::default(),
                link,
                clock,
            }),
        };
        tokio::spawn(scan(params.clone(), states));
        params
    }

    pub fn reading(&self, sysid: Sysid) -> Option<FailsafeReading> {
        lock(&self.shared.book).readings.get(&sysid).cloned()
    }

    /// The vehicles to read now. Forgets the readings of vehicles that are not reachable.
    fn due(&self, vehicles: &[(Sysid, Option<Firmware>)]) -> Vec<(Sysid, Firmware)> {
        let now = self.shared.clock.now().mono;
        let mut book = lock(&self.shared.book);
        let reachable: BTreeMap<Sysid, Firmware> = vehicles
            .iter()
            .filter_map(|(sysid, firmware)| firmware.map(|firmware| (*sysid, firmware)))
            .collect();
        book.readings
            .retain(|sysid, reading| reachable.get(sysid) == Some(&reading.firmware));
        let due: Vec<(Sysid, Firmware)> = reachable
            .into_iter()
            .filter(|(sysid, _)| !book.reading_now.contains(sysid))
            .filter(|(sysid, _)| {
                book.readings.get(sysid).is_none_or(|reading| {
                    let wait = if reading.values.is_ok() {
                        REFRESH_AFTER
                    } else {
                        RETRY_AFTER
                    };
                    now.saturating_duration_since(reading.at.mono) >= wait
                })
            })
            .collect();
        book.reading_now.extend(due.iter().map(|(sysid, _)| *sysid));
        due
    }

    async fn read(self, sysid: Sysid, firmware: Firmware) {
        let mut values = [0; 2];
        let mut failed = None;
        for (slot, rule) in values.iter_mut().zip(rules(firmware)) {
            let name = ParamName::new(rule.param).expect("failsafe parameter names are valid");
            match self.shared.link.read_param(sysid, name).await {
                Ok(reading) => *slot = int(reading.value),
                Err(error) => {
                    failed = Some(error);
                    break;
                }
            }
        }
        let reading = FailsafeReading {
            firmware,
            at: self.shared.clock.now(),
            values: failed.map_or(Ok(values), Err),
        };
        let mut book = lock(&self.shared.book);
        book.reading_now.remove(&sysid);
        book.readings.insert(sysid, reading);
    }
}

fn int(value: ParamValue) -> i64 {
    match value {
        ParamValue::Int(value) => value,
        ParamValue::Real(value) => f64::from(value).round() as i64,
    }
}

fn lock(book: &Mutex<Book>) -> std::sync::MutexGuard<'_, Book> {
    book.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A vehicle is read while its link is alive, its identity trusted, and its firmware known.
fn readable(vehicle: &VehicleSnapshot) -> Option<Firmware> {
    let alive = matches!(vehicle.link, LinkState::Alive { .. });
    match vehicle.profile {
        Profile::Resolved { firmware, .. } if alive && vehicle.identity.observations_trusted() => {
            Some(firmware)
        }
        _ => None,
    }
}

async fn scan(params: FailsafeParams, states: Arc<dyn VehicleStates>) {
    let fleet = states.subscribe();
    drop(states);
    let mut ticks = tokio::time::interval(SCAN_EVERY);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        ticks.tick().await;
        if Arc::strong_count(&params.shared) == 1 {
            return;
        }
        let vehicles: Vec<(Sysid, Option<Firmware>)> = fleet
            .borrow()
            .values()
            .map(|vehicle| (vehicle.sysid, readable(vehicle)))
            .collect();
        for (sysid, firmware) in params.due(&vehicles) {
            tokio::spawn(params.clone().read(sysid, firmware));
        }
    }
}
