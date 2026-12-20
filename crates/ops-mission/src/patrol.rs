//! Patrol routes (spec MIS-40): the same points flown lap after lap, each point with a dwell and
//! actions. A point's id is what laps are compared by (MIS-42), so it never changes once saved.
//!
//! A patrol expands to, per point, a waypoint, its actions, then a `LoiterTime` for the dwell: the
//! vehicle acts on arrival and holds there. `Times(n)` is written out lap by lap, because PX4 does
//! not take `DO_JUMP` (MIS-05). When the lane would pass the item cap, ArduPilot flies one lap and
//! a `DO_JUMP` back to its start instead, and PX4 is refused `TooManyItems`. `UntilStopped` is
//! ArduPilot's `DO_JUMP` with repeat −1 only, and the battery reserve is what ends it.

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};
use simi_mavlink::mavlink::dialects::ardupilotmega::MavCmd;
use simi_mavlink::{Firmware, WireItem};
use utoipa::ToSchema;

use crate::expand::{Expanded, LOITER_RADIUS_M, command, mount_control, positioned};
use crate::plan::{PlanAltitude, PlanPoint};
use crate::support;

/// A patrol route as one step of a plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PatrolIntent {
    /// In flight order. Each lap flies them all.
    pub points: Vec<PatrolPoint>,
    pub repeat: Repeat,
    /// Ground speed for the whole patrol. `null` keeps the vehicle's.
    pub speed_mps: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PatrolPoint {
    /// Unique in the plan. Laps are compared by it.
    pub id: PointId,
    pub position: PlanPoint,
    pub alt: PlanAltitude,
    /// How long the vehicle holds at the point after its actions. 0 flies on.
    pub dwell_s: f64,
    /// Done in order on arrival.
    pub actions: Vec<PatrolAction>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PatrolAction {
    /// One photo from every camera.
    Photo,
    VideoStart,
    VideoStop,
    Gimbal {
        /// −90 looks down, 0 ahead.
        pitch_deg: f64,
        /// From the nose, positive to the right.
        yaw_deg: f64,
    },
    /// Turns the nose to `deg` clockwise from north, the shortest way.
    Yaw {
        deg: f64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Repeat {
    /// 1..=999 laps.
    Times { laps: u16 },
    /// Laps until the operator or the battery reserve stops it. ArduPilot only.
    UntilStopped,
}

/// The most characters of a point id.
pub const MAX_POINT_ID_CHARS: usize = 64;

/// A patrol point's id: 1 to [`MAX_POINT_ID_CHARS`] characters.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, ToSchema)]
#[schema(value_type = String, min_length = 1, max_length = 64)]
pub struct PointId(String);

impl PointId {
    pub fn parse(text: &str) -> Option<PointId> {
        let chars = text.chars().count();
        (1..=MAX_POINT_ID_CHARS)
            .contains(&chars)
            .then(|| PointId(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for PointId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        PointId::parse(&text).ok_or_else(|| {
            D::Error::custom(format!(
                "a patrol point id has 1 to {MAX_POINT_ID_CHARS} characters"
            ))
        })
    }
}

/// Which point and lap an expanded item belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatrolTag {
    pub point: PointId,
    pub lap: PatrolLap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PatrolLap {
    /// Flown in lap `n` only, counted from 1.
    Lap { n: u16 },
    /// Inside a `DO_JUMP` loop, so flown every lap: its `n`th MISSION_ITEM_REACHED is lap `n`.
    EveryLap,
}

/// Which point and lap each item the vehicle is sent belongs to, by its MISSION_ITEM_INT `seq`.
/// Items of no point (takeoff, speed, the jump) are not in it. The lap records (G6-16) read it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct PatrolMap {
    /// In `seq` order.
    pub entries: Vec<PatrolMapEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct PatrolMapEntry {
    pub seq: u32,
    pub point_id: PointId,
    pub lap: PatrolLap,
}

/// The map of the items one vehicle of `firmware` is sent, as its codec numbers them.
pub fn patrol_map(items: &[Expanded], firmware: Firmware) -> PatrolMap {
    // simi_mavlink::MissionCodec: ArduPilot's wire item 0 is home, so logical item i is seq i + 1.
    let first_seq = match firmware {
        Firmware::ArduPilot => 1,
        Firmware::Px4 => 0,
    };
    PatrolMap {
        entries: items
            .iter()
            .enumerate()
            .filter_map(|(index, expanded)| {
                let tag = expanded.patrol.as_ref()?;
                Some(PatrolMapEntry {
                    seq: (index + first_seq) as u32,
                    point_id: tag.point.clone(),
                    lap: tag.lap,
                })
            })
            .collect(),
    }
}

/// How a patrol's laps reach the vehicle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Form {
    /// Every lap written out.
    Unrolled { laps: u16 },
    /// One lap and a `DO_JUMP` back to its start with this repeat count, −1 for ever.
    Looped { repeat: i32 },
}

impl PatrolIntent {
    /// How this patrol is written for `firmware` (`None` when the check has none), given whether
    /// the lane with every counted patrol written out passes the item cap.
    pub(crate) fn form(&self, firmware: Option<Firmware>, over_cap: bool) -> Form {
        let loops =
            firmware.is_none_or(|firmware| support::supports(firmware, MavCmd::MAV_CMD_DO_JUMP));
        match self.repeat {
            Repeat::UntilStopped if loops => Form::Looped { repeat: -1 },
            // Refused PatrolLoopFirmwareUnsupported; one lap still shows its commands.
            Repeat::UntilStopped => Form::Unrolled { laps: 1 },
            Repeat::Times { laps } if loops && over_cap && laps >= 2 => Form::Looped {
                repeat: i32::from(laps) - 1,
            },
            Repeat::Times { laps } => Form::Unrolled { laps },
        }
    }

    /// How many items one lap has.
    fn lap_len(&self) -> usize {
        self.points
            .iter()
            .map(|point| 1 + point.actions.len() + usize::from(point.dwell_s > 0.0))
            .sum()
    }

    /// How many items the patrol becomes in `form`.
    pub(crate) fn len(&self, form: Form) -> usize {
        let lap = self.lap_len();
        if lap == 0 {
            return 0;
        }
        let speed = usize::from(self.speed_mps.is_some());
        match form {
            Form::Unrolled { laps } => speed + lap.saturating_mul(usize::from(laps)),
            Form::Looped { .. } => speed + lap + 1,
        }
    }

    /// The items in `form`, each with its point and lap. A `DO_JUMP` names its target by its
    /// place among these items; the expansion moves it to the mission's numbering. A patrol with
    /// no points is nothing, so a loop never jumps to itself.
    pub(crate) fn items(&self, form: Form) -> Vec<(WireItem, Option<PatrolTag>)> {
        if self.points.is_empty() {
            return Vec::new();
        }
        let mut items = Vec::with_capacity(self.len(form));
        if let Some(speed) = self.speed_mps {
            items.push((
                command(
                    MavCmd::MAV_CMD_DO_CHANGE_SPEED,
                    [1.0, speed as f32, -1.0, 0.0],
                ),
                None,
            ));
        }
        match form {
            Form::Unrolled { laps } => {
                for n in 1..=laps {
                    self.push_lap(&mut items, PatrolLap::Lap { n });
                }
            }
            Form::Looped { repeat } => {
                let start = items.len();
                self.push_lap(&mut items, PatrolLap::EveryLap);
                items.push((
                    command(
                        MavCmd::MAV_CMD_DO_JUMP,
                        [start as f32, repeat as f32, 0.0, 0.0],
                    ),
                    None,
                ));
            }
        }
        items
    }

    fn push_lap(&self, items: &mut Vec<(WireItem, Option<PatrolTag>)>, lap: PatrolLap) {
        for point in &self.points {
            let tag = || {
                Some(PatrolTag {
                    point: point.id.clone(),
                    lap,
                })
            };
            items.push((
                positioned(
                    MavCmd::MAV_CMD_NAV_WAYPOINT,
                    point.position,
                    point.alt,
                    // NaN heading follows the path, so a Yaw action is not undone on the way.
                    [0.0, 0.0, 0.0, f32::NAN],
                ),
                tag(),
            ));
            items.extend(
                point
                    .actions
                    .iter()
                    .map(|action| (action_item(*action), tag())),
            );
            if point.dwell_s > 0.0 {
                items.push((
                    positioned(
                        MavCmd::MAV_CMD_NAV_LOITER_TIME,
                        point.position,
                        point.alt,
                        [point.dwell_s as f32, 0.0, LOITER_RADIUS_M, 0.0],
                    ),
                    tag(),
                ));
            }
        }
    }

    /// Where the patrol leaves the vehicle.
    pub(crate) fn last_point(&self) -> Option<(PlanPoint, PlanAltitude)> {
        self.points.last().map(|point| (point.position, point.alt))
    }

    /// The path one lap flies, and the way back to the first point when another lap follows, so a
    /// fence check sees every stretch the patrol flies.
    pub(crate) fn flown_points(&self) -> Vec<(PlanPoint, PlanAltitude)> {
        let mut path: Vec<(PlanPoint, PlanAltitude)> = self
            .points
            .iter()
            .map(|point| (point.position, point.alt))
            .collect();
        let again = match self.repeat {
            Repeat::Times { laps } => laps >= 2,
            Repeat::UntilStopped => true,
        };
        if again && path.len() >= 2 {
            path.push(path[0]);
        }
        path
    }
}

fn action_item(action: PatrolAction) -> WireItem {
    match action {
        // Every camera, one image.
        PatrolAction::Photo => command(MavCmd::MAV_CMD_IMAGE_START_CAPTURE, [0.0, 0.0, 1.0, 0.0]),
        PatrolAction::VideoStart => command(MavCmd::MAV_CMD_VIDEO_START_CAPTURE, [0.0; 4]),
        PatrolAction::VideoStop => command(MavCmd::MAV_CMD_VIDEO_STOP_CAPTURE, [0.0; 4]),
        PatrolAction::Gimbal { pitch_deg, yaw_deg } => mount_control(pitch_deg, yaw_deg),
        // Absolute, at the vehicle's default rate, the shortest way.
        PatrolAction::Yaw { deg } => {
            command(MavCmd::MAV_CMD_CONDITION_YAW, [deg as f32, 0.0, 0.0, 0.0])
        }
    }
}
