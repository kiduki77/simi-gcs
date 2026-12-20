//! `POST /vehicles/{sysid}/mission/resume` (MIS-26, G4-12): a PX4 vehicle that landed and
//! disarmed with its mission unfinished flies it again from the item the FC stopped at, rewound to
//! the start of a survey line. The mission on board is read and compared with the newest upload
//! first, the paths of flying neighbours are checked, and the item the operator saw must be the
//! item judged. The vehicle port runs the steps and the result is audited with the sysid.

use std::time::Instant;

use axum::http::StatusCode;
use ops_api::{Armed, ArmedBasis, MissionState, Sysid};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use simi_geo::tm::to_utmk_in_area;
use simi_geo::{LonLat, Utmk};
use simi_http::{Actor, ApiError, DomainError, EventKind, Params, record_audit};
use simi_mavlink::{Firmware, ModeCategory, Profile};
use simi_store::{Durability, Store, StoreError};
use utoipa::ToSchema;

use super::http::UploadApi;
use super::verify::{VerifyError, VerifyResult, verify};
use super::{Row, UploadError, UploadedItem, corrupt};
use crate::plan::PlanPoint;
use crate::safety::FirmwareName;
use crate::separation::{SeparationMinimum, closest, segments};

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ResumeRequest {
    /// The item the operator saw as the resume item: the plan's `resume_item`.
    pub from_item: u16,
    /// The operator resumes a mission this GCS has no upload record of.
    #[serde(default)]
    pub confirm_unverified: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct MissionResumed {
    pub plan: ResumePlan,
    /// The steps that went out, in order.
    pub steps: Vec<ResumeStep>,
}

/// Where the mission resumes. Item numbers are PX4 wire seqs.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ResumePlan {
    pub resume_item: u16,
    /// MISSION_CURRENT's item.
    pub fc_item: u16,
    /// `fc_item` when the resume item was rewound to a line start, `null` otherwise.
    pub rewound_from: Option<u16>,
    /// The survey line the resume item is on, from 1. `null` outside every line.
    pub line: Option<u32>,
    /// Lines that end at or after the resume item.
    pub lines_remaining: u32,
    pub total_lines: u32,
    pub verification: ResumeVerification,
    /// The upload row the vehicle's mission matched. `null` when `unverified`.
    pub upload_id: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResumeVerification {
    Match,
    Unverified,
}

/// One step of a resume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResumeStep {
    SetCurrent,
    SetMode,
    Arm,
    MissionStart,
}

/// The vehicle and every other vehicle of the fleet, as one judgement reads them.
#[derive(Debug, Clone, PartialEq)]
pub struct ResumeView {
    pub own: VehicleView,
    pub others: Vec<VehicleView>,
}

/// One vehicle at the caller's `now`. Every value is fresh at `now` but `armed_last` and `home`;
/// a vehicle whose observations are not trusted shows nothing but `trusted: false`.
#[derive(Debug, Clone, PartialEq)]
pub struct VehicleView {
    pub sysid: Sysid,
    pub profile: Profile,
    pub trusted: bool,
    pub armed_fresh: Option<Armed>,
    /// The last armed value however old.
    pub armed_last: Option<Armed>,
    pub armed_basis: Option<ArmedBasis>,
    pub mode: Option<ModeCategory>,
    /// MISSION_CURRENT's seq and mission state.
    pub mission: Option<(u16, MissionState)>,
    pub position: Option<PlanPoint>,
    pub alt_above_home_m: Option<f64>,
    /// The vehicle's HOME_POSITION as the snapshot keeps it.
    pub home: Option<PlanPoint>,
}

/// A step the vehicle port could not finish: the step's own error as the response carries it,
/// and the steps that went through before it.
#[derive(Debug, Clone, PartialEq)]
pub struct ResumeStepFailure {
    pub step: ResumeStep,
    pub sent: Vec<ResumeStep>,
    pub code: &'static str,
    pub status: StatusCode,
    pub params: Params,
}

// ---------------------------------------------------------------------------------------------
// Refusals.

