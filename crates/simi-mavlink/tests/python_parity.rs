//! Compares the vocabulary with fixtures dumped from the old Python GCS (`parity/fixtures/dump/mavlink.py`).

use serde::Deserialize;
use serde_json::Value;
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    HEARTBEAT_DATA, MavAutopilot, MavModeFlag, MavState, MavType,
};
use simi_mavlink::{
    CommandAltitude, CommandInt, CommandLong, Firmware, GlobalPoint, HomeUnknown, IntType, Mode,
    ModeCategory, MotorTest, ParamConvention, ParamEncodeError, ParamType, ParamValue, Profile,
    Unsupported, Yaw, mode_table,
};

const MODES: &str = include_str!("../../../parity/fixtures/mavlink/modes.json");
const COMMANDS: &str = include_str!("../../../parity/fixtures/mavlink/commands.json");
const PARAMS: &str = include_str!("../../../parity/fixtures/mavlink/params.json");

#[derive(Deserialize)]
struct Fixture<C> {
    cases: Vec<C>,
}

fn cases<C: for<'de> Deserialize<'de>>(json: &str) -> Vec<C> {
    serde_json::from_str::<Fixture<C>>(json)
        .expect("fixture parses")
        .cases
}

#[derive(Deserialize, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ModeCase {
    Heartbeat {
        autopilot: u8,
        r#type: u8,
        base_mode: u8,
        custom_mode: u32,
        mode: String,
        category: String,
    },
    SetMode {
        autopilot: u8,
        requested: String,
        result: Expected,
    },
}

#[derive(Deserialize, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum CommandCase {
    Command {
        autopilot: u8,
        home_alt_amsl_m: Option<f64>,
        here: LatLon,
        heading_deg: f32,
        verb: String,
        params: Value,
        result: Expected,
    },
    PointGimbalAt {
        params: Value,
        result: Expected,
    },
}

