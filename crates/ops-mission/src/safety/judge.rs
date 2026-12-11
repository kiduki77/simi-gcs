//! What prepare decides from the values it read: the refusals and warnings of design 2.2 to 2.4,
//! the return model and targets, and which names the read-back and the start check compare.

use std::collections::BTreeMap;

use ops_api::ParamName;
use simi_mavlink::{Firmware, ParamValue};

use super::link_loss::link_loss_names;
use super::params::{
    AP_FENCE_ALT_BIT, AP_FENCE_POLYGON_BIT, AP_GCS_RECORDED, GcsSysid, Layout, PX4_DLL_RECORDED,
    int_of, param_name,
};
use super::table::{Kind, When};
use super::{
    HoverCause, LinkLossChoice, LinkLossValues, ParamWrite, Px4Cone, RawParam, RcState, ReadSet,
    ReturnModel, ReturnTarget, ReturnTargets, SafetyError, SafetyWarning, TargetKind, Wanted,
};
use crate::plan::{FenceAction, MissionItem, PlanPoint, RallyPoint, ReserveAction, SafetyProfile};

/// The sysid Simi's heartbeat carries.
pub(crate) const OURS: i64 = 255;

/// `RTL_ALT_TYPE` the straight return model judges: relative to home (planning decision 22).
const RTL_ALT_TYPES: &[i64] = &[0];
/// PX4 `RTL_TYPE` that return in a straight line (R-X7). 2 and 4 follow the mission path; 5
/// lands where the vehicle is when no rally point is found (V3-B2).
const RTL_TYPES: &[i64] = &[0, 1, 3];
/// PX4 `COM_RC_IN_MODE` under which a lost RC is noticed (R-X11).
const RC_IN_MODES: &[i64] = &[0, 2, 3, 5, 6, 7, 8];
/// PX4 `BAT1_SOURCE` that report a battery state.
const BAT_SOURCES: &[i64] = &[0, 1, 2];
/// ArduPilot `BATT_MONITOR` without a current reading, so without a mAh failsafe (C10).
const VOLTAGE_ONLY_MONITORS: &[i64] = &[0, 3];
/// ArduPilot `RC_OPTIONS` bit0 ignores the receiver; bit2 ignores its failsafe flag.
const RC_IGNORE_RECEIVER: i64 = 0b001;
const RC_IGNORE_FAILSAFE_FLAG: i64 = 0b100;

