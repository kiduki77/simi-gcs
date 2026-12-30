//! The writes (design 4.11): `(firmware, names the list has, choice)` to one row per parameter
//! name. Bit rows of one name are merged, so no two fields own one bit. Which names are read
//! comes from the release's table (design 4.12).

use std::collections::BTreeSet;
use std::sync::LazyLock;

use ops_api::ParamName;
use serde::{Deserialize, Serialize};
use simi_mavlink::{Firmware, ParamConvention, ParamEncodeError, ParamType, ParamValue};
use utoipa::ToSchema;

use super::table::{self, Missing, Release, TableRow, When, instance};
use super::{LinkLossChoice, ParamIndex, PortError, ReadSet, SafetyError};
use crate::plan::{ReserveAction, SafetyProfile};

/// The field of the profile, or the always-on RC row, a row serves.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SafetyField {
    RtlAlt,
    GcsLinkLoss,
    RcLoss,
    Battery,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Wanted {
    Value(f64),
    /// The bits of `mask` become those of `set`; every other bit stays the vehicle's.
    Bits {
        mask: u32,
        set: u32,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParamWrite {
    pub name: ParamName,
    pub wanted: Wanted,
    pub fields: BTreeSet<SafetyField>,
}

/// The rows to write for `profile` and `choice` on the vehicle whose list is `index` and whose
/// values are `read`, in the order they are written: exception bits before the actions that use
/// them, the timeout before the action it times.
pub fn rows(
    index: &ParamIndex,
    read: &ReadSet,
    profile: &SafetyProfile,
    choice: LinkLossChoice,
) -> Result<Vec<ParamWrite>, SafetyError> {
    let layout = Layout::of(index, profile)?;
    let mut rows = Vec::new();
    let mut row = |name: &str, wanted: Wanted, field: SafetyField| {
        rows.push(ParamWrite {
            name: param_name(name),
            wanted,
            fields: BTreeSet::from([field]),
        });
    };
    let timeout = choice.gcs_timeout_s().map(f64::from);
    match layout.firmware {
        Firmware::ArduPilot => {
            if let Some(m) = profile.rtl_alt_m {
                let (name, unit) = &layout.rtl_alt;
                row(
                    name.as_str(),
                    Wanted::Value(unit.of_metres(m)),
                    SafetyField::RtlAlt,
                );
            }
            row("FS_OPTIONS", ap_options(choice), SafetyField::RcLoss);
            if let Some(seconds) = timeout {
                row(
                    "FS_GCS_TIMEOUT",
                    Wanted::Value(seconds),
                    SafetyField::GcsLinkLoss,
                );
            }
            row("FS_THR_ENABLE", Wanted::Value(1.0), SafetyField::RcLoss);
            if let Some(action) = ap_gcs_action(choice) {
                row(
                    "FS_GCS_ENABLE",
                    Wanted::Value(action),
                    SafetyField::GcsLinkLoss,
                );
            }
            if let Some(battery) = profile.battery {
                let capacity = int_of(read, "BATT_CAPACITY")
                    .filter(|mah| *mah > 0)
                    .ok_or(SafetyError::BatteryCapacityUnknown)?;
                let low = (f64::from(battery.min_percent) / 100.0 * capacity as f64).round();
                let action = match battery.action {
                    ReserveAction::Rtl => 2.0,
                    ReserveAction::Land => 1.0,
                };
                row("BATT_LOW_MAH", Wanted::Value(low), SafetyField::Battery);
                row(
                    "BATT_FS_LOW_ACT",
                    Wanted::Value(action),
                    SafetyField::Battery,
                );
            }
        }
        Firmware::Px4 => {
            if let Some(m) = profile.rtl_alt_m {
                row("RTL_RETURN_ALT", Wanted::Value(m), SafetyField::RtlAlt);
            }
            row(
                "COM_RCL_EXCEPT",
                Wanted::Bits {
                    mask: PX4_RCL_MASK,
                    set: PX4_RCL_SET,
                },
                SafetyField::RcLoss,
            );
            if let Some(set) = px4_dll_exceptions(choice) {
                row(
                    "COM_DLL_EXCEPT",
                    Wanted::Bits {
                        mask: PX4_DLL_MASK,
                        set,
                    },
                    SafetyField::GcsLinkLoss,
                );
            }
            if let Some(seconds) = timeout {
                row(
                    "COM_DL_LOSS_T",
                    Wanted::Value(seconds),
                    SafetyField::GcsLinkLoss,
                );
            }
            row("NAV_RCL_ACT", Wanted::Value(2.0), SafetyField::RcLoss);
            if let Some(action) = px4_dll_action(choice) {
                row(
                    "NAV_DLL_ACT",
                    Wanted::Value(action),
                    SafetyField::GcsLinkLoss,
                );
            }
            if let Some(battery) = profile.battery {
                let action = match battery.action {
                    ReserveAction::Rtl => 5.0,
                    ReserveAction::Land => 2.0,
                };
                row(
                    "BAT_CRIT_THR",
                    Wanted::Value(f64::from(battery.min_percent) / 100.0),
                    SafetyField::Battery,
                );
                row(
                    "COM_LOW_BAT_ACT",
                    Wanted::Value(action),
                    SafetyField::Battery,
                );
            }
        }
    }
    if let Some(row) = rows
        .iter_mut()
        .find(|row| row.name.as_str() == "FS_OPTIONS")
        && choice.gcs_timeout_s().is_some()
    {
        row.fields.insert(SafetyField::GcsLinkLoss);
    }
    for row in &rows {
        if let Wanted::Value(value) = row.wanted {
            let ty = index
                .types
                .get(&row.name)
                .copied()
                .ok_or_else(|| missing(&row.name))?;
            encodable(layout.firmware, value, ty).map_err(|reason| SafetyError::ValueInvalid {
                name: row.name.clone(),
                reason,
            })?;
        }
    }
    Ok(rows)
}

/// Every name the tables of `firmware`'s releases write or read.
pub fn table_names(firmware: Firmware) -> &'static [&'static str] {
    static NAMES: LazyLock<[Vec<&'static str>; 2]> =
        LazyLock::new(|| [Firmware::ArduPilot, Firmware::Px4].map(names_of));
    match firmware {
        Firmware::ArduPilot => &NAMES[0],
        Firmware::Px4 => &NAMES[1],
    }
}

fn names_of(firmware: Firmware) -> Vec<&'static str> {
    let names: BTreeSet<&'static str> = Release::ALL
        .into_iter()
        .filter(|release| release.firmware() == firmware)
        .flat_map(table::rows)
        .map(|row| row.name.as_str())
        .collect();
    names.into_iter().collect()
}

/// ArduPilot `FS_OPTIONS`: bit0 continues Auto on RC loss (off), bit2 continues Guided on RC loss
/// (on). The active link-loss choices also own bit1 (continue Auto on GCS loss) and bit4 (ignore
/// GCS loss in the pilot modes and, on 4.5 and 4.6, in BRAKE).
const AP_RC_MASK: u32 = 0b0_0101;
const AP_RC_SET: u32 = 0b0_0100;
const AP_GCS_MASK: u32 = 0b1_0010;
/// The GCS bits `keep_vehicle` records without owning them.
pub(crate) const AP_GCS_RECORDED: u32 = AP_GCS_MASK;
/// PX4 1.18 `COM_RCL_EXCEPT`: every defined bit is owned; Auto modes and Offboard stay with the
/// GCS on RC loss.
const PX4_RCL_MASK: u32 = 0b1_1111;
const PX4_RCL_SET: u32 = 0b0_0110;
/// PX4 1.18 `COM_DLL_EXCEPT` bit0 Mission, bit1 Auto modes, bit2 Offboard.
const PX4_DLL_MASK: u32 = 0b111;
pub(crate) const PX4_DLL_RECORDED: u32 = PX4_DLL_MASK;
/// ArduPilot `FENCE_TYPE` bit0, the altitude fence the return model reads.
pub(crate) const AP_FENCE_ALT_BIT: u32 = 0b001;
/// ArduPilot `FENCE_TYPE` bit2, the polygon fence G2-17 turns on with every upload.
pub(crate) const AP_FENCE_POLYGON_BIT: u32 = 0b100;

fn ap_options(choice: LinkLossChoice) -> Wanted {
    let (mask, set) = match choice {
        LinkLossChoice::Rtl { .. } | LinkLossChoice::Land { .. } => {
            (AP_RC_MASK | AP_GCS_MASK, AP_RC_SET)
        }
        LinkLossChoice::Continue { .. } => (AP_RC_MASK | AP_GCS_MASK, AP_RC_SET | 0b1_0),
        LinkLossChoice::Off {} | LinkLossChoice::KeepVehicle {} => (AP_RC_MASK, AP_RC_SET),
    };
    Wanted::Bits { mask, set }
}

fn ap_gcs_action(choice: LinkLossChoice) -> Option<f64> {
    match choice {
        LinkLossChoice::Rtl { .. } | LinkLossChoice::Continue { .. } => Some(1.0),
        LinkLossChoice::Land { .. } => Some(5.0),
        LinkLossChoice::Off {} => Some(0.0),
        LinkLossChoice::KeepVehicle {} => None,
    }
}

fn px4_dll_action(choice: LinkLossChoice) -> Option<f64> {
    match choice {
        LinkLossChoice::Rtl { .. } | LinkLossChoice::Continue { .. } => Some(2.0),
        LinkLossChoice::Land { .. } => Some(3.0),
        LinkLossChoice::Off {} => Some(0.0),
        LinkLossChoice::KeepVehicle {} => None,
    }
}

fn px4_dll_exceptions(choice: LinkLossChoice) -> Option<u32> {
    match choice {
        LinkLossChoice::Rtl { .. } | LinkLossChoice::Land { .. } => Some(0),
        LinkLossChoice::Continue { .. } => Some(0b001),
        LinkLossChoice::Off {} | LinkLossChoice::KeepVehicle {} => None,
    }
}

/// The value as the vehicle will store it. An integer a float32 slot cannot hold exactly is
/// refused even for a real parameter, since the vehicle would store a neighbour (#113).
pub(crate) fn encodable(
    firmware: Firmware,
    value: f64,
    ty: ParamType,
) -> Result<ParamValue, ParamEncodeError> {
    let convention = ParamConvention::of(firmware);
    let wire = convention.encode(value, ty)?;
    if ty == ParamType::Real32 && value.fract() == 0.0 && f64::from(wire) != value {
        return Err(ParamEncodeError::NotRepresentable);
    }
    Ok(convention.decode(wire, ty))
}

/// How the profile's metres become a parameter of this name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unit {
    Centimetres,
    Metres,
}