/// Why a resume refused, or the step it stopped at.
#[derive(Debug, Clone, PartialEq)]
pub enum ResumeError {
    /// The vehicle, link and identity refusals an upload gives, and `mission_busy`.
    Upload(UploadError),
    /// The mission read of the verify failed.
    Verify(VerifyError),
    /// Only PX4 resumes; ArduPilot's own resume is outside this route.
    UnsupportedFirmware,
    VehicleArmed,
    /// Armed, MISSION_CURRENT, its mission state or the vehicle's position is not known fresh.
    StateUnknown,
    /// MISSION_CURRENT is 0: the mission never started, or the vehicle lost its progress.
    NoProgress,
    /// The mission is complete, gone, or has no waypoint left to fly.
    NothingLeft,
    MissionDiffers {
        first_seq: u32,
    },
    UnverifiedNeedsConfirm,
    /// The item judged is not the item the operator saw.
    PlanChanged {
        plan: ResumePlan,
    },
    HomeMoved {
        distance_m: f64,
    },
    PathConflict {
        sysid: Sysid,
    },
    NeighbourUnknown {
        sysid: Sysid,
        why: NeighbourUnknown,
    },
    PathUnknown,
    /// The vehicle port stopped at a step.
    Step(ResumeStepFailure),
}

/// What is not known of a flying neighbour's remaining path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NeighbourUnknown {
    Identity,
    Position,
    Mission,
    Mode,
    Record,
    Home,
}

impl From<UploadError> for ResumeError {
    fn from(error: UploadError) -> Self {
        Self::Upload(error)
    }
}

