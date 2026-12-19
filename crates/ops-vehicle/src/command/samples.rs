//! One command of every verb, for tests that must cover them all. A new verb does not compile
//! here until it has a sample.

use ops_api::Verb;

use crate::command::types::{
    AltM, Command, GimbalPitch, GimbalYaw, HeadingDeg, ItemNo, Lat, Lon, ModeName, MotorNo, Mps,
    TestSecs, ThrottlePct, YawTarget,
};

pub(crate) fn every_command() -> Vec<Command> {
    Verb::ALL.iter().copied().map(sample).collect()
}

fn sample(verb: Verb) -> Command {
    let lat = || Lat::new(37.5001).unwrap();
    let lon = || Lon::new(127.0001).unwrap();
    match verb {
        Verb::Arm => Command::Arm,
        Verb::Disarm => Command::Disarm,
        Verb::Takeoff => Command::Takeoff {
            alt_m: AltM::new(10.0).unwrap(),
            permit: None,
        },
        Verb::Land => Command::Land,
        Verb::Rtl => Command::Rtl,
        Verb::SetMode => Command::SetMode {
            mode: ModeName::new("LOITER").unwrap(),
        },
        Verb::ChangeSpeed => Command::ChangeSpeed {
            mps: Mps::new(5.0).unwrap(),
        },
        Verb::Pause => Command::Pause,
        Verb::Continue => Command::Continue,
        Verb::MissionStart => Command::MissionStart {
            first_item: ItemNo(0),
        },
        Verb::SetCurrent => Command::SetCurrent { item: ItemNo(1) },
        Verb::Goto => Command::Goto {
            lat: lat(),
            lon: lon(),
            alt_m: AltM::new(30.0).unwrap(),
            permit: None,
        },
        Verb::LandHere => Command::LandHere {
            lat: lat(),
            lon: lon(),
        },
        Verb::ChangeAltitude => Command::ChangeAltitude {
            alt_m: AltM::new(25.0).unwrap(),
            permit: None,
        },
        Verb::SetYaw => Command::SetYaw {
            target: YawTarget::Absolute(HeadingDeg::new(90.0).unwrap()),
        },
        Verb::HoldYaw => Command::HoldYaw,
        Verb::Capture => Command::Capture,
        Verb::Gimbal => Command::Gimbal {
            pitch: GimbalPitch::new(-30.0).unwrap(),
            yaw: GimbalYaw::new(10.0).unwrap(),
        },
        Verb::PointGimbalAt => Command::PointGimbalAt {
            lat: lat(),
            lon: lon(),
        },
        Verb::PointGimbalClear => Command::PointGimbalClear,
        Verb::StopTracking => Command::StopTracking,
        Verb::MotorTest => Command::MotorTest {
            motor: MotorNo::new(1).unwrap(),
            throttle_pct: ThrottlePct::new(10.0).unwrap(),
            duration: TestSecs::new(1.0).unwrap(),
        },
        Verb::MotorStop => Command::MotorStop {
            motor: Some(MotorNo::new(1).unwrap()),
        },
    }
}
