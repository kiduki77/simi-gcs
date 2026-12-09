//! Which link reaches each vehicle (spec A-21). Every link that hears a vehicle's autopilot is a
//! candidate; the route stays on its link until that link stops hearing the vehicle or another
//! candidate is strictly better. Re-picking the newest link on every HEARTBEAT would flap between
//! a radio and LTE.

use std::collections::BTreeMap;

use ops_api::{LinkId, LinkRole, LinkState, Priority, RouteSummary, Stamp, Sysid};

/// How a link ranks. A link that discovery opened from an unauthenticated beacon ranks below
/// every configured role, so it never takes a route from a link someone configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rank {
    Configured(LinkRole),
    Discovered,
}

/// Spec priorities. Lower wins; a signed route gains 5.
pub(crate) fn priority(rank: Rank, signed: bool) -> Priority {
    let base: u8 = match rank {
        Rank::Configured(LinkRole::Primary) => 10,
        Rank::Configured(LinkRole::Secondary) => 50,
        Rank::Configured(LinkRole::Recovery) => 90,
        Rank::Discovered => 100,
    };
    Priority(if signed { base - 5 } else { base })
}

/// One link that hears a vehicle's autopilot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Route {
    pub link: LinkId,
    pub autopilot_component: u8,
    pub rank: Rank,
    pub signed: bool,
    pub last_heartbeat: Stamp,
}

impl Route {
    pub fn priority(&self) -> Priority {
        priority(self.rank, self.signed)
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
    /// A configured link has heard the vehicle at some time.
    configured: bool,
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
            configured: false,
        });
        vehicle.configured |= route.rank != Rank::Discovered;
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

    /// Drops a vehicle no link hears. False while one still does.
    pub fn forget(&mut self, sysid: Sysid) -> bool {
        let unheard = self
            .vehicles
            .get(&sysid)
            .is_none_or(|vehicle| vehicle.candidates.is_empty());
        if unheard {
            self.vehicles.remove(&sysid);
        }
        unheard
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

    /// The vehicle's current route, if it is reachable.
    pub fn route(&self, sysid: Sysid) -> Option<Route> {
        let vehicle = self.vehicles.get(&sysid)?;
        match vehicle.current {
            Current::Via(link) => vehicle.candidates.get(&link).copied(),
            Current::Lost { .. } => None,
        }
    }

    /// The route a send to `sysid` uses when only links `allowed` accepts may carry it: the current
    /// route, or else the best allowed candidate.
    pub fn route_within(&self, sysid: Sysid, allowed: impl Fn(LinkId) -> bool) -> Option<Route> {
        let current = self.route(sysid)?;
        if allowed(current.link) {
            return Some(current);
        }
        self.vehicles[&sysid]
            .candidates
            .values()
            .filter(|route| allowed(route.link))
            .min_by_key(|route| (route.priority(), route.link))
            .copied()
    }

    /// Every link that hears the vehicle.
    pub fn candidates(&self, sysid: Sysid) -> Vec<Route> {
        self.vehicles.get(&sysid).map_or_else(Vec::new, |vehicle| {
            vehicle.candidates.values().copied().collect()
        })
    }

    /// True when a configured link has ever heard the vehicle. Discovery never serves such a
    /// vehicle. Discovered links are never signed, so this covers a vehicle whose route, live or
    /// last, was signed.
    pub fn known_elsewhere(&self, sysid: Sysid) -> bool {
        self.vehicles
            .get(&sysid)
            .is_some_and(|vehicle| vehicle.configured)
    }

    /// The vehicle as `link` hears it, if it does.
    pub fn candidate(&self, sysid: Sysid, link: LinkId) -> Option<Route> {
        self.vehicles.get(&sysid)?.candidates.get(&link).copied()
    }

    /// True when a link whose frames pass the signature check hears the vehicle.
    pub fn signed(&self, sysid: Sysid) -> bool {
        self.vehicles
            .get(&sysid)
            .is_some_and(|vehicle| vehicle.candidates.values().any(|route| route.signed))
    }

    /// True when no link hears the vehicle any more.
    pub fn unheard(&self, sysid: Sysid) -> bool {
        self.vehicles
            .get(&sysid)
            .is_none_or(|vehicle| vehicle.candidates.is_empty())
    }

    /// The vehicle's link state, naming the route [`Self::route_within`] picks while one exists.
    pub fn state(&self, sysid: Sysid, allowed: impl Fn(LinkId) -> bool) -> LinkState {
        let Some(vehicle) = self.vehicles.get(&sysid) else {
            return LinkState::NeverSeen;
        };
        match vehicle.current {
            Current::Via(link) => {
                let route = self
                    .route_within(sysid, allowed)
                    .unwrap_or(vehicle.candidates[&link]);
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

#[cfg(test)]
mod tests {
    use std::time::{Instant, SystemTime};

    use super::*;

    fn heard(link: u32, rank: Rank, signed: bool) -> Route {
        Route {
            link: LinkId::new(link),
            autopilot_component: 1,
            rank,
            signed,
            last_heartbeat: Stamp {
                wall: SystemTime::now(),
                mono: Instant::now(),
            },
        }
    }

    fn routed(table: &RouteTable, sysid: Sysid) -> Option<LinkId> {
        table.route(sysid).map(|route| route.link)
    }

    #[test]
    fn a_signed_link_beats_an_unsigned_one_of_the_same_role() {
        let sysid = Sysid::new(11).unwrap();
        let secondary = Rank::Configured(LinkRole::Secondary);
        let mut table = RouteTable::default();
        table.heard(sysid, heard(1, secondary, false));
        table.heard(sysid, heard(2, secondary, true));
        assert_eq!(routed(&table, sysid), Some(LinkId::new(2)));
    }

    #[test]
    fn a_discovered_link_never_takes_a_configured_route() {
        let sysid = Sysid::new(11).unwrap();
        let mut table = RouteTable::default();
        table.heard(sysid, heard(1, Rank::Discovered, true));
        table.heard(sysid, heard(2, Rank::Configured(LinkRole::Recovery), false));
        assert_eq!(routed(&table, sysid), Some(LinkId::new(2)));
        table.heard(sysid, heard(1, Rank::Discovered, true));
        assert_eq!(routed(&table, sysid), Some(LinkId::new(2)));
    }
}
