//! Spec appendix A rules that command validation enforces, through the public `validate` and
//! `availability`.

#[path = "appendix_a/a06.rs"]
mod a06;
#[path = "appendix_a/sequencers.rs"]
mod sequencers;
mod snapshot_builder;
#[path = "support/mod.rs"]
mod support;

use std::time::{Duration, Instant};

use ops_api::{
    AglLimit, Armed, ArmedBasis, Availability, FieldGroup, Fresh as Observed, LinkId, LinkState,
    ParamFault, Position, Priority, RejectReason, RouteSummary, Source, Stamp, VehicleSnapshot,
    Verb,
};
use ops_vehicle::{
    AltM, Ceiling, Command, FenceCheck, GimbalPitch, GimbalYaw, HeadingDeg, ItemNo, Lat, Lon,
    ModeName, MotorNo, Mps, TestSecs, ThrottlePct, TurnDeg, Validated, YawTarget, availability,
};
use simi_mavlink::{Mode, Profile};
use snapshot_builder::*;

use Age::{Fresh, Stale};

/// Validation under a limit no altitude here reaches, so only appendix A rules refuse. The
/// altitude limit (spec C-9) has its own tests in `command_altitude.rs`.
fn validate(
    vehicle: &VehicleSnapshot,
    command: &Command,
    fences: &dyn FenceCheck,
    now: Instant,
) -> Result<Validated, RejectReason> {
    let highest = AglLimit::new(10_000).expect("a limit above 0");
    ops_vehicle::validate(vehicle, command, fences, Ceiling::Known(highest), now)
}

fn check(vehicle: &VehicleSnapshot, command: &Command) -> Result<(), RejectReason> {
    check_with(vehicle, command, &TestFences::None)
}

fn check_with(
    vehicle: &VehicleSnapshot,
    command: &Command,
    fences: &TestFences,
) -> Result<(), RejectReason> {
    check_at(vehicle, command, fences, vehicle.updated.mono)
}

/// Validation at `now`, checked against the preview at the same instant.
fn check_at(
    vehicle: &VehicleSnapshot,
    command: &Command,
    fences: &TestFences,
    now: Instant,
) -> Result<(), RejectReason> {
    let verdict = validate(vehicle, command, fences, now).map(drop);
    if let Err(reason) = &verdict
        && !matches!(
            reason,
            RejectReason::InvalidParam(_) | RejectReason::GeofenceBlocked { .. }
        )
    {
        assert_eq!(
            availability(vehicle, fences, now).get(command.verb()),
            &Availability::Blocked(reason.clone()),
            "{command:?} preview disagrees with validation"
        );
    }
    verdict
}

fn alt(m: f64) -> AltM {
    AltM::new(m).unwrap()
}

fn goto() -> Command {
    Command::Goto {
        lat: Lat::new(37.51).unwrap(),
        lon: Lon::new(127.01).unwrap(),
        alt_m: alt(30.0),
        permit: None,
    }
}

fn land_here() -> Command {
    Command::LandHere {
        lat: Lat::new(37.51).unwrap(),
        lon: Lon::new(127.01).unwrap(),
    }
}

fn set_yaw() -> Command {
    Command::SetYaw {
        target: YawTarget::Absolute(HeadingDeg::new(180.0).unwrap()),
    }
}

fn set_mode(name: &str) -> Command {
    Command::SetMode {
        mode: ModeName::new(name).unwrap(),
    }
}

fn airborne_only() -> [Command; 5] {
    [
        goto(),
        land_here(),
        Command::ChangeAltitude {
            alt_m: alt(40.0),
            permit: None,
        },
        set_yaw(),
        Command::HoldYaw,
    ]
}

fn motor_test() -> Command {
    Command::MotorTest {
        motor: MotorNo::new(1).unwrap(),
        throttle_pct: ThrottlePct::new(10.0).unwrap(),
        duration: TestSecs::new(2.0).unwrap(),
    }
}

fn emergency() -> Vec<Command> {
    vec![
        set_mode("RTL"),
        set_mode("LOITER"),
        Command::ChangeSpeed {
            mps: Mps::new(5.0).unwrap(),
        },
        Command::Rtl,
        Command::Land,
        Command::Pause,
        Command::Continue,
    ]
}

#[test]
fn a01_disarm_blocked_when_airborne() {
    let flying = Snap::flying().build();
    assert_eq!(
        check(&flying, &Command::Disarm),
        Err(RejectReason::Airborne)
    );

    let just_above = Snap::flying().alt(1.01, Fresh).build();
    assert_eq!(
        check(&just_above, &Command::Disarm),
        Err(RejectReason::Airborne)
    );

    let at_threshold = Snap::flying().alt(1.0, Fresh).build();
    assert_eq!(
        check(&at_threshold, &Command::Disarm),
        Ok(()),
        "1.0 m is the ground"
    );

    let disarmed = Snap::new(ARDUCOPTER)
        .armed(Armed::Disarmed, Fresh)
        .alt(0.0, Fresh)
        .build();
    assert_eq!(
        check(&disarmed, &Command::Disarm),
        Err(RejectReason::AlreadyDisarmed)
    );
}

#[test]
fn a01_disarm_allowed_when_altitude_unknown() {
    let altitude_unknown = Snap::flying().alt_unknown().build();
    assert_eq!(check(&altitude_unknown, &Command::Disarm), Ok(()));

    let armed_unknown = Snap::flying().armed_unknown().build();
    assert_eq!(
        check(&armed_unknown, &Command::Disarm),
        Ok(()),
        "the vehicle's own landed check decides"
    );

    let nothing = Snap::new(Profile::Unresolved).build();
    assert_eq!(check(&nothing, &Command::Disarm), Ok(()));
}

