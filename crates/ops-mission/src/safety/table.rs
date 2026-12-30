//! The judged-premise table (design 4.12): one typed table per firmware release. Every name that
//! changes the return altitude or path, the fence altitude cap, or a judged link, RC or battery
//! failsafe is written, compared, recorded, sealed after its stage, or exempt with a reason.

use std::sync::LazyLock;

use ops_api::ParamName;
use simi_mavlink::{Firmware, FirmwareVersion};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Release {
    Copter45,
    Copter46,
    Copter47,
    Px4v118,
}

impl Release {
    pub const ALL: [Release; 4] = [
        Release::Copter45,
        Release::Copter46,
        Release::Copter47,
        Release::Px4v118,
    ];

    /// The table for `(major, minor)`. The patch is not looked at. `None` when there is none.
    pub fn of(firmware: Firmware, version: FirmwareVersion) -> Option<Release> {
        match (firmware, version.major, version.minor) {
            (Firmware::ArduPilot, 4, 5) => Some(Release::Copter45),
            (Firmware::ArduPilot, 4, 6) => Some(Release::Copter46),
            (Firmware::ArduPilot, 4, 7) => Some(Release::Copter47),
            (Firmware::Px4, 1, 18) => Some(Release::Px4v118),
            _ => None,
        }
    }

