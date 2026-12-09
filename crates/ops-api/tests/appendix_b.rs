//! Spec appendix B rules, through the public `ArmedGuard`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ops_api::{
    Armed, ArmedBasis, ArmedGuard, Availabilities, Availability, BlockReason, Blocker, BoardId,
    Clock, ConfigPath, FleetSnapshot, Fresh, GuardDecision, GuardPolicy, GuardScope, GuardSite,
    IdentityState, LinkId, LinkState, Priority, RouteSummary, Stamp, Sysid, SysidSet,
    VehicleOrigin, VehicleSnapshot, VehicleStates,
};
use tokio::sync::watch;

struct FakeClock(Mutex<Stamp>);

impl Clock for FakeClock {
    fn now(&self) -> Stamp {
        *self.0.lock().unwrap()
    }
}

struct FakeStates(watch::Sender<FleetSnapshot>);

impl VehicleStates for FakeStates {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.0.borrow().get(&sysid).cloned()
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.0.subscribe()
    }
}

struct World {
    t0: Stamp,
    clock: Arc<FakeClock>,
    states: Arc<FakeStates>,
    guard: ArmedGuard,
}

impl World {
    fn new() -> Self {
        let t0 = Stamp::now();
        let clock = Arc::new(FakeClock(Mutex::new(t0)));
        let (tx, _) = watch::channel(FleetSnapshot::default());
        let states = Arc::new(FakeStates(tx));
        let guard = ArmedGuard::new(states.clone(), clock.clone());
        Self {
            t0,
            clock,
            states,
            guard,
        }
    }

    fn at(&self, secs: f64) -> Stamp {
        let offset = Duration::from_secs_f64(secs);
        Stamp {
            wall: self.t0.wall + offset,
            mono: self.t0.mono + offset,
        }
    }

    fn advance_to(&self, secs: f64) {
        *self.clock.0.lock().unwrap() = self.at(secs);
    }

    fn put(&self, vehicles: Vec<VehicleSnapshot>) {
        let fleet: BTreeMap<_, _> = vehicles
            .into_iter()
            .map(|vehicle| (vehicle.sysid, Arc::new(vehicle)))
            .collect();
        self.states.0.send_replace(Arc::new(fleet));
    }

    fn alive(&self) -> LinkState {
        LinkState::Alive {
            route: route(),
            last_heartbeat: self.t0,
        }
    }

    fn lost(&self) -> LinkState {
        LinkState::Lost {
            since: self.t0,
            last_route: route(),
        }
    }

    /// Observed now, by the clock.
    fn fresh(&self, armed: Armed, basis: ArmedBasis) -> Fresh<(Armed, ArmedBasis)> {
        Fresh::observed((armed, basis), self.clock.now())
    }

    fn seen_at(&self, armed: Armed, basis: ArmedBasis, secs: f64) -> Fresh<(Armed, ArmedBasis)> {
        Fresh::observed((armed, basis), self.at(secs))
    }

    fn vehicle(
        &self,
        id: u8,
        armed: Fresh<(Armed, ArmedBasis)>,
        link: LinkState,
    ) -> VehicleSnapshot {
        VehicleSnapshot {
            armed,
            ..VehicleSnapshot::unobserved(
                sysid(id),
                VehicleOrigin::Real,
                link,
                IdentityState::Ok,
                Availabilities::from_fn(|_| Availability::Allowed),
                self.t0,
            )
        }
    }

    fn check(&self, site: GuardSite, id: u8) -> GuardDecision {
        self.guard.check(site, &one(id))
    }
}

fn route() -> RouteSummary {
    RouteSummary {
        link: LinkId::new(1),
        autopilot_component: 1,
        priority: Priority(10),
        signed: false,
    }
}

fn sysid(id: u8) -> Sysid {
    Sysid::new(id).unwrap()
}

fn one(id: u8) -> GuardScope {
    GuardScope::Vehicles(SysidSet::one(sysid(id)))
}

fn paths(paths: &[&str]) -> Vec<ConfigPath> {
    paths
        .iter()
        .map(|path| ConfigPath::new(path).unwrap())
        .collect()
}

fn blocked(id: u8, reason: BlockReason) -> GuardDecision {
    GuardDecision::Blocked(vec![Blocker {
        sysid: sysid(id),
        reason,
    }])
}

const TELEMETRY: ArmedBasis = ArmedBasis::Telemetry;
const ACK: ArmedBasis = ArmedBasis::CommandAck;

