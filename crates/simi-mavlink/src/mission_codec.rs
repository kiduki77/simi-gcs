//! Mission items between what Simi plans and what a flight controller stores (spec A-24).
//!
//! A [`WireItem`] is one MISSION_ITEM_INT without its sequence number, target or mission type.
//! The codec turns the items Simi plans into the items a firmware expects and back. Every check
//! fails closed: an item list the codec cannot map exactly is refused, never repaired.

use mavlink::dialects::ardupilotmega::{MISSION_ITEM_INT_DATA, MavCmd, MavFrame, MavMissionType};

use crate::profile::{Firmware, FirmwareVersion, Profile, px4_release_verified};

/// Which of the vehicle's item lists an exchange reads or writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MissionKind {
    Mission,
    Fence,
    Rally,
}

impl MissionKind {
    pub fn wire(self) -> MavMissionType {
        match self {
            Self::Mission => MavMissionType::MAV_MISSION_TYPE_MISSION,
            Self::Fence => MavMissionType::MAV_MISSION_TYPE_FENCE,
            Self::Rally => MavMissionType::MAV_MISSION_TYPE_RALLY,
        }
    }
}

/// One mission item as MISSION_ITEM_INT carries it. `x` and `y` are degrees × 1e7 for global
/// frames.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WireItem {
    pub frame: MavFrame,
    pub command: MavCmd,
    pub current: u8,
    pub autocontinue: u8,
    pub params: [f32; 4],
    pub x: i32,
    pub y: i32,
    pub z: f32,
}

impl WireItem {
    pub fn to_wire(
        &self,
        seq: u16,
        target_system: u8,
        target_component: u8,
        kind: MissionKind,
    ) -> MISSION_ITEM_INT_DATA {
        let [param1, param2, param3, param4] = self.params;
        MISSION_ITEM_INT_DATA {
            param1,
            param2,
            param3,
            param4,
            x: self.x,
            y: self.y,
            z: self.z,
            seq,
            command: self.command,
            target_system,
            target_component,
            frame: self.frame,
            current: self.current,
            autocontinue: self.autocontinue,
            mission_type: kind.wire(),
        }
    }

    pub fn from_wire(item: &MISSION_ITEM_INT_DATA) -> Self {
        Self {
            frame: item.frame,
            command: item.command,
            current: item.current,
            autocontinue: item.autocontinue,
            params: [item.param1, item.param2, item.param3, item.param4],
            x: item.x,
            y: item.y,
            z: item.z,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CodecError {
    /// The vehicle's firmware or vehicle type is not known (`profile_unresolved`).
    ProfileUnresolved,
    /// The vehicle is not a multirotor (`vehicle_unsupported`).
    VehicleUnsupported { mav_type: u8 },
    /// A PX4 release whose round trip no SITL scenario verified, or an unknown release.
    Unverified { version: Option<FirmwareVersion> },
    /// The DO_JUMP at logical index `at` targets an item outside the mission.
    BadJump { at: usize },
    /// The nav item at logical index `at` is at latitude and longitude 0. ArduPilot reads that as
    /// the vehicle's own position, PX4 as 0°N 0°E.
    ZeroPosition { at: usize },
    /// Wire sequence numbers are not exactly 0..N-1.
    BadWireSeq,
    /// ArduPilot's item 0 is not a home waypoint.
    BadHome,
    /// More items than a MAVLink count can carry.
    TooManyItems,
    /// A fence polygon with fewer than three vertices.
    FenceTooFewVertices { polygon: usize },
    /// More fence vertices in all than the vehicle is known to store.
    FenceTooManyVertices { total: usize },
    /// The fence item at `seq` is not a vertex of a whole polygon.
    FenceBadItem { seq: u16 },
    /// The rally item at `seq` is not a rally point in the frame the GCS writes.
    RallyBadItem { seq: u16 },
}

impl CodecError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::ProfileUnresolved => "profile_unresolved",
            Self::VehicleUnsupported { .. } => "vehicle_unsupported",
            Self::Unverified { .. } => "codec_unverified",
            Self::BadJump { .. } => "codec_bad_jump",
            Self::ZeroPosition { .. } => "codec_zero_position",
            Self::BadWireSeq => "codec_bad_wire_seq",
            Self::BadHome => "codec_bad_home",
            Self::TooManyItems => "codec_too_many_items",
            Self::FenceTooFewVertices { .. } | Self::FenceTooManyVertices { .. } => {
                "fence_invalid_polygon"
            }
            Self::FenceBadItem { .. } => "fence_bad_items",
            Self::RallyBadItem { .. } => "rally_bad_items",
        }
    }
}

