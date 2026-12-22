//! Spec OPS-07: the availability a snapshot shows is the verdict validation gives at issue time.

mod snapshot_builder;
mod support;

use std::time::{Duration, Instant};

use ops_api::{
    AglLimit, Armed, Availability, FieldGroup, LinkId, ParamFault, Permit, Position, Profile,
    RejectReason, Verb,
};
use ops_vehicle::{
    AltM, Ceiling, Command, GimbalPitch, GimbalYaw, HeadingDeg, ItemNo, Lat, Lon, ModeName,
    MotorNo, Mps, TestSecs, ThrottlePct, TurnDeg, YawTarget, availability, validate,
};
use proptest::prelude::*;
use simi_mavlink::Mode;
use snapshot_builder::{
    ARDUCOPTER, Age, FIXED_WING, PX4, Snap, TestFences, conflict, fence, restricted,
};

fn age() -> impl Strategy<Value = Option<Age>> {
    prop_oneof![Just(None), Just(Some(Age::Fresh)), Just(Some(Age::Stale))]
}

fn profile() -> impl Strategy<Value = Profile> {
    prop_oneof![
        Just(Profile::Unresolved),
        Just(ARDUCOPTER),
        Just(FIXED_WING),
        Just(PX4)
    ]
}

/// Altitudes around the 1 m threshold, plus far from it.
fn altitude() -> impl Strategy<Value = f64> {
    prop_oneof![
        Just(1.0),
        Just(0.999),
        Just(1.001),
        Just(0.0),
        -5.0..200.0f64
    ]
}

fn mode_name() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec![
        "GUIDED",
        "LOITER",
        "AUTO",
        "RTL",
        "BRAKE",
        "LAND",
        "POSCTL",
        "OFFBOARD",
        "MISSION",
        "ACRO",
        "FBWA",
        "QHOVER",
        "NOT_A_MODE",
    ])
}

fn snapshot() -> impl Strategy<Value = ops_api::VehicleSnapshot> {
    let observed = (
        (age(), any::<bool>()),
        (age(), altitude()),
        (age(), mode_name(), any::<bool>()),
        (age(), prop_oneof![Just(37.5), Just(f64::NAN)]),
        (
            age(),
            prop_oneof![
                Just(90.0),
                Just(0.0),
                Just(360.0),
                Just(-1.0),
                Just(f64::NAN)
            ],
        ),
    );
    let context = (
        profile(),
        prop_oneof![Just(None), Just(Some(38.0)), Just(Some(f64::NAN))],
        prop_oneof![
            Just(ops_api::IdentityState::Ok),
            Just(conflict()),
            Just(restricted(vec![])),
            Just(restricted(vec![LinkId::new(1)])),
        ],
        // The profile the mode was decoded with, which may differ from the profile now.
        profile(),
    );
    (observed, context).prop_map(
        |(
            (
                (armed_age, armed),
                (alt_age, alt),
                (mode_age, name, decoded),
                (pos_age, lat),
                (hdg_age, hdg),
            ),
            (profile, home, identity, mode_profile),
        )| {
            let mut snap = Snap::new(profile).identity(identity);
            if let Some(age) = armed_age {
                let armed = if armed { Armed::Armed } else { Armed::Disarmed };
                snap = snap.armed(armed, age);
            }
            if let Some(age) = alt_age {
                snap = snap.alt(alt, age);
            }
            if let Some(age) = mode_age {
                let known = mode_profile
                    .mode_table()
                    .and_then(|table| table.by_name(name))
                    .filter(|_| decoded);
                let mode = known.map_or(
                    Mode::Unknown {
                        custom_mode: Some(99),
                    },
                    Mode::Known,
                );
                snap = snap.mode_value(mode, age);
            }
            if let Some(age) = pos_age {
                snap = snap.position_at(lat, 127.0, age);
            }
            if let Some(age) = hdg_age {
                snap = snap.heading(hdg, age);
            }
            if let Some(amsl) = home {
                snap = snap.home(amsl);
            }
            snap.build()
        },
    )
}