#[test]
fn b_armed_blocks() {
    let w = World::new();
    w.advance_to(10.0);
    w.put(vec![
        w.vehicle(1, w.fresh(Armed::Armed, TELEMETRY), w.alive()),
        w.vehicle(2, w.fresh(Armed::Armed, ACK), w.alive()),
        w.vehicle(3, w.seen_at(Armed::Armed, TELEMETRY, 0.0), w.alive()),
        w.vehicle(4, w.fresh(Armed::Armed, TELEMETRY), w.lost()),
        w.vehicle(5, w.fresh(Armed::Disarmed, TELEMETRY), w.alive()),
    ]);

    for id in 1..=4 {
        assert_eq!(
            w.check(GuardSite::ParamWrite, id),
            blocked(id, BlockReason::Armed)
        );
    }
    assert_eq!(w.check(GuardSite::ParamWrite, 5), GuardDecision::Clear);

    for &site in GuardSite::ALL {
        assert_eq!(
            w.check(site, 1),
            blocked(1, BlockReason::Armed),
            "{site:?} lets an armed vehicle through"
        );
    }
}

#[test]
fn b_unknown_blocks() {
    let w = World::new();
    let mut conflicted = w.vehicle(3, w.fresh(Armed::Disarmed, TELEMETRY), w.alive());
    conflicted.identity = IdentityState::Conflict {
        links: vec![LinkId::new(1), LinkId::new(2)],
    };
    w.put(vec![w.vehicle(1, Fresh::unknown(), w.alive()), conflicted]);

    assert_eq!(
        w.check(GuardSite::ParamWrite, 1),
        blocked(1, BlockReason::ArmedUnknown)
    );
    assert_eq!(
        w.check(GuardSite::ParamWrite, 2),
        blocked(2, BlockReason::ArmedUnknown),
        "a sysid the core does not know is unknown, not clear"
    );
    assert_eq!(
        w.check(GuardSite::ParamWrite, 3),
        blocked(3, BlockReason::ArmedUnknown),
        "an identity conflict mixes two vehicles' armed values"
    );
}

#[test]
fn b_stale_blocks() {
    let w = World::new();
    w.put(vec![
        w.vehicle(2, w.fresh(Armed::Disarmed, TELEMETRY), w.alive()),
        w.vehicle(3, w.seen_at(Armed::Disarmed, TELEMETRY, 0.5), w.alive()),
    ]);
    assert_eq!(
        w.check(GuardSite::ParamWrite, 3),
        blocked(3, BlockReason::Stale),
        "a stamp later than the clock is a clock fault, not a fresh value"
    );

    w.advance_to(2.9);
    assert_eq!(w.check(GuardSite::ParamWrite, 2), GuardDecision::Clear);

    w.advance_to(3.0);
    assert_eq!(
        w.check(GuardSite::ParamWrite, 2),
        blocked(2, BlockReason::Stale),
        "a snapshot read after it aged past 3 s is stale even if it was published fresh"
    );
}

#[test]
fn b_link_lost_blocks() {
    let w = World::new();
    w.put(vec![
        w.vehicle(1, w.fresh(Armed::Disarmed, TELEMETRY), w.lost()),
        w.vehicle(2, w.fresh(Armed::Disarmed, TELEMETRY), LinkState::NeverSeen),
    ]);
    assert_eq!(
        w.check(GuardSite::ParamWrite, 1),
        blocked(1, BlockReason::LinkLost)
    );
    assert_eq!(
        w.check(GuardSite::Upgrade, 2),
        blocked(2, BlockReason::LinkLost)
    );
}

#[test]
fn b_airborne_keys_exception() {
    let w = World::new();
    w.put(vec![w.vehicle(
        1,
        w.fresh(Armed::Armed, TELEMETRY),
        w.alive(),
    )]);
    let scope = one(1);
    let push = |site, keys: &[&str]| w.guard.check_changed_keys(site, &scope, &paths(keys));
    let armed = blocked(1, BlockReason::Armed);

    assert_eq!(
        push(GuardSite::ConfigPush, &["ai.model", "payload.camera.zoom"]),
        GuardDecision::Clear
    );
    assert_eq!(
        push(GuardSite::ConfigPush, &["ai.model", "network.wifi"]),
        armed
    );
    assert_eq!(
        push(GuardSite::ConfigPush, &[]),
        armed,
        "no change is not a live change"
    );
    assert_eq!(
        push(GuardSite::ConfigPush, &["ai"]),
        armed,
        "prefix includes the dot"
    );
    assert_eq!(
        w.guard.check(GuardSite::ConfigPush, &scope),
        armed,
        "the plain check claims no exception"
    );

    assert_eq!(
        push(GuardSite::AiProfileApply, &["ai.profile"]),
        GuardDecision::Clear
    );
    assert_eq!(
        push(GuardSite::AiProfileApply, &["payload.camera.zoom"]),
        armed
    );

    assert_eq!(
        push(GuardSite::ParamWrite, &["ai.model"]),
        armed,
        "a maintenance site has no key exception"
    );
}

