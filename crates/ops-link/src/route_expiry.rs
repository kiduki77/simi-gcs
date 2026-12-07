use std::collections::BTreeMap;
use std::time::Instant;

use ops_api::{Stamp, Sysid};

use crate::link_task::HEARTBEAT_TIMEOUT;

/// The vehicles one link hears, each kept alive only by its own autopilot HEARTBEAT. A vehicle
/// that goes silent expires after [`HEARTBEAT_TIMEOUT`] even while other vehicles keep the link
/// alive (spec A-20).
#[derive(Debug, Default)]
pub(crate) struct VehicleRoutes {
    heard: BTreeMap<Sysid, HeardVehicle>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HeardVehicle {
    pub autopilot_component: u8,
    pub last_heartbeat: Stamp,
}

impl VehicleRoutes {
    /// Records an autopilot HEARTBEAT. True when the vehicle was not heard on this link before,
    /// or now answers from a different autopilot component.
    pub fn heartbeat(&mut self, sysid: Sysid, autopilot_component: u8, at: Stamp) -> bool {
        let previous = self.heard.insert(
            sysid,
            HeardVehicle {
                autopilot_component,
                last_heartbeat: at,
            },
        );
        previous.is_none_or(|seen| seen.autopilot_component != autopilot_component)
    }

    /// Removes and returns every vehicle silent for [`HEARTBEAT_TIMEOUT`] or longer at `now`.
    pub fn expire(&mut self, now: Instant) -> Vec<(Sysid, HeardVehicle)> {
        let expired: Vec<_> = self
            .heard
            .iter()
            .filter(|(_, seen)| deadline(seen) <= now)
            .map(|(sysid, seen)| (*sysid, *seen))
            .collect();
        for (sysid, _) in &expired {
            self.heard.remove(sysid);
        }
        expired
    }

    pub fn next_expiry(&self) -> Option<Instant> {
        self.heard.values().map(deadline).min()
    }

    pub fn iter(&self) -> impl Iterator<Item = (Sysid, HeardVehicle)> + '_ {
        self.heard.iter().map(|(sysid, seen)| (*sysid, *seen))
    }
}

fn deadline(seen: &HeardVehicle) -> Instant {
    seen.last_heartbeat.mono + HEARTBEAT_TIMEOUT
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::*;

    fn stamp(mono: Instant) -> Stamp {
        Stamp {
            wall: SystemTime::now(),
            mono,
        }
    }

    #[test]
    fn each_vehicle_expires_on_its_own_heartbeat() {
        let start = Instant::now();
        let (a, b) = (Sysid::new(11).unwrap(), Sysid::new(12).unwrap());
        let mut routes = VehicleRoutes::default();
        assert!(routes.heartbeat(a, 1, stamp(start)));
        assert!(routes.heartbeat(b, 1, stamp(start)));
        assert!(!routes.heartbeat(a, 1, stamp(start + Duration::from_secs(3))));

        let just_before = start + HEARTBEAT_TIMEOUT - Duration::from_millis(1);
        assert!(routes.expire(just_before).is_empty());
        let expired = routes.expire(start + HEARTBEAT_TIMEOUT);
        assert_eq!(expired.iter().map(|(s, _)| *s).collect::<Vec<_>>(), [b]);
        assert_eq!(
            routes.next_expiry(),
            Some(start + Duration::from_secs(3) + HEARTBEAT_TIMEOUT)
        );
    }

    #[test]
    fn component_change_counts_as_newly_heard() {
        let at = stamp(Instant::now());
        let sysid = Sysid::new(1).unwrap();
        let mut routes = VehicleRoutes::default();
        assert!(routes.heartbeat(sysid, 0, at));
        assert!(routes.heartbeat(sysid, 1, at));
        assert!(!routes.heartbeat(sysid, 1, at));
    }
}
