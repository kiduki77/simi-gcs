//! QGroundControl `.plan` files (spec MIS-21). Export writes the items upload sends, from the one
//! expansion upload uses. Import is the reverse, and it is exact or refused: a file is read into a
//! plan, the plan is written out again, and any item that does not come back the same (command,
//! frame, parameters, position, altitude) refuses the whole file. Nothing is guessed, so an altitude
//! keeps the frame the file gave it, and a frame Simi cannot name is refused.
//!
//! Values are the vehicle's: latitude and longitude at 1e-7 degrees, parameters and altitude as
//! 32-bit floats. The file format is QGC's own (`fileType` `Plan`, version 1, mission version 2).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use simi_mavlink::mavlink::dialects::ardupilotmega::{MavCmd, MavFrame};
use simi_mavlink::{Firmware, WireItem};
use utoipa::ToSchema;

use crate::expand::expand_order;
use crate::plan::{
    AltitudeFrame, MissionItem, MissionPlan, PlanAltitude, PlanPoint, PlanStep, PlanVersion,
    SafetyProfile, SpeedType, StepRef, YawDirection,
};
use crate::validate::{self, Checks, MAX_MISSION_ITEMS, PlanFence, PlanFences, PlanIssue};

const FILE_VERSION: u32 = 1;
const MISSION_VERSION: u32 = 2;
const GEOFENCE_VERSION: u32 = 2;
const RALLY_VERSION: u32 = 2;
const POLYGON_VERSION: u32 = 1;
/// A plan has no vehicle, so the file names an ArduPilot quadrotor as the old GCS did. QGC uses it
/// only to name items.
const MAV_AUTOPILOT_ARDUPILOTMEGA: u8 = 3;
const MAV_TYPE_QUADROTOR: u8 = 2;
/// QGC `AltitudeMode`.
const ALTITUDE_MODE_RELATIVE: u8 = 1;
const ALTITUDE_MODE_ABSOLUTE: u8 = 2;
const ALTITUDE_MODE_TERRAIN_FRAME: u8 = 4;
const SIMPLE_ITEM: &str = "SimpleItem";

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct QgcPlanFile {
    #[serde(rename = "fileType")]
    pub file_type: String,
    #[serde(rename = "geoFence")]
    pub geo_fence: QgcGeoFence,
    #[serde(rename = "groundStation")]
    pub ground_station: String,
    pub mission: QgcMission,
    #[serde(rename = "rallyPoints")]
    pub rally_points: QgcRallyPoints,
    pub version: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct QgcGeoFence {
    /// Always empty: Simi fences are polygons.
    pub circles: Vec<Value>,
    pub polygons: Vec<QgcFencePolygon>,
    pub version: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct QgcFencePolygon {
    /// A keep-in zone; a keep-out zone is `false`.
    pub inclusion: bool,
    /// `[latitude, longitude]` pairs, the ring not closed.
    pub polygon: Vec<[f64; 2]>,
    pub version: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct QgcMission {
    #[serde(rename = "firmwareType")]
    pub firmware_type: u8,
    #[serde(rename = "globalPlanAltitudeMode")]
    pub global_plan_altitude_mode: u8,
    pub items: Vec<QgcItem>,
    /// `[latitude, longitude, altitude]`. The altitude is 0: plan altitudes are not above sea
    /// level.
    #[serde(rename = "plannedHomePosition")]
    pub planned_home_position: [f64; 3],
    #[serde(rename = "vehicleType")]
    pub vehicle_type: u8,
    pub version: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct QgcRallyPoints {
    /// Always empty: rally points are not in a version 1 plan.
    pub points: Vec<Value>,
    pub version: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct QgcItem {
    /// Present on items with a position.
    #[serde(flatten)]
    pub altitude: Option<QgcItemAltitude>,
    #[serde(rename = "autoContinue")]
    pub auto_continue: bool,
    pub command: u16,
    /// The item's number from 1. A jump's param1 names it.
    #[serde(rename = "doJumpId")]
    pub do_jump_id: u32,
    pub frame: u8,
    /// param1 to param4, latitude, longitude, altitude. `null` is NaN.
    pub params: Vec<Option<f64>>,
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct QgcItemAltitude {
    #[serde(rename = "AMSLAltAboveTerrain")]
    pub amsl_alt_above_terrain: Option<f64>,
    #[serde(rename = "Altitude")]
    pub altitude: f64,
    #[serde(rename = "AltitudeMode")]
    pub altitude_mode: u8,
}

/// Why a lane cannot be written as a `.plan` file.
#[derive(Debug, Clone, PartialEq)]
pub enum ExportError {
    /// The lane does not pass the plan check.
    Issues(Vec<PlanIssue>),
    /// No step has a position, so the file has no home to write (0, 0 is in the Gulf of Guinea).
    NoHome,
    /// The fence registry is not read yet, so the file's fences are unknown.
    FencesUnknown,
}

/// The `.plan` file for a vehicle given `lane` (`None` for a plan without lanes), with the fences
/// it flies under: those the plan names and those for every vehicle.
pub fn export(
    plan: &MissionPlan,
    lane: Option<&str>,
    fences: &PlanFences,
) -> Result<QgcPlanFile, ExportError> {
    let issues = validate::for_lane(plan, lane, &Checks::default());
    if !issues.is_empty() {
        return Err(ExportError::Issues(issues));
    }
    let PlanFences::Loaded(registered) = fences else {
        return Err(ExportError::FencesUnknown);
    };
    let order = plan.flight_order(lane.and_then(|id| plan.lane(id)));
    let home = planned_home(&order).ok_or(ExportError::NoHome)?;
    let polygons = registered
        .iter()
        .filter(|fence| {
            fence.for_all_vehicles || plan.fences.iter().any(|name| name == fence.name.as_str())
        })
        .map(fence_polygon)
        .collect();
    Ok(QgcPlanFile {
        file_type: "Plan".to_owned(),
        geo_fence: QgcGeoFence {
            circles: Vec::new(),
            polygons,
            version: GEOFENCE_VERSION,
        },
        ground_station: "QGroundControl".to_owned(),
        mission: QgcMission {
            firmware_type: MAV_AUTOPILOT_ARDUPILOTMEGA,
            global_plan_altitude_mode: ALTITUDE_MODE_RELATIVE,
            items: qgc_items(&order, Some(home)),
            planned_home_position: [home.lat_deg, home.lon_deg, 0.0],
            vehicle_type: MAV_TYPE_QUADROTOR,
            version: MISSION_VERSION,
        },
        rally_points: QgcRallyPoints {
            points: Vec::new(),
            version: RALLY_VERSION,
        },
        version: FILE_VERSION,
    })
}

/// Where the file says the vehicle starts: the first position the flight names, as the old GCS
/// chose it. Takeoff climbs from there.
fn planned_home(order: &[(StepRef, &PlanStep)]) -> Option<PlanPoint> {
    order.iter().find_map(|(_, step)| match &step.item {
        MissionItem::Waypoint { at, .. }
        | MissionItem::LoiterTime { at, .. }
        | MissionItem::LoiterTurns { at, .. }
        | MissionItem::LoiterUnlimited { at, .. }
        | MissionItem::LoiterToAlt { at, .. }
        | MissionItem::SetRoi { at, .. } => *at,
        MissionItem::Intent { intent } => intent
            .flown_points()
            .and_then(|path| path.first().map(|(at, _)| *at)),
        _ => None,
    })
}

fn fence_polygon(fence: &PlanFence) -> QgcFencePolygon {
    QgcFencePolygon {
        inclusion: fence.kind == ops_api::FenceKind::KeepIn,
        polygon: fence
            .polygon
            .ring()
            .iter()
            .map(|point| [point.lat, point.lon])
            .collect(),
        version: POLYGON_VERSION,
    }
}

fn qgc_items(order: &[(StepRef, &PlanStep)], home: Option<PlanPoint>) -> Vec<QgcItem> {
    expand_order(order, home, Some(Firmware::ArduPilot))
        .iter()
        .enumerate()
        .map(|(index, expanded)| qgc_item(&expanded.item, index))
        .collect()
}

fn qgc_item(item: &WireItem, index: usize) -> QgcItem {
    let mut params = item.params;
    if item.command == MavCmd::MAV_CMD_DO_JUMP {
        // The expansion counts items from 0; QGC names them by doJumpId, from 1.
        params[0] += 1.0;
    }
    let lat = f64::from(item.x) / 1e7;
    let lon = f64::from(item.y) / 1e7;
    let alt = f64::from(item.z);
    let altitude = carries_position(item).then(|| QgcItemAltitude {
        amsl_alt_above_terrain: None,
        altitude: alt,
        altitude_mode: altitude_mode(item.frame),
    });
    let number = |value: f32| (!value.is_nan()).then_some(f64::from(value));
    QgcItem {
        altitude,
        auto_continue: true,
        command: item.command as u16,
        do_jump_id: index as u32 + 1,
        frame: item.frame as u8,
        params: params
            .into_iter()
            .map(number)
            .chain([Some(lat), Some(lon), Some(alt)])
            .collect(),
        kind: SIMPLE_ITEM.to_owned(),
    }
}

/// An item flies to, or points at, a position. The others carry nothing in the position fields
/// but the gimbal's mount mode.
#[expect(deprecated, reason = "DO_SET_ROI is what the expansion sends")]
fn carries_position(item: &WireItem) -> bool {
    item.frame != MavFrame::MAV_FRAME_MISSION
        || item.command == MavCmd::MAV_CMD_DO_SET_ROI && item.params[0] != 0.0
}

fn altitude_mode(frame: MavFrame) -> u8 {
    match frame {
        MavFrame::MAV_FRAME_GLOBAL => ALTITUDE_MODE_ABSOLUTE,
        MavFrame::MAV_FRAME_GLOBAL_TERRAIN_ALT => ALTITUDE_MODE_TERRAIN_FRAME,
        _ => ALTITUDE_MODE_RELATIVE,
    }
}

/// Why a `.plan` file was refused. `item` counts the file's mission items from 1.
#[derive(Debug, Clone, PartialEq)]
pub enum QgcError {
    /// `fileType` is not `Plan`.
    NotAPlan,
    VersionUnsupported {
        file: u64,
        mission: u64,
    },
    /// The file is a `.plan` but a field is missing or has the wrong type.
    Malformed {
        item: Option<usize>,
        detail: String,
    },
    TooManyItems {
        count: usize,
        max: usize,
    },
    /// A survey, corridor or structure scan. Only simple items are read.
    ComplexItem {
        item: usize,
    },
    CommandUnsupported {
        item: usize,
        command: u64,
    },
    /// A frame no Simi altitude names, or a position-less frame on an item with a position.
    FrameUnsupported {
        item: usize,
        frame: u64,
    },
    /// The vehicle would stop at the item and wait. Simi items always continue.
    AutoContinueOff {
        item: usize,
    },
    /// Two items share a doJumpId.
    DuplicateJumpId {
        item: usize,
        id: u64,
    },
    JumpTargetMissing {
        item: usize,
        target: f64,
    },
    /// `null` (NaN) where the item needs a number. `param` counts from 1.
    ValueMissing {
        item: usize,
        param: usize,
    },
    /// Read into a plan, the item does not come back the same: Simi has no field for what the
    /// file sets. `field` is `command`, `frame`, `param1` to `param4`, `position` or `altitude`.
    NotRepresentable {
        item: usize,
        field: &'static str,
    },
}

/// What a file held that the plan does not keep.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, ToSchema)]
pub struct NotImported {
    /// Fences are registered on their own (`/fences`), not carried in a plan.
    pub fence_polygons: usize,
    pub fence_circles: usize,
    pub rally_points: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QgcImport {
    pub plan: MissionPlan,
    pub not_imported: NotImported,
}

#[derive(Deserialize)]
struct FileIn {
    version: u64,
    mission: MissionIn,
    #[serde(rename = "geoFence")]
    geo_fence: Option<GeoFenceIn>,
    #[serde(rename = "rallyPoints")]
    rally_points: Option<RallyPointsIn>,
}

#[derive(Deserialize)]
struct MissionIn {
    version: u64,
    items: Vec<Value>,
}

#[derive(Deserialize)]
struct GeoFenceIn {
    #[serde(default)]
    polygons: Vec<Value>,
    #[serde(default)]
    circles: Vec<Value>,
}

#[derive(Deserialize)]
struct RallyPointsIn {
    #[serde(default)]
    points: Vec<Value>,
}

#[derive(Deserialize)]
struct SimpleItemIn {
    #[serde(rename = "autoContinue")]
    auto_continue: bool,
    command: u64,
    #[serde(rename = "doJumpId")]
    do_jump_id: u64,
    frame: u64,
    params: [Option<f64>; 7],
}

/// The QGC frames Simi reads, by number: the global frames and their `_INT` twins.
fn altitude_frame(frame: u64) -> Option<AltitudeFrame> {
    match frame {
        0 | 5 => Some(AltitudeFrame::Amsl),
        3 | 6 => Some(AltitudeFrame::Relative),
        10 | 11 => Some(AltitudeFrame::Terrain),
        _ => None,
    }
}

const FRAME_MISSION: u64 = 2;

/// Reads a `.plan` file, already parsed as JSON, into a plan without lanes named `name`.
pub fn import(file: &Value, name: String) -> Result<QgcImport, QgcError> {
    if file.get("fileType").and_then(Value::as_str) != Some("Plan") {
        return Err(QgcError::NotAPlan);
    }
    let parsed = FileIn::deserialize(file).map_err(|error| QgcError::Malformed {
        item: None,
        detail: error.to_string(),
    })?;
    if parsed.version != u64::from(FILE_VERSION)
        || parsed.mission.version != u64::from(MISSION_VERSION)
    {
        return Err(QgcError::VersionUnsupported {
            file: parsed.version,
            mission: parsed.mission.version,
        });
    }
    let raw = &parsed.mission.items;
    if raw.len() > MAX_MISSION_ITEMS {
        return Err(QgcError::TooManyItems {
            count: raw.len(),
            max: MAX_MISSION_ITEMS,
        });
    }
    let items = raw
        .iter()
        .enumerate()
        .map(|(index, value)| simple_item(index + 1, value))
        .collect::<Result<Vec<_>, _>>()?;
    let mut ids = BTreeMap::new();
    for (index, item) in items.iter().enumerate() {
        if ids.insert(item.do_jump_id, index).is_some() {
            return Err(QgcError::DuplicateJumpId {
                item: index + 1,
                id: item.do_jump_id,
            });
        }
    }
    let step_id = |index: usize| format!("item-{}", index + 1);
    let mut head = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let number = index + 1;
        let mut mission_item = mission_item(number, item)?;
        if let MissionItem::Jump { target, .. } = &mut mission_item {
            let wanted = item.params[0].ok_or(QgcError::ValueMissing {
                item: number,
                param: 1,
            })?;
            let at =
                whole(wanted)
                    .and_then(|id| ids.get(&id))
                    .ok_or(QgcError::JumpTargetMissing {
                        item: number,
                        target: wanted,
                    })?;
            *target = step_id(*at);
        }
        head.push(PlanStep {
            id: step_id(index),
            item: mission_item,
        });
    }
    let plan = MissionPlan {
        version: PlanVersion,
        name,
        head,
        lanes: Vec::new(),
        tail: Vec::new(),
        fences: Vec::new(),
        safety: SafetyProfile::default(),
    };
    check_round_trip(&plan, &items, &ids)?;
    let not_imported = NotImported {
        fence_polygons: parsed.geo_fence.as_ref().map_or(0, |f| f.polygons.len()),
        fence_circles: parsed.geo_fence.as_ref().map_or(0, |f| f.circles.len()),
        rally_points: parsed.rally_points.as_ref().map_or(0, |r| r.points.len()),
    };
    Ok(QgcImport { plan, not_imported })
}

fn simple_item(number: usize, value: &Value) -> Result<SimpleItemIn, QgcError> {
    match value.get("type").and_then(Value::as_str) {
        Some(SIMPLE_ITEM) => {}
        Some("ComplexItem") => return Err(QgcError::ComplexItem { item: number }),
        _ => {
            return Err(QgcError::Malformed {
                item: Some(number),
                detail: "type is not SimpleItem".to_owned(),
            });
        }
    }
    let item = SimpleItemIn::deserialize(value).map_err(|error| QgcError::Malformed {
        item: Some(number),
        detail: error.to_string(),
    })?;
    if !item.auto_continue {
        return Err(QgcError::AutoContinueOff { item: number });
    }
    Ok(item)
}

/// A number the file wrote as an integer, such as a doJumpId or a repeat count.
fn whole(value: f64) -> Option<u64> {
    (value.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&value)).then_some(value as u64)
}

/// The commands a Simi plan item becomes. Survey capture commands are not read back: a survey is
/// planned in Simi, not rebuilt from waypoints.
#[expect(
    deprecated,
    reason = "DO_SET_ROI and DO_MOUNT_CONTROL are what Simi sends"
)]
const READ: [MavCmd; 14] = [
    MavCmd::MAV_CMD_NAV_TAKEOFF,
    MavCmd::MAV_CMD_NAV_WAYPOINT,
    MavCmd::MAV_CMD_NAV_LOITER_TIME,
    MavCmd::MAV_CMD_NAV_LOITER_TURNS,
    MavCmd::MAV_CMD_NAV_LOITER_UNLIM,
    MavCmd::MAV_CMD_NAV_LOITER_TO_ALT,
    MavCmd::MAV_CMD_NAV_LAND,
    MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH,
    MavCmd::MAV_CMD_NAV_DELAY,
    MavCmd::MAV_CMD_DO_CHANGE_SPEED,
    MavCmd::MAV_CMD_CONDITION_YAW,
    MavCmd::MAV_CMD_DO_SET_ROI,
    MavCmd::MAV_CMD_DO_JUMP,
    MavCmd::MAV_CMD_DO_MOUNT_CONTROL,
];

fn mission_item(number: usize, item: &SimpleItemIn) -> Result<MissionItem, QgcError> {
    let param = |index: usize| {
        item.params[index].ok_or(QgcError::ValueMissing {
            item: number,
            param: index + 1,
        })
    };
    let position = || -> Result<Option<PlanPoint>, QgcError> {
        Ok(Some(PlanPoint {
            lat_deg: param(4)?,
            lon_deg: param(5)?,
        }))
    };
    let alt = || -> Result<PlanAltitude, QgcError> {
        let frame = altitude_frame(item.frame).ok_or(QgcError::FrameUnsupported {
            item: number,
            frame: item.frame,
        })?;
        Ok(PlanAltitude {
            m: param(6)?,
            frame,
        })
    };
    let flag = |value: f64| value != 0.0;
    let unsupported = QgcError::CommandUnsupported {
        item: number,
        command: item.command,
    };
    let Some(command) = READ
        .iter()
        .copied()
        .find(|command| *command as u64 == item.command)
    else {
        return Err(unsupported);
    };
    #[expect(
        deprecated,
        reason = "DO_SET_ROI and DO_MOUNT_CONTROL are what Simi sends"
    )]
    let mission_item = match command {
        MavCmd::MAV_CMD_NAV_TAKEOFF => MissionItem::Takeoff { alt: alt()? },
        MavCmd::MAV_CMD_NAV_WAYPOINT => MissionItem::Waypoint {
            at: position()?,
            alt: alt()?,
            hold_s: param(0)?,
            accept_radius_m: param(1)?,
        },
        MavCmd::MAV_CMD_NAV_LOITER_TIME => MissionItem::LoiterTime {
            at: position()?,
            alt: alt()?,
            time_s: param(0)?,
        },
        MavCmd::MAV_CMD_NAV_LOITER_TURNS => MissionItem::LoiterTurns {
            at: position()?,
            alt: alt()?,
            turns: param(0)?,
            radius_m: param(2)?,
        },
        MavCmd::MAV_CMD_NAV_LOITER_UNLIM => MissionItem::LoiterUnlimited {
            at: position()?,
            alt: alt()?,
        },
        MavCmd::MAV_CMD_NAV_LOITER_TO_ALT => MissionItem::LoiterToAlt {
            at: position()?,
            alt: alt()?,
            heading_required: flag(param(0)?),
        },
        MavCmd::MAV_CMD_NAV_LAND => {
            alt()?;
            MissionItem::Land
        }
        MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH => MissionItem::Rtl,
        MavCmd::MAV_CMD_NAV_DELAY => MissionItem::Delay { delay_s: param(0)? },
        MavCmd::MAV_CMD_DO_CHANGE_SPEED => MissionItem::ChangeSpeed {
            speed_type: if param(0)? == 0.0 {
                SpeedType::Airspeed
            } else {
                SpeedType::Groundspeed
            },
            speed_mps: param(1)?,
        },
        MavCmd::MAV_CMD_CONDITION_YAW => MissionItem::ConditionYaw {
            angle_deg: param(0)?,
            rate_deg_s: param(1)?,
            direction: match param(2)? {
                value if value < 0.0 => YawDirection::CounterClockwise,
                value if value > 0.0 => YawDirection::Clockwise,
                _ => YawDirection::Shortest,
            },
            relative: flag(param(3)?),
        },
        MavCmd::MAV_CMD_DO_SET_ROI if param(0)? == 0.0 => MissionItem::ClearRoi,
        MavCmd::MAV_CMD_DO_SET_ROI => {
            // Simi points the camera at a location in the mission frame with a relative
            // altitude, as the old GCS verified on SITL. No other frame is read.
            if item.frame != FRAME_MISSION {
                return Err(QgcError::FrameUnsupported {
                    item: number,
                    frame: item.frame,
                });
            }
            MissionItem::SetRoi {
                at: position()?,
                alt: PlanAltitude {
                    m: param(6)?,
                    frame: AltitudeFrame::Relative,
                },
            }
        }
        MavCmd::MAV_CMD_DO_JUMP => MissionItem::Jump {
            target: String::new(),
            repeat: param(1).and_then(|repeat| {
                whole(repeat)
                    .and_then(|repeat| u32::try_from(repeat).ok())
                    .ok_or(QgcError::NotRepresentable {
                        item: number,
                        field: "param2",
                    })
            })?,
        },
        MavCmd::MAV_CMD_DO_MOUNT_CONTROL => MissionItem::Gimbal {
            pitch_deg: param(0)?,
            yaw_deg: param(2)?,
        },
        _ => unreachable!("READ lists only the commands matched above"),
    };
    Ok(mission_item)
}

/// One item as the vehicle receives it, so a file item and a written item compare field by field.
/// A jump names its target by position rather than doJumpId.
#[derive(PartialEq)]
struct Received {
    command: u64,
    frame: u64,
    params: [u32; 4],
    position: (i64, i64),
    altitude: u32,
}

impl Received {
    fn of(command: u64, frame: u64, params: &[Option<f64>], jump_target: Option<usize>) -> Self {
        let mut bits4 = [0; 4];
        for (slot, value) in bits4.iter_mut().zip(params) {
            *slot = bits(*value);
        }
        if let Some(at) = jump_target {
            bits4[0] = bits(Some(at as f64));
        }
        Received {
            command,
            frame: same_frame(frame),
            params: bits4,
            position: (e7(params[4]), e7(params[5])),
            altitude: bits(params[6]),
        }
    }

    /// The first field that differs.
    fn differs(&self, other: &Received) -> Option<&'static str> {
        if self.command != other.command {
            Some("command")
        } else if self.frame != other.frame {
            Some("frame")
        } else if let Some(param) = (0..4).find(|&i| self.params[i] != other.params[i]) {
            Some(["param1", "param2", "param3", "param4"][param])
        } else if self.position != other.position {
            Some("position")
        } else if self.altitude != other.altitude {
            Some("altitude")
        } else {
            None
        }
    }
}