#[test]
fn b_ground_retrieval_policy_table() {
    enum Armedness {
        Missing,
        Unknown,
        /// Observed this many seconds before the check. Negative is stamped after the check.
        Seen(Armed, ArmedBasis, f64),
    }
    #[derive(Clone, Copy)]
    enum Link {
        Alive,
        Lost,
        NeverSeen,
    }
    #[derive(Clone, Copy)]
    enum Identity {
        Single,
        Conflict,
    }
    use Armedness::{Missing, Seen, Unknown};
    use BlockReason as R;
    use Identity::{Conflict, Single};
    use Link::{Alive, Lost, NeverSeen};

    let rows: &[(&str, Armedness, Link, Identity, Option<BlockReason>)] = &[
        (
            "vehicle not known",
            Missing,
            Alive,
            Single,
            Some(R::ArmedUnknown),
        ),
        (
            "fresh disarm",
            Seen(Armed::Disarmed, TELEMETRY, 0.0),
            Alive,
            Single,
            None,
        ),
        (
            "disarm 60 s old is trusted",
            Seen(Armed::Disarmed, TELEMETRY, 60.0),
            Alive,
            Single,
            None,
        ),
        (
            "disarm exactly 120 s old is trusted",
            Seen(Armed::Disarmed, TELEMETRY, 120.0),
            Alive,
            Single,
            None,
        ),
        (
            "disarm past 120 s",
            Seen(Armed::Disarmed, TELEMETRY, 121.0),
            Alive,
            Single,
            Some(R::Stale),
        ),
        (
            "disarm stamped after the clock",
            Seen(Armed::Disarmed, TELEMETRY, -1.0),
            Alive,
            Single,
            Some(R::Stale),
        ),
        (
            "armed",
            Seen(Armed::Armed, TELEMETRY, 0.0),
            Alive,
            Single,
            Some(R::Armed),
        ),
        (
            "arm ACK",
            Seen(Armed::Armed, ACK, 0.0),
            Alive,
            Single,
            Some(R::Armed),
        ),
        (
            "armed unknown",
            Unknown,
            Alive,
            Single,
            Some(R::ArmedUnknown),
        ),
        (
            "link lost, armed sample still fresh",
            Seen(Armed::Armed, TELEMETRY, 0.0),
            Lost,
            Single,
            Some(R::Armed),
        ),
        (
            "link lost, armed sample stale",
            Seen(Armed::Armed, TELEMETRY, 3.0),
            Lost,
            Single,
            None,
        ),
        (
            "link lost, last armed by ACK",
            Seen(Armed::Armed, ACK, 600.0),
            Lost,
            Single,
            Some(R::Armed),
        ),
        ("link lost, armed unknown", Unknown, Lost, Single, None),
        (
            "link lost, disarm 600 s old",
            Seen(Armed::Disarmed, TELEMETRY, 600.0),
            Lost,
            Single,
            None,
        ),
        (
            "link never seen is not lost",
            Unknown,
            NeverSeen,
            Single,
            Some(R::ArmedUnknown),
        ),
        (
            "identity conflict, fresh disarm",
            Seen(Armed::Disarmed, TELEMETRY, 0.0),
            Alive,
            Conflict,
            Some(R::ArmedUnknown),
        ),
        (
            "identity conflict, link lost, armed sample stale",
            Seen(Armed::Armed, TELEMETRY, 600.0),
            Lost,
            Conflict,
            Some(R::ArmedUnknown),
        ),
    ];

    for (case, armedness, link, identity, expected) in rows {
        let w = World::new();
        let link = match link {
            Alive => w.alive(),
            Lost => w.lost(),
            NeverSeen => LinkState::NeverSeen,
        };
        let (armed, now) = match armedness {
            Missing => (None, 0.0),
            Unknown => (Some(Fresh::unknown()), 0.0),
            Seen(armed, basis, age) => (
                Some(w.seen_at(*armed, *basis, (-age).max(0.0))),
                age.max(0.0),
            ),
        };
        let vehicle = armed.map(|armed| {
            let mut vehicle = w.vehicle(1, armed, link);
            if let Conflict = identity {
                vehicle.identity = IdentityState::Conflict {
                    links: vec![LinkId::new(1), LinkId::new(2)],
                };
            }
            vehicle
        });
        w.put(vehicle.into_iter().collect());
        w.advance_to(now);

        let expected = expected.map_or(GuardDecision::Clear, |reason| blocked(1, reason));
        assert_eq!(
            w.check(GuardSite::FlightLogRetrieval, 1),
            expected,
            "{case}"
        );
    }
}