#[test]
fn a02_stale_armed_does_not_block_arm_disarm() {
    let armed_now = Snap::new(ARDUCOPTER).armed(Armed::Armed, Fresh).build();
    assert_eq!(
        check(&armed_now, &Command::Arm),
        Err(RejectReason::AlreadyArmed)
    );
    let armed_before = Snap::new(ARDUCOPTER).armed(Armed::Armed, Stale).build();
    assert_eq!(check(&armed_before, &Command::Arm), Ok(()));

    let disarmed_before = Snap::new(ARDUCOPTER)
        .armed(Armed::Disarmed, Stale)
        .alt(0.0, Stale)
        .build();
    assert_eq!(check(&disarmed_before, &Command::Disarm), Ok(()));
}

#[test]
fn a02_stale_airborne_still_blocks_disarm() {
    let last_seen_flying = Snap::new(ARDUCOPTER)
        .armed(Armed::Armed, Stale)
        .alt(20.0, Stale)
        .build();
    assert_eq!(
        check(&last_seen_flying, &Command::Disarm),
        Err(RejectReason::Airborne)
    );

    let altitude_old = Snap::flying().alt(20.0, Stale).build();
    assert_eq!(
        check(&altitude_old, &Command::Disarm),
        Err(RejectReason::Airborne)
    );
}

#[test]
fn a03_airborne_only_verbs_rejected_on_ground() {
    let cases = [
        (
            "seen disarmed",
            Snap::flying().armed(Armed::Disarmed, Fresh),
            Err(RejectReason::Disarmed),
        ),
        (
            "armed on the ground",
            Snap::flying().alt(0.3, Fresh),
            Err(RejectReason::NotAirborne),
        ),
        (
            "armed at the threshold",
            Snap::flying().alt(1.0, Fresh),
            Err(RejectReason::NotAirborne),
        ),
        (
            "armed never seen, low",
            Snap::flying().armed_unknown().alt(0.3, Fresh),
            Err(RejectReason::Unknown(FieldGroup::Armed)),
        ),
        (
            "armed never seen, high",
            Snap::flying().armed_unknown(),
            Err(RejectReason::Unknown(FieldGroup::Armed)),
        ),
        (
            "armed stale",
            Snap::flying().armed(Armed::Disarmed, Stale),
            Ok(()),
        ),
        (
            "armed, altitude unknown",
            Snap::flying().alt_unknown(),
            Ok(()),
        ),
        (
            "armed, altitude stale and low",
            Snap::flying().alt(0.3, Stale),
            Ok(()),
        ),
        ("flying", Snap::flying(), Ok(())),
    ];
    for (case, snap, expected) in cases {
        let vehicle = snap.build();
        for command in airborne_only() {
            assert_eq!(check(&vehicle, &command), expected, "{case}: {command:?}");
        }
    }
}

#[test]
fn a04_observation_verbs_rejected_when_basis_stale() {
    let change_altitude = Command::ChangeAltitude {
        alt_m: alt(40.0),
        permit: None,
    };

    let position_old = Snap::flying().position(Stale).build();
    for command in [change_altitude.clone(), land_here()] {
        assert_eq!(
            check(&position_old, &command),
            Err(RejectReason::Stale(FieldGroup::Position)),
            "{command:?}"
        );
    }
    assert_eq!(
        check(&position_old, &Command::HoldYaw),
        Ok(()),
        "hold_yaw carries the heading, not the position"
    );

    let position_never = Snap::flying().position_unknown().build();
    for command in [change_altitude.clone(), land_here()] {
        assert_eq!(
            check(&position_never, &command),
            Err(RejectReason::Unknown(FieldGroup::Position)),
            "{command:?}"
        );
    }

    let position_nan = Snap::flying().position_at(f64::NAN, 127.0, Fresh).build();
    assert_eq!(
        check(&position_nan, &change_altitude),
        Err(RejectReason::Unknown(FieldGroup::Position))
    );

    let heading_old = Snap::flying().heading(90.0, Stale).build();
    assert_eq!(
        check(&heading_old, &Command::HoldYaw),
        Err(RejectReason::Stale(FieldGroup::Heading))
    );
    assert_eq!(check(&heading_old, &change_altitude), Ok(()));

    let heading_never = Snap::flying().heading_unknown().build();
    assert_eq!(
        check(&heading_never, &Command::HoldYaw),
        Err(RejectReason::Unknown(FieldGroup::Heading))
    );

    for meaningless in [f64::NAN, -1.0, 360.5] {
        let vehicle = Snap::flying().heading(meaningless, Fresh).build();
        assert_eq!(
            check(&vehicle, &Command::HoldYaw),
            Err(RejectReason::Unknown(FieldGroup::Heading)),
            "{meaningless}"
        );
    }
}

#[test]
fn unsupported_vehicle_refuses_mode_verbs_and_uploads() {
    let unsupported = RejectReason::VehicleUnsupported { mav_type: 1 };
    let plane = Snap::flying()
        .profile(FIXED_WING)
        .mode_value(
            Mode::Unknown {
                custom_mode: Some(10),
            },
            Fresh,
        )
        .home(30.0)
        .build();
    for command in [
        set_mode("AUTO"),
        set_mode("RTL"),
        Command::Pause,
        Command::Continue,
        Command::Takeoff {
            alt_m: alt(10.0),
            permit: None,
        },
        goto(),
        land_here(),
        Command::ChangeAltitude {
            alt_m: alt(40.0),
            permit: None,
        },
        set_yaw(),
        Command::HoldYaw,
    ] {
        assert_eq!(
            check(&plane, &command),
            Err(unsupported.clone()),
            "{command:?}"
        );
    }
    for command in [Command::Land, Command::Rtl] {
        assert_eq!(
            check(&plane, &command),
            Ok(()),
            "{command:?} never looks at the airframe, so a plane can still be brought down"
        );
    }
    assert_eq!(
        simi_mavlink::MissionCodec::for_vehicle(FIXED_WING, None),
        Err(simi_mavlink::CodecError::VehicleUnsupported { mav_type: 1 }),
        "no mission or fence codec exists for a plane"
    );
}

