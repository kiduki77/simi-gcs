//! A plan lane to the ordered items one vehicle stores (spec MIS-01). Upload and QGC export call
//! this one function. The items are logical: the firmware's codec (`simi_mavlink::MissionCodec`)
//! adds ArduPilot's home item and PX4's frame forms on the way out.
//!
//! Values match the old GCS wire output: the plan screen's expansion (`plan_upload.ts`) followed by
//! the backend serializer (`mavlink_mission_item_serializer.py`).

use simi_mavlink::mavlink::dialects::ardupilotmega::{MavCmd, MavFrame};
use simi_mavlink::{Firmware, WireItem};

use crate::patrol::{Form, PatrolIntent, PatrolTag};
use crate::plan::{
    AltitudeFrame, MissionIntent, MissionItem, MissionPlan, PhotoTrigger, PlanAltitude, PlanPoint,
    PlanStep, SpeedType, StepRef, SurveyBasis, YawDirection,
};
use crate::survey::world_capture::CapturePass;
use crate::validate::{self, Checks, MAX_MISSION_ITEMS, PlanIssue};

/// The radius sent with loiters whose radius the plan does not set. Multicopters ignore it.
pub(crate) const LOITER_RADIUS_M: f32 = 50.0;
/// NAV_TAKEOFF pitch. Multicopters ignore it; PX4 stores 0.
const TAKEOFF_PITCH_DEG: f32 = 15.0;
/// DO_MOUNT_CONTROL param7: MAV_MOUNT_MODE_MAVLINK_TARGETING. 0 is RETRACT, and a retracted gimbal
/// ignores the angles (PX4 SITL).
const MOUNT_MODE_TARGETING: f32 = 2.0;
/// How far a survey's capture and gimbal may be from its basis for the basis to still describe
/// the flight.
const TRIGGER_TOLERANCE_M: f64 = 0.02;
const PITCH_TOLERANCE_DEG: f64 = 0.5;

/// What one vehicle receives for one lane. Items above sea level or the ground keep their frame
/// here; upload must send [`crate::terrain_follow::follow`]'s output instead, never these items,
/// because the vehicle's own terrain frame is not used (MIS-35). QGC export keeps the frames.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderedMission {
    pub firmware: Firmware,
    pub lane: Option<String>,
    pub items: Vec<Expanded>,
    /// The basis of the lane's one survey, when the flight still matches it. Upload checks the
    /// vehicle's camera against it (spec appendix C).
    pub survey: Option<SurveyBasis>,
}

/// One logical item, the step it came from, and for a patrol its point and lap.
#[derive(Debug, Clone, PartialEq)]
pub struct Expanded {
    pub item: WireItem,
    pub from: StepRef,
    pub patrol: Option<PatrolTag>,
}

impl OrderedMission {
    pub fn wire_items(&self) -> Vec<WireItem> {
        self.items.iter().map(|expanded| expanded.item).collect()
    }
}

/// Expands the plan for a vehicle given `lane` (`None` for a plan without lanes) that will take
/// off from `launch`. Refused with the lane's issues, fences aside, when the plan check finds any.
pub fn expand(
    plan: &MissionPlan,
    firmware: Firmware,
    lane: Option<&str>,
    launch: PlanPoint,
) -> Result<OrderedMission, Vec<PlanIssue>> {
    let checks = Checks {
        firmware: Some(firmware),
        launch: Some(launch),
        fences: None,
    };
    let issues = validate::for_lane(plan, lane, &checks);
    if !issues.is_empty() {
        return Err(issues);
    }
    let lane = lane.and_then(|id| plan.lane(id));
    let order = plan.flight_order(lane);
    Ok(OrderedMission {
        firmware,
        lane: lane.map(|lane| lane.id.clone()),
        items: expand_order(&order, Some(launch), Some(firmware)),
        survey: survey_basis(&order),
    })
}

