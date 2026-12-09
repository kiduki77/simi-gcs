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
    pub last_heartbeat: Stamp,
    /// A HEARTBEAT from it passed the signature check here since it was first heard.
    pub signed: bool,
}

impl VehicleRoutes {
    /// Records an autopilot HEARTBEAT. True when the route must be reported: the vehicle was not
    /// heard on this link since it last expired, or this is its first signed HEARTBEAT.
    pub fn heartbeat(&mut self, sysid: Sysid, at: Stamp, signed: bool) -> bool {
        let before = self.heard.insert(
            sysid,
            HeardVehicle {
                last_heartbeat: at,
                signed,
            },
        );
        match before {
            None => true,
            Some(before) => {
                if before.signed && !signed {
                    self.heard
                        .entry(sysid)
                        .and_modify(|seen| seen.signed = true);
                }
                signed && !before.signed
            }
        }
    }

    /// Forgets a vehicle never heard signed here. True when it was.
    pub fn forget_unsigned(&mut self, sysid: Sysid) -> bool {
        let unsigned = self.heard.get(&sysid).is_some_and(|seen| !seen.signed);
        if unsigned {
            self.heard.remove(&sysid);
        }
        unsigned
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
        assert!(routes.heartbeat(a, stamp(start), false));
        assert!(routes.heartbeat(b, stamp(start), false));
        assert!(!routes.heartbeat(a, stamp(start + Duration::from_secs(3)), false));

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
    fn a_first_signed_heartbeat_reports_the_route_again_and_only_unsigned_routes_are_forgotten() {
        let start = Instant::now();
        let a = Sysid::new(11).unwrap();
        let mut routes = VehicleRoutes::default();
        assert!(routes.heartbeat(a, stamp(start), false));
        assert!(routes.heartbeat(a, stamp(start), true), "now signed");
        assert!(!routes.heartbeat(a, stamp(start), false), "stays signed");
        assert!(!routes.forget_unsigned(a));
        let b = Sysid::new(12).unwrap();
        routes.heartbeat(b, stamp(start), false);
        assert!(routes.forget_unsigned(b));
        assert!(
            routes.heartbeat(b, stamp(start), true),
            "heard again after it was forgotten"
        );
    }
}