#[test]
fn a07_profile_unresolved_rejects_all_mode_verbs() {
    let unresolved = Snap::flying().profile(Profile::Unresolved).build();
    for command in [
        set_mode("GUIDED"),
        Command::Pause,
        Command::Continue,
        Command::Takeoff {
            alt_m: alt(10.0),
            permit: None,
        },
        goto(),
        land_here(),
        Command::ChangeAltitude {
            alt_m: alt(40.0),
            permit: None,
        },
    ] {
        assert_eq!(
            check(&unresolved, &command),
            Err(RejectReason::ProfileUnresolved),
            "{command:?}"
        );
    }

    let on_stand = Snap::new(Profile::Unresolved)
        .armed(Armed::Armed, Fresh)
        .alt(0.0, Fresh)
        .build();
    for command in [
        Command::Disarm,
        Command::Land,
        Command::Rtl,
        Command::ChangeSpeed {
            mps: Mps::new(3.0).unwrap(),
        },
    ] {
        assert_eq!(
            check(&on_stand, &command),
            Ok(()),
            "{command:?} is an emergency verb"
        );
    }
    for command in [
        Command::Arm,
        Command::MissionStart {
            first_item: ItemNo(0),
        },
        Command::SetCurrent { item: ItemNo(2) },
        Command::Capture,
        Command::Gimbal {
            pitch: GimbalPitch::new(-45.0).unwrap(),
            yaw: GimbalYaw::new(0.0).unwrap(),
        },
    ] {
        assert_eq!(
            check(&on_stand, &command),
            Err(RejectReason::ProfileUnresolved),
            "{command:?} waits until the vehicle is known to be a multirotor"
        );
    }

    assert_eq!(
        check(&Snap::flying().build(), &set_mode("NOT_A_MODE")),
        Err(RejectReason::InvalidParam(ParamFault::UnknownMode))
    );
}

/// Spec A-7, decision 2026-12-09. Each verb's preview on a fixed-wing (`Unsupported`) and on a
/// vehicle whose profile is unresolved. A known multirotor is never refused for its profile.
#[test]
fn a07_only_emergency_verbs_reach_a_vehicle_that_is_not_a_known_multirotor() {
    use Availability::{Allowed, Blocked};
    use Verb::*;
    let unsupported = || Blocked(RejectReason::VehicleUnsupported { mav_type: 1 });
    let unresolved = || Blocked(RejectReason::ProfileUnresolved);
    let no_motors = || Blocked(RejectReason::FirmwareUnsupported);
    let table: [(Verb, Availability, Availability); 23] = [
        (Arm, unsupported(), unresolved()),
        (Disarm, Allowed, Allowed),
        (Takeoff, unsupported(), unresolved()),
        (Land, Allowed, Allowed),
        (Rtl, Allowed, Allowed),
        (SetMode, unsupported(), unresolved()),
        (ChangeSpeed, Allowed, Allowed),
        (Pause, unsupported(), unresolved()),
        (Continue, unsupported(), unresolved()),
        (MissionStart, unsupported(), unresolved()),
        (SetCurrent, unsupported(), unresolved()),
        (Goto, unsupported(), unresolved()),
        (LandHere, unsupported(), unresolved()),
        (ChangeAltitude, unsupported(), unresolved()),
        (SetYaw, unsupported(), unresolved()),
        (HoldYaw, unsupported(), unresolved()),
        (Capture, unsupported(), unresolved()),
        (Gimbal, unsupported(), unresolved()),
        (PointGimbalAt, unsupported(), unresolved()),
        (PointGimbalClear, unsupported(), unresolved()),
        (StopTracking, unsupported(), unresolved()),
        (MotorTest, unsupported(), no_motors()),
        (MotorStop, unsupported(), no_motors()),
    ];
    assert_eq!(
        table.iter().map(|(verb, ..)| *verb).collect::<Vec<_>>(),
        Verb::ALL,
        "one row per verb, in order"
    );

    let preview = |profile| {
        let vehicle = Snap::new(profile)
            .armed(Armed::Armed, Fresh)
            .alt(0.0, Fresh)
            .mode(ARDUCOPTER, "GUIDED", Fresh)
            .position(Fresh)
            .heading(90.0, Fresh)
            .home(30.0)
            .build();
        availability(&vehicle, &TestFences::None, vehicle.updated.mono)
    };
    let plane = preview(FIXED_WING);
    let unknown = preview(Profile::Unresolved);
    for (verb, on_plane, on_unknown) in &table {
        assert_eq!(plane.get(*verb), on_plane, "fixed-wing: {verb:?}");
        assert_eq!(unknown.get(*verb), on_unknown, "unresolved: {verb:?}");
    }
    for profile in [ARDUCOPTER, PX4] {
        let multirotor = preview(profile);
        for verb in Verb::ALL {
            assert!(
                !matches!(
                    multirotor.get(*verb),
                    Blocked(
                        RejectReason::VehicleUnsupported { .. } | RejectReason::ProfileUnresolved
                    )
                ),
                "{profile:?}: {verb:?} is refused for the profile"
            );
        }
    }
}