    /// `"copter-4.5"`, `"copter-4.6"`, `"copter-4.7"` or `"px4-1.18"`.
    pub fn id(self) -> &'static str {
        match self {
            Release::Copter45 => "copter-4.5",
            Release::Copter46 => "copter-4.6",
            Release::Copter47 => "copter-4.7",
            Release::Px4v118 => "px4-1.18",
        }
    }

    pub fn firmware(self) -> Firmware {
        match self {
            Release::Copter45 | Release::Copter46 | Release::Copter47 => Firmware::ArduPilot,
            Release::Px4v118 => Firmware::Px4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Write,
    Premise,
    /// Read only, compared inside these bits.
    Bits(u32),
    FenceStage,
    RallyStage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum When {
    Always,
    Battery,
    BatteryInstance,
    GcsJudged,
    RcChannel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Missing {
    Refuse,
    Skip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Allow {
    Any,
    OneOf(&'static [i64]),
    /// Every value but these.
    NoneOf(&'static [i64]),
    /// No value above this one.
    AtMost(i64),
}

impl Allow {
    pub fn admits(self, value: f64) -> bool {
        match self {
            Allow::Any => true,
            Allow::OneOf(values) => values.iter().any(|allowed| *allowed as f64 == value),
            Allow::NoneOf(values) => values.iter().all(|refused| *refused as f64 != value),
            Allow::AtMost(limit) => value <= limit as f64,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableRow {
    pub name: ParamName,
    /// The spelling of a renamed name in another release, picked by which one the vehicle lists.
    pub pair: Option<ParamName>,
    pub kind: Kind,
    pub when: When,
    pub missing: Missing,
    pub allow: Allow,
}

/// The release's table with the `BATTn` (n = 2..9) and `RCn` rows spelled out.
pub fn table(release: Release) -> Vec<TableRow> {
    rows(release).to_vec()
}

/// [`table`] without the copy.
pub(crate) fn rows(release: Release) -> &'static [TableRow] {
    static TABLES: LazyLock<Vec<Vec<TableRow>>> = LazyLock::new(|| {
        Release::ALL
            .iter()
            .map(|release| {
                SOURCE
                    .iter()
                    .filter(|source| source.releases.contains(release))
                    .flat_map(Source::spell_out)
                    .collect()
            })
            .collect()
    });
    let at = Release::ALL
        .iter()
        .position(|other| *other == release)
        .expect("every release is in ALL");
    &TABLES[at]
}

/// The number `n` of a spelled-out row such as `BATT2_MONITOR` or `RC3_MIN` after `prefix`.
pub(crate) fn instance(name: &str, prefix: &str) -> Option<i64> {
    name.strip_prefix(prefix)?.split('_').next()?.parse().ok()
}

/// One line of the design's machine table. A name `{a..b}` stands for each integer of the range.
struct Source {
    releases: &'static [Release],
    name: &'static str,
    pair: Option<&'static str>,
    kind: Kind,
    missing: Missing,
    when: When,
    allow: Allow,
}

impl Source {
    const fn pair(self, pair: &'static str) -> Source {
        Source {
            pair: Some(pair),
            ..self
        }
    }

    const fn allow(self, values: &'static [i64]) -> Source {
        Source {
            allow: Allow::OneOf(values),
            ..self
        }
    }

    const fn refuse(self, values: &'static [i64]) -> Source {
        Source {
            allow: Allow::NoneOf(values),
            ..self
        }
    }

    const fn at_most(self, limit: i64) -> Source {
        Source {
            allow: Allow::AtMost(limit),
            ..self
        }
    }

    fn spell_out(&self) -> Vec<TableRow> {
        let names = match (self.name.find('{'), self.name.find('}')) {
            (Some(open), Some(close)) => {
                let (low, high) = self.name[open + 1..close]
                    .split_once("..")
                    .expect("a range in braces");
                let low: u8 = low.parse().expect("a range bound");
                let high: u8 = high.parse().expect("a range bound");
                (low..=high)
                    .map(|n| format!("{}{n}{}", &self.name[..open], &self.name[close + 1..]))
                    .collect()
            }
            _ => vec![self.name.to_owned()],
        };
        names
            .iter()
            .map(|name| TableRow {
                name: param(name),
                pair: self.pair.map(param),
                kind: self.kind,
                when: self.when,
                missing: self.missing,
                allow: self.allow,
            })
            .collect()
    }
}

fn param(name: &str) -> ParamName {
    ParamName::new(name).expect("the table's names are parameter names")
}

const fn row(
    releases: &'static [Release],
    name: &'static str,
    kind: Kind,
    missing: Missing,
    when: When,
) -> Source {
    Source {
        releases,
        name,
        pair: None,
        kind,
        missing,
        when,
        allow: Allow::Any,
    }
}

const UNTIL_46: &[Release] = &[Release::Copter45, Release::Copter46];
const FROM_46: &[Release] = &[Release::Copter46, Release::Copter47];
const ONLY_47: &[Release] = &[Release::Copter47];
const COPTER: &[Release] = &[Release::Copter45, Release::Copter46, Release::Copter47];
const PX4: &[Release] = &[Release::Px4v118];

const WRITE: Kind = Kind::Write;
const PREMISE: Kind = Kind::Premise;
const FENCE_STAGE: Kind = Kind::FenceStage;
const REFUSE: Missing = Missing::Refuse;
const SKIP: Missing = Missing::Skip;
const ALWAYS: When = When::Always;
const BATTERY: When = When::Battery;
const INSTANCE: When = When::BatteryInstance;
const GCS: When = When::GcsJudged;
const CHANNEL: When = When::RcChannel;

/// ArduPilot battery failsafe actions but 5 (Terminate) and undefined values (Q7).
const AP_BATTERY_ACTIONS: &[i64] = &[0, 1, 2, 3, 4, 6, 7];
/// The first battery's critical actions that end on the ground or at home (Q27): voltage Critical
/// can come before the written Low action and replaces it.
const AP_CRITICAL_ACTIONS: &[i64] = &[1, 2, 3, 4, 6];
/// PX4 `CBRK_SUPPLY_CHK` key that switches the battery failsafe off (Q25).
const PX4_SUPPLY_BREAKER_KEY: i64 = 894_281;
/// PX4 `GF_ACTION` but 4 (Terminate) (Q16).
const PX4_FENCE_ACTIONS: &[i64] = &[0, 1, 2, 3, 5];

#[rustfmt::skip]
const SOURCE: &[Source] = &[
    row(UNTIL_46, "RTL_ALT", WRITE, REFUSE, ALWAYS).pair("RTL_ALT_M"),
    row(ONLY_47, "RTL_ALT_M", WRITE, REFUSE, ALWAYS).pair("RTL_ALT"),
    row(UNTIL_46, "RTL_ALT_FINAL", PREMISE, REFUSE, ALWAYS).pair("RTL_ALT_FINAL_M"),
    row(ONLY_47, "RTL_ALT_FINAL_M", PREMISE, REFUSE, ALWAYS).pair("RTL_ALT_FINAL"),
    row(UNTIL_46, "RTL_CLIMB_MIN", PREMISE, SKIP, ALWAYS).pair("RTL_CLIMB_MIN_M"),
    row(ONLY_47, "RTL_CLIMB_MIN_M", PREMISE, SKIP, ALWAYS).pair("RTL_CLIMB_MIN"),
    row(COPTER, "RTL_CONE_SLOPE", PREMISE, SKIP, ALWAYS),
    row(COPTER, "RTL_ALT_TYPE", PREMISE, REFUSE, ALWAYS),
    row(COPTER, "RALLY_TOTAL", Kind::RallyStage, SKIP, ALWAYS),
    row(COPTER, "OA_TYPE", PREMISE, SKIP, ALWAYS).allow(&[0]),
    row(COPTER, "MIS_RESTART", PREMISE, REFUSE, ALWAYS).allow(&[0]),
    row(UNTIL_46, "WPNAV_RADIUS", PREMISE, SKIP, ALWAYS).pair("WP_RADIUS_M"),
    row(ONLY_47, "WP_RADIUS_M", PREMISE, SKIP, ALWAYS).pair("WPNAV_RADIUS"),
    row(COPTER, "FENCE_ENABLE", FENCE_STAGE, SKIP, ALWAYS),
    row(FROM_46, "FENCE_AUTOENABLE", PREMISE, SKIP, ALWAYS),
    row(COPTER, "FENCE_TYPE", Kind::Bits(0b1111), SKIP, ALWAYS),
    row(COPTER, "FENCE_ALT_MAX", PREMISE, SKIP, ALWAYS),
    row(COPTER, "FENCE_MARGIN", PREMISE, SKIP, ALWAYS),
    row(ONLY_47, "FENCE_ALT_MAX_TP", PREMISE, SKIP, ALWAYS),
    row(COPTER, "FENCE_RADIUS", PREMISE, SKIP, ALWAYS),
    row(COPTER, "FENCE_ALT_MIN", PREMISE, SKIP, ALWAYS),
    row(ONLY_47, "FENCE_ALT_MIN_TP", PREMISE, SKIP, ALWAYS),
    row(FROM_46, "FENCE_OPTIONS", PREMISE, SKIP, ALWAYS),
    row(COPTER, "FENCE_ACTION", FENCE_STAGE, SKIP, ALWAYS),
    row(COPTER, "FENCE_TOTAL", FENCE_STAGE, SKIP, ALWAYS),
    row(COPTER, "FS_THR_ENABLE", WRITE, REFUSE, ALWAYS),
    row(COPTER, "FS_OPTIONS", WRITE, REFUSE, ALWAYS),
    row(COPTER, "FS_GCS_ENABLE", WRITE, REFUSE, ALWAYS),
    row(COPTER, "FS_GCS_TIMEOUT", WRITE, REFUSE, ALWAYS),
    row(COPTER, "FS_THR_VALUE", PREMISE, SKIP, ALWAYS),
    row(COPTER, "RCMAP_THROTTLE", PREMISE, SKIP, ALWAYS),
    row(COPTER, "RC{1..16}_MIN", PREMISE, SKIP, CHANNEL),
    row(COPTER, "RC{1..16}_MAX", PREMISE, SKIP, CHANNEL),
    row(COPTER, "RC_FS_TIMEOUT", PREMISE, SKIP, ALWAYS),
    row(COPTER, "RC_OPTIONS", PREMISE, REFUSE, ALWAYS),
    row(UNTIL_46, "SYSID_MYGCS", PREMISE, REFUSE, GCS).pair("MAV_GCS_SYSID"),
    row(ONLY_47, "MAV_GCS_SYSID", PREMISE, REFUSE, GCS).pair("SYSID_MYGCS"),
    row(ONLY_47, "MAV_GCS_SYSID_HI", PREMISE, REFUSE, GCS),
    row(COPTER, "BATT_MONITOR", PREMISE, REFUSE, BATTERY),
    row(COPTER, "BATT_CAPACITY", PREMISE, REFUSE, BATTERY),
    row(COPTER, "BATT_CRT_MAH", PREMISE, REFUSE, BATTERY),
    row(COPTER, "BATT_LOW_MAH", WRITE, REFUSE, BATTERY),
    row(COPTER, "BATT_FS_LOW_ACT", WRITE, REFUSE, BATTERY),
    row(COPTER, "BATT_FS_CRT_ACT", PREMISE, SKIP, BATTERY).allow(AP_CRITICAL_ACTIONS),
    row(COPTER, "BATT_CRT_VOLT", PREMISE, SKIP, BATTERY),
    row(COPTER, "BATT_LOW_TIMER", PREMISE, SKIP, BATTERY),
    row(COPTER, "BATT_FS_VOLTSRC", PREMISE, SKIP, BATTERY),
    row(COPTER, "BATT_LOW_VOLT", PREMISE, SKIP, BATTERY),
    row(COPTER, "BATT_OPTIONS", PREMISE, SKIP, BATTERY),
    row(COPTER, "BATT{2..9}_MONITOR", PREMISE, SKIP, BATTERY),
    row(COPTER, "BATT{2..9}_FS_LOW_ACT", PREMISE, SKIP, INSTANCE).allow(AP_BATTERY_ACTIONS),
    row(COPTER, "BATT{2..9}_FS_CRT_ACT", PREMISE, SKIP, INSTANCE).allow(AP_BATTERY_ACTIONS),
    row(COPTER, "BATT{2..9}_LOW_MAH", PREMISE, SKIP, INSTANCE),
    row(COPTER, "BATT{2..9}_CRT_MAH", PREMISE, SKIP, INSTANCE),
    row(COPTER, "BATT{2..9}_LOW_VOLT", PREMISE, SKIP, INSTANCE),
    row(COPTER, "BATT{2..9}_CRT_VOLT", PREMISE, SKIP, INSTANCE),
    row(COPTER, "BATT{2..9}_LOW_TIMER", PREMISE, SKIP, INSTANCE),
    row(COPTER, "BATT{2..9}_FS_VOLTSRC", PREMISE, SKIP, INSTANCE),
    row(COPTER, "BATT{2..9}_CAPACITY", PREMISE, SKIP, INSTANCE),
    row(COPTER, "BATT{2..9}_OPTIONS", PREMISE, SKIP, INSTANCE),
    row(COPTER, "AFS_ENABLE", PREMISE, SKIP, ALWAYS).allow(&[0]),
    row(COPTER, "TMODE_ENABLE", PREMISE, SKIP, ALWAYS).allow(&[0]),
    row(COPTER, "CHUTE_ENABLED", PREMISE, SKIP, ALWAYS),
    row(COPTER, "CHUTE_CRT_SINK", PREMISE, SKIP, ALWAYS).at_most(0),
    row(COPTER, "BATTA_MONITOR", PREMISE, SKIP, BATTERY).allow(&[0]),
    row(COPTER, "BATTB_MONITOR", PREMISE, SKIP, BATTERY).allow(&[0]),
    row(COPTER, "BATTC_MONITOR", PREMISE, SKIP, BATTERY).allow(&[0]),
    row(COPTER, "BATTD_MONITOR", PREMISE, SKIP, BATTERY).allow(&[0]),
    row(COPTER, "BATTE_MONITOR", PREMISE, SKIP, BATTERY).allow(&[0]),
    row(COPTER, "BATTF_MONITOR", PREMISE, SKIP, BATTERY).allow(&[0]),
    row(COPTER, "BATTG_MONITOR", PREMISE, SKIP, BATTERY).allow(&[0]),
    row(PX4, "RTL_RETURN_ALT", WRITE, REFUSE, ALWAYS),
    row(PX4, "RTL_TYPE", PREMISE, REFUSE, ALWAYS),
    row(PX4, "RTL_CONE_ANG", PREMISE, REFUSE, ALWAYS),
    row(PX4, "RTL_MIN_DIST", PREMISE, REFUSE, ALWAYS),
    row(PX4, "NAV_ACC_RAD", PREMISE, REFUSE, ALWAYS),
    row(PX4, "NAV_MC_ALT_RAD", PREMISE, SKIP, ALWAYS),
    row(PX4, "RTL_DESCEND_ALT", PREMISE, REFUSE, ALWAYS),
    row(PX4, "RTL_LAND_DELAY", PREMISE, SKIP, ALWAYS),
    row(PX4, "NAV_LTR_LAST_DL", PREMISE, SKIP, ALWAYS).allow(&[0]),
    row(PX4, "GF_ACTION", FENCE_STAGE, SKIP, ALWAYS).allow(PX4_FENCE_ACTIONS),
    row(PX4, "GF_MAX_HOR_DIST", PREMISE, SKIP, ALWAYS),
    row(PX4, "GF_MAX_VER_DIST", PREMISE, SKIP, ALWAYS),
    row(PX4, "NAV_RCL_ACT", WRITE, REFUSE, ALWAYS),
    row(PX4, "COM_RCL_EXCEPT", WRITE, REFUSE, ALWAYS),
    row(PX4, "COM_RC_IN_MODE", PREMISE, REFUSE, ALWAYS),
    row(PX4, "RC_MAP_FAILSAFE", PREMISE, SKIP, ALWAYS),
    row(PX4, "RC_MAP_THROTTLE", PREMISE, SKIP, ALWAYS),
    row(PX4, "RC{1..18}_MIN", PREMISE, SKIP, CHANNEL),
    row(PX4, "RC{1..18}_MAX", PREMISE, SKIP, CHANNEL),
    row(PX4, "RC_FAILS_THR", PREMISE, SKIP, ALWAYS),
    row(PX4, "COM_RC_LOSS_T", PREMISE, SKIP, ALWAYS),
    row(PX4, "COM_FAIL_ACT_T", PREMISE, SKIP, ALWAYS),
    row(PX4, "NAV_DLL_ACT", WRITE, REFUSE, ALWAYS),
    row(PX4, "COM_DL_LOSS_T", WRITE, REFUSE, ALWAYS),
    row(PX4, "COM_DLL_EXCEPT", WRITE, REFUSE, ALWAYS),
    row(PX4, "COM_LOW_BAT_ACT", WRITE, REFUSE, BATTERY),
    row(PX4, "BAT_CRIT_THR", WRITE, REFUSE, BATTERY),
    row(PX4, "BAT_LOW_THR", PREMISE, REFUSE, BATTERY),
    row(PX4, "BAT_EMERGEN_THR", PREMISE, REFUSE, BATTERY),
    row(PX4, "BAT1_SOURCE", PREMISE, REFUSE, BATTERY),
    row(PX4, "BAT2_SOURCE", PREMISE, SKIP, BATTERY),
    row(PX4, "BAT3_SOURCE", PREMISE, SKIP, BATTERY),
    row(PX4, "CBRK_SUPPLY_CHK", PREMISE, SKIP, ALWAYS).refuse(&[PX4_SUPPLY_BREAKER_KEY]),
    row(PX4, "COM_GNSSLOSS_ACT", PREMISE, SKIP, ALWAYS).allow(&[0, 1, 2]),
    row(PX4, "COM_POS_LOW_ACT", PREMISE, SKIP, ALWAYS).allow(&[0, 1, 2, 3, 5]),
    row(PX4, "COM_WIND_MAX_ACT", PREMISE, SKIP, ALWAYS).allow(&[0, 1, 2, 3, 5]),
    row(PX4, "COM_ARM_ODID", PREMISE, SKIP, ALWAYS).allow(&[0, 1, 2, 3, 4]),
];
