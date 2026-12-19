use mavlink::dialects::ardupilotmega::{
    AUTOPILOT_VERSION_DATA, HEARTBEAT_DATA, MavAutopilot, MavType,
};

use crate::modes::{self, ModeTable};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Firmware {
    Px4,
    ArduPilot,
}

/// What a vehicle runs, as far as its HEARTBEAT tells. Simi flies multirotors only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Profile {
    /// No HEARTBEAT yet, or one whose autopilot or vehicle type Simi does not know.
    Unresolved,
    /// A fixed-wing, VTOL or helicopter airframe. Seen and shown, never commanded.
    Unsupported { mav_type: u8 },
    /// A multirotor on a firmware Simi knows.
    Resolved { firmware: Firmware },
}

impl Profile {
    pub fn from_heartbeat(heartbeat: &HEARTBEAT_DATA) -> Self {
        match (
            airframe_of(heartbeat.mavtype),
            firmware_of(heartbeat.autopilot),
        ) {
            (Airframe::Unsupported, _) => Self::Unsupported {
                mav_type: heartbeat.mavtype as u8,
            },
            (Airframe::Multirotor, Some(firmware)) => Self::Resolved { firmware },
            _ => Self::Unresolved,
        }
    }

    pub fn mode_table(self) -> Option<&'static ModeTable> {
        match self {
            Self::Resolved { firmware } => Some(modes::mode_table(firmware)),
            Self::Unresolved | Self::Unsupported { .. } => None,
        }
    }
}

/// A flight controller's software version, from AUTOPILOT_VERSION `flight_sw_version`
/// (major, minor and patch in the top three bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FirmwareVersion {
    pub major: u8,
    pub minor: u8,
    pub patch: u8,
}

impl FirmwareVersion {
    /// `None` when the vehicle leaves the field zero, as it does before it knows its version.
    pub fn from_autopilot_version(version: &AUTOPILOT_VERSION_DATA) -> Option<Self> {
        let [major, minor, patch, _] = version.flight_sw_version.to_be_bytes();
        (version.flight_sw_version != 0).then_some(Self {
            major,
            minor,
            patch,
        })
    }
}

/// The build of a flight controller's software, from the same AUTOPILOT_VERSION frame as its
/// [`FirmwareVersion`]: `flight_sw_version` whole, with the build type in its last byte, and
/// `flight_custom_version` as the bytes the vehicle sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FirmwareBuild {
    pub sw_version: u32,
    pub custom_version: [u8; 8],
}

impl FirmwareBuild {
    /// `None` when `flight_sw_version` is zero.
    pub fn from_autopilot_version(version: &AUTOPILOT_VERSION_DATA) -> Option<Self> {
        (version.flight_sw_version != 0).then_some(Self {
            sw_version: version.flight_sw_version,
            custom_version: version.flight_custom_version,
        })
    }
}

/// PX4 releases (major, minor) whose mission and fence round trip passed the SITL scenario
/// `parity/e2e/scenarios/mission_roundtrip_wire.py`. Add a release only in the PR that runs that
/// scenario on it. Uploads to any other PX4 release are refused (spec A-24).
pub const PX4_VERIFIED_RELEASES: &[(u8, u8)] = &[(1, 18)];

pub fn px4_release_verified(version: FirmwareVersion) -> bool {
    PX4_VERIFIED_RELEASES.contains(&(version.major, version.minor))
}

fn firmware_of(autopilot: MavAutopilot) -> Option<Firmware> {
    match autopilot {
        MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA => Some(Firmware::ArduPilot),
        MavAutopilot::MAV_AUTOPILOT_PX4 => Some(Firmware::Px4),
        _ => None,
    }
}

enum Airframe {
    Multirotor,
    Unsupported,
    Other,
}