/// The items a flight order becomes for `firmware` (`None` when the check has none). Never fails:
/// a step the check refuses (no position, a jump to nowhere) still yields its items with zeros, so
/// the check can count and judge them.
pub(crate) fn expand_order(
    order: &[(StepRef, &PlanStep)],
    launch: Option<PlanPoint>,
    firmware: Option<Firmware>,
) -> Vec<Expanded> {
    expansion(order, launch, firmware).items
}

/// A flight order's items and how many the vehicle would be sent.
pub(crate) struct Expansion {
    pub items: Vec<Expanded>,
    /// Equals `items.len()` unless the lane passes [`MAX_MISSION_ITEMS`]: then a patrol written
    /// out lap by lap has one lap in `items`, so a huge lap count never builds its items. The
    /// check refuses the lane, and one lap carries every command the others would send.
    pub needed: usize,
}

pub(crate) fn expansion(
    order: &[(StepRef, &PlanStep)],
    launch: Option<PlanPoint>,
    firmware: Option<Firmware>,
) -> Expansion {
    let mut groups: Vec<Vec<(WireItem, Option<PatrolTag>)>> = {
        let mut last: Option<(PlanPoint, PlanAltitude)> = None;
        order
            .iter()
            .map(|(_, step)| {
                step_items(&step.item, launch, &mut last)
                    .into_iter()
                    .map(|item| (item, None))
                    .collect()
            })
            .collect()
    };
    let patrols: Vec<(usize, &PatrolIntent)> = order
        .iter()
        .enumerate()
        .filter_map(|(at, (_, step))| step.item.patrol().map(|patrol| (at, patrol)))
        .collect();
    let others: usize = groups
        .iter()
        .enumerate()
        .filter(|(at, _)| !patrols.iter().any(|(patrol_at, _)| patrol_at == at))
        .map(|(_, group)| group.len())
        .sum();
    let needed_with = |over_cap: bool| {
        patrols.iter().fold(others, |sum, (_, patrol)| {
            sum.saturating_add(patrol.len(patrol.form(firmware, over_cap)))
        })
    };
    let over_cap = needed_with(false) > MAX_MISSION_ITEMS;
    let needed = needed_with(over_cap);
    for (at, patrol) in &patrols {
        let form = match patrol.form(firmware, over_cap) {
            Form::Unrolled { laps } if needed > MAX_MISSION_ITEMS => {
                Form::Unrolled { laps: laps.min(1) }
            }
            form => form,
        };
        groups[*at] = patrol.items(form);
    }

    let first_item: Vec<usize> = groups
        .iter()
        .scan(0, |next, group| {
            let first = *next;
            *next += group.len();
            Some(first)
        })
        .collect();
    let mut items = Vec::new();
    for (at, ((from, step), group)) in order.iter().zip(groups).enumerate() {
        for (mut item, patrol) in group {
            if let MissionItem::Jump { target, .. } = &step.item {
                let target = order
                    .iter()
                    .position(|(_, candidate)| &candidate.id == target)
                    .map_or(0, |to| first_item[to]);
                item.params[0] = target as f32;
            } else if step.item.patrol().is_some() && item.command == MavCmd::MAV_CMD_DO_JUMP {
                item.params[0] += first_item[at] as f32;
            }
            items.push(Expanded {
                item,
                from: from.clone(),
                patrol,
            });
        }
    }
    Expansion { items, needed }
}

/// Where each `Land` of `items` lands, by index: the point and altitude of the positioned item
/// before it, as the expanded mission carries them. A landing with nothing before it is left out.
pub(crate) fn landings(
    items: &[MissionItem],
    launch: Option<PlanPoint>,
) -> Vec<(usize, PlanPoint, PlanAltitude)> {
    let mut last = None;
    let mut landings = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if let (MissionItem::Land, Some((at, alt))) = (item, last) {
            landings.push((index, at, alt));
        }
        step_items(item, launch, &mut last);
    }
    landings
}

