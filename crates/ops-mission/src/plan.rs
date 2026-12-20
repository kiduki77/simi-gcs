//! The mission plan document (spec MIS-01): what the plan screen edits, the library stores, and every
//! upload expands. A plan has no owning vehicle. It is a common head, one lane per vehicle, and a
//! common tail; the vehicle that receives a lane is chosen at upload.
//!
//! The JSON is the type: every value is written out, nothing defaults on the way in. Numbers the
//! editor may leave out of range still parse, so a draft can be checked and shown; [`crate::validate`]
//! says what is wrong with it.
//!
//! Version 1. A later version keeps today's types in a frozen `v1` module, adds `upgrade(v1) ->
//! MissionPlan`, and reads `version` before choosing the type. Stored revisions are never
//! rewritten; an older document is upgraded as it is read and saved as a new revision.

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use utoipa::ToSchema;

use crate::patrol::PatrolIntent;
use crate::survey::world_capture::WorldCaptureStep;

/// The only document version this build reads and writes.
pub const PLAN_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanVersion;

impl Serialize for PlanVersion {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u32(PLAN_VERSION)
    }
}

impl<'de> Deserialize<'de> for PlanVersion {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match u32::deserialize(deserializer)? {
            PLAN_VERSION => Ok(Self),
            other => Err(D::Error::custom(format!(
                "plan version {other} is not supported; this build reads version {PLAN_VERSION}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MissionPlan {
    #[schema(value_type = u32, minimum = 1, maximum = 1)]
    pub version: PlanVersion,
    pub name: String,
    /// Flown first by every lane.
    pub head: Vec<PlanStep>,
    /// One per vehicle. Empty when the plan is the head and tail alone.
    pub lanes: Vec<PlanLane>,
    /// Flown last by every lane.
    pub tail: Vec<PlanStep>,
    /// Registered fences (`/fences`) this plan is flown under, by name. Fences for every vehicle
    /// apply without being named.
    pub fences: Vec<String>,
    pub safety: SafetyProfile,
}

/// Per-mission safety settings (spec MIS-38). Every field may be unset, so a version 1 document
/// written as `{}` reads as "nothing set".
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SafetyProfile {
    /// Above home, 2..=3000 m.
    #[serde(default)]
    pub rtl_alt_m: Option<f64>,
    /// Empty keeps the vehicle's rally points.
    #[serde(default)]
    pub rally: Vec<RallyPoint>,
    /// What the upload screen fills in first. The upload request carries the operator's choice.
    #[serde(default)]
    pub link_loss: Option<LinkLossPrefill>,
    #[serde(default)]
    pub battery: Option<BatteryReserve>,
    #[serde(default)]
    pub fence_action: Option<FenceAction>,
}

/// The most rally points a plan may carry.
pub const MAX_RALLY_POINTS: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RallyPoint {
    pub at: PlanPoint,
    /// Above home.
    pub alt_m: f64,
}

/// A link-loss behaviour the screen may fill in first. Never `off` or `keep_vehicle`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LinkLossPrefill {
    pub action: PrefillAction,
    /// 5..=120 s.
    pub gcs_timeout_s: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PrefillAction {
    Rtl,
    Land,
    Continue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BatteryReserve {
    /// 5..=50 % of the capacity left.
    pub min_percent: u8,
    pub action: ReserveAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReserveAction {
    Rtl,
    Land,
}

/// What the onboard fence does on a breach. The same four as G2-17.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FenceAction {
    Report,
    Rtl,
    Land,
    Brake,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanLane {
    pub id: String,
    pub name: String,
    pub steps: Vec<PlanStep>,
}

/// One entry of a slot. `id` is unique in the plan and is what a jump names.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanStep {
    pub id: String,
    pub item: MissionItem,
}

/// A WGS84 position.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanPoint {
    pub lat_deg: f64,
    pub lon_deg: f64,
}

/// An altitude and what it is measured from. Every altitude names its frame.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanAltitude {
    pub m: f64,
    pub frame: AltitudeFrame,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AltitudeFrame {
    /// Above the vehicle's home.
    Relative,
    /// Above mean sea level.
    Amsl,
    /// Above the ground under the item.
    Terrain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SpeedType {
    Airspeed,
    Groundspeed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum YawDirection {
    CounterClockwise,
    Shortest,
    Clockwise,
}

/// One command of a plan. `at` is `null` while the editor has no position for it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MissionItem {
    /// Climbs from where the vehicle stands.
    Takeoff {
        alt: PlanAltitude,
    },
    Waypoint {
        at: Option<PlanPoint>,
        alt: PlanAltitude,
        hold_s: f64,
        /// 0 is the vehicle's default.
        accept_radius_m: f64,
    },
    LoiterTime {
        at: Option<PlanPoint>,
        alt: PlanAltitude,
        time_s: f64,
    },
    LoiterTurns {
        at: Option<PlanPoint>,
        alt: PlanAltitude,
        turns: f64,
        radius_m: f64,
    },
    /// Ends the mission: the vehicle stays there.
    LoiterUnlimited {
        at: Option<PlanPoint>,
        alt: PlanAltitude,
    },
    LoiterToAlt {
        at: Option<PlanPoint>,
        alt: PlanAltitude,
        heading_required: bool,
    },
    /// Ends the mission where the last positioned item was.
    Land,
    /// Ends the mission at home.
    Rtl,
    Delay {
        delay_s: f64,
    },
    ChangeSpeed {
        speed_type: SpeedType,
        speed_mps: f64,
    },
    ConditionYaw {
        angle_deg: f64,
        /// 0 is the vehicle's default.
        rate_deg_s: f64,
        direction: YawDirection,
        relative: bool,
    },
    SetRoi {
        at: Option<PlanPoint>,
        alt: PlanAltitude,
    },
    ClearRoi,
    /// Goes back to the step with id `target`, `repeat` times.
    Jump {
        target: String,
        repeat: u32,
    },
    Gimbal {
        /// −90 looks down, 0 ahead.
        pitch_deg: f64,
        /// From the nose, positive to the right.
        yaw_deg: f64,
    },
    /// A pattern the server plans into items.
    Intent {
        intent: MissionIntent,
    },
}

/// What the operator asked for when a step is a pattern rather than one command. Each kind
/// expands to items of its own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MissionIntent {
    Survey(Box<SurveyIntent>),
    Corridor(Box<CorridorIntent>),
    /// One site photographed for a world (spec MIS-34).
    WorldCapture(Box<WorldCaptureStep>),
    /// The same points flown lap after lap (spec MIS-40).
    Patrol(Box<PatrolIntent>),
}

/// An area survey: back-and-forth lines over `geometry.area`, photographed as `capture` says.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SurveyIntent {
    pub geometry: SurveyGeometry,
    pub capture: SurveyCapture,
    /// The planner's lines. `null` until planned; a path planned for other geometry is stale.
    pub path: Option<SurveyPath>,
    /// What the survey was planned to achieve. `null` for a hand-made or replanned survey.
    pub basis: Option<SurveyBasis>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SurveyGeometry {
    /// The polygon ring as drawn, not closed.
    pub area: Vec<PlanPoint>,
    pub alt: PlanAltitude,
    pub line_spacing_m: f64,
    /// Line heading, degrees clockwise from true north.
    pub angle_deg: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SurveyPath {
    /// The geometry the planner was given.
    pub planned_for: SurveyGeometry,
    pub waypoints: Vec<PlanPoint>,
}

/// A corridor survey: passes parallel to `geometry.centerline`, flown back and forth.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CorridorIntent {
    pub geometry: CorridorGeometry,
    pub capture: SurveyCapture,
    /// The planner's passes. `null` until planned; a path planned for other geometry is stale.
    pub path: Option<CorridorPath>,
    /// What the corridor was planned to achieve. `null` for a hand-made or replanned corridor.
    pub basis: Option<SurveyBasis>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CorridorGeometry {
    /// The line as drawn, from its start.
    pub centerline: Vec<PlanPoint>,
    /// Across the whole corridor, centred on the line.
    pub width_m: f64,
    pub alt: PlanAltitude,
    pub line_spacing_m: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CorridorPath {
    /// The geometry the planner was given.
    pub planned_for: CorridorGeometry,
    pub waypoints: Vec<PlanPoint>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SurveyCapture {
    pub photo: PhotoTrigger,
    pub video: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PhotoTrigger {
    Off,
    /// A photo every `m` metres along the lines.
    Distance {
        m: f64,
    },
    /// A photo every `s` seconds, sent as `MAV_CMD_IMAGE_START_CAPTURE`.
    Time {
        s: f64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SurveyBasis {
    pub survey_id: String,
    pub target_gsd_m_per_px: f64,
    pub front_overlap: f64,
    pub side_overlap: f64,
    pub gimbal_pitch_deg: f64,
    pub trigger_distance_m: f64,
    /// The lines this plan flies, from 1, inclusive.
    pub line_first: u32,
    pub line_last: u32,
    pub line_total: u32,
    pub georeferencing: Georeferencing,
    pub camera: Option<SurveyCamera>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Georeferencing {
    Gcp,
    RtkNoGcp,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SurveyCamera {
    pub label: String,
    pub sensor_width_mm: f64,
    pub sensor_height_mm: f64,
    pub focal_length_mm: f64,
    pub image_width_px: u32,
    pub image_height_px: u32,
}

/// Where a step sits in the plan.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SlotRef {
    Head,
    Lane { lane: String },
    Tail,
}

/// A step and where it sits.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StepRef {
    pub slot: SlotRef,
    pub index: usize,
}

impl MissionPlan {
    pub fn lane(&self, id: &str) -> Option<&PlanLane> {
        self.lanes.iter().find(|lane| lane.id == id)
    }

    /// Every slot and its steps, in document order.
    pub fn slots(&self) -> impl Iterator<Item = (SlotRef, &[PlanStep])> {
        std::iter::once((SlotRef::Head, self.head.as_slice()))
            .chain(self.lanes.iter().map(|lane| {
                (
                    SlotRef::Lane {
                        lane: lane.id.clone(),
                    },
                    lane.steps.as_slice(),
                )
            }))
            .chain(std::iter::once((SlotRef::Tail, self.tail.as_slice())))
    }

    /// What a vehicle given `lane` flies: head, the lane, tail. `None` names the head and tail of
    /// a plan without lanes.
    pub fn flight_order<'a>(&'a self, lane: Option<&'a PlanLane>) -> Vec<(StepRef, &'a PlanStep)> {
        let mut order = slot_steps(&SlotRef::Head, &self.head);
        if let Some(lane) = lane {
            order.extend(slot_steps(
                &SlotRef::Lane {
                    lane: lane.id.clone(),
                },
                &lane.steps,
            ));
        }
        order.extend(slot_steps(&SlotRef::Tail, &self.tail));
        order
    }
}

fn slot_steps<'a>(slot: &SlotRef, steps: &'a [PlanStep]) -> Vec<(StepRef, &'a PlanStep)> {
    steps
        .iter()
        .enumerate()
        .map(|(index, step)| {
            (
                StepRef {
                    slot: slot.clone(),
                    index,
                },
                step,
            )
        })
        .collect()
}

impl MissionItem {
    /// Ends the mission: nothing may follow it.
    pub fn ends_mission(&self) -> bool {
        matches!(self, Self::Land | Self::Rtl | Self::LoiterUnlimited { .. })
    }

    pub fn patrol(&self) -> Option<&PatrolIntent> {
        match self {
            Self::Intent {
                intent: MissionIntent::Patrol(patrol),
            } => Some(patrol),
            _ => None,
        }
    }

    /// Flies to a position of its own.
    pub fn is_positioned_nav(&self) -> bool {
        matches!(
            self,
            Self::Takeoff { .. }
                | Self::Waypoint { .. }
                | Self::LoiterTime { .. }
                | Self::LoiterTurns { .. }
                | Self::LoiterUnlimited { .. }
                | Self::LoiterToAlt { .. }
                | Self::Intent { .. }
        )
    }
}

impl SurveyIntent {
    /// The planned lines, if they were planned for the geometry as it is now.
    pub fn current_path(&self) -> Option<&[PlanPoint]> {
        self.path
            .as_ref()
            .filter(|path| path.planned_for == self.geometry)
            .map(|path| path.waypoints.as_slice())
    }
}

impl CorridorIntent {
    /// The planned passes, if they were planned for the geometry as it is now.
    pub fn current_path(&self) -> Option<&[PlanPoint]> {
        self.path
            .as_ref()
            .filter(|path| path.planned_for == self.geometry)
            .map(|path| path.waypoints.as_slice())
    }
}

impl MissionIntent {
    /// Every planned waypoint and its altitude, if planned for the intent as it is now.
    pub fn flown_points(&self) -> Option<Vec<(PlanPoint, PlanAltitude)>> {
        let flat = |path: &[PlanPoint], alt: PlanAltitude| path.iter().map(|p| (*p, alt)).collect();
        match self {
            Self::Survey(survey) => Some(flat(survey.current_path()?, survey.geometry.alt)),
            Self::Corridor(corridor) => Some(flat(corridor.current_path()?, corridor.geometry.alt)),
            Self::WorldCapture(capture) => Some(
                capture
                    .current_passes()?
                    .iter()
                    .flat_map(|pass| pass.waypoints().map(move |p| (p, pass.alt)))
                    .collect(),
            ),
            Self::Patrol(patrol) => Some(patrol.flown_points()),
        }
    }

    /// How an area survey or a corridor photographs. A world capture names it per pass.
    pub fn capture(&self) -> Option<SurveyCapture> {
        match self {
            Self::Survey(survey) => Some(survey.capture),
            Self::Corridor(corridor) => Some(corridor.capture),
            Self::WorldCapture(_) | Self::Patrol(_) => None,
        }
    }

    /// Every photo trigger the intent switches on.
    pub fn photo_triggers(&self) -> Vec<PhotoTrigger> {
        match self {
            Self::Survey(survey) => vec![survey.capture.photo],
            Self::Corridor(corridor) => vec![corridor.capture.photo],
            Self::WorldCapture(capture) => capture
                .path
                .iter()
                .flat_map(|path| path.passes.iter().map(|pass| pass.photo))
                .collect(),
            Self::Patrol(_) => Vec::new(),
        }
    }

    pub fn basis(&self) -> Option<&SurveyBasis> {
        match self {
            Self::Survey(survey) => survey.basis.as_ref(),
            Self::Corridor(corridor) => corridor.basis.as_ref(),
            Self::WorldCapture(_) | Self::Patrol(_) => None,
        }
    }
}