impl Unit {
    fn of_metres(self, m: f64) -> f64 {
        match self {
            Unit::Centimetres => (m * 100.0).round(),
            Unit::Metres => m,
        }
    }

    pub(crate) fn to_metres(self, value: f64) -> f64 {
        match self {
            Unit::Centimetres => value / 100.0,
            Unit::Metres => value,
        }
    }
}

/// Where ArduPilot hears its GCS: one sysid before 4.7, a range from 4.7.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum GcsSysid {
    One(ParamName),
    Range { low: ParamName, high: ParamName },
}

/// One table row the vehicle lists, by the spelling it lists.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Listed {
    pub name: ParamName,
    pub row: &'static TableRow,
}

/// Which name of each renamed pair the vehicle lists, and the table rows it lists.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Layout {
    pub firmware: Firmware,
    pub rtl_alt: (ParamName, Unit),
    /// ArduPilot's final return altitude.
    pub rtl_alt_final: Option<(ParamName, Unit)>,
    pub gcs_sysid: Option<GcsSysid>,
    /// In table order.
    pub listed: Vec<Listed>,
}

impl Layout {
    pub(crate) fn of(index: &ParamIndex, profile: &SafetyProfile) -> Result<Layout, SafetyError> {
        let (release, _) = super::release_of(&index.identity)?;
        let firmware = index.identity.firmware;
        let has = |name: &str| index.types.contains_key(&param_name(name));
        let (rtl_alt, rtl_alt_final, gcs_sysid) = match firmware {
            Firmware::ArduPilot => {
                let rtl_alt = renamed(&has, "rtl_alt", "RTL_ALT_M", "RTL_ALT")?;
                let final_ = renamed(&has, "rtl_alt_final", "RTL_ALT_FINAL_M", "RTL_ALT_FINAL")?;
                let gcs = match (has("MAV_GCS_SYSID"), has("SYSID_MYGCS")) {
                    (true, true) => {
                        return Err(SafetyError::ParamAmbiguous {
                            names: vec![param_name("SYSID_MYGCS"), param_name("MAV_GCS_SYSID")],
                        });
                    }
                    (false, false) => {
                        return Err(SafetyError::ParamMissing {
                            field: "gcs_sysid",
                            names: vec![param_name("MAV_GCS_SYSID"), param_name("SYSID_MYGCS")],
                        });
                    }
                    (true, false) if !has("MAV_GCS_SYSID_HI") => {
                        return Err(SafetyError::ParamMissing {
                            field: "gcs_sysid",
                            names: vec![param_name("MAV_GCS_SYSID_HI")],
                        });
                    }
                    (true, false) => GcsSysid::Range {
                        low: param_name("MAV_GCS_SYSID"),
                        high: param_name("MAV_GCS_SYSID_HI"),
                    },
                    (false, true) => GcsSysid::One(param_name("SYSID_MYGCS")),
                };
                (rtl_alt, Some(final_), Some(gcs))
            }
            Firmware::Px4 => ((param_name("RTL_RETURN_ALT"), Unit::Metres), None, None),
        };
        let battery = profile.battery.is_some();
        let mut listed = Vec::new();
        for row in table::rows(release) {
            let spelled = [Some(&row.name), row.pair.as_ref()]
                .into_iter()
                .flatten()
                .find(|name| index.types.contains_key(*name));
            let required = row.missing == Missing::Refuse
                && match row.when {
                    When::Battery => battery,
                    // The GCS sysid names were resolved above.
                    When::GcsJudged => false,
                    When::Always | When::BatteryInstance | When::RcChannel => true,
                };
            match spelled {
                Some(name) => listed.push(Listed {
                    name: name.clone(),
                    row,
                }),
                None if required => return Err(missing(&row.name)),
                None => {}
            }
        }
        // A 4.5 or 4.6 vehicle that lists 4.7's GCS range is heard on both ends of it.
        if let Some(GcsSysid::Range { high, .. }) = &gcs_sysid
            && listed.iter().all(|listed| &listed.name != high)
            && let Some(gcs) = listed
                .iter()
                .find(|listed| listed.row.when == When::GcsJudged)
        {
            listed.push(Listed {
                name: high.clone(),
                row: gcs.row,
            });
        }
        Ok(Layout {
            firmware,
            rtl_alt,
            rtl_alt_final,
            gcs_sysid,
            listed,
        })
    }

