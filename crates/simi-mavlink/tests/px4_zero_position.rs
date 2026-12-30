//! issue-122 rows Z1 to Z6. A nav item at latitude and longitude 0 means "where the vehicle is" to
//! ArduPilot and 0°N 0°E to PX4, so the PX4 codec refuses it before any vehicle write (spec A-24).

use simi_mavlink::mavlink::dialects::ardupilotmega::{MavCmd, MavFrame};
use simi_mavlink::{CodecError, MissionCodec, MissionKind, WireItem};

/// Near Seoul, degrees × 1e7.
const LAT: i32 = 375_000_000;
const LON: i32 = 1_274_400_000;

fn nav(command: MavCmd, x: i32, y: i32) -> WireItem {
    WireItem {
        frame: MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT,
        command,
        current: 0,
        autocontinue: 1,
        params: [0.0; 4],
        x,
        y,
        z: 30.0,
    }
}

fn at_zero(command: MavCmd) -> WireItem {
    nav(command, 0, 0)
}

fn takeoff_at_home() -> WireItem {
    nav(MavCmd::MAV_CMD_NAV_TAKEOFF, LAT, LON)
}

/// A command `expand` builds without a position: x = y = 0 in the mission frame.
fn positionless(command: MavCmd, params: [f32; 4]) -> WireItem {
    WireItem {
        frame: MavFrame::MAV_FRAME_MISSION,
        command,
        current: 0,
        autocontinue: 1,
        params,
        x: 0,
        y: 0,
        z: 0.0,
    }
}

#[expect(deprecated, reason = "PX4 stores the INT frame variants")]
const RELATIVE_INT: MavFrame = MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT_INT;

/// Z1.
#[test]
fn px4_refuses_a_waypoint_at_zero() {
    let one = [takeoff_at_home(), at_zero(MavCmd::MAV_CMD_NAV_WAYPOINT)];
    let error = MissionCodec::Px4
        .encode(&one)
        .expect_err("a waypoint at 0,0 never reaches PX4");
    assert_eq!(error, CodecError::ZeroPosition { at: 1 });
    assert_eq!(error.code(), "codec_zero_position");

    let two = [
        takeoff_at_home(),
        at_zero(MavCmd::MAV_CMD_NAV_WAYPOINT),
        at_zero(MavCmd::MAV_CMD_NAV_LAND),
    ];
    assert_eq!(
        MissionCodec::Px4.encode(&two),
        Err(CodecError::ZeroPosition { at: 1 }),
        "the first zero item is named"
    );
}

/// Z2.
#[test]
fn px4_refuses_every_nav_item_at_zero() {
    for command in [
        MavCmd::MAV_CMD_NAV_TAKEOFF,
        MavCmd::MAV_CMD_NAV_WAYPOINT,
        MavCmd::MAV_CMD_NAV_LOITER_TIME,
        MavCmd::MAV_CMD_NAV_LOITER_TURNS,
        MavCmd::MAV_CMD_NAV_LOITER_UNLIM,
        MavCmd::MAV_CMD_NAV_LOITER_TO_ALT,
        MavCmd::MAV_CMD_NAV_LAND,
    ] {
        let items = [
            nav(MavCmd::MAV_CMD_NAV_WAYPOINT, LAT, LON),
            at_zero(command),
        ];
        assert_eq!(
            MissionCodec::Px4.encode(&items),
            Err(CodecError::ZeroPosition { at: 1 }),
            "{command:?}"
        );
        assert_eq!(
            MissionCodec::Px4.encode(&[at_zero(command)]),
            Err(CodecError::ZeroPosition { at: 0 }),
            "{command:?} first"
        );
    }
}