fn lat() -> impl Strategy<Value = Lat> {
    (-90.0..=90.0f64).prop_map(|value| Lat::new(value).unwrap())
}

fn lon() -> impl Strategy<Value = Lon> {
    (-180.0..=180.0f64).prop_map(|value| Lon::new(value).unwrap())
}

fn alt_m() -> impl Strategy<Value = AltM> {
    (0.1..500.0f64).prop_map(|value| AltM::new(value).unwrap())
}

fn motor() -> impl Strategy<Value = MotorNo> {
    (1..=8u8).prop_map(|value| MotorNo::new(value).unwrap())
}

fn command() -> impl Strategy<Value = Command> {
    prop_oneof![
        Just(Command::Arm),
        Just(Command::Disarm),
        (alt_m(), permit()).prop_map(|(alt_m, permit)| Command::Takeoff { alt_m, permit }),
        Just(Command::Land),
        Just(Command::Rtl),
        mode_name().prop_map(|name| Command::SetMode {
            mode: ModeName::new(name).unwrap()
        }),
        (0.1..30.0f64).prop_map(|mps| Command::ChangeSpeed {
            mps: Mps::new(mps).unwrap()
        }),
        Just(Command::Pause),
        Just(Command::Continue),
        any::<u16>().prop_map(|item| Command::MissionStart {
            first_item: ItemNo(item)
        }),
        any::<u16>().prop_map(|item| Command::SetCurrent { item: ItemNo(item) }),
        (lat(), lon(), alt_m(), permit()).prop_map(|(lat, lon, alt_m, permit)| Command::Goto {
            lat,
            lon,
            alt_m,
            permit
        }),
        (lat(), lon()).prop_map(|(lat, lon)| Command::LandHere { lat, lon }),
        (alt_m(), permit()).prop_map(|(alt_m, permit)| Command::ChangeAltitude { alt_m, permit }),
        prop_oneof![
            (0.0..=360.0f64).prop_map(|deg| YawTarget::Absolute(HeadingDeg::new(deg).unwrap())),
            (-360.0..=360.0f64).prop_map(|deg| YawTarget::Relative(TurnDeg::new(deg).unwrap())),
        ]
        .prop_map(|target| Command::SetYaw { target }),
        Just(Command::HoldYaw),
        Just(Command::Capture),
        ((-90.0..=90.0f64), (-180.0..=180.0f64)).prop_map(|(pitch, yaw)| Command::Gimbal {
            pitch: GimbalPitch::new(pitch).unwrap(),
            yaw: GimbalYaw::new(yaw).unwrap(),
        }),
        (lat(), lon()).prop_map(|(lat, lon)| Command::PointGimbalAt { lat, lon }),
        Just(Command::PointGimbalClear),
        Just(Command::StopTracking),
        (motor(), 0.1..=30.0f64, 0.1..=3.0f64).prop_map(|(motor, throttle, secs)| {
            Command::MotorTest {
                motor,
                throttle_pct: ThrottlePct::new(throttle).unwrap(),
                duration: TestSecs::new(secs).unwrap(),
            }
        }),
        prop::option::of(motor()).prop_map(|motor| Command::MotorStop { motor }),
    ]
}

fn permit() -> impl Strategy<Value = Option<Permit>> {
    prop::option::of(Just(Permit::new("2026-0142", None).unwrap()))
}

/// The altitude limit (spec C-9): any limit, unreadable settings, or not read.
fn ceiling() -> impl Strategy<Value = Ceiling> {
    prop_oneof![
        (1..=10_000u32).prop_map(|metres| Ceiling::Known(AglLimit::new(metres).unwrap())),
        Just(Ceiling::Unreadable),
        Just(Ceiling::NotRead),
    ]
}