    /// The first read: every listed row but the extra battery instances and the RC channels,
    /// which the values of this read pick.
    pub(crate) fn reads(&self) -> Vec<ParamName> {
        self.listed
            .iter()
            .filter(|listed| !matches!(listed.row.when, When::BatteryInstance | When::RcChannel))
            .map(|listed| listed.name.clone())
            .collect()
    }

    /// The second read (Q8, Q21): with a battery reserve, the rows of every extra battery whose
    /// `BATTn_MONITOR` is on, and the two rows of the channel the RC-loss threshold is read on.
    pub(crate) fn second_reads(&self, read: &ReadSet, profile: &SafetyProfile) -> Vec<ParamName> {
        let channel = rc_channel(self.firmware, read);
        let battery_on = |n: i64| int_of(read, &format!("BATT{n}_MONITOR")).is_some_and(|m| m != 0);
        self.listed
            .iter()
            .filter(|listed| {
                let name = listed.row.name.as_str();
                match listed.row.when {
                    When::BatteryInstance => {
                        profile.battery.is_some() && instance(name, "BATT").is_some_and(battery_on)
                    }
                    When::RcChannel => channel.is_some() && instance(name, "RC") == channel,
                    When::Always | When::Battery | When::GcsJudged => false,
                }
            })
            .map(|listed| listed.name.clone())
            .collect()
    }
}