/// A `_INT` frame is its global twin with integer coordinates; the vehicle flies both the same.
fn same_frame(frame: u64) -> u64 {
    match frame {
        5 => 0,
        6 => 3,
        11 => 10,
        other => other,
    }
}

fn bits(value: Option<f64>) -> u32 {
    match value {
        Some(value) if !value.is_nan() => (value as f32).to_bits(),
        _ => f32::NAN.to_bits(),
    }
}

fn e7(value: Option<f64>) -> i64 {
    value.map_or(0, |deg| (deg * 1e7).round_ties_even() as i64)
}

/// Writes the imported plan out and refuses the file unless every item comes back as it was.
/// Takeoff's position is not compared: a Simi takeoff climbs from where the vehicle stands.
fn check_round_trip(
    plan: &MissionPlan,
    file: &[SimpleItemIn],
    ids: &BTreeMap<u64, usize>,
) -> Result<(), QgcError> {
    let order = plan.flight_order(None);
    let written = qgc_items(&order, planned_home(&order));
    let jump = MavCmd::MAV_CMD_DO_JUMP as u64;
    for (index, (theirs, ours)) in file.iter().zip(&written).enumerate() {
        let their_target = (theirs.command == jump).then(|| {
            theirs.params[0]
                .and_then(whole)
                .and_then(|id| ids.get(&id).copied())
                .unwrap_or(usize::MAX)
        });
        let our_target = (u64::from(ours.command) == jump)
            .then(|| ours.params[0].map_or(usize::MAX, |id| id as usize - 1));
        let mut a = Received::of(theirs.command, theirs.frame, &theirs.params, their_target);
        let b = Received::of(
            u64::from(ours.command),
            u64::from(ours.frame),
            &ours.params,
            our_target,
        );
        if theirs.command == MavCmd::MAV_CMD_NAV_TAKEOFF as u64 {
            a.position = b.position;
        }
        if let Some(field) = a.differs(&b) {
            return Err(QgcError::NotRepresentable {
                item: index + 1,
                field,
            });
        }
    }
    Ok(())
}