/// The refusals of the read values, and the warnings that do not refuse. `rc_refuses` is false
/// for the preview, which shows an RC failsafe that cannot fire as `RcState::Unavailable`.
pub(crate) fn judge(
    layout: &Layout,
    read: &ReadSet,
    profile: &SafetyProfile,
    choice: LinkLossChoice,
    effective: LinkLossValues,
    rc_refuses: bool,
) -> Result<Vec<SafetyWarning>, SafetyError> {
    let mut warnings = Vec::new();
    if let (RcState::Unavailable { param, value }, true) =
        (rc_state(layout.firmware, read), rc_refuses)
    {
        return Err(SafetyError::RcFailsafeUnavailable {
            param: param_name(&param),
            value,
        });
    }
    let value = |name: &str| int_of(read, name);
    match layout.firmware {
        Firmware::ArduPilot => {
            if let Some(kind) = value("RTL_ALT_TYPE").filter(|kind| !RTL_ALT_TYPES.contains(kind)) {
                return Err(SafetyError::RtlAltTypeUnsupported { value: kind });
            }
            if value("RC_OPTIONS").is_some_and(|bits| bits & RC_IGNORE_FAILSAFE_FLAG != 0) {
                warnings.push(SafetyWarning::RcReceiverFailsafeFlagIgnored);
            }
            let heard = gcs_heard(layout, read);
            match choice {
                LinkLossChoice::Rtl { .. }
                | LinkLossChoice::Land { .. }
                | LinkLossChoice::Continue { .. } => {
                    if let Err(vehicle_gcs_sysid) = heard {
                        return Err(SafetyError::GcsSysidMismatch { vehicle_gcs_sysid });
                    }
                }
                LinkLossChoice::KeepVehicle {} => {
                    if heard.is_err() && effective.action != 0 {
                        warnings.push(SafetyWarning::GcsFailsafeInert);
                    }
                }
                LinkLossChoice::Off {} => {}
            }
            if let Some(battery) = profile.battery {
                if let Some(monitor) =
                    value("BATT_MONITOR").filter(|monitor| VOLTAGE_ONLY_MONITORS.contains(monitor))
                {
                    return Err(SafetyError::BatteryMonitorUnsuitable { monitor });
                }
                let capacity = value("BATT_CAPACITY").unwrap_or(0) as f64;
                let low = (f64::from(battery.min_percent) / 100.0 * capacity).round();
                let critical = real_of(read, "BATT_CRT_MAH").unwrap_or(0.0);
                if critical != 0.0 && low <= critical {
                    return Err(SafetyError::BatteryReserveOrder {
                        low,
                        critical,
                        emergency: None,
                    });
                }
            }
        }
        Firmware::Px4 => {
            if let Some(kind) = value("RTL_TYPE").filter(|kind| !RTL_TYPES.contains(kind)) {
                return Err(SafetyError::RtlTypeUnsupported { value: kind });
            }
            if let Some(battery) = profile.battery {
                if let Some(source) =
                    value("BAT1_SOURCE").filter(|source| !BAT_SOURCES.contains(source))
                {
                    return Err(SafetyError::BatteryMonitorUnsuitable { monitor: source });
                }
                // Compared as the float32 the vehicle holds: 15 % against a 0.15 threshold is not
                // below it.
                let critical = f32::from(battery.min_percent) / 100.0;
                let low = real32_of(read, "BAT_LOW_THR").unwrap_or(0.0);
                let emergency = real32_of(read, "BAT_EMERGEN_THR").unwrap_or(0.0);
                if !(emergency < critical && critical < low) {
                    return Err(SafetyError::BatteryReserveOrder {
                        low: f64::from(low),
                        critical: f64::from(battery.min_percent) / 100.0,
                        emergency: Some(f64::from(emergency)),
                    });
                }
            }
        }
    }
    allowed(layout, read, profile)?;
    if effective.action == 0 {
        warnings.insert(0, SafetyWarning::NoGcsFailsafe);
    }
    Ok(warnings)
}

/// Refuses a value outside its row's allowlist (Q7, Q16, Q23 to Q28), and an ArduCopter fence
/// altitude frame other than above home while the cap is in force (L4e): the model's cap is above
/// home.
fn allowed(layout: &Layout, read: &ReadSet, profile: &SafetyProfile) -> Result<(), SafetyError> {
    for listed in &layout.listed {
        let judged = match (listed.row.kind, listed.row.when) {
            // The stage writes its own value.
            (Kind::FenceStage, _) if profile.fence_action.is_some() => false,
            (_, When::Battery) => profile.battery.is_some(),
            _ => true,
        };
        let Some(value) = real_of(read, listed.name.as_str()) else {
            continue;
        };
        if judged && !listed.row.allow.admits(value) {
            return Err(SafetyError::ParamUnsupported {
                param: listed.name.clone(),
                value,
            });
        }
    }
    if let Some(frame) = real_of(read, "FENCE_ALT_MAX_TP")
        && frame != 1.0
        && fence_cap_m(read, profile).is_some()
    {
        return Err(SafetyError::ParamUnsupported {
            param: param_name("FENCE_ALT_MAX_TP"),
            value: frame,
        });
    }
    Ok(())
}

