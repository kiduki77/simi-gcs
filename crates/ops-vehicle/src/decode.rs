//! MAVLink frames and companion samples into one firmware-neutral vocabulary. Each observation
//! is one field group, so the merge can pick a source per group.

use ops_api::{
    Altitude, Armed, Battery, FixType, GpsFix, Hdop, Heading, Home, LinkId, MavlinkFrame,
    MissionCurrent, MissionState, Position, SensorHealth, SensorState, Stamp, Velocity,
};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    MavAutopilot, MavMessage, MavModeFlag, MavSysStatusSensor, MissionState as WireMissionState,
    SYS_STATUS_DATA,
};
use simi_mavlink::{Firmware, Mode, Profile};

/// Vehicle state comes only from the autopilot component, as in the old GCS.
const AUTOPILOT_COMPONENT: u8 = 1;
const HEADING_UNKNOWN: u16 = u16::MAX;
const VOLTAGE_UNKNOWN: u16 = u16::MAX;
const CURRENT_UNKNOWN: i16 = -1;
const REMAINING_UNKNOWN: i8 = -1;
const SATELLITES_UNKNOWN: u8 = u8::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceTag {
    Mavlink(LinkId),
    Companion,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DecodedTelemetry {
    /// From the autopilot HEARTBEAT only. The companion computer does not report it.
    Profile(Profile),
    Armed(Armed),
    Mode(Mode),
    /// A companion computer's normalized mode name. The actor resolves it with the vehicle's
    /// profile through [`companion_mode`].
    CompanionMode(String),
    Position(Position),
    Altitude(Altitude),
    Heading(Heading),
    Velocity(Velocity),
    Battery(Battery),
    Gps(GpsFix),
    /// From SYS_STATUS only. The companion computer does not report it.
    Sensors(SensorHealth),
    Home(Home),
    Mission(MissionCurrent),
    /// From MISSION_ITEM_REACHED only: the wire seq of the item the vehicle last reached.
    MissionItemReached {
        seq: u16,
    },
}

/// Observations that arrived together, with where and when they were received.
#[derive(Debug, Clone, PartialEq)]
pub struct Tagged {
    pub source: SourceTag,
    pub at: Stamp,
    pub telemetry: Vec<DecodedTelemetry>,
}

/// `None` for a frame that carries no vehicle state: another component, a message the GCS does
/// not read, or a HEARTBEAT from something that is not an autopilot.
pub fn decode(frame: &MavlinkFrame) -> Option<Tagged> {
    if frame.header.component_id != AUTOPILOT_COMPONENT {
        return None;
    }
    let telemetry = match &frame.message {
        MavMessage::HEARTBEAT(heartbeat) => {
            if heartbeat.autopilot == MavAutopilot::MAV_AUTOPILOT_INVALID {
                return None;
            }
            let profile = Profile::from_heartbeat(heartbeat);
            let mode = profile.mode_table().map_or(
                Mode::Unknown {
                    custom_mode: heartbeat
                        .base_mode
                        .contains(MavModeFlag::MAV_MODE_FLAG_CUSTOM_MODE_ENABLED)
                        .then_some(heartbeat.custom_mode),
                },
                |table| table.decode(heartbeat.base_mode, heartbeat.custom_mode),
            );
            let armed = if heartbeat
                .base_mode
                .contains(MavModeFlag::MAV_MODE_FLAG_SAFETY_ARMED)
            {
                Armed::Armed
            } else {
                Armed::Disarmed
            };
            vec![
                DecodedTelemetry::Profile(profile),
                DecodedTelemetry::Armed(armed),
                DecodedTelemetry::Mode(mode),
            ]
        }
        MavMessage::GLOBAL_POSITION_INT(position) => {
            let mut telemetry = vec![
                DecodedTelemetry::Position(Position {
                    lat_deg: f64::from(position.lat) / 1e7,
                    lon_deg: f64::from(position.lon) / 1e7,
                }),
                DecodedTelemetry::Altitude(Altitude {
                    above_home_m: f64::from(position.relative_alt) / 1000.0,
                }),
                DecodedTelemetry::Velocity(Velocity {
                    ground_mps: f64::from(position.vx).hypot(f64::from(position.vy)) / 100.0,
                    // NED: vz is positive down.
                    climb_mps: -f64::from(position.vz) / 100.0,
                }),
            ];
            if position.hdg != HEADING_UNKNOWN {
                telemetry.push(DecodedTelemetry::Heading(Heading {
                    deg: f64::from(position.hdg) / 100.0,
                }));
            }
            telemetry
        }
        MavMessage::SYS_STATUS(status) => vec![
            DecodedTelemetry::Battery(Battery {
                voltage_v: (status.voltage_battery != VOLTAGE_UNKNOWN)
                    .then(|| f64::from(status.voltage_battery) / 1000.0),
                remaining_pct: (status.battery_remaining != REMAINING_UNKNOWN)
                    .then(|| f64::from(status.battery_remaining)),
                current_a: (status.current_battery != CURRENT_UNKNOWN)
                    .then(|| f64::from(status.current_battery) / 100.0),
            }),
            DecodedTelemetry::Sensors(sensor_health(status)),
        ],
        MavMessage::GPS_RAW_INT(gps) => vec![DecodedTelemetry::Gps(GpsFix {
            fix: FixType::from_mavlink(gps.fix_type as u8),
            satellites: (gps.satellites_visible != SATELLITES_UNKNOWN)
                .then_some(gps.satellites_visible),
            hdop: Hdop::from_eph(gps.eph),
        })],
        MavMessage::HOME_POSITION(home) => vec![DecodedTelemetry::Home(Home {
            position: Position {
                lat_deg: f64::from(home.latitude) / 1e7,
                lon_deg: f64::from(home.longitude) / 1e7,
            },
            amsl_m: f64::from(home.altitude) / 1000.0,
        })],
        // `total` is a MAVLink 2 extension; 0 and 65535 (PX4 with no mission) say nothing.
        MavMessage::MISSION_CURRENT(current) => vec![DecodedTelemetry::Mission(MissionCurrent {
            seq: current.seq,
            total: (current.total != 0 && current.total != u16::MAX).then_some(current.total),
            state: mission_state(current.mission_state),
        })],
        MavMessage::MISSION_ITEM_REACHED(reached) => {
            vec![DecodedTelemetry::MissionItemReached { seq: reached.seq }]
        }
        _ => return None,
    };
    Some(Tagged {
        source: SourceTag::Mavlink(frame.link),
        at: frame.received,
        telemetry,
    })
}

/// MISSION_CURRENT `mission_state`. A MAVLink 1 frame and a vehicle that does not fill it send 0,
/// which is unknown.
fn mission_state(state: WireMissionState) -> MissionState {
    match state {
        WireMissionState::MISSION_STATE_UNKNOWN => MissionState::Unknown,
        WireMissionState::MISSION_STATE_NO_MISSION => MissionState::NoMission,
        WireMissionState::MISSION_STATE_NOT_STARTED => MissionState::NotStarted,
        WireMissionState::MISSION_STATE_ACTIVE => MissionState::Active,
        WireMissionState::MISSION_STATE_PAUSED => MissionState::Paused,
        WireMissionState::MISSION_STATE_COMPLETE => MissionState::Complete,
    }
}

/// The old decoder's reading of one SYS_STATUS bit: present and enabled sensors are healthy or
/// failed, present and disabled ones are disabled. A vehicle that reports a sensor enabled or
/// healthy without present contradicts itself, and the health bit wins.
fn sensor_health(status: &SYS_STATUS_DATA) -> SensorHealth {
    let state = |bit: MavSysStatusSensor| {
        let present = status.onboard_control_sensors_present.contains(bit);
        let enabled = status.onboard_control_sensors_enabled.contains(bit);
        let healthy = status.onboard_control_sensors_health.contains(bit);
        match (present, enabled, healthy) {
            (true, false, _) => SensorState::Disabled,
            (false, false, false) => SensorState::Absent,
            (_, _, true) => SensorState::Ok,
            (_, _, false) => SensorState::Fail,
        }
    };
    SensorHealth {
        gyro: state(MavSysStatusSensor::MAV_SYS_STATUS_SENSOR_3D_GYRO),
        accel: state(MavSysStatusSensor::MAV_SYS_STATUS_SENSOR_3D_ACCEL),
        mag: state(MavSysStatusSensor::MAV_SYS_STATUS_SENSOR_3D_MAG),
        baro: state(MavSysStatusSensor::MAV_SYS_STATUS_SENSOR_ABSOLUTE_PRESSURE),
        gps: state(MavSysStatusSensor::MAV_SYS_STATUS_SENSOR_GPS),
        ekf: state(MavSysStatusSensor::MAV_SYS_STATUS_AHRS),
        rc: state(MavSysStatusSensor::MAV_SYS_STATUS_SENSOR_RC_RECEIVER),
        prearm_check: state(MavSysStatusSensor::MAV_SYS_STATUS_PREARM_CHECK),
    }
}

/// The firmware mode a companion computer means by its normalized name. Unknown until the
/// vehicle's HEARTBEAT has told the firmware, and for a name the firmware's table lacks.
pub fn companion_mode(name: &str, profile: Profile) -> Mode {
    const UNKNOWN: Mode = Mode::Unknown { custom_mode: None };
    let (Profile::Resolved { firmware }, Some(table)) = (profile, profile.mode_table()) else {
        return UNKNOWN;
    };
    if name == "unknown" {
        return UNKNOWN;
    }
    let upper;
    let firmware_name = match firmware {
        Firmware::ArduPilot => match name {
            "stabilize" => "STABILIZE",
            "altitude_hold" => "ALT_HOLD",
            "position_hold" => "POSHOLD",
            "auto_mission" => "AUTO",
            "manual" => "MANUAL",
            other => {
                upper = other.to_ascii_uppercase();
                &upper
            }
        },
        Firmware::Px4 => match name {
            "manual" => "MANUAL",
            "altitude_hold" => "ALTCTL",
            "position_hold" => "POSCTL",
            "acro" => "ACRO",
            "offboard" => "OFFBOARD",
            "stabilize" => "STABILIZED",
            "rattitude" => "RATTITUDE",
            "takeoff" => "TAKEOFF",
            "loiter" => "LOITER",
            "auto_mission" => "MISSION",
            "rtl" => "RTL",
            "land" => "LAND",
            "rtgs" => "RTGS",
            "follow" => "FOLLOWME",
            "ready" => "READY",
            _ => return UNKNOWN,
        },
    };
    table.by_name(firmware_name).map_or(UNKNOWN, Mode::Known)
}

#[cfg(test)]
mod tests {
    use simi_mavlink::mavlink::MavHeader;
    use simi_mavlink::mavlink::dialects::ardupilotmega::MISSION_ITEM_REACHED_DATA;

    use super::*;

    const COPTER: Profile = Profile::Resolved {
        firmware: Firmware::ArduPilot,
    };
    const PX4_COPTER: Profile = Profile::Resolved {
        firmware: Firmware::Px4,
    };

    #[test]
    fn companion_mode_names_map_per_firmware() {
        assert_eq!(companion_mode("guided", COPTER).name(), Some("GUIDED"));
        assert_eq!(companion_mode("auto_mission", COPTER).name(), Some("AUTO"));
        assert_eq!(
            companion_mode("auto_mission", PX4_COPTER).name(),
            Some("MISSION")
        );
        assert_eq!(companion_mode("guided", PX4_COPTER).name(), None);
        assert_eq!(companion_mode("rtl", Profile::Unresolved).name(), None);
        assert_eq!(companion_mode("unknown", COPTER).name(), None);
    }

    #[test]
    fn mission_state_maps_every_wire_value() {
        let states = [
            (
                WireMissionState::MISSION_STATE_UNKNOWN,
                MissionState::Unknown,
            ),
            (
                WireMissionState::MISSION_STATE_NO_MISSION,
                MissionState::NoMission,
            ),
            (
                WireMissionState::MISSION_STATE_NOT_STARTED,
                MissionState::NotStarted,
            ),
            (WireMissionState::MISSION_STATE_ACTIVE, MissionState::Active),
            (WireMissionState::MISSION_STATE_PAUSED, MissionState::Paused),
            (
                WireMissionState::MISSION_STATE_COMPLETE,
                MissionState::Complete,
            ),
        ];
        for (wire, state) in states {
            assert_eq!(mission_state(wire), state, "{wire:?}");
        }
        assert_eq!(
            mission_state(WireMissionState::default()),
            MissionState::Unknown,
            "a MAVLink 1 frame or a vehicle that leaves it 0"
        );
    }

    #[test]
    fn item_reached_comes_from_the_autopilot_only() {
        let reached = |component_id| MavlinkFrame {
            link: LinkId::new(1),
            header: MavHeader {
                system_id: 3,
                component_id,
                sequence: 0,
            },
            message: MavMessage::MISSION_ITEM_REACHED(MISSION_ITEM_REACHED_DATA { seq: 4 }),
            signed: false,
            received: Stamp::now(),
        };
        assert_eq!(
            decode(&reached(AUTOPILOT_COMPONENT)).map(|tagged| tagged.telemetry),
            Some(vec![DecodedTelemetry::MissionItemReached { seq: 4 }])
        );
        assert_eq!(decode(&reached(154)), None, "a companion's frame");
    }
}