#[test]
fn a07_px4_goto_requires_home_amsl() {
    let px4 = || Snap::flying().profile(PX4).mode(PX4, "OFFBOARD", Fresh);
    let needs_home = [
        goto(),
        land_here(),
        Command::Takeoff {
            alt_m: alt(10.0),
            permit: None,
        },
        Command::ChangeAltitude {
            alt_m: alt(40.0),
            permit: None,
        },
    ];
    for vehicle in [px4().build(), px4().home(f64::NAN).build()] {
        for command in &needs_home {
            assert_eq!(
                check(&vehicle, command),
                Err(RejectReason::HomeUnknown),
                "{command:?}"
            );
        }
    }
    let with_home = px4().home(38.0).build();
    for command in &needs_home {
        assert_eq!(check(&with_home, command), Ok(()), "{command:?}");
    }
    assert_eq!(
        check(&Snap::flying().build(), &goto()),
        Ok(()),
        "ArduPilot takes altitude above home and needs no home"
    );
}

#[test]
fn a08_ardupilot_takeoff_guided_only() {
    let takeoff = Command::Takeoff {
        alt_m: alt(10.0),
        permit: None,
    };
    let ready = || {
        Snap::new(ARDUCOPTER)
            .armed(Armed::Armed, Fresh)
            .alt(0.0, Fresh)
    };

    let loiter = ready().mode(ARDUCOPTER, "LOITER", Fresh).build();
    assert_eq!(check(&loiter, &takeoff), Err(RejectReason::ModeNotGuided));

    let guided = ready().mode(ARDUCOPTER, "GUIDED", Fresh).build();
    assert_eq!(check(&guided, &takeoff), Ok(()));

    let loiter_old = ready().mode(ARDUCOPTER, "LOITER", Stale).build();
    assert_eq!(check(&loiter_old, &takeoff), Ok(()));

    let mode_undecoded = ready()
        .mode_value(
            Mode::Unknown {
                custom_mode: Some(99),
            },
            Fresh,
        )
        .build();
    assert_eq!(check(&mode_undecoded, &takeoff), Ok(()));

    let px4_posctl = Snap::new(PX4)
        .armed(Armed::Armed, Fresh)
        .home(38.0)
        .mode(PX4, "POSCTL", Fresh)
        .build();
    assert_eq!(
        check(&px4_posctl, &takeoff),
        Ok(()),
        "PX4 switches to takeoff by itself"
    );

    let armed_unknown = Snap::new(ARDUCOPTER)
        .mode(ARDUCOPTER, "GUIDED", Fresh)
        .build();
    assert_eq!(check(&armed_unknown, &takeoff), Ok(()));

    assert_eq!(
        check(&Snap::flying().build(), &takeoff),
        Ok(()),
        "takeoff in the air is not blocked"
    );
}

#[test]
fn a08_takeoff_rejected_when_disarmed() {
    let takeoff = Command::Takeoff {
        alt_m: alt(10.0),
        permit: None,
    };
    for profile in [ARDUCOPTER, PX4] {
        let disarmed = Snap::new(profile)
            .armed(Armed::Disarmed, Fresh)
            .home(38.0)
            .build();
        assert_eq!(
            check(&disarmed, &takeoff),
            Err(RejectReason::Disarmed),
            "{profile:?}"
        );
        let disarmed_before = Snap::new(profile)
            .armed(Armed::Disarmed, Stale)
            .home(38.0)
            .build();
        assert_eq!(check(&disarmed_before, &takeoff), Ok(()), "{profile:?}");
    }
}

#[test]
fn a09_yaw_verbs_ardupilot_guided_only() {
    let turn = Command::SetYaw {
        target: YawTarget::Relative(TurnDeg::new(-90.0).unwrap()),
    };
    for command in [set_yaw(), turn, Command::HoldYaw] {
        let px4 = Snap::flying().profile(PX4).home(38.0).build();
        assert_eq!(
            check(&px4, &command),
            Err(RejectReason::FirmwareUnsupported),
            "{command:?}"
        );
        let unresolved = Snap::flying().profile(Profile::Unresolved).build();
        assert_eq!(
            check(&unresolved, &command),
            Err(RejectReason::ProfileUnresolved),
            "{command:?}"
        );
        let loiter = Snap::flying().mode(ARDUCOPTER, "LOITER", Fresh).build();
        assert_eq!(
            check(&loiter, &command),
            Err(RejectReason::ModeNotGuided),
            "{command:?}"
        );
        let loiter_old = Snap::flying().mode(ARDUCOPTER, "LOITER", Stale).build();
        assert_eq!(check(&loiter_old, &command), Ok(()), "{command:?}");
        assert_eq!(
            check(&Snap::flying().build(), &command),
            Ok(()),
            "{command:?}"
        );
    }
    assert!(
        HeadingDeg::new(-1.0).is_err(),
        "an absolute heading is 0 or more"
    );
    assert!(TurnDeg::new(360.5).is_err());
    assert!(TurnDeg::new(f64::NAN).is_err());
}

#[test]
fn a10_motor_test_limits_and_disarmed() {
    assert!(ThrottlePct::new(30.0).is_ok());
    for bad in [0.0, -1.0, 30.01, f64::NAN, f64::INFINITY] {
        assert!(ThrottlePct::new(bad).is_err(), "throttle {bad}");
    }
    assert!(TestSecs::new(3.0).is_ok());
    for bad in [0.0, 3.01, f64::NAN] {
        assert!(TestSecs::new(bad).is_err(), "duration {bad}");
    }
    assert!(MotorNo::new(0).is_err());

    let test = motor_test();
    for profile in [ARDUCOPTER, PX4] {
        let disarmed = Snap::new(profile).armed(Armed::Disarmed, Fresh).build();
        assert_eq!(check(&disarmed, &test), Ok(()), "{profile:?}");
        let armed = Snap::new(profile).armed(Armed::Armed, Fresh).build();
        assert_eq!(
            check(&armed, &test),
            Err(RejectReason::ArmedForMotorTest),
            "{profile:?}"
        );
        let disarmed_before = Snap::new(profile).armed(Armed::Disarmed, Stale).build();
        assert_eq!(
            check(&disarmed_before, &test),
            Err(RejectReason::Stale(FieldGroup::Armed)),
            "{profile:?}"
        );
        let never = Snap::new(profile).build();
        assert_eq!(
            check(&never, &test),
            Err(RejectReason::Unknown(FieldGroup::Armed)),
            "{profile:?}"
        );
    }
    let unresolved = Snap::new(Profile::Unresolved)
        .armed(Armed::Disarmed, Fresh)
        .build();
    assert_eq!(
        check(&unresolved, &test),
        Err(RejectReason::FirmwareUnsupported)
    );
    let plane = Snap::new(FIXED_WING).armed(Armed::Disarmed, Fresh).build();
    assert_eq!(
        check(&plane, &test),
        Err(RejectReason::VehicleUnsupported { mav_type: 1 })
    );
}