/// Whether ArduPilot's GCS failsafe counts our heartbeat: `Err` carries the sysid it hears.
fn gcs_heard(layout: &Layout, read: &ReadSet) -> Result<(), i64> {
    match &layout.gcs_sysid {
        None => Ok(()),
        Some(GcsSysid::One(name)) => {
            let sysid = int_of(read, name.as_str()).unwrap_or(0);
            if sysid == OURS { Ok(()) } else { Err(sysid) }
        }
        Some(GcsSysid::Range { low, high }) => {
            let low = int_of(read, low.as_str()).unwrap_or(0);
            let high = int_of(read, high.as_str()).unwrap_or(0);
            // A high end below the low end means the low sysid alone.
            let high = high.max(low);
            if (low..=high).contains(&OURS) {
                Ok(())
            } else {
                Err(low)
            }
        }
    }
}

/// Whether the RC failsafe fires on a lost transmitter and acts as the push sets it.
pub(crate) fn rc_state(firmware: Firmware, read: &ReadSet) -> RcState {
    let value = |name: &str| int_of(read, name);
    let raw = |names: &[&str]| {
        names
            .iter()
            .filter_map(|name| Some(RawParam::of(name, read.value(name)?)))
            .collect()
    };
    match firmware {
        Firmware::ArduPilot => {
            if let Some(bits) = value("RC_OPTIONS").filter(|bits| bits & RC_IGNORE_RECEIVER != 0) {
                return RcState::Unavailable {
                    param: "RC_OPTIONS".to_owned(),
                    value: bits,
                };
            }
            let options = value("FS_OPTIONS").unwrap_or(0);
            if value("FS_THR_ENABLE") == Some(1) && options & 0b101 == 0b100 {
                RcState::Enforced
            } else {
                RcState::NotEnforced {
                    params: raw(&["FS_THR_ENABLE", "FS_OPTIONS"]),
                }
            }
        }
        Firmware::Px4 => {
            if let Some(mode) = value("COM_RC_IN_MODE").filter(|mode| !RC_IN_MODES.contains(mode)) {
                return RcState::Unavailable {
                    param: "COM_RC_IN_MODE".to_owned(),
                    value: mode,
                };
            }
            let exceptions = value("COM_RCL_EXCEPT").unwrap_or(0);
            if value("NAV_RCL_ACT") == Some(2) && exceptions & 0b1_1111 == 0b0_0110 {
                RcState::Enforced
            } else {
                RcState::NotEnforced {
                    params: raw(&["NAV_RCL_ACT", "COM_RCL_EXCEPT"]),
                }
            }
        }
    }
}

/// The link-loss action and exception bits the vehicle flies with once `rows` land on `read`, or
/// the values read when the choice writes none.
pub(crate) fn effective_link_loss(
    firmware: Firmware,
    rows: &[ParamWrite],
    read: &ReadSet,
) -> LinkLossValues {
    let [action, _, exceptions] = link_loss_names(firmware);
    let landed = |name: &str| {
        let current = int_of(read, name).unwrap_or(0);
        match rows.iter().find(|row| row.name.as_str() == name) {
            Some(ParamWrite {
                wanted: Wanted::Value(value),
                ..
            }) => *value as i64,
            Some(ParamWrite {
                wanted: Wanted::Bits { mask, set },
                ..
            }) => (current & !i64::from(*mask)) | i64::from(*set),
            None => current,
        }
    };
    LinkLossValues {
        action: landed(action),
        exceptions: landed(exceptions),
    }
}

/// ArduPilot's final return altitude in metres.
pub(crate) fn rtl_alt_final_m(layout: &Layout, read: &ReadSet) -> Option<f64> {
    let (name, unit) = layout.rtl_alt_final.as_ref()?;
    Some(unit.to_metres(number(read.value(name.as_str())?)))
}

/// The mission-end warning (U12) for the item the vehicle flies last.
pub(crate) fn mission_end_warning(
    layout: &Layout,
    read: &ReadSet,
    effective: LinkLossValues,
    mission: &[MissionItem],
) -> Option<SafetyWarning> {
    let end = mission.last()?;
    super::mission_end_ignores_link_loss(
        layout.firmware,
        &effective,
        end,
        rtl_alt_final_m(layout, read),
    )
    .then(|| SafetyWarning::MissionEndIgnoresLinkLoss {
        end_step: kind_of(end),
    })
}

