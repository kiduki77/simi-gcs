use std::collections::BTreeMap;
use std::sync::Arc;

use simi_mavlink::{Mode, Profile};
use tokio::sync::watch;

use crate::link::{BoardId, LinkId, LinkState};
use crate::time::{Fresh, Stamp};

/// A vehicle's MAVLink system id. 0 is broadcast and 251..=255 belong to ground stations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sysid(u8);

impl Sysid {
    pub const fn new(value: u8) -> Option<Self> {
        match value {
            1..=250 => Some(Self(value)),
            _ => None,
        }
    }

    pub const fn get(self) -> u8 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Armed {
    Armed,
    Disarmed,
}

/// Where the armed value came from. An arm or disarm ACK shows at once; the next telemetry wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArmedBasis {
    Telemetry,
    CommandAck,
}

/// Armed and more than 1.0 m above home. `Unknown` when the altitude is unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Airborne {
    Yes,
    No,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum VehicleOrigin {
    Real,
    Sim { studio: String, run_id: String },
}

/// Spec A-15. Two devices answering as one sysid make every observation of it untrustworthy.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum IdentityState {
    Ok,
    Conflict {
        links: Vec<LinkId>,
    },
    /// One board is kept after another was dropped or an administrator chose it. Commands other
    /// than A-26 emergency commands go only on `routable`, the links that hear the sysid and whose
    /// last AUTOPILOT_VERSION named `kept`. Empty when no such link exists.
    Restricted {
        kept: BoardId,
        routable: Vec<LinkId>,
    },
}

/// One vehicle as the vehicle actor last published it. Immutable; the actor publishes a new one at
/// the end of each reduce. Telemetry fields, status, availability, breaches, mission, gimbal and
/// pending state join with the PRs that compute them.
#[derive(Debug, Clone, PartialEq)]
pub struct VehicleSnapshot {
    pub sysid: Sysid,
    pub origin: VehicleOrigin,
    pub profile: Profile,
    pub link: LinkState,
    pub identity: IdentityState,
    pub armed: Fresh<(Armed, ArmedBasis)>,
    pub mode: Fresh<Mode>,
    pub updated: Stamp,
}

/// Every vehicle the core knows, published as one value so a reader sees one consistent moment.
pub type FleetSnapshot = Arc<BTreeMap<Sysid, Arc<VehicleSnapshot>>>;

/// Contract for implementors. The fleet snapshot holds every vehicle the core is responsible for,
/// including one that is registered or routed but has not sent telemetry yet, with its unknown
/// fields left unknown. `ArmedGuard` with `GuardScope::AllVehicles` checks exactly the vehicles in
/// the snapshot, so a vehicle missing from it is never refused.
pub trait VehicleStates: Send + Sync {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>>;

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sysid_accepts_only_vehicle_range() {
        assert_eq!(Sysid::new(0), None);
        assert_eq!(Sysid::new(1).map(Sysid::get), Some(1));
        assert_eq!(Sysid::new(250).map(Sysid::get), Some(250));
        assert!((251..=255).all(|value| Sysid::new(value).is_none()));
    }
}