/// VTOL is the MAV_TYPE 19..=24 range the old setup wizard treated as VTOL. Types that are no
/// airframe at all (GCS, gimbal, generic) stay unresolved.
fn airframe_of(mav_type: MavType) -> Airframe {
    use MavType::*;
    match mav_type {
        MAV_TYPE_QUADROTOR | MAV_TYPE_COAXIAL | MAV_TYPE_HEXAROTOR | MAV_TYPE_OCTOROTOR
        | MAV_TYPE_TRICOPTER | MAV_TYPE_DODECAROTOR | MAV_TYPE_DECAROTOR => Airframe::Multirotor,
        MAV_TYPE_FIXED_WING
        | MAV_TYPE_HELICOPTER
        | MAV_TYPE_VTOL_TAILSITTER_DUOROTOR
        | MAV_TYPE_VTOL_TAILSITTER_QUADROTOR
        | MAV_TYPE_VTOL_TILTROTOR
        | MAV_TYPE_VTOL_FIXEDROTOR
        | MAV_TYPE_VTOL_TAILSITTER
        | MAV_TYPE_VTOL_TILTWING => Airframe::Unsupported,
        _ => Airframe::Other,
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
    fn build_comes_with_the_version() {
        let frame = AUTOPILOT_VERSION_DATA {
            flight_sw_version: u32::from_be_bytes([4, 6, 3, 192]),
            flight_custom_version: [0x61, 0x62, 0x63, 0x64, 0x31, 0x32, 0x33, 0x34],
            ..AUTOPILOT_VERSION_DATA::default()
        };
        assert_eq!(
            FirmwareBuild::from_autopilot_version(&frame),
            Some(FirmwareBuild {
                sw_version: 0x0406_03c0,
                custom_version: *b"abcd1234",
            })
        );
        assert_eq!(
            FirmwareVersion::from_autopilot_version(&frame),
            Some(FirmwareVersion {
                major: 4,
                minor: 6,
                patch: 3
            })
        );

        let unknown = AUTOPILOT_VERSION_DATA {
            flight_custom_version: *b"abcd1234",
            ..AUTOPILOT_VERSION_DATA::default()
        };
        assert_eq!(FirmwareBuild::from_autopilot_version(&unknown), None);
        assert_eq!(FirmwareVersion::from_autopilot_version(&unknown), None);
    }

    #[test]
    fn multirotors_resolve() {
        use MavType::*;
        for mavtype in [
            MAV_TYPE_QUADROTOR,
            MAV_TYPE_COAXIAL,
            MAV_TYPE_HEXAROTOR,
            MAV_TYPE_OCTOROTOR,
            MAV_TYPE_TRICOPTER,
            MAV_TYPE_DECAROTOR,
            MAV_TYPE_DODECAROTOR,
        ] {
            for (autopilot, firmware) in [
                (
                    MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
                    Firmware::ArduPilot,
                ),
                (MavAutopilot::MAV_AUTOPILOT_PX4, Firmware::Px4),
            ] {
                assert_eq!(
                    Profile::from_heartbeat(&heartbeat(autopilot, mavtype)),
                    Profile::Resolved { firmware },
                    "{mavtype:?}"
                );
            }
        }
    }

    #[test]
    fn unsupported_types_never_resolve() {
        use MavType::*;
        let unsupported = [
            (MAV_TYPE_FIXED_WING, 1),
            (MAV_TYPE_HELICOPTER, 4),
            (MAV_TYPE_VTOL_TAILSITTER_DUOROTOR, 19),
            (MAV_TYPE_VTOL_TAILSITTER_QUADROTOR, 20),
            (MAV_TYPE_VTOL_TILTROTOR, 21),
            (MAV_TYPE_VTOL_FIXEDROTOR, 22),
            (MAV_TYPE_VTOL_TAILSITTER, 23),
            (MAV_TYPE_VTOL_TILTWING, 24),
        ];
        for (mavtype, mav_type) in unsupported {
            for autopilot in [
                MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
                MavAutopilot::MAV_AUTOPILOT_PX4,
                MavAutopilot::MAV_AUTOPILOT_GENERIC,
            ] {
                let profile = Profile::from_heartbeat(&heartbeat(autopilot, mavtype));
                assert_eq!(profile, Profile::Unsupported { mav_type }, "{mavtype:?}");
                assert!(profile.mode_table().is_none(), "{mavtype:?}");
            }
        }
    }
}
