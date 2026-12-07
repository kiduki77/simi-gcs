use mavlink::dialects::ardupilotmega::{HEARTBEAT_DATA, MavAutopilot, MavType};

use crate::modes::{self, ModeTable};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Firmware {
    Px4,
    ArduPilot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VehicleClass {
    Multicopter,
    FixedWing,
    Vtol,
}

/// What a vehicle runs, as far as its HEARTBEAT tells. Anything Simi cannot fly stays `Unresolved`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Profile {
    Unresolved,
    Resolved {
        firmware: Firmware,
        class: VehicleClass,
    },
}

impl Profile {
    pub fn from_heartbeat(heartbeat: &HEARTBEAT_DATA) -> Self {
        match (
            firmware_of(heartbeat.autopilot),
            class_of(heartbeat.mavtype),
        ) {
            (Some(firmware), Some(class)) => Self::Resolved { firmware, class },
            _ => Self::Unresolved,
        }
    }

    pub fn mode_table(self) -> Option<&'static ModeTable> {
        match self {
            Self::Unresolved => None,
            Self::Resolved { firmware, class } => Some(modes::mode_table(firmware, class)),
        }
    }
}

fn firmware_of(autopilot: MavAutopilot) -> Option<Firmware> {
    match autopilot {
        MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA => Some(Firmware::ArduPilot),
        MavAutopilot::MAV_AUTOPILOT_PX4 => Some(Firmware::Px4),
        _ => None,
    }
}

/// Copter types are the ones pymavlink decodes with the ArduCopter mode map. VTOL is the
/// MAV_TYPE 19..=24 range the old setup wizard treated as VTOL.
fn class_of(mav_type: MavType) -> Option<VehicleClass> {
    use MavType::*;
    match mav_type {
        MAV_TYPE_QUADROTOR | MAV_TYPE_COAXIAL | MAV_TYPE_HELICOPTER | MAV_TYPE_HEXAROTOR
        | MAV_TYPE_OCTOROTOR | MAV_TYPE_TRICOPTER | MAV_TYPE_DODECAROTOR | MAV_TYPE_DECAROTOR => {
            Some(VehicleClass::Multicopter)
        }
        MAV_TYPE_FIXED_WING => Some(VehicleClass::FixedWing),
        MAV_TYPE_VTOL_TAILSITTER_DUOROTOR
        | MAV_TYPE_VTOL_TAILSITTER_QUADROTOR
        | MAV_TYPE_VTOL_TILTROTOR
        | MAV_TYPE_VTOL_FIXEDROTOR
        | MAV_TYPE_VTOL_TAILSITTER
        | MAV_TYPE_VTOL_TILTWING => Some(VehicleClass::Vtol),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mavlink::dialects::ardupilotmega::{MavModeFlag, MavState};

    fn heartbeat(autopilot: MavAutopilot, mavtype: MavType) -> HEARTBEAT_DATA {
        HEARTBEAT_DATA {
            custom_mode: 0,
            mavtype,
            autopilot,
            base_mode: MavModeFlag::empty(),
            system_status: MavState::MAV_STATE_STANDBY,
            mavlink_version: 3,
        }
    }

    #[test]
    fn unknown_type_unresolved() {
        for mavtype in [
            MavType::MAV_TYPE_GENERIC,
            MavType::MAV_TYPE_GROUND_ROVER,
            MavType::MAV_TYPE_SUBMARINE,
            MavType::MAV_TYPE_GCS,
            MavType::MAV_TYPE_GIMBAL,
            MavType::MAV_TYPE_ONBOARD_CONTROLLER,
        ] {
            let profile = Profile::from_heartbeat(&heartbeat(
                MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
                mavtype,
            ));
            assert_eq!(profile, Profile::Unresolved, "{mavtype:?}");
            assert!(profile.mode_table().is_none());
        }
        for autopilot in [
            MavAutopilot::MAV_AUTOPILOT_GENERIC,
            MavAutopilot::MAV_AUTOPILOT_INVALID,
            MavAutopilot::MAV_AUTOPILOT_OPENPILOT,
        ] {
            let profile =
                Profile::from_heartbeat(&heartbeat(autopilot, MavType::MAV_TYPE_QUADROTOR));
            assert_eq!(profile, Profile::Unresolved, "{autopilot:?}");
        }
    }

    #[test]
    fn known_heartbeats_resolve() {
        let cases = [
            (
                MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
                MavType::MAV_TYPE_QUADROTOR,
                Firmware::ArduPilot,
                VehicleClass::Multicopter,
            ),
            (
                MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
                MavType::MAV_TYPE_FIXED_WING,
                Firmware::ArduPilot,
                VehicleClass::FixedWing,
            ),
            (
                MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
                MavType::MAV_TYPE_VTOL_FIXEDROTOR,
                Firmware::ArduPilot,
                VehicleClass::Vtol,
            ),
            (
                MavAutopilot::MAV_AUTOPILOT_PX4,
                MavType::MAV_TYPE_HEXAROTOR,
                Firmware::Px4,
                VehicleClass::Multicopter,
            ),
            (
                MavAutopilot::MAV_AUTOPILOT_PX4,
                MavType::MAV_TYPE_VTOL_TILTROTOR,
                Firmware::Px4,
                VehicleClass::Vtol,
            ),
        ];
        for (autopilot, mavtype, firmware, class) in cases {
            assert_eq!(
                Profile::from_heartbeat(&heartbeat(autopilot, mavtype)),
                Profile::Resolved { firmware, class }
            );
        }
    }
}