#[test]
fn a10_motor_stop_unconditional() {
    let lost = LinkState::Lost {
        since: Stamp::now(),
        last_route: RouteSummary {
            link: LinkId::new(1),
            autopilot_component: 1,
            priority: Priority(10),
            signed: false,
        },
    };
    let states = || {
        [
            Snap::flying(),
            Snap::flying().armed(Armed::Armed, Stale).alt(20.0, Stale),
            Snap::flying().armed_unknown(),
            Snap::new(ARDUCOPTER),
            Snap::new(ARDUCOPTER).armed(Armed::Disarmed, Fresh),
            Snap::flying().link(lost),
        ]
    };
    let stop_one = Command::MotorStop {
        motor: Some(MotorNo::new(2).unwrap()),
    };
    let stop_all = Command::MotorStop { motor: None };
    for snap in states() {
        let ardupilot = snap.clone().build();
        assert_eq!(check(&ardupilot, &stop_all), Ok(()));
        assert_eq!(check(&ardupilot, &stop_one), Ok(()));
        let px4 = snap.profile(PX4).build();
        assert_eq!(check(&px4, &stop_one), Ok(()));
        assert_eq!(
            check(&px4, &stop_all),
            Err(RejectReason::InvalidParam(ParamFault::MotorRequired)),
            "PX4 has no all-motors stop"
        );
    }
    let unresolved = Snap::flying().profile(Profile::Unresolved).build();
    assert_eq!(
        check(&unresolved, &stop_one),
        Err(RejectReason::FirmwareUnsupported)
    );
    let plane = Snap::flying().profile(FIXED_WING).build();
    for stop in [stop_one, stop_all] {
        assert_eq!(
            check(&plane, &stop),
            Err(RejectReason::VehicleUnsupported { mav_type: 1 }),
            "{stop:?}"
        );
    }
}

#[test]
fn a11_mission_start_rejected_when_disarmed() {
    let start = Command::MissionStart {
        first_item: ItemNo(0),
    };
    let disarmed = Snap::new(ARDUCOPTER).armed(Armed::Disarmed, Fresh).build();
    assert_eq!(check(&disarmed, &start), Err(RejectReason::Disarmed));

    for (case, vehicle) in [
        (
            "disarmed before",
            Snap::new(ARDUCOPTER)
                .armed(Armed::Disarmed, Stale)
                .mode(ARDUCOPTER, "LOITER", Fresh),
        ),
        (
            "armed unknown",
            Snap::new(ARDUCOPTER).mode(ARDUCOPTER, "LOITER", Fresh),
        ),
        (
            "armed in LOITER",
            Snap::new(ARDUCOPTER)
                .armed(Armed::Armed, Fresh)
                .mode(ARDUCOPTER, "LOITER", Fresh),
        ),
    ] {
        assert_eq!(check(&vehicle.build(), &start), Ok(()), "{case}");
    }
}

fn start(first_item: u16) -> Command {
    Command::MissionStart {
        first_item: ItemNo(first_item),
    }
}

fn mode_row(profile: Profile, name: &str) -> &'static simi_mavlink::FlightMode {
    profile.mode_table().unwrap().by_name(name).unwrap()
}

/// #125, S3. ArduCopter goes to a later item only while MIS_RESTART is 0, which may change after
/// the safety check reads it (#136), so it takes only its first item. The preview is per verb and
/// stays allowed.
#[test]
fn a11_ardupilot_refuses_a_start_past_the_first_item() {
    let paused = Snap::flying().mode(ARDUCOPTER, "BRAKE", Fresh).build();
    for first_item in [0, 1] {
        assert_eq!(check(&paused, &start(first_item)), Ok(()), "{first_item}");
    }
    for first_item in [2, 3, u16::MAX] {
        assert_eq!(
            check(&paused, &start(first_item)),
            Err(RejectReason::InvalidParam(ParamFault::FirstItemUnsupported)),
            "{first_item}"
        );
    }
    assert_eq!(
        availability(&paused, &TestFences::None, paused.updated.mono).get(Verb::MissionStart),
        &Availability::Allowed
    );
    let px4 = Snap::flying()
        .profile(PX4)
        .mode(PX4, "LOITER", Fresh)
        .build();
    assert_eq!(check(&px4, &start(3)), Ok(()), "PX4 takes any item");
}

