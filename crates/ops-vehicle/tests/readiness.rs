use std::time::{Duration, Instant, SystemTime};

use ops_api::{
    Availabilities, Availability, Battery, FixType, Fresh, GpsFix, Hdop, IdentityState, LinkEpoch,
    LinkId, LinkState, ParamError, Priority, Profile, RouteSummary, SensorHealth, SensorState,
    Stamp, Sysid, VehicleOrigin, VehicleSnapshot,
};
use ops_vehicle::readiness::failsafe::{self, FailsafeReading};
use ops_vehicle::readiness::{Facts, FenceStanding, built_in_checks, summarize};
use ops_vehicle::{Check, Outcome, Readiness, ReadinessStatus, Thresholds, UnknownCause};
use proptest::prelude::*;
use simi_mavlink::Firmware;

const COPTER: Profile = Profile::Resolved {
    firmware: Firmware::ArduPilot,
};

fn route() -> RouteSummary {
    RouteSummary {
        link: LinkId::new(1),
        autopilot_component: 1,
        priority: Priority(10),
        signed: false,
    }
}

fn healthy() -> SensorHealth {
    SensorHealth {
        gyro: SensorState::Ok,
        accel: SensorState::Ok,
        mag: SensorState::Ok,
        baro: SensorState::Ok,
        gps: SensorState::Ok,
        ekf: SensorState::Ok,
        rc: SensorState::Ok,
        prearm_check: SensorState::Ok,
    }
}

/// A vehicle ready to fly, observed at `now`.
fn ready_vehicle(now: Stamp) -> VehicleSnapshot {
    let mut vehicle = VehicleSnapshot::unobserved(
        Sysid::new(1).unwrap(),
        VehicleOrigin::Real,
        LinkState::Alive {
            route: route(),
            last_heartbeat: now,
        },
        IdentityState::Ok,
        Availabilities::from_fn(|_| Availability::Allowed),
        now,
    );
    vehicle.profile = COPTER;
    vehicle.battery = Fresh::observed(
        Battery {
            voltage_v: Some(16.6),
            remaining_pct: Some(98.0),
            current_a: None,
        },
        now,
    );
    vehicle.gps = Fresh::observed(
        GpsFix {
            fix: FixType::RtkFixed,
            satellites: Some(18),
            hdop: Hdop::from_eph(70),
        },
        now,
    );
    vehicle.sensors = Fresh::observed(healthy(), now);
    vehicle
}

fn failsafe_on(now: Stamp) -> FailsafeReading {
    FailsafeReading {
        firmware: Firmware::ArduPilot,
        link_epoch: LinkEpoch::INITIAL,
        at: now,
        values: Ok([1, 2]),
    }
}

fn judge(
    vehicle: &VehicleSnapshot,
    now: Instant,
    fence: FenceStanding,
    failsafe: Option<&FailsafeReading>,
) -> Readiness {
    let thresholds = Thresholds::default();
    let facts = Facts {
        vehicle,
        now,
        fence,
        failsafe,
        thresholds: &thresholds,
    };
    summarize(vehicle, built_in_checks(&facts))
}

fn outcome(readiness: &Readiness, id: &str) -> Outcome {
    readiness
        .checks
        .iter()
        .find(|check| check.id == id)
        .unwrap_or_else(|| panic!("no check {id}"))
        .outcome
}

const LIVE_CHECKS: [&str; 5] = ["battery", "gps", "ekf", "onboard_fence", "failsafe"];

#[test]
fn a_ready_vehicle_is_ready() {
    let now = Stamp::now();
    let readiness = judge(
        &ready_vehicle(now),
        now.mono,
        FenceStanding::Verified,
        Some(&failsafe_on(now)),
    );
    let ids: Vec<&str> = readiness.checks.iter().map(|check| check.id).collect();
    assert_eq!(ids, ["battery", "gps", "ekf", "onboard_fence", "failsafe"]);
    assert!(
        readiness.checks.iter().all(|c| c.outcome == Outcome::Pass),
        "{readiness:?}"
    );
    assert_eq!(readiness.status, ReadinessStatus::Ready);
}