fn fences() -> impl Strategy<Value = TestFences> {
    prop_oneof![
        Just(TestFences::NotLoaded),
        Just(TestFences::None),
        Just(TestFences::Blocks(fence("school"))),
        Just(TestFences::Clamps(
            Position {
                lat_deg: 37.5,
                lon_deg: 127.0
            },
            fence("river")
        )),
    ]
}

/// When validation runs, measured from the snapshot's `updated`: at once, around the 3 s staleness
/// edge, and long after the actor stopped publishing.
fn elapsed() -> impl Strategy<Value = Duration> {
    prop_oneof![
        Just(Duration::ZERO),
        Just(Duration::from_millis(2_999)),
        Just(Duration::from_secs(3)),
        Just(Duration::from_secs(3_600)),
        (0..20_000u64).prop_map(Duration::from_millis),
    ]
}

fn untrusted() -> impl Strategy<Value = ops_api::IdentityState> {
    prop_oneof![Just(conflict()), Just(restricted(vec![]))]
}

/// Whether `reason` comes from a command's parameters, which a per-verb preview cannot know.
fn from_parameters(verb: Verb, reason: &RejectReason) -> bool {
    matches!(
        (verb, reason),
        (
            Verb::SetMode,
            RejectReason::InvalidParam(ParamFault::UnknownMode)
        ) | (
            Verb::MotorStop,
            RejectReason::InvalidParam(ParamFault::MotorRequired)
        ) | (
            Verb::MissionStart,
            RejectReason::InvalidParam(ParamFault::FirstItemUnsupported)
        ) | (
            Verb::Goto | Verb::LandHere,
            RejectReason::GeofenceBlocked { .. }
        ) | (
            Verb::Takeoff | Verb::Goto | Verb::ChangeAltitude,
            RejectReason::AltitudeAboveLimit { .. } | RejectReason::AltitudeLimitUnknown
        )
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4_096))]

    #[test]
    fn availability_equals_validate(
        vehicle in snapshot(),
        command in command(),
        fences in fences(),
        ceiling in ceiling(),
        elapsed in elapsed(),
    ) {
        let now = vehicle.updated.mono + elapsed;
        let preview = availability(&vehicle, &fences, now);
        let issued = validate(&vehicle, &command, &fences, ceiling, now).map(drop);
        match preview.get(command.verb()) {
            Availability::Blocked(reason) => prop_assert_eq!(issued, Err(reason.clone())),
            Availability::Allowed => {
                if let Err(reason) = &issued {
                    prop_assert!(
                        from_parameters(command.verb(), reason),
                        "preview allows {:?} but issuing refuses with {:?}",
                        command,
                        reason
                    );
                }
            }
        }
    }

    #[test]
    fn untrusted_identity_allows_only_emergency_verbs(
        vehicle in snapshot(),
        identity in untrusted(),
        command in command(),
        fences in fences(),
        ceiling in ceiling(),
        elapsed in elapsed(),
    ) {
        let vehicle = ops_api::VehicleSnapshot { identity, ..vehicle };
        let now: Instant = vehicle.updated.mono + elapsed;
        let emergency = matches!(command.verb(), Verb::Rtl | Verb::Land | Verb::ChangeSpeed);
        let issued = validate(&vehicle, &command, &fences, ceiling, now).map(drop);
        if emergency {
            prop_assert_eq!(issued, Ok(()), "A-26 {:?}", command);
        } else {
            prop_assert_eq!(issued, Err(RejectReason::IdentityUnverified), "{:?}", command);
        }
        for (verb, shown) in availability(&vehicle, &fences, now).iter() {
            let allowed = matches!(verb, Verb::Rtl | Verb::Land | Verb::ChangeSpeed);
            prop_assert_eq!(shown == &Availability::Allowed, allowed, "{:?}", verb);
        }
    }
}

#[test]
fn every_verb_has_a_verdict() {
    let vehicle = Snap::flying().build();
    let preview = availability(&vehicle, &TestFences::None, vehicle.updated.mono);
    assert_eq!(preview.iter().count(), Verb::ALL.len());
}