/// The channel whose PWM the RC-loss threshold is compared with: ArduPilot's throttle channel;
/// PX4's `RC_MAP_FAILSAFE` when above 0, its throttle channel otherwise (`rc_update.cpp:423-428`).
fn rc_channel(firmware: Firmware, read: &ReadSet) -> Option<i64> {
    match firmware {
        Firmware::ArduPilot => int_of(read, "RCMAP_THROTTLE"),
        Firmware::Px4 => int_of(read, "RC_MAP_FAILSAFE")
            .filter(|n| *n > 0)
            .or_else(|| int_of(read, "RC_MAP_THROTTLE")),
    }
}

/// The one of a renamed pair the vehicle lists: `new` in metres, `old` in centimetres.
fn renamed(
    has: &impl Fn(&str) -> bool,
    field: &'static str,
    new: &str,
    old: &str,
) -> Result<(ParamName, Unit), SafetyError> {
    match (has(new), has(old)) {
        (true, true) => Err(SafetyError::ParamAmbiguous {
            names: vec![param_name(old), param_name(new)],
        }),
        (true, false) => Ok((param_name(new), Unit::Metres)),
        (false, true) => Ok((param_name(old), Unit::Centimetres)),
        (false, false) => Err(SafetyError::ParamMissing {
            field,
            names: vec![param_name(new), param_name(old)],
        }),
    }
}