impl DomainError for ResumeError {
    fn code(&self) -> &'static str {
        match self {
            Self::Upload(error) => error.code(),
            Self::Verify(error) => error.code(),
            Self::UnsupportedFirmware => "unsupported_firmware",
            Self::VehicleArmed => "resume_vehicle_armed",
            Self::StateUnknown => "resume_state_unknown",
            Self::NoProgress => "resume_no_progress",
            Self::NothingLeft => "resume_nothing_left",
            Self::MissionDiffers { .. } => "resume_mission_differs",
            Self::UnverifiedNeedsConfirm => "resume_unverified_needs_confirm",
            Self::PlanChanged { .. } => "resume_plan_changed",
            Self::HomeMoved { .. } => "resume_home_moved",
            Self::PathConflict { .. } => "resume_path_conflict",
            Self::NeighbourUnknown { .. } => "resume_neighbour_unknown",
            Self::PathUnknown => "resume_path_unknown",
            Self::Step(failure) => failure.code,
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::Upload(error) => error.status(),
            Self::Verify(error) => error.status(),
            Self::UnsupportedFirmware => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Step(failure) => failure.status,
            Self::VehicleArmed
            | Self::StateUnknown
            | Self::NoProgress
            | Self::NothingLeft
            | Self::MissionDiffers { .. }
            | Self::UnverifiedNeedsConfirm
            | Self::PlanChanged { .. }
            | Self::HomeMoved { .. }
            | Self::PathConflict { .. }
            | Self::NeighbourUnknown { .. }
            | Self::PathUnknown => StatusCode::CONFLICT,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        let mut put = |name: &str, value: Value| {
            params.insert(name.to_owned(), value);
        };
        match self {
            Self::Upload(error) => return error.params(),
            Self::Verify(error) => return error.params(),
            Self::MissionDiffers { first_seq } => put("first_seq", json!(first_seq)),
            Self::PlanChanged { plan } => put("plan", json!(plan)),
            Self::HomeMoved { distance_m } => put("distance_m", json!(distance_m)),
            Self::PathConflict { sysid } => put("sysid", json!(sysid.get())),
            Self::NeighbourUnknown { sysid, why } => {
                put("sysid", json!(sysid.get()));
                put("why", json!(why));
            }
            Self::Step(failure) => {
                params.clone_from(&failure.params);
                params.insert("step".to_owned(), json!(failure.step));
                params.insert("sent".to_owned(), json!(failure.sent));
            }
            Self::UnsupportedFirmware
            | Self::VehicleArmed
            | Self::StateUnknown
            | Self::NoProgress
            | Self::NothingLeft
            | Self::UnverifiedNeedsConfirm
            | Self::PathUnknown => {}
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[
            "mission_resume_judge_resume_firmware_unsupported",
            "mission_resume_judge_unknown_vehicle",
            "mission_resume_path_blocker_resume_neighbour_unknown",
            "mission_resume_path_blocker_resume_path_conflict",
            "mission_resume_path_blocker_resume_state_unknown",
            "mission_resume_resume_mission_resume_in_progress",
            "mission_resume_resume_once_resume_plan_changed",
            "mission_resume_resume_once_resume_unverified_needs_confirm",
            "resume_plan_plan_resume_resume_mission_differs",
            "resume_plan_plan_resume_resume_nothing_left",
            "resume_plan_plan_resume_resume_nothing_left_2",
            "resume_plan_plan_resume_resume_nothing_left_3",
            "resume_plan_plan_resume_resume_state_unknown",
            "resume_plan_plan_resume_resume_vehicle_armed",
        ]
    }
}

// ---------------------------------------------------------------------------------------------
// The pipeline.

const RESUME: EventKind = EventKind::flight_command("ops.mission.resume");

/// How far the vehicle may stand from the home its mission was made relative to: past RTL landing
/// and non-RTK GNSS error, and within 1 m of ground on a 10 % slope (spec C-7).
pub const HOME_MOVED_M: f64 = 10.0;

const METRES_PER_DEGREE: f64 = 111_320.0;

/// Wire commands a resume target may be: the waypoint and loiter commands.
const FLOWN: [u32; 5] = [16, 17, 18, 19, 31];
/// Logical commands a neighbour flies through at their position: [`FLOWN`], land and takeoff.
const POSITIONED: [u32; 7] = [16, 17, 18, 19, 21, 22, 31];
const NAV_WAYPOINT: u32 = 16;
const DO_SET_CAM_TRIGG_DIST: u32 = 206;
const IMAGE_START_CAPTURE: u32 = 2000;
const IMAGE_STOP_CAPTURE: u32 = 2001;

/// The upload row the vehicle's mission matched, as far as a resume reads it.
#[derive(Debug, Clone, Deserialize)]
struct Recorded {
    home: RecordedGround,
    /// The logical items, every altitude above home.
    items: Vec<UploadedItem>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
struct RecordedGround {
    position: PlanPoint,
    ground_amsl_m: f64,
}

impl Recorded {
    /// `alt_m` above home, above sea level.
    fn amsl(&self, alt_m: Option<f64>) -> Option<f64> {
        alt_m.map(|alt| self.home.ground_amsl_m + alt)
    }
}

/// A newer upload row of a flying neighbour, with its firmware for the item numbering.
#[derive(Debug, Clone, Deserialize)]
struct NeighbourRecord {
    firmware: FirmwareName,
    #[serde(flatten)]
    recorded: Recorded,
}

/// Every step from the vehicle's view to the audited result, in the order of the design (§3).
/// The caller holds the vehicle's upload slot and runs this to its end even when its own caller
/// leaves. A refusal before the vehicle port is not audited.
pub(crate) async fn resume(
    api: &UploadApi,
    sysid: Sysid,
    actor: Actor,
    request: ResumeRequest,
) -> Result<MissionResumed, ApiError> {
    let judged = judge(api, sysid, &actor, &request).await?;
    let steps = api.vehicle.resume(sysid, judged.resume_item).await;
    record_resume(&api.store, &actor, sysid, &judged, &steps).await;
    match steps {
        Ok(steps) => Ok(MissionResumed {
            plan: judged,
            steps,
        }),
        Err(failure) => Err(ResumeError::Step(failure).into()),
    }
}

/// Every check before the vehicle port, in the order of the design (§3).
async fn judge(
    api: &UploadApi,
    sysid: Sysid,
    actor: &Actor,
    request: &ResumeRequest,
) -> Result<ResumePlan, ResumeError> {
    judged_view(api, sysid)?;
    let verification = verify(api, sysid, actor.clone())
        .await
        .map_err(ResumeError::Verify)?;
    let recorded = match verification.result {
        VerifyResult::Differs { first_seq } => {
            return Err(ResumeError::MissionDiffers { first_seq });
        }
        VerifyResult::NoRecord if !request.confirm_unverified => {
            return Err(ResumeError::UnverifiedNeedsConfirm);
        }
        VerifyResult::NoRecord => None,
        VerifyResult::Match => {
            let upload = verification.upload.as_ref().ok_or(UploadError::Storage)?;
            let id = upload["id"].as_i64().ok_or(UploadError::Storage)?;
            let recorded: Recorded =
                serde_json::from_value(upload.clone()).map_err(|_| UploadError::Storage)?;
            Some((id, recorded))
        }
    };

    let (view, fc_item) = judged_view(api, sysid)?;
    let wire = &verification.read.wire;
    let plan = plan(wire, fc_item, recorded.as_ref().map(|(id, _)| *id))?;
    if request.from_item != plan.resume_item {
        return Err(ResumeError::PlanChanged { plan });
    }

    let recorded = recorded.map(|(_, recorded)| recorded);
    if let Some(recorded) = &recorded {
        let here = view.own.position.ok_or(ResumeError::StateUnknown)?;
        let distance_m = ground_distance_m(here, recorded.home.position);
        if distance_m > HOME_MOVED_M {
            return Err(ResumeError::HomeMoved { distance_m });
        }
    }

    neighbours(&api.store, &view, recorded.as_ref(), wire, plan.resume_item).await?;
    Ok(plan)
}

/// The vehicle as step 1 judges it: PX4, seen disarmed just now, its MISSION_CURRENT fresh and
/// in a mission that is neither done nor unstarted. With MISSION_CURRENT's item.
fn judged_view(api: &UploadApi, sysid: Sysid) -> Result<(ResumeView, u16), ResumeError> {
    let view = api
        .vehicle
        .resume_view(sysid, Instant::now())
        .map_err(UploadError::from)?;
    match view.own.profile {
        Profile::Unresolved => return Err(UploadError::ProfileUnresolved.into()),
        Profile::Unsupported { mav_type } => {
            return Err(UploadError::VehicleUnsupported { mav_type }.into());
        }
        Profile::Resolved {
            firmware: Firmware::ArduPilot,
        } => return Err(ResumeError::UnsupportedFirmware),
        Profile::Resolved {
            firmware: Firmware::Px4,
        } => {}
    }
    match view.own.armed_fresh {
        Some(Armed::Disarmed) => {}
        Some(Armed::Armed) => return Err(ResumeError::VehicleArmed),
        None => return Err(ResumeError::StateUnknown),
    }
    match view.own.mission {
        None | Some((_, MissionState::Unknown)) => Err(ResumeError::StateUnknown),
        Some((_, MissionState::Complete | MissionState::NoMission)) => {
            Err(ResumeError::NothingLeft)
        }
        Some((0, _)) => Err(ResumeError::NoProgress),
        Some((seq, _)) => Ok((view, seq)),
    }
}

/// Where the mission read back resumes from FC item `fc_item`.
fn plan(
    wire: &[UploadedItem],
    fc_item: u16,
    upload_id: Option<i64>,
) -> Result<ResumePlan, ResumeError> {
    let last = wire.iter().map(|item| item.seq).max();
    if last.is_none_or(|last| u32::from(fc_item) > last) {
        return Err(ResumeError::NothingLeft);
    }
    let survey = Survey::of(wire);
    let resume_item = survey.rewind(fc_item);
    if target(wire, resume_item).is_none() {
        return Err(ResumeError::NothingLeft);
    }
    Ok(ResumePlan {
        resume_item,
        fc_item,
        rewound_from: (resume_item != fc_item).then_some(fc_item),
        line: survey.line_of(resume_item),
        lines_remaining: survey.lines_ending_from(resume_item),
        total_lines: survey.lines.len() as u32,
        verification: match upload_id {
            Some(_) => ResumeVerification::Match,
            None => ResumeVerification::Unverified,
        },
        upload_id,
    })
}

/// The first waypoint or loiter item from `from` on: where the vehicle flies first.
fn target(wire: &[UploadedItem], from: u16) -> Option<&UploadedItem> {
    let mut flown: Vec<&UploadedItem> = wire
        .iter()
        .filter(|item| item.seq >= u32::from(from) && FLOWN.contains(&item.command))
        .collect();
    flown.sort_by_key(|item| item.seq);
    flown.first().copied()
}

/// One photographed line, as wire seqs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Line {
    start: u16,
    end: u16,
    timed: bool,
}

/// The capture sections of a mission: waypoints between a trigger on and off, paired into lines
/// as the old `survey_lines` paired them. A time-triggered section rewinds to its first point,
/// a distance-triggered line to its start.
#[derive(Debug, Default)]
struct Survey {
    lines: Vec<Line>,
    /// First and last point of each time-triggered section.
    timed: Vec<(u16, u16)>,
}

/// A capture section still open while the items are read.
struct Open {
    timed: bool,
    /// The waypoint right before the trigger.
    lead: Option<u16>,
    points: Vec<u16>,
}

impl Survey {
    fn of(wire: &[UploadedItem]) -> Self {
        let mut items: Vec<&UploadedItem> = wire.iter().collect();
        items.sort_by_key(|item| item.seq);
        let mut survey = Self::default();
        let mut open: Option<Open> = None;
        let mut previous: Option<&UploadedItem> = None;
        for item in items {
            let Ok(seq) = u16::try_from(item.seq) else {
                break;
            };
            if let Some(timed) = trigger(item) {
                if let Some(section) = open.take() {
                    survey.close(section);
                }
                let lead = previous
                    .filter(|previous| previous.command == NAV_WAYPOINT)
                    .and_then(|previous| u16::try_from(previous.seq).ok());
                open = timed.map(|timed| Open {
                    timed,
                    lead,
                    points: Vec::new(),
                });
            } else if item.command == NAV_WAYPOINT
                && let Some(section) = &mut open
            {
                section.points.push(seq);
            }
            previous = Some(item);
        }
        if let Some(section) = open {
            survey.close(section);
        }
        survey
    }

