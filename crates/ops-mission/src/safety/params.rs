//! The firmware tables (design 4.11): `(firmware, names the list has, choice)` to one row per
//! parameter name. Bit rows of one name are merged, so no two fields own one bit.

use std::collections::BTreeSet;

use ops_api::ParamName;
use serde::{Deserialize, Serialize};
use simi_mavlink::{Firmware, ParamConvention, ParamEncodeError, ParamType, ParamValue};
use utoipa::ToSchema;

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

/// Every name the table may write or read on `firmware`, across the releases it supports.
pub fn table_names(firmware: Firmware) -> &'static [&'static str] {
    match firmware {
        Firmware::ArduPilot => &[
            "RTL_ALT",
            "RTL_ALT_M",
            "RTL_ALT_FINAL",
            "RTL_ALT_FINAL_M",
            "RTL_ALT_TYPE",
            "RTL_CONE_SLOPE",
            "FS_THR_ENABLE",
            "FS_OPTIONS",
            "FS_GCS_ENABLE",
            "FS_GCS_TIMEOUT",
            "SYSID_MYGCS",
            "MAV_GCS_SYSID",
            "MAV_GCS_SYSID_HI",
            "RC_OPTIONS",
            "BATT_MONITOR",
            "BATT_CAPACITY",
            "BATT_CRT_MAH",
            "BATT_LOW_MAH",
            "BATT_FS_LOW_ACT",
            "FENCE_ACTION",
            "FENCE_ENABLE",
            "FENCE_AUTOENABLE",
            "FENCE_TYPE",
            "FENCE_ALT_MAX",
            "FENCE_MARGIN",
        ],
        Firmware::Px4 => &[
            "RTL_RETURN_ALT",
            "RTL_DESCEND_ALT",
            "RTL_CONE_ANG",
            "RTL_TYPE",
            "NAV_RCL_ACT",
            "COM_RCL_EXCEPT",
            "COM_RC_IN_MODE",
            "NAV_DLL_ACT",
            "COM_DL_LOSS_T",
            "COM_DLL_EXCEPT",
            "COM_LOW_BAT_ACT",
            "BAT_CRIT_THR",
            "BAT_LOW_THR",
            "BAT_EMERGEN_THR",
            "BAT1_SOURCE",
            "GF_ACTION",
        ],
    }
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
/// ArduPilot `FENCE_TYPE` bit0, the altitude fence the return model reads. G2-17 sets the polygon
/// bit with every upload, so only this bit is recorded.
pub(crate) const AP_FENCE_ALT_BIT: u32 = 0b001;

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

/// Which name of each renamed pair the vehicle lists, and every name prepare reads.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Layout {
    pub firmware: Firmware,
    pub rtl_alt: (ParamName, Unit),
    /// ArduPilot's final return altitude.
    pub rtl_alt_final: Option<(ParamName, Unit)>,
    pub gcs_sysid: Option<GcsSysid>,
    /// In table order.
    pub reads: Vec<ParamName>,
}