#[tokio::test(start_paused = true)]
async fn published_availability_turns_with_time_alone() {
    use support::*;

    let rig = Rig::new();
    rig.identity(1, ops_api::IdentityState::Ok);
    rig.send(L1, 1, heartbeat(GUIDED, true));
    rig.send(L1, 1, position(375_000_000));
    settle().await;
    let vehicle = rig.vehicle(1);
    assert_eq!(
        vehicle.availability,
        availability(
            &vehicle,
            &ops_vehicle::Fences::NotLoaded,
            vehicle.updated.mono
        ),
        "the actor publishes the verdict of its own snapshot"
    );
    assert_eq!(
        vehicle.availability.get(Verb::HoldYaw),
        &Availability::Allowed
    );
    assert_eq!(
        vehicle.availability.get(Verb::Goto),
        &Availability::Blocked(RejectReason::GeofenceUnknown),
        "the rig's fence registry is unread"
    );
    assert_eq!(
        vehicle.availability.get(Verb::Disarm),
        &Availability::Blocked(RejectReason::Airborne)
    );

    advance(Duration::from_secs(3)).await;
    let vehicle = rig.vehicle(1);
    assert_eq!(
        vehicle.availability.get(Verb::HoldYaw),
        &Availability::Blocked(RejectReason::Stale(FieldGroup::Heading)),
        "a heading 3 s old is not current, with no new input"
    );
    assert_eq!(
        vehicle.availability.get(Verb::Disarm),
        &Availability::Blocked(RejectReason::Airborne),
        "a stale airborne still blocks disarm"
    );
}

/// Companion reports move position and heading staleness off every other crossing, so only the
/// actor's own wake for those fields can turn the preview.
#[tokio::test(start_paused = true)]
async fn published_availability_turns_when_companion_position_or_heading_ages() {
    use ops_api::{Heading, Velocity};
    use ops_vehicle::DecodedTelemetry;
    use support::*;

    let change_altitude = Verb::ChangeAltitude;
    let rig = Rig::new();
    rig.identity(1, ops_api::IdentityState::Ok);
    rig.send(L1, 1, heartbeat(GUIDED, true));
    rig.send(L1, 1, position(375_000_000));
    settle().await;
    let companion = |reading| {
        rig.fleet.companion(sysid(1), now(), vec![reading]).unwrap();
    };
    advance(Duration::from_secs(1)).await;
    companion(DecodedTelemetry::Heading(Heading { deg: 90.0 }));
    advance(Duration::from_secs(1)).await;
    companion(DecodedTelemetry::Position(Position {
        lat_deg: 37.5,
        lon_deg: 127.0,
    }));
    advance(Duration::from_millis(500)).await;
    companion(DecodedTelemetry::Velocity(Velocity {
        ground_mps: 0.0,
        climb_mps: 0.0,
    }));
    settle().await;

    advance(Duration::from_millis(1_000)).await;
    let vehicle = rig.vehicle(1);
    assert_eq!(
        vehicle.availability.get(Verb::HoldYaw),
        &Availability::Allowed
    );
    assert_eq!(
        vehicle.availability.get(change_altitude),
        &Availability::Allowed
    );

    advance(Duration::from_millis(1_000)).await;
    let vehicle = rig.vehicle(1);
    assert_eq!(
        vehicle.availability.get(Verb::HoldYaw),
        &Availability::Blocked(RejectReason::Stale(FieldGroup::Heading)),
        "the companion heading turned 3 s old with nothing else changing"
    );
    assert_eq!(
        vehicle.availability.get(change_altitude),
        &Availability::Allowed
    );

    advance(Duration::from_millis(700)).await;
    assert_eq!(
        rig.vehicle(1).availability.get(change_altitude),
        &Availability::Blocked(RejectReason::Stale(FieldGroup::Position)),
        "the companion position turned 3 s old before the companion went silent"
    );
}