/// #125, S8, S44, S45, S46, S49. A start's first frame restarts a mission the vehicle flies now,
/// so no mission_start goes to a vehicle in its mission mode. A fresh disarm refuses first.
/// #126 G3: PX4 v1.18 in RTL with RTL_TYPE 1 flies the mission's items to its landing and follows
/// MISSION_SET_CURRENT there, so PX4 RTL counts as a mission mode whatever RTL_TYPE is.
#[test]
fn a11_mission_start_refused_in_the_mission_mode() {
    for (profile, name) in [
        (ARDUCOPTER, "AUTO"),
        (ARDUCOPTER, "AUTO_RTL"),
        (PX4, "MISSION"),
        (PX4, "RTL"),
    ] {
        let flying = Snap::flying().profile(profile).mode(profile, name, Fresh);
        assert_eq!(
            check(&flying.clone().build(), &start(0)),
            Err(RejectReason::InMissionMode {
                mode: mode_row(profile, name)
            }),
            "{profile:?} {name}"
        );
        assert_eq!(
            check(
                &flying.armed(Armed::Disarmed, Fresh).alt(0.0, Fresh).build(),
                &start(0)
            ),
            Err(RejectReason::Disarmed),
            "{profile:?} {name} seen disarmed"
        );
    }
    for (profile, names) in [
        (
            ARDUCOPTER,
            &[
                "BRAKE", "LOITER", "GUIDED", "RTL", "LAND", "CIRCLE", "FOLLOW", "ZIGZAG",
            ][..],
        ),
        (PX4, &["LOITER", "POSCTL", "LAND", "TAKEOFF"][..]),
    ] {
        for name in names {
            let vehicle = Snap::flying()
                .profile(profile)
                .mode(profile, name, Fresh)
                .build();
            assert_eq!(
                check(&vehicle, &start(0)),
                Ok(()),
                "{profile:?} {name} flies no mission"
            );
        }
    }
}

/// #125, S47, S48. Whether the vehicle flies its mission is known only from a fresh mode in the
/// table, so a stale or unknown mode refuses. The edge is 3 s, as for every observation. ArduPilot
/// lets a stale armed pass, so a snapshot nobody refreshed is refused for its mode.
#[test]
fn a11_mission_start_needs_a_fresh_mode() {
    let paused = Snap::flying().mode(ARDUCOPTER, "BRAKE", Fresh).build();
    let taken = paused.updated.mono;
    for (age, expected) in [
        (Duration::from_millis(2_999), Ok(())),
        (
            Duration::from_secs(3),
            Err(RejectReason::Stale(FieldGroup::Mode)),
        ),
        (
            Duration::from_secs(3_600),
            Err(RejectReason::Stale(FieldGroup::Mode)),
        ),
    ] {
        assert_eq!(
            check_at(&paused, &start(0), &TestFences::None, taken + age),
            expected,
            "BRAKE {age:?} old"
        );
    }
    for (profile, name) in [(ARDUCOPTER, "BRAKE"), (PX4, "LOITER")] {
        let stale_mode = Snap::flying()
            .profile(profile)
            .mode(profile, name, Stale)
            .build();
        assert_eq!(
            check(&stale_mode, &start(0)),
            Err(RejectReason::Stale(FieldGroup::Mode)),
            "{profile:?}: armed fresh, mode stale"
        );
        for (case, mode) in [
            (
                "not in the table",
                Some(Mode::Unknown {
                    custom_mode: Some(12),
                }),
            ),
            (
                "no custom mode flag",
                Some(Mode::Unknown { custom_mode: None }),
            ),
            ("never seen", None),
        ] {
            let mut vehicle = Snap::new(profile)
                .armed(Armed::Armed, Fresh)
                .alt(20.0, Fresh)
                .position(Fresh);
            if let Some(mode) = mode {
                vehicle = vehicle.mode_value(mode, Fresh);
            }
            assert_eq!(
                check(&vehicle.build(), &start(0)),
                Err(RejectReason::Unknown(FieldGroup::Mode)),
                "{profile:?}: {case}"
            );
        }
    }
}

/// #125, S51. The preview shows the mission mode refusal, and the actor publishes the stale mode
/// once 3 s pass with no heartbeat, with no new frame and no timer of its own.
#[tokio::test(start_paused = true)]
async fn a11_mission_start_preview_follows_the_mode() {
    let auto = Snap::flying().mode(ARDUCOPTER, "AUTO", Fresh).build();
    let at = auto.updated.mono;
    assert_eq!(
        availability(&auto, &TestFences::None, at).get(Verb::MissionStart),
        &Availability::Blocked(RejectReason::InMissionMode {
            mode: mode_row(ARDUCOPTER, "AUTO")
        })
    );
    assert_eq!(
        availability(&auto, &TestFences::None, at + Duration::from_secs(3)).get(Verb::MissionStart),
        &Availability::Blocked(RejectReason::Stale(FieldGroup::Mode))
    );
    let paused = Snap::flying().mode(ARDUCOPTER, "BRAKE", Fresh).build();
    assert_eq!(
        availability(&paused, &TestFences::None, paused.updated.mono).get(Verb::MissionStart),
        &Availability::Allowed
    );

    let rig = support::Rig::new();
    rig.identity(1, ops_api::IdentityState::Ok);
    rig.send(support::L1, 1, support::heartbeat(17, true));
    support::settle().await;
    assert_eq!(
        rig.vehicle(1).availability.get(Verb::MissionStart),
        &Availability::Allowed,
        "seen in BRAKE just now"
    );
    support::advance(Duration::from_secs(3)).await;
    assert_eq!(
        rig.vehicle(1).availability.get(Verb::MissionStart),
        &Availability::Blocked(RejectReason::Stale(FieldGroup::Mode)),
        "the published snapshot turns once the mode is 3 s old"
    );
}

/// A PX4 vehicle 20 m up in a fresh POSCTL, its armed state as `armed` says.
fn px4_posctl(armed: Option<(Armed, Age)>) -> VehicleSnapshot {
    let vehicle = Snap::new(PX4)
        .alt(20.0, Fresh)
        .position(Fresh)
        .mode(PX4, "POSCTL", Fresh);
    match armed {
        Some((armed, age)) => vehicle.armed(armed, age),
        None => vehicle.armed_unknown(),
    }
    .build()
}