#[test]
fn cutting_the_link_turns_readiness_unknown() {
    let now = Stamp::now();
    let mut vehicle = ready_vehicle(now);
    vehicle.link = LinkState::Lost {
        since: now,
        last_route: route(),
    };
    let readiness = judge(
        &vehicle,
        now.mono,
        FenceStanding::Verified,
        Some(&failsafe_on(now)),
    );
    assert_eq!(readiness.status, ReadinessStatus::Unknown);
    for id in LIVE_CHECKS {
        assert_eq!(
            outcome(&readiness, id),
            Outcome::Unknown {
                cause: UnknownCause::Unreachable,
                reason: "vehicle_unreachable"
            },
            "{id}"
        );
    }

    let mut low = vehicle;
    low.battery = Fresh::observed(
        Battery {
            voltage_v: None,
            remaining_pct: Some(10.0),
            current_a: None,
        },
        now,
    );
    let readiness = judge(&low, now.mono, FenceStanding::NotVerified, None);
    assert_eq!(
        readiness.status,
        ReadinessStatus::Unknown,
        "even with a value that would fail"
    );
}

#[test]
fn stale_or_untrusted_values_are_unreadable() {
    let now = Stamp::now();
    let later = now.mono + Duration::from_secs(3);
    let stale = judge(
        &ready_vehicle(now),
        later,
        FenceStanding::Verified,
        Some(&failsafe_on(now)),
    );
    for id in ["battery", "gps", "ekf"] {
        assert_eq!(
            outcome(&stale, id),
            Outcome::Unknown {
                cause: UnknownCause::Unreadable,
                reason: "not_reported"
            },
            "{id} 3 s old"
        );
    }
    assert_eq!(stale.status, ReadinessStatus::Unknown);

    let mut conflict = ready_vehicle(now);
    conflict.identity = IdentityState::Conflict {
        links: vec![LinkId::new(1), LinkId::new(2)],
    };
    let untrusted = judge(
        &conflict,
        now.mono,
        FenceStanding::Verified,
        Some(&failsafe_on(now)),
    );
    for id in LIVE_CHECKS {
        assert_eq!(
            outcome(&untrusted, id),
            Outcome::Unknown {
                cause: UnknownCause::Unreadable,
                reason: "identity_unverified"
            },
            "{id}"
        );
    }
}

#[test]
fn each_check_fails_for_its_own_reason() {
    let now = Stamp::now();
    let failsafe = failsafe_on(now);
    let case = |change: &dyn Fn(&mut VehicleSnapshot)| {
        let mut vehicle = ready_vehicle(now);
        change(&mut vehicle);
        judge(&vehicle, now.mono, FenceStanding::Verified, Some(&failsafe))
    };
    let fail = |reason| Outcome::Fail { reason };

    let low = case(&|v| {
        v.battery = Fresh::observed(
            Battery {
                voltage_v: None,
                remaining_pct: Some(89.0),
                current_a: None,
            },
            now,
        );
    });
    assert_eq!(outcome(&low, "battery"), fail("battery_low"));
    assert_eq!(low.status, ReadinessStatus::NotReady);

    let gps = |fix, satellites, eph| {
        case(&move |v: &mut VehicleSnapshot| {
            v.gps = Fresh::observed(
                GpsFix {
                    fix,
                    satellites,
                    hdop: Hdop::from_eph(eph),
                },
                now,
            );
        })
    };
    assert_eq!(
        outcome(&gps(FixType::Fix2d, Some(20), 50), "gps"),
        fail("gps_no_3d_fix")
    );
    assert_eq!(
        outcome(&gps(FixType::Fix3d, Some(11), 50), "gps"),
        fail("gps_few_satellites")
    );
    assert_eq!(
        outcome(&gps(FixType::Fix3d, Some(12), 121), "gps"),
        fail("gps_hdop_high")
    );
    assert_eq!(
        outcome(&gps(FixType::Fix3d, Some(12), 120), "gps"),
        Outcome::Pass
    );
    for fix in [FixType::Static, FixType::Other(42)] {
        assert_eq!(
            outcome(&gps(fix, Some(20), 50), "gps"),
            Outcome::Unknown {
                cause: UnknownCause::Unreadable,
                reason: "gps_fix_unrecognized"
            },
            "{fix:?} says nothing about a 3D position"
        );
    }
    assert_eq!(
        outcome(&gps(FixType::Fix3d, Some(12), u16::MAX), "gps"),
        Outcome::Unknown {
            cause: UnknownCause::Unreadable,
            reason: "gps_hdop_unreported"
        }
    );

    let sensors = |ekf, mag| {
        case(&move |v: &mut VehicleSnapshot| {
            v.sensors = Fresh::observed(
                SensorHealth {
                    ekf,
                    mag,
                    ..healthy()
                },
                now,
            );
        })
    };
    assert_eq!(
        outcome(&sensors(SensorState::Fail, SensorState::Ok), "ekf"),
        fail("ekf_unhealthy")
    );
    assert_eq!(
        outcome(&sensors(SensorState::Ok, SensorState::Fail), "ekf"),
        fail("compass_unhealthy")
    );
    assert_eq!(
        outcome(&sensors(SensorState::Ok, SensorState::Absent), "ekf"),
        Outcome::Pass
    );
    assert!(matches!(
        outcome(&sensors(SensorState::Absent, SensorState::Ok), "ekf"),
        Outcome::Unknown { .. }
    ));
}

