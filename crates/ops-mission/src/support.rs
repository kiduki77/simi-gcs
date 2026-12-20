//! Which mission commands each firmware accepts from Simi (spec MIS-05, A-24). The table fails
//! closed: a command joins a firmware only after a SITL round trip showed it flies as planned.
//! It is fixed per GCS build, so the screen takes it as a constant.

use simi_mavlink::Firmware;
use simi_mavlink::mavlink::dialects::ardupilotmega::MavCmd;

#[expect(
    deprecated,
    reason = "the old GCS verified DO_SET_ROI, not its successors"
)]
/// ArduPilot Copter, from the old GCS `vehicle_mission_profile.py` (SITL-verified set).
const ARDUPILOT: &[MavCmd] = &[
    MavCmd::MAV_CMD_NAV_WAYPOINT,
    MavCmd::MAV_CMD_NAV_TAKEOFF,
    MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH,
    MavCmd::MAV_CMD_NAV_LAND,
    MavCmd::MAV_CMD_DO_CHANGE_SPEED,
    MavCmd::MAV_CMD_NAV_LOITER_TIME,
    MavCmd::MAV_CMD_NAV_LOITER_TURNS,
    MavCmd::MAV_CMD_NAV_LOITER_UNLIM,
    MavCmd::MAV_CMD_NAV_LOITER_TO_ALT,
    MavCmd::MAV_CMD_DO_JUMP,
    MavCmd::MAV_CMD_NAV_DELAY,
    MavCmd::MAV_CMD_CONDITION_YAW,
    MavCmd::MAV_CMD_DO_SET_ROI,
];

#[expect(
    deprecated,
    reason = "PX4 SITL verified DO_MOUNT_CONTROL, not the gimbal manager commands"
)]
/// PX4 multicopter. DO_JUMP and the loiters ArduPilot takes mean other things on PX4, so only the
/// verified ones are in. Capture and gimbal commands were measured on PX4 1.17 SITL.
const PX4: &[MavCmd] = &[
    MavCmd::MAV_CMD_NAV_WAYPOINT,
    MavCmd::MAV_CMD_NAV_TAKEOFF,
    MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH,
    MavCmd::MAV_CMD_NAV_LAND,
    MavCmd::MAV_CMD_DO_CHANGE_SPEED,
    MavCmd::MAV_CMD_NAV_LOITER_TIME,
    MavCmd::MAV_CMD_NAV_LOITER_UNLIM,
    MavCmd::MAV_CMD_DO_SET_CAM_TRIGG_DIST,
    MavCmd::MAV_CMD_VIDEO_START_CAPTURE,
    MavCmd::MAV_CMD_VIDEO_STOP_CAPTURE,
    MavCmd::MAV_CMD_DO_MOUNT_CONTROL,
];

pub const FIRMWARES: [Firmware; 2] = [Firmware::ArduPilot, Firmware::Px4];

pub fn supported_commands(firmware: Firmware) -> &'static [MavCmd] {
    match firmware {
        Firmware::ArduPilot => ARDUPILOT,
        Firmware::Px4 => PX4,
    }
}

pub fn supports(firmware: Firmware, command: MavCmd) -> bool {
    supported_commands(firmware).contains(&command)
}

/// Whether the firmware turns the nose to a mission waypoint's yaw (param 4). PX4 multicopters
/// do. ArduPilot Copter ignores it and points the nose by `WP_YAW_BEHAVIOR`, so a waypoint that
/// names a heading is refused there.
pub fn flies_waypoint_yaw(firmware: Firmware) -> bool {
    match firmware {
        Firmware::ArduPilot => false,
        Firmware::Px4 => true,
    }
}