/// #126 M1, M3, M4, M6, I2. PX4 arms on MISSION_START, so a PX4 start goes only while the vehicle
/// is seen armed just now. Seen disarmed, armed seen 3 s ago or more whatever it was, and armed
/// never seen all refuse, and the preview shows the same.
#[test]
fn a11_px4_mission_start_needs_fresh_armed() {
    for (case, armed, expected) in [
        ("seen armed just now", Some((Armed::Armed, Fresh)), Ok(())),
        (
            "seen disarmed just now",
            Some((Armed::Disarmed, Fresh)),
            Err(RejectReason::Disarmed),
        ),
        (
            "last seen armed, stale",
            Some((Armed::Armed, Stale)),
            Err(RejectReason::Stale(FieldGroup::Armed)),
        ),
        (
            "last seen disarmed, stale",
            Some((Armed::Disarmed, Stale)),
            Err(RejectReason::Stale(FieldGroup::Armed)),
        ),
        (
            "armed never seen",
            None,
            Err(RejectReason::Unknown(FieldGroup::Armed)),
        ),
    ] {
        for first_item in [0, 3] {
            assert_eq!(
                check(&px4_posctl(armed), &start(first_item)),
                expected,
                "{case}, first_item {first_item}"
            );
        }
    }
}

/// #126 M7. A PX4 armed observation 2.999 s old passes; at 3.000 s it is stale.
#[test]
fn a11_px4_mission_start_freshness_boundary() {
    let vehicle = px4_posctl(Some((Armed::Armed, Fresh)));
    let seen = vehicle.updated.mono;
    for (age, expected) in [
        (Duration::from_millis(2_999), Ok(())),
        (
            Duration::from_secs(3),
            Err(RejectReason::Stale(FieldGroup::Armed)),
        ),
    ] {
        assert_eq!(
            check_at(&vehicle, &start(0), &TestFences::None, seen + age),
            expected,
            "armed {age:?} old"
        );
    }
}

/// #126 M8. A snapshot nobody refreshed for an hour is judged at the time of the issue, so its
/// armed is stale.
#[test]
fn a11_px4_hour_old_snapshot_refuses_mission_start() {
    let vehicle = px4_posctl(Some((Armed::Armed, Fresh)));
    assert_eq!(check(&vehicle, &start(0)), Ok(()), "when taken");
    assert_eq!(
        check_at(
            &vehicle,
            &start(0),
            &TestFences::None,
            vehicle.updated.mono + Duration::from_secs(3_600)
        ),
        Err(RejectReason::Stale(FieldGroup::Armed))
    );
}

/// #126 M9, I5. The preview of a PX4 start is the issue's verdict. The same observations on
/// ArduCopter keep its rule: a stale armed passes there.
#[test]
fn a11_px4_preview_matches_issue() {
    let stale_armed = |profile, mode| {
        Snap::new(profile)
            .armed(Armed::Armed, Stale)
            .alt(20.0, Fresh)
            .position(Fresh)
            .mode(profile, mode, Fresh)
            .build()
    };
    let px4 = stale_armed(PX4, "LOITER");
    let stale = RejectReason::Stale(FieldGroup::Armed);
    assert_eq!(check(&px4, &start(0)), Err(stale.clone()));
    assert_eq!(
        availability(&px4, &TestFences::None, px4.updated.mono).get(Verb::MissionStart),
        &Availability::Blocked(stale)
    );
    let arducopter = stale_armed(ARDUCOPTER, "LOITER");
    assert_eq!(check(&arducopter, &start(0)), Ok(()));
    assert_eq!(
        availability(&arducopter, &TestFences::None, arducopter.updated.mono)
            .get(Verb::MissionStart),
        &Availability::Allowed
    );
}

/// #126 M29, M2. While the companion computer leads the telemetry, the armed state is not the
/// autopilot's HEARTBEAT, so a PX4 start is refused as armed unknown whatever it says. While
/// MAVLink leads, an armed state the server knows from the arm's clean ACK counts.
#[test]
fn a11_px4_companion_armed_never_starts() {
    for armed in [Armed::Armed, Armed::Disarmed] {
        let mut companion = px4_posctl(Some((armed, Fresh)));
        companion.source.current = Source::Companion;
        assert_eq!(
            check(&companion, &start(0)),
            Err(RejectReason::Unknown(FieldGroup::Armed)),
            "companion reports {armed:?}"
        );
    }
    let mut acked = px4_posctl(None);
    acked.armed = Observed::observed((Armed::Armed, ArmedBasis::CommandAck), acked.updated);
    assert_eq!(acked.source.current, Source::Mavlink);
    assert_eq!(check(&acked, &start(0)), Ok(()), "armed from the arm's ACK");
}

/// #126 M40, I3. The armed rule comes before the mission mode rule, so a stale armed is the reason
/// even in a fresh MISSION.
#[test]
fn a11_px4_armed_is_judged_before_the_mission_mode() {
    let vehicle = Snap::new(PX4)
        .armed(Armed::Armed, Stale)
        .alt(20.0, Fresh)
        .position(Fresh)
        .mode(PX4, "MISSION", Fresh)
        .build();
    assert_eq!(
        check(&vehicle, &start(0)),
        Err(RejectReason::Stale(FieldGroup::Armed))
    );
}

#[test]
fn a26_emergency_verbs_never_blocked_airborne() {
    let states = [
        ("flying", Snap::flying()),
        (
            "low and armed",
            Snap::flying()
                .alt(0.5, Fresh)
                .mode(ARDUCOPTER, "AUTO", Fresh),
        ),
        (
            "everything stale",
            Snap::flying()
                .armed(Armed::Armed, Stale)
                .alt(20.0, Stale)
                .mode(ARDUCOPTER, "AUTO", Stale)
                .position(Stale)
                .heading(90.0, Stale),
        ),
        ("nothing observed", Snap::new(ARDUCOPTER)),
        (
            "seen disarmed",
            Snap::new(ARDUCOPTER).armed(Armed::Disarmed, Fresh),
        ),
    ];
    for (case, snap) in states {
        for profile in [ARDUCOPTER, PX4] {
            let vehicle = snap.clone().profile(profile).build();
            let now = vehicle.updated.mono;
            let preview = availability(&vehicle, &TestFences::NotLoaded, now);
            for command in emergency() {
                assert_eq!(
                    validate(&vehicle, &command, &TestFences::NotLoaded, now).map(drop),
                    Ok(()),
                    "{case}, {profile:?}: {command:?}"
                );
                assert_eq!(
                    preview.get(command.verb()),
                    &Availability::Allowed,
                    "{case}, {profile:?}: {command:?}"
                );
            }
        }
    }
}