#[expect(
    deprecated,
    reason = "DO_SET_ROI and DO_MOUNT_CONTROL are what the old GCS verified on SITL"
)]
fn step_items(
    item: &MissionItem,
    launch: Option<PlanPoint>,
    last: &mut Option<(PlanPoint, PlanAltitude)>,
) -> Vec<WireItem> {
    let mut nav = |command, at: Option<PlanPoint>, alt: PlanAltitude, params| {
        let point = at.unwrap_or(PlanPoint {
            lat_deg: 0.0,
            lon_deg: 0.0,
        });
        *last = Some((point, alt));
        positioned(command, point, alt, params)
    };
    let radius = LOITER_RADIUS_M;
    match item {
        MissionItem::Takeoff { alt } => vec![nav(
            MavCmd::MAV_CMD_NAV_TAKEOFF,
            launch,
            *alt,
            [TAKEOFF_PITCH_DEG, 0.0, 0.0, 0.0],
        )],
        MissionItem::Waypoint {
            at,
            alt,
            hold_s,
            accept_radius_m,
        } => vec![nav(
            MavCmd::MAV_CMD_NAV_WAYPOINT,
            *at,
            *alt,
            // NaN heading follows the path; 0 would turn a PX4 vehicle north.
            [*hold_s as f32, *accept_radius_m as f32, 0.0, f32::NAN],
        )],
        MissionItem::LoiterTime { at, alt, time_s } => vec![nav(
            MavCmd::MAV_CMD_NAV_LOITER_TIME,
            *at,
            *alt,
            [*time_s as f32, 0.0, radius, 0.0],
        )],
        MissionItem::LoiterTurns {
            at,
            alt,
            turns,
            radius_m,
        } => vec![nav(
            MavCmd::MAV_CMD_NAV_LOITER_TURNS,
            *at,
            *alt,
            [*turns as f32, 0.0, *radius_m as f32, 0.0],
        )],
        MissionItem::LoiterUnlimited { at, alt } => vec![nav(
            MavCmd::MAV_CMD_NAV_LOITER_UNLIM,
            *at,
            *alt,
            [0.0, 0.0, radius, 0.0],
        )],
        MissionItem::LoiterToAlt {
            at,
            alt,
            heading_required,
        } => vec![nav(
            MavCmd::MAV_CMD_NAV_LOITER_TO_ALT,
            *at,
            *alt,
            [f32::from(u8::from(*heading_required)), radius, 0.0, 0.0],
        )],
        MissionItem::Land => {
            let (point, alt) = last.unwrap_or((
                PlanPoint {
                    lat_deg: 0.0,
                    lon_deg: 0.0,
                },
                PlanAltitude {
                    m: 0.0,
                    frame: AltitudeFrame::Relative,
                },
            ));
            vec![positioned(MavCmd::MAV_CMD_NAV_LAND, point, alt, [0.0; 4])]
        }
        MissionItem::Rtl => vec![command(MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH, [0.0; 4])],
        MissionItem::Delay { delay_s } => vec![command(
            MavCmd::MAV_CMD_NAV_DELAY,
            [*delay_s as f32, -1.0, -1.0, -1.0],
        )],
        MissionItem::ChangeSpeed {
            speed_type,
            speed_mps,
        } => {
            let kind = match speed_type {
                SpeedType::Airspeed => 0.0,
                SpeedType::Groundspeed => 1.0,
            };
            // param3 -1 leaves the throttle unchanged.
            vec![command(
                MavCmd::MAV_CMD_DO_CHANGE_SPEED,
                [kind, *speed_mps as f32, -1.0, 0.0],
            )]
        }
        MissionItem::ConditionYaw {
            angle_deg,
            rate_deg_s,
            direction,
            relative,
        } => {
            let direction = match direction {
                YawDirection::CounterClockwise => -1.0,
                YawDirection::Shortest => 0.0,
                YawDirection::Clockwise => 1.0,
            };
            vec![command(
                MavCmd::MAV_CMD_CONDITION_YAW,
                [
                    *angle_deg as f32,
                    *rate_deg_s as f32,
                    direction,
                    f32::from(u8::from(*relative)),
                ],
            )]
        }
        MissionItem::SetRoi { at, alt } => {
            let point = at.unwrap_or(PlanPoint {
                lat_deg: 0.0,
                lon_deg: 0.0,
            });
            // MAV_ROI_LOCATION. A relative altitude goes in the mission frame as the old GCS sent
            // it (SITL-verified); any other names its frame so terrain following can convert it.
            let frame = match alt.frame {
                AltitudeFrame::Relative => MavFrame::MAV_FRAME_MISSION,
                other => frame_of(other),
            };
            vec![WireItem {
                frame,
                x: degrees_e7(point.lat_deg),
                y: degrees_e7(point.lon_deg),
                z: alt.m as f32,
                ..command(MavCmd::MAV_CMD_DO_SET_ROI, [3.0, 0.0, 0.0, 0.0])
            }]
        }
        MissionItem::ClearRoi => vec![command(MavCmd::MAV_CMD_DO_SET_ROI, [0.0; 4])],
        MissionItem::Jump { repeat, .. } => vec![command(
            MavCmd::MAV_CMD_DO_JUMP,
            [0.0, *repeat as f32, 0.0, 0.0],
        )],
        MissionItem::Gimbal { pitch_deg, yaw_deg } => vec![mount_control(*pitch_deg, *yaw_deg)],
        // One lap: where it leaves the vehicle is the same in every form, and [`expansion`] writes
        // the form the firmware takes.
        MissionItem::Intent {
            intent: MissionIntent::Patrol(patrol),
        } => {
            if let Some(end) = patrol.last_point() {
                *last = Some(end);
            }
            patrol
                .items(Form::Unrolled { laps: 1 })
                .into_iter()
                .map(|(item, _)| item)
                .collect()
        }
        MissionItem::Intent { intent } => survey_items(intent, &mut nav),
    }
}

