use mavlink::dialects::ardupilotmega::MavModeFlag;

use crate::profile::Firmware;

/// What a mode means for status and sequencing, independent of firmware naming.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModeCategory {
    Manual,
    AltitudeHold,
    PositionHold,
    Guided,
    AutoMission,
    Takeoff,
    Return,
    Landing,
    Other,
}

/// One row of a firmware mode table. Names follow pymavlink's `mode_string_v10` spelling.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct FlightMode {
    name: &'static str,
    custom_mode: u32,
    /// `None` where the old GCS had no category for the name. Status code treats it as unknown.
    category: Option<ModeCategory>,
    /// Only modes the old GCS verified with DO_SET_MODE in SITL can be requested.
    settable: bool,
}

impl FlightMode {
    pub fn name(&self) -> &'static str {
        self.name
    }

    pub fn custom_mode(&self) -> u32 {
        self.custom_mode
    }

    pub fn category(&self) -> Option<ModeCategory> {
        self.category
    }
}

/// How a firmware packs its mode into HEARTBEAT `custom_mode` and DO_SET_MODE params.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CustomModeLayout {
    /// ArduPilot: the mode number itself. DO_SET_MODE param2.
    Number,
    /// PX4: `main << 16 | sub << 24`, low 16 bits unused. DO_SET_MODE param2 = main, param3 = sub.
    Px4MainSub,
}

#[derive(Debug)]
pub struct ModeTable {
    layout: CustomModeLayout,
    modes: &'static [FlightMode],
    /// Requested name -> table name, used only when the requested name is not settable itself.
    aliases: &'static [(&'static str, &'static str)],
    hold: Option<&'static str>,
    resume: Option<&'static str>,
    takeoff: Option<&'static str>,
    /// The modes in which the firmware flies the uploaded mission, so a current-item change
    /// takes effect at once. Not the AutoMission category: ArduCopter CIRCLE is in it and does
    /// not fly the mission, AUTO_RTL is a Return mode that does.
    mission: &'static [&'static str],
}

/// A mode as decoded from a HEARTBEAT.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    Known(&'static FlightMode),
    /// `custom_mode` is `None` when the HEARTBEAT did not set MAV_MODE_FLAG_CUSTOM_MODE_ENABLED.
    Unknown {
        custom_mode: Option<u32>,
    },
}

impl Mode {
    pub fn name(self) -> Option<&'static str> {
        match self {
            Self::Known(mode) => Some(mode.name),
            Self::Unknown { .. } => None,
        }
    }

    pub fn category(self) -> Option<ModeCategory> {
        match self {
            Self::Known(mode) => mode.category,
            Self::Unknown { .. } => None,
        }
    }
}

/// A mode the vehicle can be asked to enter. Only a `ModeTable` hands these out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettableMode {
    pub(crate) layout: CustomModeLayout,
    mode: &'static FlightMode,
}

impl SettableMode {
    pub fn mode(self) -> &'static FlightMode {
        self.mode
    }
}

impl ModeTable {
    pub fn modes(&self) -> &'static [FlightMode] {
        self.modes
    }

    pub fn decode(&self, base_mode: MavModeFlag, custom_mode: u32) -> Mode {
        if !base_mode.contains(MavModeFlag::MAV_MODE_FLAG_CUSTOM_MODE_ENABLED) {
            return Mode::Unknown { custom_mode: None };
        }
        let key = match self.layout {
            CustomModeLayout::Number => custom_mode,
            CustomModeLayout::Px4MainSub => custom_mode & 0xFFFF_0000,
        };
        self.modes
            .iter()
            .find(|mode| mode.custom_mode == key)
            .map_or(
                Mode::Unknown {
                    custom_mode: Some(custom_mode),
                },
                Mode::Known,
            )
    }

    pub fn by_name(&self, name: &str) -> Option<&'static FlightMode> {
        self.modes.iter().find(|mode| mode.name == name)
    }

    /// Resolves an operator's mode request. A name another firmware uses for the same mode is
    /// accepted through the alias list, for example `MISSION` on ArduPilot.
    pub fn settable(&self, requested: &str) -> Option<SettableMode> {
        let settable = |name: &str| {
            self.by_name(name)
                .filter(|mode| mode.settable)
                .map(|mode| SettableMode {
                    layout: self.layout,
                    mode,
                })
        };
        settable(requested).or_else(|| {
            self.aliases
                .iter()
                .find(|(alias, _)| *alias == requested)
                .and_then(|(_, target)| settable(target))
        })
    }

    /// Where a pause sends the vehicle. A position-holding mode, because DO_PAUSE_CONTINUE is
    /// ignored outside a mission.
    pub fn hold(&self) -> Option<SettableMode> {
        self.hold.and_then(|name| self.settable(name))
    }

    /// Where a continue after a pause sends the vehicle.
    pub fn resume(&self) -> Option<SettableMode> {
        self.resume.and_then(|name| self.settable(name))
    }

    /// The mode the firmware shows while it carries out a takeoff command. `None` on ArduCopter:
    /// a GUIDED takeoff stays in GUIDED, and THROW waits for a throw.
    pub fn takeoff(&self) -> Option<&'static FlightMode> {
        self.takeoff.and_then(|name| self.by_name(name))
    }

    /// Whether the firmware flies its uploaded mission in `mode` (spec A-11, #125).
    pub fn flies_mission(&self, mode: &FlightMode) -> bool {
        self.mission.contains(&mode.name)
    }
}