#[test]
fn the_failsafe_check_reads_the_link_loss_and_low_battery_failsafes() {
    let now = Stamp::now();
    let vehicle = ready_vehicle(now);
    let with = |values: Result<[i64; 2], ParamError>| {
        let reading = FailsafeReading {
            firmware: Firmware::ArduPilot,
            link_epoch: LinkEpoch::INITIAL,
            at: now,
            values,
        };
        outcome(
            &judge(&vehicle, now.mono, FenceStanding::Verified, Some(&reading)),
            "failsafe",
        )
    };
    assert_eq!(
        with(Ok([0, 2])),
        Outcome::Fail {
            reason: "gcs_failsafe_off"
        }
    );
    assert_eq!(
        with(Ok([3, 0])),
        Outcome::Fail {
            reason: "battery_failsafe_off"
        }
    );
    assert_eq!(with(Ok([3, 1])), Outcome::Pass);
    assert_eq!(
        with(Err(ParamError::NoResponse)),
        Outcome::Unknown {
            cause: UnknownCause::Unreadable,
            reason: "failsafe_unreadable"
        }
    );
    let px4_reading = FailsafeReading {
        firmware: Firmware::Px4,
        link_epoch: LinkEpoch::INITIAL,
        at: now,
        values: Ok([2, 3]),
    };
    assert_eq!(
        outcome(
            &judge(
                &vehicle,
                now.mono,
                FenceStanding::Verified,
                Some(&px4_reading)
            ),
            "failsafe"
        ),
        Outcome::Unknown {
            cause: UnknownCause::Unreadable,
            reason: "failsafe_not_read_yet"
        },
        "a reading from another firmware does not count"
    );
}

#[test]
fn a_failsafe_reading_from_an_earlier_link_epoch_does_not_count() {
    let now = Stamp::now();
    let mut reconnected = ready_vehicle(now);
    reconnected.link_epoch = LinkEpoch::fresh();
    assert_eq!(
        failsafe::check(&reconnected, Some(&failsafe_on(now))).outcome,
        Outcome::Unknown {
            cause: UnknownCause::Unreadable,
            reason: "failsafe_not_read_yet"
        },
        "another board may answer on this sysid now"
    );
}

#[test]
fn the_onboard_fence_check_claims_only_what_was_verified() {
    let now = Stamp::now();
    let vehicle = ready_vehicle(now);
    let failsafe = failsafe_on(now);
    let fence = |standing| {
        outcome(
            &judge(&vehicle, now.mono, standing, Some(&failsafe)),
            "onboard_fence",
        )
    };
    assert_eq!(fence(FenceStanding::Verified), Outcome::Pass);
    assert_eq!(
        fence(FenceStanding::Outdated),
        Outcome::Fail {
            reason: "onboard_fence_outdated"
        }
    );
    assert_eq!(
        fence(FenceStanding::NoneApply),
        Outcome::Unknown {
            cause: UnknownCause::NotConfigured,
            reason: "no_fence_for_vehicle"
        }
    );
    assert_eq!(
        fence(FenceStanding::UnverifiedSinceReconnect),
        Outcome::Unknown {
            cause: UnknownCause::Unreadable,
            reason: "fence_unverified_since_reconnect"
        }
    );
    assert_eq!(
        fence(FenceStanding::RegistryUnread),
        Outcome::Unknown {
            cause: UnknownCause::Unreadable,
            reason: "geofence_unknown"
        }
    );
    assert_eq!(
        fence(FenceStanding::ProfileUnresolved),
        Outcome::Unknown {
            cause: UnknownCause::Unreadable,
            reason: "profile_unresolved"
        }
    );
}