    /// A planner turns the trigger on after the first point, which leaves an odd count; that
    /// point is then the waypoint right before the trigger.
    fn close(&mut self, mut section: Open) {
        if section.points.len() % 2 == 1
            && let Some(lead) = section.lead
        {
            section.points.insert(0, lead);
        }
        if section.timed
            && let (Some(first), Some(last)) = (section.points.first(), section.points.last())
        {
            self.timed.push((*first, *last));
        }
        for [start, end] in section.points.as_chunks::<2>().0 {
            self.lines.push(Line {
                start: *start,
                end: *end,
                timed: section.timed,
            });
        }
    }

    fn rewind(&self, fc_item: u16) -> u16 {
        let in_timed = self
            .timed
            .iter()
            .find(|(first, last)| *first < fc_item && fc_item <= *last)
            .map(|(first, _)| *first);
        let mid_line = self
            .lines
            .iter()
            .filter(|line| !line.timed)
            .find(|line| line.start < fc_item && fc_item <= line.end)
            .map(|line| line.start);
        in_timed.or(mid_line).unwrap_or(fc_item)
    }

    /// The line `item` is on, from 1.
    fn line_of(&self, item: u16) -> Option<u32> {
        self.lines
            .iter()
            .position(|line| line.start <= item && item <= line.end)
            .map(|index| index as u32 + 1)
    }

