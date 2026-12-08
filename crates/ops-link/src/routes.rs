//! Which link reaches each vehicle (spec A-21). Every link that hears a vehicle's autopilot is a
//! candidate; the route stays on its link until that link stops hearing the vehicle or another
//! candidate is strictly better. Re-picking the newest link on every HEARTBEAT would flap between
//! a radio and LTE.

use std::collections::BTreeMap;

use ops_api::{LinkId, LinkRole, LinkState, Priority, RouteSummary, Stamp, Sysid};

/// Spec priorities. Lower wins; a signed route gains 5.
pub(crate) fn priority(role: LinkRole, signed: bool) -> Priority {
    let base: u8 = match role {
        LinkRole::Primary => 10,
        LinkRole::Secondary => 50,
        LinkRole::Recovery => 90,
    };
    Priority(if signed { base - 5 } else { base })
}

/// One link that hears a vehicle's autopilot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Route {
    pub link: LinkId,
    pub autopilot_component: u8,
    pub role: LinkRole,
    pub signed: bool,
    pub last_heartbeat: Stamp,
}

impl Route {
    pub fn priority(&self) -> Priority {
        priority(self.role, self.signed)
    }

    pub fn summary(&self) -> RouteSummary {
        RouteSummary {
            link: self.link,
            autopilot_component: self.autopilot_component,
            priority: self.priority(),
            signed: self.signed,
        }
    }
}

#[derive(Debug)]
struct VehicleRoutes {
    candidates: BTreeMap<LinkId, Route>,
    current: Current,
}

#[derive(Debug, Clone, Copy)]
enum Current {
    Via(LinkId),
    Lost { since: Stamp, last: RouteSummary },
}

#[derive(Debug, Default)]
pub(crate) struct RouteTable {
    vehicles: BTreeMap<Sysid, VehicleRoutes>,
}

impl RouteTable {
    /// A link hears the vehicle, first time or again. Moves the route only when it has none or
    /// this candidate is strictly better than the current one.
    pub fn heard(&mut self, sysid: Sysid, route: Route) {
        let vehicle = self.vehicles.entry(sysid).or_insert(VehicleRoutes {
            candidates: BTreeMap::new(),
            current: Current::Via(route.link),
        });
        vehicle.candidates.insert(route.link, route);
        vehicle.reselect(route.last_heartbeat, None);
    }

    /// The link stopped hearing the vehicle. When it carried the route, the best remaining
    /// candidate takes over, or the vehicle is lost.
    pub fn lost(&mut self, sysid: Sysid, link: LinkId, at: Stamp) {
        if let Some(vehicle) = self.vehicles.get_mut(&sysid)
            && let Some(departed) = vehicle.candidates.remove(&link)
        {
            vehicle.reselect(at, Some(departed));
        }
    }

    /// Every vehicle the link heard loses it.
    pub fn link_gone(&mut self, link: LinkId, at: Stamp) -> Vec<Sysid> {
        let affected: Vec<Sysid> = self
            .vehicles
            .iter()
            .filter(|(_, vehicle)| vehicle.candidates.contains_key(&link))
            .map(|(sysid, _)| *sysid)
            .collect();
        for sysid in &affected {
            self.lost(*sysid, link, at);
        }
        affected
    }

    /// The route a send to `sysid` uses, if the vehicle is reachable.
    pub fn route(&self, sysid: Sysid) -> Option<Route> {
        let vehicle = self.vehicles.get(&sysid)?;
        match vehicle.current {
            Current::Via(link) => vehicle.candidates.get(&link).copied(),
            Current::Lost { .. } => None,
        }
    }

    /// The vehicle as `link` hears it, if it does.
    pub fn candidate(&self, sysid: Sysid, link: LinkId) -> Option<Route> {
        self.vehicles.get(&sysid)?.candidates.get(&link).copied()
    }

    /// True when no link hears the vehicle any more.
    pub fn unheard(&self, sysid: Sysid) -> bool {
        self.vehicles
            .get(&sysid)
            .is_none_or(|vehicle| vehicle.candidates.is_empty())
    }

    pub fn state(&self, sysid: Sysid) -> LinkState {
        let Some(vehicle) = self.vehicles.get(&sysid) else {
            return LinkState::NeverSeen;
        };
        match vehicle.current {
            Current::Via(link) => {
                let route = vehicle.candidates[&link];
                LinkState::Alive {
                    route: route.summary(),
                    last_heartbeat: route.last_heartbeat,
                }
            }
            Current::Lost { since, last } => LinkState::Lost {
                since,
                last_route: last,
            },
        }
    }

    pub fn vehicles(&self) -> impl Iterator<Item = Sysid> + '_ {
        self.vehicles.keys().copied()
    }

    /// Vehicles the link currently hears.
    pub fn heard_on(&self, link: LinkId) -> Vec<Sysid> {
        self.vehicles
            .iter()
            .filter(|(_, vehicle)| vehicle.candidates.contains_key(&link))
            .map(|(sysid, _)| *sysid)
            .collect()
    }
}

impl VehicleRoutes {
    /// `departed` is the candidate just removed, if any. It names the route a lost vehicle had.
    fn reselect(&mut self, at: Stamp, departed: Option<Route>) {
        let best = self
            .candidates
            .values()
            .min_by_key(|route| (route.priority(), route.link))
            .copied();
        let current = match self.current {
            Current::Via(link) => self.candidates.get(&link).copied(),
            Current::Lost { .. } => None,
        };
        self.current = match (current, best, self.current, departed) {
            (Some(current), Some(best), ..) if best.priority() < current.priority() => {
                Current::Via(best.link)
            }
            (Some(current), ..) => Current::Via(current.link),
            (None, Some(best), ..) => Current::Via(best.link),
            (None, None, Current::Via(link), Some(departed)) if departed.link == link => {
                Current::Lost {
                    since: at,
                    last: departed.summary(),
                }
            }
            (None, None, unchanged, _) => unchanged,
        };
    }
}
