use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use ops_api::{
    Availabilities, Availability, Battery, Clock, FixType, FleetSnapshot, Fresh, GpsFix,
    IdentityState, LinkId, LinkState, Priority, RouteSummary, Source, SourceSwitch, Stamp,
    SwitchReason, Sysid, TelemetrySource, VehicleOrigin, VehicleSnapshot, VehicleStates,
};
use ops_vehicle::alerts::{
    AlertBook, AlertParam, GPS_CLEAR_AFTER, LOW_BATTERY_BELOW_PCT, LOW_BATTERY_CLEAR_PCT,
    UnknownAlert,
};
use ops_vehicle::{AlertKind, AlertPort, Alerts, Condition, Severity};
use tokio::sync::watch;

fn sysid(value: u8) -> Sysid {
    Sysid::new(value).unwrap()
}

fn later(at: Stamp, by: Duration) -> Stamp {
    Stamp {
        wall: at.wall + by,
        mono: at.mono + by,
    }
}

fn alive(at: Stamp) -> LinkState {
    LinkState::Alive {
        route: RouteSummary {
            link: LinkId::new(1),
            autopilot_component: 1,
            priority: Priority(10),
            signed: false,
        },
        last_heartbeat: at,
    }
}

fn vehicle(id: u8, at: Stamp) -> VehicleSnapshot {
    VehicleSnapshot::unobserved(
        sysid(id),
        VehicleOrigin::Real,
        alive(at),
        IdentityState::Ok,
        Availabilities::from_fn(|_| Availability::Allowed),
        at,
    )
}

fn with_battery(mut snapshot: VehicleSnapshot, pct: f64, at: Stamp) -> VehicleSnapshot {
    snapshot.battery = Fresh::observed(
        Battery {
            voltage_v: Some(15.0),
            remaining_pct: Some(pct),
            current_a: None,
        },
        at,
    );
    snapshot
}

fn with_fix(mut snapshot: VehicleSnapshot, fix: FixType, at: Stamp) -> VehicleSnapshot {
    snapshot.gps = Fresh::observed(
        GpsFix {
            fix,
            satellites: Some(14),
            hdop: None,
        },
        at,
    );
    snapshot
}

fn fleet(vehicles: impl IntoIterator<Item = VehicleSnapshot>) -> FleetSnapshot {
    Arc::new(
        vehicles
            .into_iter()
            .map(|vehicle| (vehicle.sysid, Arc::new(vehicle)))
            .collect::<BTreeMap<_, _>>(),
    )
}

fn kinds(book: &AlertBook) -> Vec<AlertKind> {
    book.list().iter().map(|alert| alert.kind).collect()
}

/// Judges one vehicle observed at `now` with this battery charge.
fn battery_at(book: &mut AlertBook, pct: f64, now: Stamp) -> bool {
    book.judge(&fleet([with_battery(vehicle(1, now), pct, now)]), &[], now)
}

#[test]
fn low_battery_hysteresis() {
    let mut book = AlertBook::default();
    let mut now = Stamp::now();
    let mut step = |book: &mut AlertBook, pct: f64| {
        now = later(now, Duration::from_millis(500));
        battery_at(book, pct, now);
        kinds(book).contains(&AlertKind::LowBattery)
    };

    assert!(!step(&mut book, 30.0));
    assert!(
        !step(&mut book, LOW_BATTERY_BELOW_PCT),
        "20 % is not below 20 %"
    );
    assert!(step(&mut book, 19.0), "rises below 20 %");
    let first = book.list()[0].clone();
    assert_eq!(first.severity, Severity::Critical);
    assert_eq!(first.detail_code, "remaining_below");
    assert!(
        first
            .params
            .contains(&("remaining_pct", AlertParam::Number(19.0)))
    );

    for hovering in [20.0, 22.0, 24.9, 21.0] {
        assert!(step(&mut book, hovering), "{hovering} % keeps it standing");
    }
    assert_eq!(
        book.list()[0].id,
        first.id,
        "one alert, not a new one each time"
    );
    assert!(!step(&mut book, LOW_BATTERY_CLEAR_PCT), "clears at 25 %");
    assert!(!step(&mut book, 22.0), "22 % does not raise it again");
    assert!(step(&mut book, 19.9));
    assert_ne!(book.list()[0].id, first.id, "a new rise is a new alert");
}