fn kind_of(item: &MissionItem) -> String {
    serde_json::to_value(item)
        .ok()
        .and_then(|value| value.get("kind")?.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// The vehicle's return altitude in metres as read.
pub(crate) fn vehicle_rtl_alt_m(layout: &Layout, read: &ReadSet) -> Option<f64> {
    let (name, unit) = &layout.rtl_alt;
    Some(unit.to_metres(number(read.value(name.as_str())?)))
}

/// ArduCopter's `FENCE_MARGIN` default: the return stays this far under `FENCE_ALT_MAX`.
const AP_FENCE_MARGIN_M: f64 = 2.0;

/// The fence is off and cannot turn itself on: `FENCE_ENABLE` 0, `FENCE_AUTOENABLE` 0 or not
/// listed (before 4.6), and no onboard fence stage, which turns it on. Only then does ArduPilot
/// return above `FENCE_ALT_MAX`.
fn fence_stays_off(read: &ReadSet, profile: &SafetyProfile) -> bool {
    profile.fence_action.is_none()
        && int_of(read, "FENCE_ENABLE") == Some(0)
        && int_of(read, "FENCE_AUTOENABLE").unwrap_or(0) == 0
}

/// ArduPilot's altitude fence cap on the return, `FENCE_ALT_MAX - FENCE_MARGIN`, when the fence
/// can be on and its altitude bit is set.
fn fence_cap_m(read: &ReadSet, profile: &SafetyProfile) -> Option<f64> {
    let altitude_fence = !fence_stays_off(read, profile)
        && int_of(read, "FENCE_TYPE").is_some_and(|bits| bits & i64::from(AP_FENCE_ALT_BIT) != 0);
    let margin = real_of(read, "FENCE_MARGIN").unwrap_or(AP_FENCE_MARGIN_M);
    real_of(read, "FENCE_ALT_MAX")
        .filter(|_| altitude_fence)
        .map(|max| max - margin)
}

/// ArduPilot `FENCE_TYPE` bits a return can breach: circle, polygon, floor (H1). The altitude
/// bit caps the return instead (L4a).
const AP_FENCE_RETURN_BITS: i64 = 0b1110;
/// PX4 `GF_ACTION` that only report a breach: none, warning (H3).
const PX4_FENCE_REPORTS: &[i64] = &[0, 1];

/// Whether a fence may cut a return this check does not judge (H1 to H4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FenceCut {
    Never,
    May,
    /// PX4 with no stage and no distance limit: only a fence the vehicle holds can (H4).
    IfOnboardFence,
}

/// Whether a fence may cut a return of a mission. A breach action that only reports never does;
/// otherwise the stage's action counts, or the value read when there is no stage.
pub(crate) fn fence_cut(firmware: Firmware, read: &ReadSet, profile: &SafetyProfile) -> FenceCut {
    let acts = match profile.fence_action {
        Some(action) => action != FenceAction::Report,
        None => match firmware {
            Firmware::ArduPilot => int_of(read, "FENCE_ACTION") != Some(0),
            Firmware::Px4 => {
                int_of(read, "GF_ACTION").is_none_or(|action| !PX4_FENCE_REPORTS.contains(&action))
            }
        },
    };
    if !acts {
        return FenceCut::Never;
    }
    match firmware {
        Firmware::ArduPilot => {
            let stage_polygon = if profile.fence_action.is_some() {
                i64::from(AP_FENCE_POLYGON_BIT)
            } else {
                0
            };
            let breachable = int_of(read, "FENCE_TYPE")
                .is_none_or(|bits| (bits | stage_polygon) & AP_FENCE_RETURN_BITS != 0);
            if !fence_stays_off(read, profile) && breachable {
                FenceCut::May
            } else {
                FenceCut::Never
            }
        }
        Firmware::Px4 => {
            let limited = |name| real_of(read, name).is_some_and(|limit| limit > 0.0);
            if profile.fence_action.is_some()
                || limited("GF_MAX_HOR_DIST")
                || limited("GF_MAX_VER_DIST")
            {
                FenceCut::May
            } else {
                FenceCut::IfOnboardFence
            }
        }
    }
}

/// ArduPilot `BATT_FS_CRT_ACT` Land: the only battery action that lands a hovering return.
const AP_BATTERY_LAND: i64 = 1;

/// A return that hovers over its destination instead of landing (2.12): ArduPilot
/// `RTL_ALT_FINAL` above 0, PX4 `RTL_LAND_DELAY` below 0. It passes with a warning only when the
/// battery failsafe is sure to land the vehicle there, and refuses otherwise (M1 to M6).
pub(crate) fn hover_bound(
    layout: &Layout,
    read: &ReadSet,
    profile: &SafetyProfile,
) -> Result<Option<SafetyWarning>, SafetyError> {
    let hover = match layout.firmware {
        Firmware::ArduPilot => layout
            .rtl_alt_final
            .as_ref()
            .and_then(|(name, _)| Some((name.clone(), real_of(read, name.as_str())?)))
            .filter(|(_, value)| *value > 0.0),
        Firmware::Px4 => real_of(read, "RTL_LAND_DELAY")
            .filter(|delay| *delay < 0.0)
            .map(|delay| (param_name("RTL_LAND_DELAY"), delay)),
    };
    let Some((param, value)) = hover else {
        return Ok(None);
    };
    let refuse = |cause| SafetyError::RtlHoverUnbounded {
        param: param.clone(),
        value,
        cause,
    };
    let battery = profile
        .battery
        .ok_or_else(|| refuse(HoverCause::NoBatteryReserve))?;
    let lands = match (battery.action, layout.firmware) {
        (ReserveAction::Land, _) => true,
        // An unlisted Critical action or threshold never lands (N3).
        (ReserveAction::Rtl, Firmware::ArduPilot) => {
            int_of(read, "BATT_FS_CRT_ACT") == Some(AP_BATTERY_LAND)
                && real_of(read, "BATT_CRT_MAH").is_some_and(|mah| mah > 0.0)
        }
        // `COM_LOW_BAT_ACT` 5 lands only at EMERGENCY, which never fires at threshold 0 (R6-B1).
        (ReserveAction::Rtl, Firmware::Px4) => {
            real_of(read, "BAT_EMERGEN_THR").is_some_and(|threshold| threshold > 0.0)
        }
    };
    if !lands {
        return Err(refuse(HoverCause::BatteryActionNeverLands));
    }
    Ok(Some(SafetyWarning::RtlHoverForever {
        param: param.as_str().to_owned(),
        value,
    }))
}

pub(crate) fn return_model(
    layout: &Layout,
    read: &ReadSet,
    profile: &SafetyProfile,
) -> ReturnModel {
    let rtl_alt_m = profile
        .rtl_alt_m
        .or_else(|| vehicle_rtl_alt_m(layout, read))
        .unwrap_or(0.0);
    match layout.firmware {
        Firmware::ArduPilot => ReturnModel::ArduPilot {
            rtl_alt_m,
            cone_slope: real_of(read, "RTL_CONE_SLOPE"),
            fence_alt_max_m: fence_cap_m(read, profile),
            climb_min_m: climb_min_m(read),
        },
        Firmware::Px4 => ReturnModel::Px4 {
            return_alt_m: rtl_alt_m,
            cone: px4_cone(read),
            rtl_type: int_of(read, "RTL_TYPE").unwrap_or(0) as i32,
        },
    }
}

/// ArduCopter's `RTL_CLIMB_MIN`, centimetres up to 4.6 and metres as `RTL_CLIMB_MIN_M` on 4.7. The
/// copter climbs `MAX(0, climb_min)`; 0 when the release lists neither.
fn climb_min_m(read: &ReadSet) -> f64 {
    real_of(read, "RTL_CLIMB_MIN_M")
        .or_else(|| real_of(read, "RTL_CLIMB_MIN").map(|cm| cm / 100.0))
        .unwrap_or(0.0)
        .max(0.0)
}

/// PX4 flies a cone only when `RTL_CONE_ANG` is above 0 (`rtl.cpp:603`), and bounds the angle to
/// 1..=89 (`rtl.cpp:623`). The three names are premises the table refuses to miss.
fn px4_cone(read: &ReadSet) -> Option<Px4Cone> {
    let angle = real_of(read, "RTL_CONE_ANG").filter(|&angle| angle > 0.0)?;
    Some(Px4Cone {
        half_angle_deg: angle.clamp(1.0, 89.0),
        min_dist_m: real_of(read, "RTL_MIN_DIST")?,
        acc_rad_m: real_of(read, "NAV_ACC_RAD")?,
    })
}

/// Every place the firmware may return to: home, every rally point, and for PX4 `RTL_TYPE` 1 and
/// 3 every landing of the mission. `home` is the vehicle's when it reported one; until then the
/// target is still listed, with no position (NaN, `null` in JSON).
pub(crate) fn return_targets(
    model: &ReturnModel,
    rally: &[RallyPoint],
    mission: Option<&[MissionItem]>,
    home: Option<PlanPoint>,
) -> ReturnTargets {
    let (return_alt_m, landings) = match *model {
        ReturnModel::ArduPilot { rtl_alt_m, .. } => (rtl_alt_m, false),
        ReturnModel::Px4 {
            return_alt_m,
            rtl_type,
            ..
        } => (return_alt_m, matches!(rtl_type, 1 | 3)),
    };
    let unknown = PlanPoint {
        lat_deg: f64::NAN,
        lon_deg: f64::NAN,
    };
    let mut candidates = vec![ReturnTarget {
        kind: TargetKind::Home,
        at: home.unwrap_or(unknown),
        return_alt_m,
        landing: None,
    }];
    for (index, point) in rally.iter().enumerate() {
        let return_alt_m = match model {
            // The vehicle climbs to the higher of the rally altitude and RTL_ALT (R-A7).
            ReturnModel::ArduPilot { .. } => return_alt_m.max(point.alt_m),
            // RTL_RETURN_ALT is above the destination (R-X7).
            ReturnModel::Px4 { .. } => point.alt_m + return_alt_m,
        };
        candidates.push(ReturnTarget {
            kind: TargetKind::Rally { index },
            at: point.at,
            return_alt_m,
            landing: None,
        });
    }
    if landings {
        let landed = crate::expand::landings(mission.unwrap_or_default(), home);
        for (step, at, alt) in landed {
            candidates.push(ReturnTarget {
                kind: TargetKind::MissionLanding { step },
                at,
                return_alt_m,
                landing: Some(alt),
            });
        }
    }
    ReturnTargets { candidates }
}

/// How the read-back and the start check compare a name the push does not write, or the part a
/// stage seals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Recorded {
    Whole,
    Bits(u32),
}