/// A survey's or corridor's waypoints, with capture switched on after the first and off after
/// the last (PX4 SITL: a trigger before the first waypoint fires on the way there). A world
/// capture flies its passes this way, each with its own gimbal and trigger.
fn survey_items(
    intent: &MissionIntent,
    nav: &mut impl FnMut(MavCmd, Option<PlanPoint>, PlanAltitude, [f32; 4]) -> WireItem,
) -> Vec<WireItem> {
    let (path, alt, capture) = match intent {
        MissionIntent::Survey(survey) => (
            survey.current_path().unwrap_or_default(),
            survey.geometry.alt,
            survey.capture,
        ),
        MissionIntent::Corridor(corridor) => (
            corridor.current_path().unwrap_or_default(),
            corridor.geometry.alt,
            corridor.capture,
        ),
        MissionIntent::WorldCapture(capture) => {
            return capture
                .current_passes()
                .unwrap_or_default()
                .iter()
                .flat_map(|pass| pass_items(pass, nav))
                .collect();
        }
        MissionIntent::Patrol(_) => return Vec::new(),
    };
    let waypoints: Vec<WireItem> = path
        .iter()
        .map(|point| follow_path(nav, *point, alt))
        .collect();
    let Some((first, rest)) = waypoints.split_first() else {
        return waypoints;
    };
    let photo = trigger_on(capture.photo);
    if photo.is_none() && !capture.video {
        return waypoints;
    }
    let mut items = vec![*first];
    items.extend(photo);
    if capture.video {
        items.push(command(MavCmd::MAV_CMD_VIDEO_START_CAPTURE, [0.0; 4]));
    }
    items.extend_from_slice(rest);
    items.extend(trigger_off(capture.photo));
    if capture.video {
        items.push(command(MavCmd::MAV_CMD_VIDEO_STOP_CAPTURE, [0.0; 4]));
    }
    items
}