#[test]
fn untrusted_identity_refuses_all_but_emergency_verbs() {
    let seen_disarmed = || {
        Snap::new(ARDUCOPTER)
            .armed(Armed::Disarmed, Fresh)
            .alt(0.0, Fresh)
            .position(Fresh)
    };
    for identity in [conflict(), restricted(vec![])] {
        let vehicle = seen_disarmed().identity(identity.clone()).build();
        assert_eq!(
            check(&vehicle, &motor_test()),
            Err(RejectReason::IdentityUnverified),
            "{identity:?}: a disarm another board reported is not a disarm"
        );
        assert_eq!(
            check(&Snap::flying().identity(identity.clone()).build(), &goto()),
            Err(RejectReason::IdentityUnverified),
            "{identity:?}"
        );
        for vehicle in [
            vehicle.clone(),
            Snap::flying().identity(identity.clone()).build(),
        ] {
            assert_eq!(
                check(&vehicle, &Command::Disarm),
                Err(RejectReason::IdentityUnverified),
                "{identity:?}: only emergency frames go out during a conflict (A-15)"
            );
        }
        for command in [
            Command::Rtl,
            Command::Land,
            Command::ChangeSpeed {
                mps: Mps::new(5.0).unwrap(),
            },
        ] {
            assert_eq!(
                check(&Snap::flying().identity(identity.clone()).build(), &command),
                Ok(()),
                "{identity:?}: {command:?} needs no observation"
            );
        }
        assert_eq!(
            check(
                &Snap::flying().identity(identity.clone()).build(),
                &Command::Pause
            ),
            Err(RejectReason::IdentityUnverified),
            "{identity:?}: a mode number for the wrong firmware switches to another mode"
        );
    }

    let trusted = seen_disarmed()
        .identity(restricted(vec![LinkId::new(1)]))
        .build();
    assert_eq!(check(&trusted, &motor_test()), Ok(()));
}

#[test]
fn fenced_moves_follow_the_registry() {
    let flying = Snap::flying().build();
    for command in [goto(), land_here()] {
        assert_eq!(
            check_with(&flying, &command, &TestFences::NotLoaded),
            Err(RejectReason::GeofenceUnknown),
            "{command:?}"
        );
        assert_eq!(
            check_with(&flying, &command, &TestFences::Blocks(fence("school"))),
            Err(RejectReason::GeofenceBlocked {
                fence: fence("school"),
                why: ops_api::FenceBlock::PathCrosses,
            }),
            "{command:?}"
        );
        let applied = Position {
            lat_deg: 37.505,
            lon_deg: 127.005,
        };
        let clamped = validate(
            &flying,
            &command,
            &TestFences::Clamps(applied, fence("river")),
            flying.updated.mono,
        )
        .unwrap();
        assert_eq!(clamped.adjusted().map(|clamp| clamp.applied), Some(applied));
        assert_eq!(clamped.command(), &command);
    }
    assert_eq!(
        check_with(
            &flying,
            &Command::ChangeAltitude {
                alt_m: alt(40.0),
                permit: None,
            },
            &TestFences::NotLoaded
        ),
        Ok(()),
        "change_altitude does not look at fences"
    );
}

#[test]
fn tracking_needs_a_reported_component() {
    let flying = Snap::flying().build();
    for command in [
        Command::PointGimbalAt {
            lat: Lat::new(37.5).unwrap(),
            lon: Lon::new(127.0).unwrap(),
        },
        Command::PointGimbalClear,
        Command::StopTracking,
    ] {
        assert_eq!(
            check(&flying, &command),
            Err(RejectReason::NoTrackingComponent),
            "{command:?}"
        );
    }
    assert_eq!(
        availability(&flying, &TestFences::None, flying.updated.mono).get(Verb::StopTracking),
        &Availability::Blocked(RejectReason::NoTrackingComponent)
    );
}

#[test]
fn an_hour_old_snapshot_refuses_every_freshness_verb() {
    let hour = Duration::from_secs(3_600);
    let flying = Snap::flying().build();
    let on_ground = Snap::new(ARDUCOPTER)
        .armed(Armed::Disarmed, Fresh)
        .alt(0.0, Fresh)
        .build();
    let cases = [
        (
            &flying,
            Command::ChangeAltitude {
                alt_m: alt(40.0),
                permit: None,
            },
            RejectReason::Stale(FieldGroup::Position),
        ),
        (
            &flying,
            land_here(),
            RejectReason::Stale(FieldGroup::Position),
        ),
        (
            &flying,
            Command::HoldYaw,
            RejectReason::Stale(FieldGroup::Heading),
        ),
        (
            &on_ground,
            motor_test(),
            RejectReason::Stale(FieldGroup::Armed),
        ),
    ];
    for (vehicle, command, stale) in cases {
        assert_eq!(check(vehicle, &command), Ok(()), "{command:?} when taken");
        assert_eq!(
            check_at(
                vehicle,
                &command,
                &TestFences::None,
                vehicle.updated.mono + hour
            ),
            Err(stale),
            "{command:?}: a snapshot nobody refreshed for an hour is not current"
        );
    }
}