/// What the read-back and the start check compare besides the written values.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Comparisons {
    /// Compared whole with what prepare read.
    pub premises: Vec<ParamName>,
    /// Compared with what prepare read within the part recorded.
    pub recorded: BTreeMap<ParamName, Recorded>,
    /// Written by a stage of the push, so not compared with prepare: the final read-back records
    /// them once the stage verified (Q10 to Q12). `Bits` seals only those bits of a recorded name.
    pub sealed: BTreeMap<ParamName, Recorded>,
}

/// The table rows the vehicle lists, sorted by how the read-back and the start check compare them.
/// A row is compared only when its condition holds and it was read.
pub(crate) fn comparisons(
    layout: &Layout,
    read: &ReadSet,
    profile: &SafetyProfile,
    choice: LinkLossChoice,
) -> Comparisons {
    let mut out = Comparisons::default();
    let fence_stage = profile.fence_action.is_some();
    if profile.rtl_alt_m.is_none() && read.value(layout.rtl_alt.0.as_str()).is_some() {
        out.premises.push(layout.rtl_alt.0.clone());
    }
    for listed in &layout.listed {
        let name = &listed.name;
        let applies = match listed.row.when {
            When::Always | When::BatteryInstance | When::RcChannel => true,
            When::Battery => profile.battery.is_some(),
            When::GcsJudged => !matches!(choice, LinkLossChoice::Off {}),
        };
        if !applies || read.value(name.as_str()).is_none() {
            continue;
        }
        match listed.row.kind {
            Kind::Write => {}
            Kind::Premise => out.premises.push(name.clone()),
            Kind::Bits(bits) => {
                out.recorded.insert(name.clone(), Recorded::Bits(bits));
                if fence_stage && name.as_str() == "FENCE_TYPE" {
                    out.sealed
                        .insert(name.clone(), Recorded::Bits(AP_FENCE_POLYGON_BIT));
                }
            }
            Kind::FenceStage if !fence_stage => out.premises.push(name.clone()),
            Kind::FenceStage | Kind::RallyStage => {
                out.sealed.insert(name.clone(), Recorded::Whole);
            }
        }
    }
    if matches!(choice, LinkLossChoice::KeepVehicle {}) {
        let kept = match layout.firmware {
            Firmware::ArduPilot => [
                ("FS_GCS_ENABLE", Recorded::Whole),
                ("FS_GCS_TIMEOUT", Recorded::Whole),
                ("FS_OPTIONS", Recorded::Bits(AP_GCS_RECORDED)),
            ],
            Firmware::Px4 => [
                ("NAV_DLL_ACT", Recorded::Whole),
                ("COM_DL_LOSS_T", Recorded::Whole),
                ("COM_DLL_EXCEPT", Recorded::Bits(PX4_DLL_RECORDED)),
            ],
        };
        for (name, part) in kept {
            if read.value(name).is_some() {
                out.recorded.insert(param_name(name), part);
            }
        }
    }
    out
}