/// Z3.
#[test]
#[expect(deprecated, reason = "expand builds DO_SET_ROI and DO_MOUNT_CONTROL")]
fn px4_keeps_positionless_commands() {
    let roi_location = WireItem {
        z: 10.0,
        ..positionless(MavCmd::MAV_CMD_DO_SET_ROI, [3.0, 0.0, 0.0, 0.0])
    };
    let commands = [
        positionless(MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH, [0.0; 4]),
        positionless(MavCmd::MAV_CMD_NAV_DELAY, [5.0, -1.0, -1.0, -1.0]),
        positionless(MavCmd::MAV_CMD_DO_CHANGE_SPEED, [1.0, 5.0, -1.0, 0.0]),
        positionless(MavCmd::MAV_CMD_CONDITION_YAW, [90.0, 30.0, 1.0, 0.0]),
        positionless(MavCmd::MAV_CMD_DO_JUMP, [0.0, 2.0, 0.0, 0.0]),
        positionless(MavCmd::MAV_CMD_DO_SET_ROI, [0.0; 4]),
        roi_location,
        positionless(MavCmd::MAV_CMD_DO_MOUNT_CONTROL, [-45.0, 0.0, 0.0, 0.0]),
        positionless(MavCmd::MAV_CMD_DO_SET_CAM_TRIGG_DIST, [20.0, 0.0, 1.0, 0.0]),
        positionless(MavCmd::MAV_CMD_IMAGE_START_CAPTURE, [0.0, 2.0, 0.0, 0.0]),
        positionless(MavCmd::MAV_CMD_IMAGE_STOP_CAPTURE, [0.0; 4]),
        positionless(MavCmd::MAV_CMD_VIDEO_START_CAPTURE, [0.0; 4]),
        positionless(MavCmd::MAV_CMD_VIDEO_STOP_CAPTURE, [0.0; 4]),
    ];
    let mut logical = vec![takeoff_at_home()];
    logical.extend(commands);

    let wire = MissionCodec::Px4
        .encode(&logical)
        .expect("commands without a position are sent");

    assert_eq!(wire.len(), logical.len(), "no home item on PX4");
    assert_eq!(
        wire[0].frame, RELATIVE_INT,
        "the takeoff in PX4's INT frame"
    );
    assert_eq!(&wire[1..], &commands[..], "every command as planned");
}

/// Z4.
#[test]
fn px4_keeps_a_point_on_one_zero_axis() {
    for (x, y) in [(0, LON), (LAT, 0)] {
        let items = [takeoff_at_home(), nav(MavCmd::MAV_CMD_NAV_WAYPOINT, x, y)];
        let wire = MissionCodec::Px4
            .encode(&items)
            .unwrap_or_else(|error| panic!("({x}, {y}) is a real place: {error:?}"));
        assert_eq!((wire[1].x, wire[1].y), (x, y));
    }
}

/// Z5.
#[test]
fn ardupilot_keeps_zero_position_items() {
    let logical = [
        takeoff_at_home(),
        at_zero(MavCmd::MAV_CMD_NAV_WAYPOINT),
        at_zero(MavCmd::MAV_CMD_NAV_LAND),
    ];
    let wire = MissionCodec::ArduPilot
        .encode(&logical)
        .expect("ArduPilot reads 0,0 as its own position");
    assert_eq!(wire.len(), logical.len() + 1);
    assert_eq!(wire[0].command, MavCmd::MAV_CMD_NAV_WAYPOINT, "home first");
    assert_eq!(&wire[1..], &logical[..], "the items unchanged");
}

/// Z6. A read-back mission another GCS wrote decodes as it is (A-24: decoding never fails the
/// request).
#[test]
fn px4_decode_keeps_zero_position() {
    let stored = [takeoff_at_home(), at_zero(MavCmd::MAV_CMD_NAV_WAYPOINT)];
    let wire: Vec<_> = stored
        .iter()
        .enumerate()
        .map(|(seq, item)| item.to_wire(seq as u16, 255, 0, MissionKind::Mission))
        .collect();
    let decoded = MissionCodec::Px4
        .decode(&wire)
        .expect("a stored mission decodes");
    assert_eq!(decoded.len(), 2);
    assert_eq!(decoded[1].command, MavCmd::MAV_CMD_NAV_WAYPOINT);
    assert_eq!((decoded[1].x, decoded[1].y), (0, 0));
}