#[test]
fn identity_conflict_blocks_every_site() {
    let w = World::new();
    let mut conflicted = w.vehicle(1, w.fresh(Armed::Disarmed, TELEMETRY), w.alive());
    conflicted.identity = IdentityState::Conflict {
        links: vec![LinkId::new(1), LinkId::new(2)],
    };
    w.put(vec![conflicted]);

    for &site in GuardSite::ALL {
        assert_eq!(
            w.check(site, 1),
            blocked(1, BlockReason::ArmedUnknown),
            "{site:?} trusts an armed value mixed from two devices"
        );
    }
}

#[test]
fn kept_board_heard_on_no_trusted_link_blocks_every_site() {
    let w = World::new();
    let mut unroutable = w.vehicle(1, w.fresh(Armed::Disarmed, TELEMETRY), w.alive());
    unroutable.identity = IdentityState::Restricted {
        kept: BoardId::Uid(1),
        routable: vec![],
    };
    let mut routable = w.vehicle(2, w.fresh(Armed::Disarmed, TELEMETRY), w.alive());
    routable.identity = IdentityState::Restricted {
        kept: BoardId::Uid(2),
        routable: vec![LinkId::new(1)],
    };
    w.put(vec![unroutable, routable]);

    for &site in GuardSite::ALL {
        assert_eq!(
            w.check(site, 1),
            blocked(1, BlockReason::ArmedUnknown),
            "{site:?} trusts a disarm that may be the dropped board's"
        );
    }
    assert_eq!(
        w.check(GuardSite::ParamWrite, 2),
        GuardDecision::Clear,
        "a kept board heard on a trusted link is observed like any vehicle"
    );
}

#[test]
fn config_path_rejects_malformed_paths() {
    for bad in [
        "",
        ".",
        "ai.",
        ".ai",
        "ai..model",
        "..",
        "ai/model",
        "ai.\0",
        " ai.model",
        "ai.model ",
        "ai. model",
    ] {
        assert_eq!(ConfigPath::new(bad), None, "{bad:?}");
    }
    assert_eq!(
        ConfigPath::new("payload.camera.zoom").map(|path| path.as_str().to_owned()),
        Some("payload.camera.zoom".to_owned())
    );
}

#[test]
fn vehicle_scope_is_never_empty() {
    assert_eq!(SysidSet::new([]), None);
    assert_eq!(
        SysidSet::new([sysid(2), sysid(1), sysid(2)]).map(|set| set.iter().collect::<Vec<_>>()),
        Some(vec![sysid(1), sysid(2)])
    );
}

#[test]
fn all_vehicles_scope_reports_each_blocked_vehicle_in_sysid_order() {
    let w = World::new();
    assert_eq!(
        w.guard.check(GuardSite::Upgrade, &GuardScope::AllVehicles),
        GuardDecision::Clear,
        "no vehicles, nothing to protect"
    );

    w.put(vec![
        w.vehicle(12, w.fresh(Armed::Armed, TELEMETRY), w.alive()),
        w.vehicle(11, w.fresh(Armed::Disarmed, TELEMETRY), w.alive()),
        w.vehicle(13, Fresh::unknown(), w.alive()),
    ]);
    assert_eq!(
        w.guard.check(GuardSite::Upgrade, &GuardScope::AllVehicles),
        GuardDecision::Blocked(vec![
            Blocker {
                sysid: sysid(12),
                reason: BlockReason::Armed
            },
            Blocker {
                sysid: sysid(13),
                reason: BlockReason::ArmedUnknown
            },
        ])
    );
    assert_eq!(w.check(GuardSite::Upgrade, 11), GuardDecision::Clear);
}

#[test]
fn site_policies_follow_plan_table() {
    let unique: BTreeSet<_> = GuardSite::ALL.iter().collect();
    assert_eq!(unique.len(), GuardSite::ALL.len());
    assert_eq!(GuardSite::ALL.len(), 33);

    for &site in GuardSite::ALL {
        let expected = match site {
            GuardSite::ConfigPush => GuardPolicy::AirborneKeys(&["ai.", "payload.camera."]),
            GuardSite::AiProfileApply => GuardPolicy::AirborneKeys(&["ai."]),
            GuardSite::FlightLogRetrieval => GuardPolicy::GroundRetrieval,
            _ => GuardPolicy::Maintenance,
        };
        assert_eq!(site.policy(), expected, "{site:?}");
    }
}