/// The battery monitor setting a reserve requires: ArduPilot `BATT_MONITOR`, PX4 `BAT1_SOURCE`.
pub(crate) fn battery_monitor(firmware: Firmware, read: &ReadSet) -> i64 {
    let name = match firmware {
        Firmware::ArduPilot => "BATT_MONITOR",
        Firmware::Px4 => "BAT1_SOURCE",
    };
    int_of(read, name).unwrap_or(0)
}

/// The names the preview shows as the vehicle's battery reserve.
pub(crate) fn battery_names(firmware: Firmware) -> &'static [&'static str] {
    match firmware {
        Firmware::ArduPilot => &[
            "BATT_MONITOR",
            "BATT_CAPACITY",
            "BATT_CRT_MAH",
            "BATT_LOW_MAH",
            "BATT_FS_LOW_ACT",
        ],
        Firmware::Px4 => &[
            "COM_LOW_BAT_ACT",
            "BAT_CRIT_THR",
            "BAT_LOW_THR",
            "BAT_EMERGEN_THR",
            "BAT1_SOURCE",
        ],
    }
}

pub(crate) fn number(value: ParamValue) -> f64 {
    match value {
        ParamValue::Int(value) => value as f64,
        ParamValue::Real(value) => f64::from(value),
    }
}

fn real_of(read: &ReadSet, name: &str) -> Option<f64> {
    read.value(name).map(number)
}

fn real32_of(read: &ReadSet, name: &str) -> Option<f32> {
    match read.value(name)? {
        ParamValue::Real(value) => Some(value),
        ParamValue::Int(value) => Some(value as f32),
    }
}