/// How one firmware stores mission items. A PX4 codec exists only for verified releases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MissionCodec {
    /// Wire item 0 is home; logical item `i` is wire item `i + 1`.
    ArduPilot,
    /// No home item. PX4 stores INT frames and NAV_TAKEOFF without a pitch.
    Px4,
}

impl MissionCodec {
    pub fn for_vehicle(
        profile: Profile,
        version: Option<FirmwareVersion>,
    ) -> Result<Self, CodecError> {
        match profile {
            Profile::Unresolved => Err(CodecError::ProfileUnresolved),
            Profile::Unsupported { mav_type } => Err(CodecError::VehicleUnsupported { mav_type }),
            Profile::Resolved {
                firmware: Firmware::ArduPilot,
            } => Ok(Self::ArduPilot),
            Profile::Resolved {
                firmware: Firmware::Px4,
            } => match version {
                Some(version) if px4_release_verified(version) => Ok(Self::Px4),
                _ => Err(CodecError::Unverified { version }),
            },
        }
    }

    pub fn encode(self, logical: &[WireItem]) -> Result<Vec<WireItem>, CodecError> {
        let wire = match self {
            Self::ArduPilot => {
                let mut wire = Vec::with_capacity(logical.len() + 1);
                wire.push(ARDUPILOT_HOME);
                for (at, item) in logical.iter().enumerate() {
                    let mut item = *item;
                    if item.command == MavCmd::MAV_CMD_DO_JUMP {
                        let target = jump_target(&item)
                            .filter(|target| (0.0..logical.len() as f64).contains(target))
                            .ok_or(CodecError::BadJump { at })?;
                        item.params[0] = (target + 1.0) as f32;
                    }
                    wire.push(item);
                }
                wire
            }
            Self::Px4 => {
                if let Some(at) = logical.iter().position(px4_reads_zero_literally) {
                    return Err(CodecError::ZeroPosition { at });
                }
                logical.iter().map(px4_canonical).collect()
            }
        };
        if wire.len() > usize::from(u16::MAX) {
            return Err(CodecError::TooManyItems);
        }
        Ok(wire)
    }

    #[expect(
        deprecated,
        reason = "ArduPilot builds still report home in GLOBAL_INT"
    )]
    pub fn decode(self, wire: &[MISSION_ITEM_INT_DATA]) -> Result<Vec<WireItem>, CodecError> {
        match self {
            Self::ArduPilot => {
                let Some((home, body)) = wire.split_first() else {
                    return Ok(Vec::new());
                };
                check_seq(wire)?;
                if home.command != MavCmd::MAV_CMD_NAV_WAYPOINT
                    || !matches!(
                        home.frame,
                        MavFrame::MAV_FRAME_GLOBAL | MavFrame::MAV_FRAME_GLOBAL_INT
                    )
                {
                    return Err(CodecError::BadHome);
                }
                body.iter()
                    .enumerate()
                    .map(|(at, item)| {
                        let mut item = WireItem::from_wire(item);
                        if item.command == MavCmd::MAV_CMD_DO_JUMP {
                            let target = jump_target(&item)
                                .map(|target| target - 1.0)
                                .filter(|target| (0.0..body.len() as f64).contains(target))
                                .ok_or(CodecError::BadJump { at })?;
                            item.params[0] = target as f32;
                        }
                        Ok(item)
                    })
                    .collect()
            }
            Self::Px4 => Ok(wire
                .iter()
                .map(|item| WireItem {
                    current: 0,
                    ..px4_canonical(&WireItem::from_wire(item))
                })
                .collect()),
        }
    }
}