#[test]
fn gps_loss_clears_only_after_a_3d_fix_holds() {
    let mut book = AlertBook::default();
    let start = Stamp::now();
    let judge = |book: &mut AlertBook, fix: FixType, offset_ms: u64| {
        let now = later(start, Duration::from_millis(offset_ms));
        book.judge(&fleet([with_fix(vehicle(1, now), fix, now)]), &[], now);
        kinds(book).contains(&AlertKind::GpsLoss)
    };

    assert!(!judge(&mut book, FixType::Fix3d, 0));
    assert!(
        judge(&mut book, FixType::Fix2d, 1_000),
        "a 2D fix raises it"
    );
    assert_eq!(book.list()[0].severity, Severity::Warning);
    assert!(judge(&mut book, FixType::Fix3d, 2_000));
    assert!(judge(&mut book, FixType::RtkFixed, 6_999), "3D for 4.999 s");
    assert!(judge(&mut book, FixType::NoFix, 7_000), "lost again");
    let hold = GPS_CLEAR_AFTER.as_millis() as u64;
    assert!(judge(&mut book, FixType::Fix3d, 8_000));
    assert!(
        !judge(&mut book, FixType::Fix3d, 8_000 + hold),
        "3D for 5 s clears"
    );
}

#[test]
fn a_stale_gap_restarts_the_gps_clear_wait() {
    let mut book = AlertBook::default();
    let start = Stamp::now();
    let judge = |book: &mut AlertBook, fix: FixType, offset_ms: u64| {
        let now = later(start, Duration::from_millis(offset_ms));
        book.judge(&fleet([with_fix(vehicle(1, now), fix, now)]), &[], now);
        kinds(book).contains(&AlertKind::GpsLoss)
    };
    assert!(judge(&mut book, FixType::NoFix, 0));
    assert!(judge(&mut book, FixType::Fix3d, 1_000));
    let gap = later(start, Duration::from_secs(5));
    book.judge(
        &fleet([with_fix(
            vehicle(1, gap),
            FixType::Fix3d,
            later(start, Duration::from_secs(1)),
        )]),
        &[],
        gap,
    );
    assert!(
        judge(&mut book, FixType::Fix3d, 6_500),
        "the 3D run began again after the gap, 0 s ago"
    );
    let hold = GPS_CLEAR_AFTER.as_millis() as u64;
    assert!(!judge(&mut book, FixType::Fix3d, 6_500 + hold));
}

#[test]
fn a_fix_type_that_names_no_dimension_neither_raises_nor_clears_gps_loss() {
    let mut book = AlertBook::default();
    let start = Stamp::now();
    let judge = |book: &mut AlertBook, fix: FixType, offset_ms: u64| {
        let now = later(start, Duration::from_millis(offset_ms));
        book.judge(&fleet([with_fix(vehicle(1, now), fix, now)]), &[], now);
        kinds(book).contains(&AlertKind::GpsLoss)
    };
    assert!(!judge(&mut book, FixType::Static, 0));
    assert!(judge(&mut book, FixType::NoFix, 1_000));
    assert!(judge(&mut book, FixType::Other(42), 2_000));
    assert!(judge(&mut book, FixType::Static, 8_000), "still standing");
}