impl Layout {
    pub(crate) fn of(index: &ParamIndex, profile: &SafetyProfile) -> Result<Layout, SafetyError> {
        let firmware = index.identity.firmware;
        let has = |name: &str| index.types.contains_key(&param_name(name));
        let battery = profile.battery.is_some();
        let (rtl_alt, rtl_alt_final, gcs_sysid, required, optional): (_, _, _, &[&str], &[&str]) =
            match firmware {
                Firmware::ArduPilot => {
                    let rtl_alt = renamed(&has, "rtl_alt", "RTL_ALT_M", "RTL_ALT")?;
                    let final_ =
                        renamed(&has, "rtl_alt_final", "RTL_ALT_FINAL_M", "RTL_ALT_FINAL")?;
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
                    let required: &[&str] = if battery {
                        &[
                            "RTL_ALT_TYPE",
                            "FS_THR_ENABLE",
                            "FS_OPTIONS",
                            "FS_GCS_ENABLE",
                            "FS_GCS_TIMEOUT",
                            "RC_OPTIONS",
                            "BATT_MONITOR",
                            "BATT_CAPACITY",
                            "BATT_CRT_MAH",
                            "BATT_LOW_MAH",
                            "BATT_FS_LOW_ACT",
                        ]
                    } else {
                        &[
                            "RTL_ALT_TYPE",
                            "FS_THR_ENABLE",
                            "FS_OPTIONS",
                            "FS_GCS_ENABLE",
                            "FS_GCS_TIMEOUT",
                            "RC_OPTIONS",
                        ]
                    };
                    (
                        rtl_alt,
                        Some(final_),
                        Some(gcs),
                        required,
                        &[
                            "RTL_CONE_SLOPE",
                            "BATT_MONITOR",
                            "BATT_CAPACITY",
                            "BATT_CRT_MAH",
                            "BATT_LOW_MAH",
                            "BATT_FS_LOW_ACT",
                            "FENCE_ACTION",
                            "FENCE_ENABLE",
                            "FENCE_AUTOENABLE",
                            "FENCE_TYPE",
                            "FENCE_ALT_MAX",
                            "FENCE_MARGIN",
                        ] as &[&str],
                    )
                }
                Firmware::Px4 => {
                    if !has("RTL_RETURN_ALT") {
                        return Err(missing(&param_name("RTL_RETURN_ALT")));
                    }
                    let required: &[&str] = if battery {
                        &[
                            "RTL_DESCEND_ALT",
                            "RTL_CONE_ANG",
                            "RTL_TYPE",
                            "NAV_RCL_ACT",
                            "COM_RCL_EXCEPT",
                            "COM_RC_IN_MODE",
                            "NAV_DLL_ACT",
                            "COM_DL_LOSS_T",
                            "COM_DLL_EXCEPT",
                            "COM_LOW_BAT_ACT",
                            "BAT_CRIT_THR",
                            "BAT_LOW_THR",
                            "BAT_EMERGEN_THR",
                            "BAT1_SOURCE",
                        ]
                    } else {
                        &[
                            "RTL_DESCEND_ALT",
                            "RTL_CONE_ANG",
                            "RTL_TYPE",
                            "NAV_RCL_ACT",
                            "COM_RCL_EXCEPT",
                            "COM_RC_IN_MODE",
                            "NAV_DLL_ACT",
                            "COM_DL_LOSS_T",
                            "COM_DLL_EXCEPT",
                        ]
                    };
                    let rtl_alt = (param_name("RTL_RETURN_ALT"), Unit::Metres);
                    (
                        rtl_alt,
                        None,
                        None,
                        required,
                        &[
                            "COM_LOW_BAT_ACT",
                            "BAT_CRIT_THR",
                            "BAT_LOW_THR",
                            "BAT_EMERGEN_THR",
                            "BAT1_SOURCE",
                            "GF_ACTION",
                        ] as &[&str],
                    )
                }
            };
        if let Some(name) = required.iter().find(|name| !has(name)) {
            return Err(missing(&param_name(name)));
        }
        let mut wanted: BTreeSet<&str> = required.iter().chain(optional).copied().collect();
        wanted.insert(rtl_alt.0.as_str());
        if let Some((name, _)) = &rtl_alt_final {
            wanted.insert(name.as_str());
        }
        match &gcs_sysid {
            Some(GcsSysid::One(name)) => {
                wanted.insert(name.as_str());
            }
            Some(GcsSysid::Range { low, high }) => {
                wanted.insert(low.as_str());
                wanted.insert(high.as_str());
            }
            None => {}
        }
        let reads = table_names(firmware)
            .iter()
            .filter(|name| wanted.contains(*name) && has(name))
            .map(|name| param_name(name))
            .collect();
        Ok(Layout {
            firmware,
            rtl_alt,
            rtl_alt_final,
            gcs_sysid,
            reads,
        })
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
        "RTL_ALT_TYPE" | "RTL_DESCEND_ALT" | "RTL_CONE_ANG" | "RTL_TYPE" => "rtl",
        "FS_THR_ENABLE" | "RC_OPTIONS" | "NAV_RCL_ACT" | "COM_RCL_EXCEPT" | "COM_RC_IN_MODE" => {
            "rc_loss"
        }
        "FS_GCS_ENABLE" | "FS_GCS_TIMEOUT" | "NAV_DLL_ACT" | "COM_DL_LOSS_T" | "COM_DLL_EXCEPT" => {
            "gcs_link_loss"
        }
        "FS_OPTIONS" => "failsafe_options",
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