/// A placeholder ArduPilot overwrites with the real home.
const ARDUPILOT_HOME: WireItem = WireItem {
    frame: MavFrame::MAV_FRAME_GLOBAL,
    command: MavCmd::MAV_CMD_NAV_WAYPOINT,
    current: 0,
    autocontinue: 1,
    params: [0.0; 4],
    x: 0,
    y: 0,
    z: 0.0,
};

/// The DO_JUMP target, rounded half to even as the old Python codec did.
fn jump_target(item: &WireItem) -> Option<f64> {
    let target = f64::from(item.params[0]).round_ties_even();
    target.is_finite().then_some(target)
}

pub(crate) fn check_seq(wire: &[MISSION_ITEM_INT_DATA]) -> Result<(), CodecError> {
    let contiguous = wire
        .iter()
        .enumerate()
        .all(|(index, item)| usize::from(item.seq) == index);
    if contiguous {
        Ok(())
    } else {
        Err(CodecError::BadWireSeq)
    }
}

/// A nav item at 0,0, which PX4 flies to 0°N 0°E where ArduPilot stays in place.
fn px4_reads_zero_literally(item: &WireItem) -> bool {
    matches!(
        item.command,
        MavCmd::MAV_CMD_NAV_TAKEOFF
            | MavCmd::MAV_CMD_NAV_WAYPOINT
            | MavCmd::MAV_CMD_NAV_LOITER_TIME
            | MavCmd::MAV_CMD_NAV_LOITER_TURNS
            | MavCmd::MAV_CMD_NAV_LOITER_UNLIM
            | MavCmd::MAV_CMD_NAV_LOITER_TO_ALT
            | MavCmd::MAV_CMD_NAV_LAND
    ) && item.x == 0
        && item.y == 0
}

/// What PX4 hands back for an item it stored (measured on PX4 1.15.4 SITL by the old GCS).
#[expect(deprecated, reason = "PX4 stores the INT frame variants")]
fn px4_canonical(item: &WireItem) -> WireItem {
    let mut item = *item;
    item.frame = match item.frame {
        MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT => MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT_INT,
        MavFrame::MAV_FRAME_GLOBAL => MavFrame::MAV_FRAME_GLOBAL_INT,
        frame => frame,
    };
    if item.command == MavCmd::MAV_CMD_NAV_TAKEOFF && item.params[0] != 0.0 {
        item.params[0] = 0.0;
    }
    item
}

#[cfg(test)]
mod tests {
    use super::*;

    const PX4: Profile = Profile::Resolved {
        firmware: Firmware::Px4,
    };
    const ARDUCOPTER: Profile = Profile::Resolved {
        firmware: Firmware::ArduPilot,
    };

    fn version(major: u8, minor: u8, patch: u8) -> Option<FirmwareVersion> {
        Some(FirmwareVersion {
            major,
            minor,
            patch,
        })
    }

    fn waypoint(x: i32) -> WireItem {
        WireItem {
            frame: MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT,
            command: MavCmd::MAV_CMD_NAV_WAYPOINT,
            current: 0,
            autocontinue: 1,
            params: [0.0; 4],
            x,
            y: 1_272_059_363,
            z: 30.0,
        }
    }

    fn jump(target: f32) -> WireItem {
        WireItem {
            frame: MavFrame::MAV_FRAME_MISSION,
            command: MavCmd::MAV_CMD_DO_JUMP,
            params: [target, 2.0, 0.0, 0.0],
            x: 0,
            y: 0,
            z: 0.0,
            ..waypoint(0)
        }
    }

    fn on_wire(items: &[WireItem]) -> Vec<MISSION_ITEM_INT_DATA> {
        items
            .iter()
            .enumerate()
            .map(|(seq, item)| item.to_wire(seq as u16, 255, 0, MissionKind::Mission))
            .collect()
    }