#[derive(Deserialize, Debug)]
struct LatLon {
    lat: f64,
    lon: f64,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
enum Expected {
    Long {
        command: u32,
        params: Vec<Option<f64>>,
    },
    Int {
        command: u32,
        frame: u32,
        params: Vec<Option<f64>>,
        x: i32,
        y: i32,
        z: Option<f64>,
    },
    Error(String),
}

#[derive(Debug)]
enum Wire {
    Long(CommandLong),
    Int(CommandInt),
    Refused(&'static str),
}

fn firmware(autopilot: u8) -> Firmware {
    match autopilot {
        3 => Firmware::ArduPilot,
        12 => Firmware::Px4,
        other => panic!("fixture autopilot {other} has no firmware"),
    }
}

fn heartbeat(autopilot: u8, mav_type: u8, base_mode: u8, custom_mode: u32) -> HEARTBEAT_DATA {
    let autopilot = match autopilot {
        3 => MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
        12 => MavAutopilot::MAV_AUTOPILOT_PX4,
        other => panic!("fixture autopilot {other}"),
    };
    let mavtype = match mav_type {
        1 => MavType::MAV_TYPE_FIXED_WING,
        2 => MavType::MAV_TYPE_QUADROTOR,
        3 => MavType::MAV_TYPE_COAXIAL,
        4 => MavType::MAV_TYPE_HELICOPTER,
        13 => MavType::MAV_TYPE_HEXAROTOR,
        14 => MavType::MAV_TYPE_OCTOROTOR,
        15 => MavType::MAV_TYPE_TRICOPTER,
        19 => MavType::MAV_TYPE_VTOL_TAILSITTER_DUOROTOR,
        20 => MavType::MAV_TYPE_VTOL_TAILSITTER_QUADROTOR,
        21 => MavType::MAV_TYPE_VTOL_TILTROTOR,
        29 => MavType::MAV_TYPE_DODECAROTOR,
        35 => MavType::MAV_TYPE_DECAROTOR,
        other => panic!("fixture MAV_TYPE {other}"),
    };
    HEARTBEAT_DATA {
        custom_mode,
        mavtype,
        autopilot,
        base_mode: MavModeFlag::from_bits_retain(base_mode),
        system_status: MavState::MAV_STATE_STANDBY,
        mavlink_version: 3,
    }
}

fn category_name(category: Option<ModeCategory>) -> &'static str {
    match category {
        Some(ModeCategory::Manual) => "MANUAL",
        Some(ModeCategory::AltitudeHold) => "ALTITUDE_HOLD",
        Some(ModeCategory::PositionHold) => "POSITION_HOLD",
        Some(ModeCategory::Guided) => "GUIDED",
        Some(ModeCategory::AutoMission) => "AUTO_MISSION",
        Some(ModeCategory::Takeoff) => "TAKEOFF",
        Some(ModeCategory::Return) => "RETURN",
        Some(ModeCategory::Landing) => "LANDING",
        Some(ModeCategory::Other) => "OTHER",
        None => "UNKNOWN",
    }
}

/// A null param is NaN on the wire. Anything else must match bit for bit once rounded to float32.
fn same_f32(expected: Option<f64>, actual: f32) -> bool {
    match expected {
        None => actual.is_nan(),
        Some(value) => (value as f32).to_bits() == actual.to_bits(),
    }
}

fn same_params(expected: &[Option<f64>], actual: &[f32]) -> bool {
    expected.len() == actual.len() && expected.iter().zip(actual).all(|(e, a)| same_f32(*e, *a))
}

fn matches(expected: &Expected, actual: &Wire) -> bool {
    match (expected, actual) {
        (Expected::Long { command, params }, Wire::Long(long)) => {
            long.command() as u32 == *command && same_params(params, &long.params())
        }
        (
            Expected::Int {
                command,
                frame,
                params,
                x,
                y,
                z,
            },
            Wire::Int(int),
        ) => {
            int.command() as u32 == *command
                && int.frame() as u32 == *frame
                && same_params(params, &int.params())
                && int.at().lat_e7() == *x
                && int.at().lon_e7() == *y
                && same_f32(*z, int.z())
        }
        (Expected::Error(code), Wire::Refused(ours)) => code == ours,
        _ => false,
    }
}

#[test]
fn mode_table_matches_python() {
    let cases: Vec<ModeCase> = cases(MODES);
    assert!(cases.len() > 1000, "fixture has {} cases", cases.len());
    for case in &cases {
        match case {
            ModeCase::Heartbeat {
                autopilot,
                r#type,
                base_mode,
                custom_mode,
                mode,
                category,
            } => {
                let heartbeat = heartbeat(*autopilot, *r#type, *base_mode, *custom_mode);
                let table = match Profile::from_heartbeat(&heartbeat) {
                    Profile::Resolved { firmware } => mode_table(firmware),
                    Profile::Unsupported { mav_type } => {
                        assert_eq!(mav_type, *r#type, "{case:?}");
                        continue;
                    }
                    Profile::Unresolved => panic!("fixture types resolve: {case:?}"),
                };
                let ours = table.decode(heartbeat.base_mode, heartbeat.custom_mode);
                let old_known = mode != "UNKNOWN" && !mode.starts_with("Mode(");
                if old_known {
                    assert_eq!(ours.name(), Some(mode.as_str()), "{case:?}");
                } else {
                    let flagged = heartbeat
                        .base_mode
                        .contains(MavModeFlag::MAV_MODE_FLAG_CUSTOM_MODE_ENABLED);
                    let expected = Mode::Unknown {
                        custom_mode: flagged.then_some(*custom_mode),
                    };
                    assert_eq!(ours, expected, "{case:?}");
                }
                assert_eq!(category_name(ours.category()), category, "{case:?}");
            }
            ModeCase::SetMode {
                autopilot,
                requested,
                result,
            } => {
                let table = mode_table(firmware(*autopilot));
                let ours = table
                    .settable(requested)
                    .map_or(Wire::Refused("unknown_mode"), |mode| {
                        Wire::Long(CommandLong::set_mode(mode))
                    });
                assert!(matches(result, &ours), "{case:?} -> {ours:?}");
            }
        }
    }
}

fn number(params: &Value, key: &str) -> f64 {
    params[key]
        .as_f64()
        .unwrap_or_else(|| panic!("param {key} in {params}"))
}

fn optional(params: &Value, key: &str) -> Option<f64> {
    params.get(key).and_then(Value::as_f64)
}

fn encode(
    firmware: Firmware,
    home: Option<f64>,
    here: &LatLon,
    heading: f32,
    verb: &str,
    params: &Value,
) -> Wire {
    let table = mode_table(firmware);
    let point =
        |lat: f64, lon: f64| GlobalPoint::from_degrees(lat, lon).expect("fixture point in range");
    let altitude = |key: &str| CommandAltitude::above_home(firmware, number(params, key), home);
    let home_unknown = |_: HomeUnknown| Wire::Refused("home_unknown");
    let unsupported = |_: Unsupported| Wire::Refused("unsupported_firmware");
    match verb {
        "arm" => Wire::Long(CommandLong::arm()),
        "disarm" => Wire::Long(CommandLong::disarm()),
        "takeoff" => {
            altitude("alt_m").map_or_else(home_unknown, |alt| Wire::Long(CommandLong::takeoff(alt)))
        }
        "land" => Wire::Long(CommandLong::land()),
        "rtl" => Wire::Long(CommandLong::rtl()),
        "change_speed" => Wire::Long(CommandLong::change_speed(number(params, "speed_m_s") as f32)),
        "pause" => Wire::Long(CommandLong::set_mode(
            table.hold().expect("copter hold mode"),
        )),
        "continue" => Wire::Long(CommandLong::set_mode(
            table.resume().expect("copter resume mode"),
        )),
        "mission_start" => Wire::Long(CommandLong::mission_start(
            optional(params, "first_item").unwrap_or(0.0) as u16,
        )),
        "set_current" => Wire::Long(CommandLong::set_mission_current(
            number(params, "seq") as u16
        )),
        "goto" | "land_here" => altitude("alt_m").map_or_else(home_unknown, |alt| {
            Wire::Int(CommandInt::reposition(
                point(number(params, "lat"), number(params, "lon")),
                alt,
            ))
        }),
        "change_altitude" => altitude("alt_m").map_or_else(home_unknown, |alt| {
            Wire::Int(CommandInt::reposition(point(here.lat, here.lon), alt))
        }),
        "set_yaw" => {
            let deg = number(params, "heading_deg") as f32;
            let yaw = if params["relative"].as_bool() == Some(true) {
                Yaw::Relative(deg)
            } else {
                Yaw::Absolute(deg)
            };
            CommandLong::condition_yaw(firmware, yaw).map_or_else(unsupported, Wire::Long)
        }
        "hold_yaw" => CommandLong::condition_yaw(firmware, Yaw::Absolute(heading))
            .map_or_else(unsupported, Wire::Long),
        "capture" => Wire::Long(CommandLong::image_capture()),
        "gimbal" => Wire::Long(CommandLong::gimbal_pitch_yaw(
            number(params, "pitch_deg") as f32,
            number(params, "yaw_deg") as f32,
        )),
        "motor_test" => Wire::Long(CommandLong::motor_test(
            firmware,
            MotorTest {
                motor: number(params, "motor") as u8,
                throttle_pct: number(params, "throttle_pct") as f32,
                duration_s: number(params, "timeout_s") as f32,
            },
        )),
        "motor_stop" => Wire::Long(CommandLong::motor_stop(
            firmware,
            number(params, "motor") as u8,
        )),
        other => panic!("fixture verb {other} has no builder"),
    }
}

#[test]
fn commands_match_python() {
    let cases: Vec<CommandCase> = cases(COMMANDS);
    assert!(cases.len() > 100, "fixture has {} cases", cases.len());
    for case in &cases {
        let (ours, expected) = match case {
            CommandCase::Command {
                autopilot,
                home_alt_amsl_m,
                here,
                heading_deg,
                verb,
                params,
                result,
            } => (
                encode(
                    firmware(*autopilot),
                    *home_alt_amsl_m,
                    here,
                    *heading_deg,
                    verb,
                    params,
                ),
                result,
            ),
            CommandCase::PointGimbalAt { params, result } => {
                let at = GlobalPoint::from_degrees(number(params, "lat"), number(params, "lon"))
                    .unwrap();
                let alt = optional(params, "alt_m").map(|v| v as f32);
                let sigma = optional(params, "alt_sigma_m").map(|v| v as f32);
                (Wire::Int(CommandInt::roi_location(at, alt, sigma)), result)
            }
        };
        assert!(matches(expected, &ours), "{case:?} -> {ours:?}");
    }
}

#[derive(Deserialize, Debug)]
struct ParamCase {
    kind: String,
    convention: String,
    r#type: u8,
    value: Option<f64>,
    wire_bits: Option<u32>,
    decoded: Option<Value>,
}

fn param_type(mav: u8) -> ParamType {
    match mav {
        1 => ParamType::Int(IntType::U8),
        2 => ParamType::Int(IntType::I8),
        3 => ParamType::Int(IntType::U16),
        4 => ParamType::Int(IntType::I16),
        5 => ParamType::Int(IntType::U32),
        6 => ParamType::Int(IntType::I32),
        9 => ParamType::Real32,
        other => panic!("fixture param type {other}"),
    }
}

fn same_value(expected: &Value, actual: ParamValue) -> bool {
    match actual {
        ParamValue::Int(int) => expected.as_i64() == Some(int),
        ParamValue::Real(real) => expected
            .as_f64()
            .is_some_and(|e| (e as f32).to_bits() == real.to_bits()),
    }
}

#[test]
fn params_match_python() {
    let cases: Vec<ParamCase> = cases(PARAMS);
    assert!(cases.len() > 200, "fixture has {} cases", cases.len());
    for case in &cases {
        let convention = match case.convention.as_str() {
            "cast" => ParamConvention::Cast,
            "bytewise" => ParamConvention::Bytewise,
            other => panic!("fixture convention {other}"),
        };
        let ty = param_type(case.r#type);
        if case.kind == "encode" {
            let value = case.value.expect("encode case has a value");
            let ours = convention.encode(value, ty);
            // The old GCS sent integers float32 cannot hold and the vehicle stored a neighbour.
            let python_lost_it = case.decoded.as_ref().is_some_and(Value::is_i64)
                && case.decoded.as_ref().and_then(Value::as_f64) != Some(value);
            if python_lost_it {
                assert_eq!(ours, Err(ParamEncodeError::NotRepresentable), "{case:?}");
                continue;
            }
            assert_eq!(ours.ok().map(f32::to_bits), case.wire_bits, "{case:?}");
        }
        if let (Some(bits), Some(decoded)) = (case.wire_bits, &case.decoded) {
            let ours = convention.decode(f32::from_bits(bits), ty);
            assert!(same_value(decoded, ours), "{case:?} -> {ours:?}");
        }
    }
}