/// Simi flies multirotors only, so a firmware has one table.
pub fn mode_table(firmware: Firmware) -> &'static ModeTable {
    match firmware {
        Firmware::ArduPilot => &ARDUCOPTER,
        Firmware::Px4 => &PX4,
    }
}

const fn row(
    name: &'static str,
    custom_mode: u32,
    category: Option<ModeCategory>,
    settable: bool,
) -> FlightMode {
    FlightMode {
        name,
        custom_mode,
        category,
        settable,
    }
}

const fn px4(main: u32, sub: u32) -> u32 {
    (main << 16) | (sub << 24)
}

use ModeCategory::{
    AltitudeHold, AutoMission, Guided, Landing, Manual, Other, PositionHold, Return, Takeoff,
};

const SET: bool = true;
const READ: bool = false;

static ARDUCOPTER: ModeTable = ModeTable {
    layout: CustomModeLayout::Number,
    modes: &[
        row("STABILIZE", 0, Some(Manual), SET),
        row("ACRO", 1, Some(Manual), READ),
        row("ALT_HOLD", 2, Some(AltitudeHold), READ),
        row("AUTO", 3, Some(AutoMission), SET),
        row("GUIDED", 4, Some(Guided), SET),
        row("LOITER", 5, Some(PositionHold), SET),
        row("RTL", 6, Some(Return), SET),
        row("CIRCLE", 7, Some(AutoMission), READ),
        row("POSITION", 8, Some(PositionHold), READ),
        row("LAND", 9, Some(Landing), SET),
        row("OF_LOITER", 10, Some(PositionHold), READ),
        row("DRIFT", 11, Some(Manual), READ),
        row("SPORT", 13, Some(Manual), READ),
        row("FLIP", 14, Some(Other), READ),
        row("AUTOTUNE", 15, Some(Other), READ),
        row("POSHOLD", 16, Some(PositionHold), READ),
        row("BRAKE", 17, Some(PositionHold), SET),
        row("THROW", 18, Some(Takeoff), READ),
        row("AVOID_ADSB", 19, Some(Guided), READ),
        row("GUIDED_NOGPS", 20, Some(Guided), READ),
        row("SMART_RTL", 21, Some(Return), READ),
        row("FLOWHOLD", 22, Some(PositionHold), READ),
        row("FOLLOW", 23, Some(AutoMission), READ),
        row("ZIGZAG", 24, Some(AutoMission), READ),
        row("SYSTEMID", 25, Some(Other), READ),
        row("AUTOROTATE", 26, Some(Landing), READ),
        row("AUTO_RTL", 27, Some(Return), READ),
        row("TURTLE", 28, None, READ),
        row("RATE_ACRO", 29, None, READ),
    ],
    aliases: &[("POSCTL", "LOITER"), ("MISSION", "AUTO")],
    hold: Some("BRAKE"),
    resume: Some("AUTO"),
    takeoff: None,
    mission: &["AUTO", "AUTO_RTL"],
};