    #[test]
    fn a24_px4_codec_rejects_unverified() {
        for unverified in [
            None,
            version(1, 17, 0),
            version(1, 19, 0),
            version(2, 18, 0),
        ] {
            assert_eq!(
                MissionCodec::for_vehicle(PX4, unverified),
                Err(CodecError::Unverified {
                    version: unverified
                })
            );
            assert_eq!(
                CodecError::Unverified {
                    version: unverified
                }
                .code(),
                "codec_unverified"
            );
        }
        assert_eq!(
            MissionCodec::for_vehicle(PX4, version(1, 18, 0)),
            Ok(MissionCodec::Px4)
        );
        assert_eq!(
            MissionCodec::for_vehicle(PX4, version(1, 18, 3)),
            Ok(MissionCodec::Px4)
        );
        assert_eq!(
            MissionCodec::for_vehicle(Profile::Unresolved, version(1, 18, 0)),
            Err(CodecError::ProfileUnresolved)
        );
        assert_eq!(
            MissionCodec::for_vehicle(ARDUCOPTER, None),
            Ok(MissionCodec::ArduPilot)
        );
    }

    #[test]
    #[expect(
        deprecated,
        reason = "ArduPilot builds still report home in GLOBAL_INT"
    )]
    fn a24_ardupilot_codec_rejects_seq_gap_and_bad_home() {
        let codec = MissionCodec::ArduPilot;
        let logical = [waypoint(1), waypoint(2), jump(0.0)];
        let wire = on_wire(&codec.encode(&logical).unwrap());
        assert_eq!(wire.len(), 4, "home goes in front");
        assert_eq!(wire[3].param1, 1.0, "jump target moves past home");
        assert_eq!(codec.decode(&wire).unwrap(), logical);

        let mut gap = wire.clone();
        gap.remove(2);
        assert_eq!(codec.decode(&gap), Err(CodecError::BadWireSeq));
        let mut duplicate = wire.clone();
        duplicate[2].seq = 1;
        assert_eq!(codec.decode(&duplicate), Err(CodecError::BadWireSeq));
        let shifted: Vec<_> = wire
            .iter()
            .map(|item| MISSION_ITEM_INT_DATA {
                seq: item.seq + 1,
                ..*item
            })
            .collect();
        assert_eq!(codec.decode(&shifted), Err(CodecError::BadWireSeq));

        let mut takeoff_home = wire.clone();
        takeoff_home[0].command = MavCmd::MAV_CMD_NAV_TAKEOFF;
        assert_eq!(codec.decode(&takeoff_home), Err(CodecError::BadHome));
        let mut relative_home = wire.clone();
        relative_home[0].frame = MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT;
        assert_eq!(codec.decode(&relative_home), Err(CodecError::BadHome));
        let mut int_home = wire.clone();
        int_home[0].frame = MavFrame::MAV_FRAME_GLOBAL_INT;
        assert!(
            codec.decode(&int_home).is_ok(),
            "some builds report home as GLOBAL_INT"
        );

        let mut jump_to_home = wire;
        jump_to_home[3].param1 = 0.0;
        assert_eq!(
            codec.decode(&jump_to_home),
            Err(CodecError::BadJump { at: 2 })
        );
        assert_eq!(
            codec.encode(&[waypoint(1), jump(2.0)]),
            Err(CodecError::BadJump { at: 1 })
        );
        assert_eq!(
            codec.encode(&[jump(f32::NAN)]),
            Err(CodecError::BadJump { at: 0 })
        );
        assert_eq!(codec.decode(&[]), Ok(Vec::new()));
    }

    #[test]
    fn encode_refuses_more_items_than_a_count_carries() {
        let items = vec![waypoint(1); usize::from(u16::MAX)];
        assert_eq!(
            MissionCodec::ArduPilot.encode(&items),
            Err(CodecError::TooManyItems)
        );
        assert!(MissionCodec::Px4.encode(&items).is_ok());
    }

    #[test]
    fn px4_names_a_zero_waypoint_by_its_logical_index_past_commands() {
        let zero = WireItem {
            x: 0,
            y: 0,
            ..waypoint(0)
        };
        let items = [waypoint(1), jump(0.0), waypoint(2), jump(2.0), zero];
        assert_eq!(
            MissionCodec::Px4.encode(&items),
            Err(CodecError::ZeroPosition { at: 4 })
        );
    }
}