/// The mission items one world capture pass expands to.
pub(crate) fn pass_item_count(pass: &CapturePass) -> usize {
    pass_items(pass, &mut |cmd, _, _, params| command(cmd, params)).len()
}

/// One world capture pass: its speed for a time trigger, the gimbal, then each line. Photos start
/// at the first line's start and stop at the last line's end. The gimbal turns at the start of a
/// line whose camera faces another way from the nose than the line before. A line that starts
/// where the one before ended, as a ring's do, adds no waypoint there; a line's end takes its
/// nose heading, and so does its start when it adds one.
fn pass_items(
    pass: &CapturePass,
    nav: &mut impl FnMut(MavCmd, Option<PlanPoint>, PlanAltitude, [f32; 4]) -> WireItem,
) -> Vec<WireItem> {
    let mut items = Vec::new();
    items.extend(pass.speed_mps.map(|speed| {
        command(
            MavCmd::MAV_CMD_DO_CHANGE_SPEED,
            [1.0, speed as f32, -1.0, 0.0],
        )
    }));
    let mut yaw = None;
    let mut at = None;
    for (n, line) in pass.lines.iter().enumerate() {
        let gimbal = (yaw != Some(line.gimbal_yaw_deg))
            .then(|| mount_control(pass.gimbal_pitch_deg, line.gimbal_yaw_deg));
        yaw = Some(line.gimbal_yaw_deg);
        let start =
            (at != Some(line.from)).then(|| heading_to(nav, line.from, pass.alt, line.nose_deg));
        if n == 0 {
            items.extend(gimbal);
            items.extend(start);
            items.extend(trigger_on(pass.photo));
        } else {
            items.extend(start);
            items.extend(gimbal);
        }
        if line.to != line.from {
            items.push(heading_to(nav, line.to, pass.alt, line.nose_deg));
        }
        at = Some(line.to);
    }
    if !pass.lines.is_empty() {
        items.extend(trigger_off(pass.photo));
    }
    items
}

/// A waypoint the vehicle flies through with its nose along the path.
fn follow_path(
    nav: &mut impl FnMut(MavCmd, Option<PlanPoint>, PlanAltitude, [f32; 4]) -> WireItem,
    at: PlanPoint,
    alt: PlanAltitude,
) -> WireItem {
    heading_to(nav, at, alt, None)
}

/// A waypoint the vehicle flies to with its nose at `nose_deg`, or along the path for `None`.
fn heading_to(
    nav: &mut impl FnMut(MavCmd, Option<PlanPoint>, PlanAltitude, [f32; 4]) -> WireItem,
    at: PlanPoint,
    alt: PlanAltitude,
    nose_deg: Option<f64>,
) -> WireItem {
    let yaw = nose_deg.map_or(f32::NAN, |deg| deg as f32);
    nav(
        MavCmd::MAV_CMD_NAV_WAYPOINT,
        Some(at),
        alt,
        [0.0, 0.0, 0.0, yaw],
    )
}

fn trigger_on(photo: PhotoTrigger) -> Option<WireItem> {
    match photo {
        PhotoTrigger::Off => None,
        PhotoTrigger::Distance { m } => Some(command(
            MavCmd::MAV_CMD_DO_SET_CAM_TRIGG_DIST,
            [m as f32, 0.0, 0.0, 0.0],
        )),
        // Every camera, every `s` seconds, until stopped.
        PhotoTrigger::Time { s } => Some(command(
            MavCmd::MAV_CMD_IMAGE_START_CAPTURE,
            [0.0, s as f32, 0.0, 0.0],
        )),
    }
}

fn trigger_off(photo: PhotoTrigger) -> Option<WireItem> {
    match photo {
        PhotoTrigger::Off => None,
        PhotoTrigger::Distance { .. } => {
            Some(command(MavCmd::MAV_CMD_DO_SET_CAM_TRIGG_DIST, [0.0; 4]))
        }
        PhotoTrigger::Time { .. } => Some(command(MavCmd::MAV_CMD_IMAGE_STOP_CAPTURE, [0.0; 4])),
    }
}