fn missing(name: &ParamName) -> SafetyError {
    SafetyError::ParamMissing {
        field: field_of(name.as_str()),
        names: vec![name.clone()],
    }
}

/// The profile field, or always-on row, a required name serves.
fn field_of(name: &str) -> &'static str {
    match name {
        "RTL_RETURN_ALT" | "RTL_ALT" | "RTL_ALT_M" => "rtl_alt",
        "RTL_ALT_TYPE" | "RTL_DESCEND_ALT" | "RTL_CONE_ANG" | "RTL_TYPE" | "RTL_MIN_DIST"
        | "NAV_ACC_RAD" => "rtl",
        "FS_THR_ENABLE" | "RC_OPTIONS" | "NAV_RCL_ACT" | "COM_RCL_EXCEPT" | "COM_RC_IN_MODE" => {
            "rc_loss"
        }
        "FS_GCS_ENABLE" | "FS_GCS_TIMEOUT" | "NAV_DLL_ACT" | "COM_DL_LOSS_T" | "COM_DLL_EXCEPT" => {
            "gcs_link_loss"
        }
        "FS_OPTIONS" => "failsafe_options",
        "MIS_RESTART" => "mission_restart",
        _ => "battery",
    }
}

/// A name the table spells, which is always a valid parameter name.
pub(crate) fn param_name(name: &str) -> ParamName {
    ParamName::new(name).expect("the table's names are parameter names")
}

pub(crate) fn int_of(read: &ReadSet, name: &str) -> Option<i64> {
    match read.value(name)? {
        ParamValue::Int(value) => Some(value),
        ParamValue::Real(_) => None,
    }
}

/// How one row of a write call ended.
#[derive(Debug, Clone, PartialEq)]
pub enum RowOutcome {
    Unchanged(ParamValue),
    Written {
        previous: ParamValue,
        read: ParamValue,
        sends: u8,
    },
    Rejected {
        previous: ParamValue,
        read: ParamValue,
    },
    Unknown {
        previous: ParamValue,
    },
    Refused(PortError),
    NotAttempted,
}