#[derive(Debug, Clone, Copy)]
enum Seen<T> {
    Never,
    Stale(T),
    Fresh(T),
}

fn seen<T: std::fmt::Debug + Clone + Copy + 'static>(
    value: impl Strategy<Value = T>,
) -> impl Strategy<Value = Seen<T>> {
    value.prop_flat_map(|value| {
        prop_oneof![
            Just(Seen::Never),
            Just(Seen::Stale(value)),
            Just(Seen::Fresh(value)),
        ]
    })
}

fn sensor_state() -> impl Strategy<Value = SensorState> {
    prop_oneof![
        Just(SensorState::Ok),
        Just(SensorState::Fail),
        Just(SensorState::Absent),
        Just(SensorState::Disabled),
    ]
}

fn store<T>(seen: Seen<T>, now: Stamp) -> Fresh<T> {
    let stale = Stamp {
        wall: now.wall - Duration::from_secs(5),
        mono: now.mono - Duration::from_secs(5),
    };
    match seen {
        Seen::Never => Fresh::unknown(),
        Seen::Stale(value) => Fresh::observed(value, stale),
        Seen::Fresh(value) => Fresh::observed(value, now),
    }
}

fn is_fresh<T>(seen: &Seen<T>) -> bool {
    matches!(seen, Seen::Fresh(_))
}

proptest! {
    /// Whatever the vehicle shows, a check passes only on fresh, trusted values from a reachable
    /// vehicle, and the whole is ready only when every check passed.
    #[test]
    fn readiness_unknown_not_pass(
        link in 0..3u8,
        conflict in any::<bool>(),
        battery in seen(proptest::option::of(0.0..100.0f64)),
        gps in seen((0..10u8, proptest::option::of(0..30u8), proptest::option::of(0..400u16))),
        sensors in seen((sensor_state(), sensor_state())),
        failsafe in proptest::option::of(prop_oneof![
            (0..3i64, 0..3i64).prop_map(|(a, b)| Ok([a, b])),
            Just(Err(ParamError::NoResponse)),
        ]),
        fence in prop_oneof![
            Just(FenceStanding::Verified),
            Just(FenceStanding::NotVerified),
            Just(FenceStanding::UnverifiedSinceReconnect),
            Just(FenceStanding::NoneApply),
            Just(FenceStanding::RegistryUnread),
        ],
    ) {
        let now = Stamp { wall: SystemTime::now(), mono: Instant::now() + Duration::from_secs(60) };
        let mut vehicle = ready_vehicle(now);
        vehicle.link = match link {
            0 => LinkState::Alive { route: route(), last_heartbeat: now },
            1 => LinkState::Lost { since: now, last_route: route() },
            _ => LinkState::NeverSeen,
        };
        if conflict {
            vehicle.identity = IdentityState::Conflict { links: vec![LinkId::new(1), LinkId::new(2)] };
        }
        vehicle.battery = store(
            match battery {
                Seen::Never => Seen::Never,
                Seen::Stale(pct) => Seen::Stale(Battery { voltage_v: None, remaining_pct: pct, current_a: None }),
                Seen::Fresh(pct) => Seen::Fresh(Battery { voltage_v: None, remaining_pct: pct, current_a: None }),
            },
            now,
        );
        let gps_fix = |(fix, satellites, eph): (u8, Option<u8>, Option<u16>)| GpsFix {
            fix: FixType::from_mavlink(fix),
            satellites,
            hdop: eph.and_then(Hdop::from_eph),
        };
        vehicle.gps = store(
            match gps {
                Seen::Never => Seen::Never,
                Seen::Stale(g) => Seen::Stale(gps_fix(g)),
                Seen::Fresh(g) => Seen::Fresh(gps_fix(g)),
            },
            now,
        );
        let health = |(ekf, mag)| SensorHealth { ekf, mag, ..healthy() };
        vehicle.sensors = store(
            match sensors {
                Seen::Never => Seen::Never,
                Seen::Stale(s) => Seen::Stale(health(s)),
                Seen::Fresh(s) => Seen::Fresh(health(s)),
            },
            now,
        );
        let reading = failsafe.map(|values| FailsafeReading { firmware: Firmware::ArduPilot, link_epoch: LinkEpoch::INITIAL, at: now, values });
        let readiness = judge(&vehicle, now.mono, fence, reading.as_ref());

        let live = link == 0 && !conflict;
        let passes = |id| outcome(&readiness, id) == Outcome::Pass;
        if passes("battery") {
            prop_assert!(live && is_fresh(&battery));
        }
        if passes("gps") {
            prop_assert!(live && is_fresh(&gps));
        }
        if passes("ekf") {
            prop_assert!(live && is_fresh(&sensors));
        }
        if passes("failsafe") {
            let read = reading.as_ref().is_some_and(|r| r.values.is_ok());
            prop_assert!(live && read);
        }
        if passes("onboard_fence") {
            prop_assert!(live && fence == FenceStanding::Verified);
        }
        if link != 0 {
            prop_assert_eq!(readiness.status, ReadinessStatus::Unknown);
            for id in LIVE_CHECKS {
                let unreachable = matches!(
                    outcome(&readiness, id),
                    Outcome::Unknown { cause: UnknownCause::Unreachable, .. }
                );
                prop_assert!(unreachable);
            }
        }
        let all_pass = readiness.checks.iter().all(|c: &Check| c.outcome == Outcome::Pass);
        prop_assert_eq!(readiness.status == ReadinessStatus::Ready, all_pass && link == 0);
    }
}