    fn lines_ending_from(&self, item: u16) -> u32 {
        self.lines.iter().filter(|line| line.end >= item).count() as u32
    }
}

/// `Some(Some(timed))` turns a capture section on, `Some(None)` turns it off.
fn trigger(item: &UploadedItem) -> Option<Option<bool>> {
    match item.command {
        DO_SET_CAM_TRIGG_DIST => Some(
            item.param1
                .is_some_and(|distance| distance > 0.0)
                .then_some(false),
        ),
        IMAGE_START_CAPTURE => Some(Some(true)),
        IMAGE_STOP_CAPTURE => Some(None),
        _ => None,
    }
}

/// Spec I6. Every vehicle last seen armed, or whose identity is not trusted, is counted; its
/// remaining path must be known and stay apart from the resume's path.
async fn neighbours(
    store: &Store,
    view: &ResumeView,
    recorded: Option<&Recorded>,
    wire: &[UploadedItem],
    resume_item: u16,
) -> Result<(), ResumeError> {
    let counted: Vec<&VehicleView> = view
        .others
        .iter()
        .filter(|other| !other.trusted || other.armed_last == Some(Armed::Armed))
        .collect();
    if counted.is_empty() {
        return Ok(());
    }
    let mut paths = Vec::with_capacity(counted.len());
    for neighbour in counted {
        match remaining_path(store, neighbour).await? {
            Remaining::Path(path) => paths.push((neighbour.sysid, Some(path))),
            Remaining::OutsideArea => paths.push((neighbour.sysid, None)),
            Remaining::Unknown(why) => {
                return Err(ResumeError::NeighbourUnknown {
                    sysid: neighbour.sysid,
                    why,
                });
            }
        }
    }
    let own = own_path(&view.own, recorded, wire, resume_item).ok_or(ResumeError::PathUnknown)?;
    let own = segments(&own);
    for (sysid, path) in paths {
        let path = path.ok_or(ResumeError::PathUnknown)?;
        let found = closest(&own, &segments(&path), SeparationMinimum::default());
        if found.is_some_and(|found| found.conflict) {
            return Err(ResumeError::PathConflict { sysid });
        }
    }
    Ok(())
}

type PathPoints = Vec<(Utmk, Option<f64>)>;

/// The resume's own path above sea level: straight up from where the vehicle stands to the
/// target's altitude, then to the target (decision 2026-10-27 §3.4). `None` when it cannot be
/// measured: no record, a target with no position, or a point outside UTM-K.
fn own_path(
    own: &VehicleView,
    recorded: Option<&Recorded>,
    wire: &[UploadedItem],
    resume_item: u16,
) -> Option<PathPoints> {
    let recorded = recorded?;
    let here = utmk(own.position?)?;
    let target = target(wire, resume_item)?;
    if target.x == 0 && target.y == 0 {
        return None;
    }
    let at = utmk(item_point(target))?;
    let alt = recorded.amsl(
        recorded
            .items
            .iter()
            .find(|item| item.seq == target.seq)
            .and_then(|item| item.z),
    );
    let ground = Some(recorded.home.ground_amsl_m);
    Some(vec![(here, ground), (here, alt), (at, alt)])
}

/// What a counted neighbour's remaining path is.
enum Remaining {
    /// Above sea level: where it is, then every positioned item of its upload from its
    /// MISSION_CURRENT on.
    Path(PathPoints),
    /// A point of it lies outside UTM-K, so it cannot be measured.
    OutsideArea,
    Unknown(NeighbourUnknown),
}

async fn remaining_path(store: &Store, neighbour: &VehicleView) -> Result<Remaining, ResumeError> {
    if !neighbour.trusted {
        return Ok(Remaining::Unknown(NeighbourUnknown::Identity));
    }
    let (Some(position), Some(alt_m)) = (neighbour.position, neighbour.alt_above_home_m) else {
        return Ok(Remaining::Unknown(NeighbourUnknown::Position));
    };
    let Some((seq, _)) = neighbour.mission else {
        return Ok(Remaining::Unknown(NeighbourUnknown::Mission));
    };
    if neighbour.mode != Some(ModeCategory::AutoMission) {
        return Ok(Remaining::Unknown(NeighbourUnknown::Mode));
    }
    let record = flying_record(store, neighbour.sysid).await.map_err(|error| {
        tracing::error!(%error, sysid = neighbour.sysid.get(), "resume neighbour record unreadable");
        ResumeError::Upload(UploadError::Storage)
    })?;
    let Some(record) = record else {
        return Ok(Remaining::Unknown(NeighbourUnknown::Record));
    };
    let recorded = &record.recorded;
    let home_known = neighbour
        .home
        .is_some_and(|home| ground_distance_m(home, recorded.home.position) <= HOME_MOVED_M);
    if !home_known {
        return Ok(Remaining::Unknown(NeighbourUnknown::Home));
    }
    let first = match record.firmware {
        FirmwareName::ArduPilot => usize::from(seq).saturating_sub(1),
        FirmwareName::Px4 => usize::from(seq),
    };
    let Some(here) = utmk(position) else {
        return Ok(Remaining::OutsideArea);
    };
    let mut points = vec![(here, recorded.amsl(Some(alt_m)))];
    for item in recorded.items.iter().skip(first) {
        if !POSITIONED.contains(&item.command) || (item.x == 0 && item.y == 0) {
            continue;
        }
        let Some(at) = utmk(item_point(item)) else {
            return Ok(Remaining::OutsideArea);
        };
        points.push((at, recorded.amsl(item.z)));
    }
    Ok(Remaining::Path(points))
}

/// The newest upload row of `sysid` the vehicle may hold, when it is uploaded and not cleared.
async fn flying_record(store: &Store, sysid: Sysid) -> Result<Option<NeighbourRecord>, StoreError> {
    let sysid = i64::from(sysid.get());
    let row = store
        .read(move |conn| {
            let mut statement = conn.prepare_cached(&format!(
                "SELECT {} FROM mission_uploads WHERE sysid = ?1 ORDER BY id DESC",
                Row::COLUMNS
            ))?;
            let mut rows = statement.query_map([sysid], Row::read)?;
            for row in &mut rows {
                let row = row?;
                if !row.untouched_failure()? {
                    return Ok(Some(row));
                }
            }
            Ok::<_, StoreError>(None)
        })
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.outcome != "uploaded" || row.cleared_at_ms.is_some() {
        return Ok(None);
    }
    serde_json::from_str(&row.record_json)
        .map(Some)
        .map_err(corrupt)
}

fn item_point(item: &UploadedItem) -> PlanPoint {
    PlanPoint {
        lat_deg: f64::from(item.x) / 1e7,
        lon_deg: f64::from(item.y) / 1e7,
    }
}

fn utmk(point: PlanPoint) -> Option<Utmk> {
    to_utmk_in_area(LonLat {
        lon: point.lon_deg,
        lat: point.lat_deg,
    })
}

/// Horizontal distance on an equirectangular approximation, fine over tens of metres.
fn ground_distance_m(from: PlanPoint, to: PlanPoint) -> f64 {
    let north = (to.lat_deg - from.lat_deg) * METRES_PER_DEGREE;
    let east = (to.lon_deg - from.lon_deg) * METRES_PER_DEGREE * from.lat_deg.to_radians().cos();
    north.hypot(east)
}

/// The resume's audit row, once the vehicle port ran. A flight command's row: a write failure is
/// logged and the result still answers, since the steps went out.
async fn record_resume(
    store: &Store,
    actor: &Actor,
    sysid: Sysid,
    plan: &ResumePlan,
    steps: &Result<Vec<ResumeStep>, ResumeStepFailure>,
) {
    let mut audit = json!({
        "sysid": sysid.get(),
        "upload_id": plan.upload_id,
        "resume_item": plan.resume_item,
        "verification": plan.verification,
    });
    match steps {
        Ok(steps) => {
            audit["steps"] = json!(steps);
            audit["outcome"] = json!("resumed");
        }
        Err(failure) => {
            audit["steps"] = json!(failure.sent);
            audit["outcome"] = json!("failed");
            audit["step"] = json!(failure.step);
            audit["code"] = json!(failure.code);
        }
    }
    let target = format!("/api/ops/v1/vehicles/{}/mission/resume", sysid.get());
    let actor = actor.clone();
    let written = store
        .write(Durability::Critical, move |tx| {
            record_audit(tx, &actor, RESUME, &target, &audit)?;
            Ok::<_, StoreError>(())
        })
        .await;
    if let Err(error) = written {
        tracing::error!(%error, sysid = sysid.get(), "mission resume not recorded");
    }
}

#[cfg(test)]
#[path = "resume_tests.rs"]
mod tests;