#[test]
fn alert_ids_never_repeat_across_server_runs() {
    let boot = SystemTime::now();
    let now = Stamp::now();
    let mut first_run = AlertBook::for_run(boot);
    for pct in [10.0, 50.0, 10.0, 50.0, 10.0] {
        battery_at(&mut first_run, pct, now);
    }
    let first_id = first_run.list()[0].id;
    let mut next_run = AlertBook::for_run(boot + Duration::from_secs(1));
    battery_at(&mut next_run, 10.0, now);
    let next_id = next_run.list()[0].id;
    assert!(
        next_id > first_id,
        "a screen left open across a restart cannot acknowledge another alert"
    );
    assert!(
        next_id.get() < 1 << 53,
        "the id survives a JSON number: {}",
        next_id.get()
    );
}

#[test]
fn an_unknown_or_stale_value_neither_raises_nor_clears() {
    let mut book = AlertBook::default();
    let start = Stamp::now();
    let stale = later(start, Duration::from_secs(4));

    book.judge(
        &fleet([with_battery(vehicle(1, start), 5.0, start)]),
        &[],
        stale,
    );
    assert!(kinds(&book).is_empty(), "a stale 5 % raises nothing");

    battery_at(&mut book, 5.0, start);
    assert_eq!(kinds(&book), [AlertKind::LowBattery]);
    book.judge(
        &fleet([with_battery(vehicle(1, start), 90.0, start)]),
        &[],
        stale,
    );
    assert_eq!(
        kinds(&book),
        [AlertKind::LowBattery],
        "a stale 90 % clears nothing"
    );
    book.judge(&fleet([vehicle(1, stale)]), &[], stale);
    assert_eq!(
        kinds(&book),
        [AlertKind::LowBattery],
        "no reading clears nothing"
    );
}

#[test]
fn the_server_raises_link_loss_identity_conflict_and_source_fallback() {
    let mut book = AlertBook::default();
    let now = Stamp::now();
    let mut lost = vehicle(1, now);
    lost.link = LinkState::Lost {
        since: now,
        last_route: RouteSummary {
            link: LinkId::new(1),
            autopilot_component: 1,
            priority: Priority(10),
            signed: false,
        },
    };
    let mut conflict = vehicle(2, now);
    conflict.identity = IdentityState::Conflict {
        links: vec![LinkId::new(1), LinkId::new(2)],
    };
    let mut fallback = vehicle(3, now);
    fallback.source = TelemetrySource {
        current: Source::Mavlink,
        switched: Some(SourceSwitch {
            reason: SwitchReason::CompanionSilent,
            at: now,
        }),
    };
    let mut never = vehicle(4, now);
    never.link = LinkState::NeverSeen;

    assert!(book.judge(&fleet([lost, conflict, fallback, never.clone()]), &[], now));
    let raised: Vec<(u8, AlertKind, Severity)> = book
        .list()
        .iter()
        .map(|alert| (alert.sysid.get(), alert.kind, alert.severity))
        .collect();
    assert_eq!(
        raised,
        [
            (1, AlertKind::LinkLoss, Severity::Critical),
            (2, AlertKind::IdentityConflict, Severity::Critical),
            (3, AlertKind::SourceFallback, Severity::Warning),
        ]
    );

    let mut heard_again = vehicle(3, now);
    heard_again.source = TelemetrySource {
        current: Source::Companion,
        switched: Some(SourceSwitch {
            reason: SwitchReason::CompanionHeard,
            at: now,
        }),
    };
    assert!(book.judge(
        &fleet([vehicle(1, now), vehicle(2, now), heard_again, never]),
        &[],
        now
    ));
    assert!(book.list().is_empty(), "every condition cleared");
}