mod reader {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use ops_api::link::{BoxFuture, CommandAnswer};
    use ops_api::{
        Clock, FleetSnapshot, LinkAdminError, LinkControl, LinkSpec, LinkStatus, ParamName,
        ParamReading, TargetComponent, VehicleStates,
    };
    use ops_vehicle::readiness::failsafe::{FailsafeParams, REFRESH_AFTER, RETRY_AFTER};
    use simi_mavlink::{IntType, MavCommand, ParamType, ParamValue};
    use tokio::sync::watch;

    use super::*;

    struct TokioClock;

    impl Clock for TokioClock {
        fn now(&self) -> Stamp {
            Stamp {
                wall: SystemTime::now(),
                mono: tokio::time::Instant::now().into_std(),
            }
        }
    }

    struct Fleet(watch::Sender<FleetSnapshot>);

    impl VehicleStates for Fleet {
        fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
            self.0.borrow().get(&sysid).cloned()
        }

        fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
            self.0.subscribe()
        }
    }

    /// Answers parameter reads from a table; a missing name gets no response.
    #[derive(Default)]
    struct Params(Mutex<BTreeMap<&'static str, i64>>);

    impl Params {
        fn set(&self, name: &'static str, value: i64) {
            self.0.lock().unwrap().insert(name, value);
        }

        fn unset(&self, name: &'static str) {
            self.0.lock().unwrap().remove(name);
        }
    }

    impl LinkControl for Params {
        fn add_link(&self, _: LinkSpec) -> BoxFuture<'_, Result<LinkId, LinkAdminError>> {
            unimplemented!("parameters only")
        }

        fn remove_link(&self, _: LinkId) -> BoxFuture<'_, Result<(), LinkAdminError>> {
            unimplemented!("parameters only")
        }

        fn link_statuses(&self) -> Vec<LinkStatus> {
            Vec::new()
        }

        fn queue_command(
            &self,
            _: Sysid,
            _: TargetComponent,
            _: MavCommand,
            _: ops_api::QueuedBy,
            _: ops_api::EarlierCopies,
        ) -> BoxFuture<'_, CommandAnswer> {
            unimplemented!("parameters only")
        }

        fn stop_resends(&self, _: Sysid, _: Option<MavCommand>) -> BoxFuture<'_, ()> {
            unimplemented!("parameters only")
        }

        fn read_param(
            &self,
            _: Sysid,
            name: ParamName,
        ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
            let value = self.0.lock().unwrap().get(name.as_str()).copied();
            Box::pin(async move {
                let value = value.ok_or(ParamError::NoResponse)?;
                Ok(ParamReading {
                    name,
                    value: ParamValue::Int(value),
                    ty: ParamType::Int(IntType::I8),
                    index: 0,
                    count: 1,
                })
            })
        }

        fn write_param(
            &self,
            _: Sysid,
            _: ParamName,
            _: f64,
            _: ParamType,
        ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
            unimplemented!("parameters only")
        }

        fn fetch_params(&self, _: Sysid) -> BoxFuture<'_, Result<Vec<ParamReading>, ParamError>> {
            unimplemented!("parameters only")
        }
    }

    fn fleet_of(vehicle: VehicleSnapshot) -> FleetSnapshot {
        Arc::new(BTreeMap::from([(vehicle.sysid, Arc::new(vehicle))]))
    }

    async fn settle() {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }

    async fn values(params: &FailsafeParams) -> Option<Result<[i64; 2], ParamError>> {
        settle().await;
        params
            .reading(Sysid::new(1).unwrap())
            .map(|reading| reading.values)
    }

    #[tokio::test(start_paused = true)]
    async fn failsafe_params_are_read_while_reachable_and_forgotten_when_lost() {
        let now = TokioClock.now();
        let fleet = Arc::new(Fleet(watch::Sender::new(fleet_of(ready_vehicle(now)))));
        let link = Arc::new(Params::default());
        link.set("FS_GCS_ENABLE", 1);
        link.set("BATT_FS_LOW_ACT", 2);
        let params = FailsafeParams::spawn(fleet.clone(), link.clone(), Arc::new(TokioClock));

        assert_eq!(
            values(&params).await,
            Some(Ok([1, 2])),
            "read once reachable"
        );

        link.set("FS_GCS_ENABLE", 0);
        tokio::time::sleep(REFRESH_AFTER / 2).await;
        assert_eq!(
            values(&params).await,
            Some(Ok([1, 2])),
            "not read again yet"
        );
        tokio::time::sleep(REFRESH_AFTER / 2 + Duration::from_secs(1)).await;
        assert_eq!(
            values(&params).await,
            Some(Ok([0, 2])),
            "read again after a minute"
        );

        let mut lost = ready_vehicle(now);
        lost.link = LinkState::Lost {
            since: now,
            last_route: route(),
        };
        fleet.0.send_replace(fleet_of(lost));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(values(&params).await, None, "forgotten while unreachable");

        link.unset("BATT_FS_LOW_ACT");
        fleet
            .0
            .send_replace(fleet_of(ready_vehicle(TokioClock.now())));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(values(&params).await, Some(Err(ParamError::NoResponse)));

        link.set("BATT_FS_LOW_ACT", 1);
        tokio::time::sleep(RETRY_AFTER + Duration::from_secs(1)).await;
        assert_eq!(
            values(&params).await,
            Some(Ok([0, 1])),
            "a failed read is retried"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_reconnect_between_scans_never_lends_the_old_reading_to_a_swapped_vehicle() {
        let now = TokioClock.now();
        let fleet = Arc::new(Fleet(watch::Sender::new(fleet_of(ready_vehicle(now)))));
        let link = Arc::new(Params::default());
        link.set("FS_GCS_ENABLE", 1);
        link.set("BATT_FS_LOW_ACT", 2);
        let params = FailsafeParams::spawn(fleet.clone(), link.clone(), Arc::new(TokioClock));
        assert_eq!(values(&params).await, Some(Ok([1, 2])));
        let first = fleet.snapshot(Sysid::new(1).unwrap()).unwrap();
        let reading = params.reading(first.sysid);
        assert_eq!(
            failsafe::check(&first, reading.as_ref()).outcome,
            Outcome::Pass
        );

        link.set("FS_GCS_ENABLE", 0);
        let mut swapped = ready_vehicle(TokioClock.now());
        swapped.link_epoch = LinkEpoch::fresh();
        fleet.0.send_replace(fleet_of(swapped.clone()));
        let reading = params.reading(swapped.sysid);
        assert_eq!(
            failsafe::check(&swapped, reading.as_ref()).outcome,
            Outcome::Unknown {
                cause: UnknownCause::Unreadable,
                reason: "failsafe_not_read_yet"
            },
            "the lost and alive flip fell between two scans"
        );

        tokio::time::sleep(Duration::from_secs(1)).await;
        settle().await;
        let reading = params.reading(swapped.sysid);
        assert_eq!(
            failsafe::check(&swapped, reading.as_ref()).outcome,
            Outcome::Fail {
                reason: "gcs_failsafe_off"
            },
            "the next scan reads the vehicle that answers now"
        );
    }
}