#[expect(deprecated, reason = "DO_MOUNT_CONTROL is what PX4 SITL verified")]
pub(crate) fn mount_control(pitch_deg: f64, yaw_deg: f64) -> WireItem {
    WireItem {
        z: MOUNT_MODE_TARGETING,
        ..command(
            MavCmd::MAV_CMD_DO_MOUNT_CONTROL,
            [pitch_deg as f32, 0.0, yaw_deg as f32, 0.0],
        )
    }
}

/// The survey basis travels with the mission only when the lane flies exactly one survey, area or
/// corridor, flown as planned: its path is current, it photographs at the basis's trigger
/// distance, and every gimbal pitch from the one it starts with on matches the basis's pitch.
fn survey_basis(order: &[(StepRef, &PlanStep)]) -> Option<SurveyBasis> {
    let mut surveys = order
        .iter()
        .enumerate()
        .filter_map(|(at, (_, step))| match &step.item {
            MissionItem::Intent {
                intent: MissionIntent::Patrol(_),
            } => None,
            MissionItem::Intent { intent } => Some((at, intent)),
            _ => None,
        });
    let (survey_at, survey) = surveys.next()?;
    if surveys.next().is_some() {
        return None;
    }
    let basis = survey.basis()?;
    survey.flown_points()?;
    let PhotoTrigger::Distance { m } = survey.capture()?.photo else {
        return None;
    };
    if (m - basis.trigger_distance_m).abs() > TRIGGER_TOLERANCE_M {
        return None;
    }
    let pitches: Vec<(usize, f64)> = order
        .iter()
        .enumerate()
        .filter_map(|(at, (_, step))| match step.item {
            MissionItem::Gimbal { pitch_deg, .. } => Some((at, pitch_deg)),
            _ => None,
        })
        .collect();
    let matches = |pitch: f64| (pitch - basis.gimbal_pitch_deg).abs() <= PITCH_TOLERANCE_DEG;
    let at_start = pitches.iter().rev().find(|(at, _)| *at < survey_at)?;
    let later_match = pitches
        .iter()
        .filter(|(at, _)| *at > survey_at)
        .all(|(_, pitch)| matches(*pitch));
    (matches(at_start.1) && later_match).then(|| basis.clone())
}

pub(crate) fn positioned(
    command: MavCmd,
    at: PlanPoint,
    alt: PlanAltitude,
    params: [f32; 4],
) -> WireItem {
    WireItem {
        frame: frame_of(alt.frame),
        command,
        current: 0,
        autocontinue: 1,
        params,
        x: degrees_e7(at.lat_deg),
        y: degrees_e7(at.lon_deg),
        z: alt.m as f32,
    }
}

pub(crate) fn command(command: MavCmd, params: [f32; 4]) -> WireItem {
    WireItem {
        frame: MavFrame::MAV_FRAME_MISSION,
        command,
        current: 0,
        autocontinue: 1,
        params,
        x: 0,
        y: 0,
        z: 0.0,
    }
}

/// The frame an altitude is expanded in. Terrain following
/// ([`crate::terrain_follow::follow`]) turns the other two into [`AltitudeFrame::Relative`] before
/// anything is sent.
pub(crate) fn frame_of(frame: AltitudeFrame) -> MavFrame {
    match frame {
        AltitudeFrame::Relative => MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT,
        AltitudeFrame::Amsl => MavFrame::MAV_FRAME_GLOBAL,
        AltitudeFrame::Terrain => MavFrame::MAV_FRAME_GLOBAL_TERRAIN_ALT,
    }
}

/// Degrees × 1e7, rounded half to even as the old serializer did.
fn degrees_e7(deg: f64) -> i32 {
    (deg * 1e7).round_ties_even() as i32
}