#[test]
fn acknowledging_keeps_the_alert_until_its_condition_clears() {
    let mut book = AlertBook::default();
    let now = Stamp::now();
    battery_at(&mut book, 10.0, now);
    let id = book.list()[0].id;

    let acked = book
        .acknowledge(id, "kim", later(now, Duration::from_secs(1)))
        .unwrap();
    assert_eq!(acked.acknowledged.as_ref().unwrap().by, "kim");
    let again = book
        .acknowledge(id, "lee", later(now, Duration::from_secs(2)))
        .unwrap();
    assert_eq!(
        again.acknowledged, acked.acknowledged,
        "the first one stays"
    );

    battery_at(&mut book, 10.0, later(now, Duration::from_secs(3)));
    assert_eq!(
        book.list().len(),
        1,
        "still standing after the acknowledgement"
    );
    assert_eq!(book.list()[0].acknowledged, acked.acknowledged);

    battery_at(&mut book, 80.0, later(now, Duration::from_secs(4)));
    assert!(
        book.list().is_empty(),
        "cleared by the condition, not by the acknowledgement"
    );
    assert_eq!(
        book.acknowledge(id, "kim", later(now, Duration::from_secs(5))),
        Err(UnknownAlert(id))
    );

    battery_at(&mut book, 10.0, later(now, Duration::from_secs(6)));
    let back = &book.list()[0];
    assert_ne!(back.id, id);
    assert_eq!(
        back.acknowledged, None,
        "a new rise needs a new acknowledgement"
    );
}

#[test]
fn port_conditions_stand_while_listed_and_cannot_claim_server_kinds() {
    let mut book = AlertBook::default();
    let now = Stamp::now();
    let device = Condition {
        sysid: sysid(5),
        kind: AlertKind::DeviceIdentity,
        detail_code: "response_signature_invalid",
        params: Vec::new(),
    };
    let forged = Condition {
        sysid: sysid(5),
        kind: AlertKind::LinkLoss,
        detail_code: "vehicle_silent",
        params: Vec::new(),
    };
    book.judge(&fleet([vehicle(5, now)]), &[device.clone(), forged], now);
    assert_eq!(kinds(&book), [AlertKind::DeviceIdentity]);
    assert_eq!(book.list()[0].severity, Severity::Critical);

    book.judge(&fleet([vehicle(5, now)]), &[device], now);
    assert_eq!(kinds(&book), [AlertKind::DeviceIdentity]);
    book.judge(&fleet([vehicle(5, now)]), &[], now);
    assert!(book.list().is_empty());
}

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

struct DevicePort;

impl AlertPort for DevicePort {
    fn conditions(&self) -> Vec<Condition> {
        vec![Condition {
            sysid: sysid(1),
            kind: AlertKind::DeviceIdentity,
            detail_code: "key_changed",
            params: Vec::new(),
        }]
    }
}

#[tokio::test(start_paused = true)]
async fn alerts_follow_the_fleet_and_the_ports() {
    let now = TokioClock.now();
    let fleet = Fleet(watch::Sender::new(fleet([vehicle(1, now)])));
    let alerts = Alerts::spawn(&fleet, vec![Arc::new(DevicePort)], Arc::new(TokioClock));
    let mut list = alerts.subscribe();

    tokio::time::timeout(Duration::from_secs(2), list.wait_for(|l| !l.is_empty()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(alerts.list()[0].kind, AlertKind::DeviceIdentity);

    let mut lost = vehicle(1, now);
    lost.link = LinkState::Lost {
        since: now,
        last_route: RouteSummary {
            link: LinkId::new(1),
            autopilot_component: 1,
            priority: Priority(10),
            signed: false,
        },
    };
    fleet.0.send_replace(self::fleet([lost]));
    tokio::time::timeout(
        Duration::from_secs(2),
        list.wait_for(|l| l.iter().any(|a| a.kind == AlertKind::LinkLoss)),
    )
    .await
    .unwrap()
    .unwrap();

    let id = alerts.list()[0].id;
    let acked = alerts.acknowledge(id, "kim").unwrap();
    assert!(acked.acknowledged.is_some());
    assert!(
        list.borrow_and_update()
            .iter()
            .any(|a| a.id == id && a.acknowledged.is_some()),
        "the acknowledgement is published"
    );
}