static PX4: ModeTable = ModeTable {
    layout: CustomModeLayout::Px4MainSub,
    modes: &[
        row("MANUAL", px4(1, 0), Some(Manual), SET),
        row("ALTCTL", px4(2, 0), Some(AltitudeHold), SET),
        row("POSCTL", px4(3, 0), Some(PositionHold), SET),
        row("ACRO", px4(5, 0), Some(Manual), SET),
        row("OFFBOARD", px4(6, 0), Some(Guided), SET),
        row("STABILIZED", px4(7, 0), Some(Manual), SET),
        // Without TAKEOFF a vehicle in RTL or LAND cannot be sent back to POSCTL or LOITER to fly again.
        row("TAKEOFF", px4(4, 2), Some(Takeoff), SET),
        row("LOITER", px4(4, 3), Some(PositionHold), SET),
        row("MISSION", px4(4, 4), Some(AutoMission), SET),
        row("RTL", px4(4, 5), Some(Return), SET),
        row("LAND", px4(4, 6), Some(Landing), SET),
    ],
    aliases: &[("AUTO", "MISSION")],
    hold: Some("LOITER"),
    resume: Some("AUTO"),
    takeoff: Some("TAKEOFF"),
    // #126 G3: RTL with RTL_TYPE 1 flies the mission's items and follows MISSION_SET_CURRENT.
    mission: &["MISSION", "RTL"],
};

#[cfg(test)]
mod tests {
    use super::*;

    const CUSTOM: MavModeFlag = MavModeFlag::MAV_MODE_FLAG_CUSTOM_MODE_ENABLED;

    #[test]
    fn every_table_round_trips_custom_mode() {
        for table in [&ARDUCOPTER, &PX4] {
            for mode in table.modes {
                assert_eq!(table.decode(CUSTOM, mode.custom_mode), Mode::Known(mode));
                assert_eq!(table.by_name(mode.name), Some(mode));
            }
        }
    }

    #[test]
    fn names_and_custom_modes_are_unique_per_table() {
        for table in [&ARDUCOPTER, &PX4] {
            for (i, a) in table.modes.iter().enumerate() {
                for b in &table.modes[i + 1..] {
                    assert_ne!(a.name, b.name);
                    assert_ne!(a.custom_mode, b.custom_mode);
                }
            }
        }
    }

    #[test]
    fn decode_without_custom_flag_is_unknown() {
        assert_eq!(
            ARDUCOPTER.decode(MavModeFlag::empty(), 4),
            Mode::Unknown { custom_mode: None }
        );
        assert_eq!(
            ARDUCOPTER.decode(CUSTOM, 12),
            Mode::Unknown {
                custom_mode: Some(12)
            }
        );
    }

    #[test]
    fn hold_and_resume_follow_firmware() {
        let name = |mode: Option<SettableMode>| mode.map(|m| m.mode().name());
        assert_eq!(name(ARDUCOPTER.hold()), Some("BRAKE"));
        assert_eq!(name(ARDUCOPTER.resume()), Some("AUTO"));
        assert_eq!(name(PX4.hold()), Some("LOITER"));
        assert_eq!(name(PX4.resume()), Some("MISSION"));
    }

    #[test]
    fn takeoff_mode_follows_firmware() {
        assert_eq!(ARDUCOPTER.takeoff().map(FlightMode::name), None);
        assert_eq!(PX4.takeoff().map(FlightMode::name), Some("TAKEOFF"));
    }

    #[test]
    fn every_mission_mode_is_a_row() {
        for table in [&ARDUCOPTER, &PX4] {
            for name in table.mission {
                let mode = table.by_name(name).unwrap_or_else(|| panic!("{name}"));
                assert!(table.flies_mission(mode), "{name}");
            }
        }
        let flies = |table: &ModeTable| -> Vec<&str> {
            table
                .modes
                .iter()
                .filter(|mode| table.flies_mission(mode))
                .map(FlightMode::name)
                .collect()
        };
        assert_eq!(flies(&ARDUCOPTER), ["AUTO", "AUTO_RTL"]);
        // #126 G3: PX4 v1.18 RTL with RTL_TYPE 1 flies the mission's items and follows
        // MISSION_SET_CURRENT, so it counts whatever RTL_TYPE is.
        assert_eq!(flies(&PX4), ["MISSION", "RTL"]);
    }

    #[test]
    fn mode_table_has_no_plane() {
        let plane_only = [
            "FBWA", "FBWB", "CRUISE", "QHOVER", "QLOITER", "QRTL", "THERMAL",
        ];
        for firmware in [Firmware::ArduPilot, Firmware::Px4] {
            let table = mode_table(firmware);
            for name in plane_only {
                assert_eq!(table.by_name(name), None, "{firmware:?} {name}");
            }
        }
        assert!(std::ptr::eq(mode_table(Firmware::ArduPilot), &ARDUCOPTER));
        assert!(std::ptr::eq(mode_table(Firmware::Px4), &PX4));
    }
}
