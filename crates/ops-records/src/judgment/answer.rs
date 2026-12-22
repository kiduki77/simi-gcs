//! The judgment as it is answered: the header, the rows and the map. A check, capability or
//! finding that needs an input Simi does not build yet answers `unavailable` with that input.
//! A group judgment carries its members, who shot each area, and the member of each row.

use serde::Serialize;

use super::vocabulary::{
    Action, Basis, BatteryReason, CameraPointing, Capability, CapabilityReason, CapabilityState,
    CapabilityUnit, CellReason, CheckName, CheckReason, CheckState, Comparison,
    ExposureConfirmation, ExposureSource, FlightTimeReason, Georeferencing, GnssFixType,
    HeadVerdict, JudgedGrade, LaterItem, LaterWhy, MeasuredReason, Metric, PhotoIssueReason,
    Profile, ReinspectionPlanReason, Relevance, Requirement, Site, SourceId, SurfaceKind,
    TargetGsdSource, TimeBasis, Unit, UnjudgedReason, Verdict, WarnReason,
};

/// An input the old engine read and Simi does not build yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MissingInput {
    /// The onboard photo metrics file: exposure times, sharpness, brightness.
    PhotoMetrics,
    QuickReconstruction,
    VideoSamples,
    Detections,
    /// Motion blur, measured from the exposure times of the photo metrics.
    Blur,
}

/// The state word of a row answered without its input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Unavailable {
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Judged {
    Judged,
}

/// `mixed` when the plan units of a group judgment used different cameras.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HeaderCameraSource {
    Registry,
    RegistryAfterFlight,
    Unknown,
    Mixed,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SortieJudgment {
    pub device_id: String,
    pub sortie_id: String,
    pub root_device_id: String,
    pub root_sortie_id: String,
    pub group_sortie_ids: Vec<String>,
    pub state: Judged,
    pub analysis_id: String,
    pub reshoot_areas_id: String,
    pub analyzer: &'static str,
    pub flight_started_at_ms: i64,
    pub time_basis: TimeBasis,
    pub profile: Profile,
    pub target_gsd_cm: Option<f64>,
    pub target_gsd_source: Option<TargetGsdSource>,
    pub scale_grade: Option<u32>,
    pub site: Site,
    pub site_relief_ratio: Option<f64>,
    pub georeferencing: Georeferencing,
    pub judged_grade: Option<JudgedGrade>,
    pub judged_area_m2: u64,
    pub pass_area_m2: u64,
    pub warn_area_m2: u64,
    pub cannot_judge_area_m2: u64,
    pub reshoot_area_m2: u64,
    pub not_flown_area_m2: u64,
    pub area_total: usize,
    pub reshoot_area_total: usize,
    pub reshoot_est_flight_min_total: Option<f64>,
    pub observed_5plus_pct: Option<f64>,
    pub surface_kind: SurfaceKind,
    pub terrain_dataset_id: Option<String>,
    pub terrain_resolution_m: Option<f64>,
    pub grid_resolution_m: f64,
    pub shutters_planned: Option<usize>,
    pub missed_shutter_total: Option<usize>,
    pub shutter_seq_gap_total: Option<u64>,
    pub trigger_reports: u32,
    pub exposures_confirmed: Option<u32>,
    pub capture_files: Option<u32>,
    pub exposure_confirmation: ExposureConfirmation,
    pub camera_source: HeaderCameraSource,
    /// `None` only for a group whose plan units used different cameras.
    pub camera_pointing: Option<CameraPointing>,
    pub camera_hfov_deg: Option<f64>,
    pub photo_total: usize,
    pub usable_photo_total: usize,
    pub excluded_photo_total: usize,
    pub held_photo_total: usize,
    pub photo_issue_total: usize,
    pub reinspection_flight_total: usize,
    pub remaining_reshoot_area_total: Option<usize>,
    pub remaining_reshoot_area_m2: Option<u64>,
    pub checks: Vec<CheckRow>,
    pub capabilities: Vec<CapabilityRow>,
    pub requirement_gaps: Vec<RequirementGapRow>,
    pub areas: Vec<AreaRow>,
    pub findings: Vec<FindingRow>,
    pub not_flown: Vec<NotFlownRow>,
    pub later_checks: Vec<LaterCheckRow>,
    pub photo_issues: Vec<PhotoIssueRow>,
    pub reinspection_flights: Vec<ReflightRow>,
    pub reinspection_plans: Vec<PlanRow>,
    pub map: JudgmentMap,
    /// The capabilities a cannot-judge finding needs, in capability order.
    pub blocked_capabilities: Vec<Capability>,
    pub verdict: HeadVerdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub members: Option<Vec<GroupMember>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub area_shot_by: Option<Vec<AreaShotRow>>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum CheckRow {
    Read {
        device_id: String,
        sortie_id: String,
        check: CheckName,
        state: CheckState,
        reason: Option<CheckReason>,
    },
    Unavailable {
        device_id: String,
        sortie_id: String,
        check: CheckName,
        state: Unavailable,
        input: MissingInput,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum CapabilityRow {
    Read {
        device_id: String,
        sortie_id: String,
        evidence_id: String,
        capability: Capability,
        state: CapabilityState,
        reason: Option<CapabilityReason>,
        measure: Option<f64>,
        unit: Option<CapabilityUnit>,
    },
    Unavailable {
        device_id: String,
        sortie_id: String,
        evidence_id: String,
        capability: Capability,
        state: Unavailable,
        input: MissingInput,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RequirementGapRow {
    pub device_id: String,
    pub sortie_id: String,
    pub evidence_id: String,
    pub requirement: Requirement,
    pub capability: Capability,
    pub capability_state: CapabilityState,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LaterCheckRow {
    pub device_id: String,
    pub sortie_id: String,
    pub evidence_id: String,
    pub item: LaterItem,
    pub relevant: Relevance,
    pub why: Option<LaterWhy>,
}

/// The reason word of a measured finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum MeasuredWhy {
    Measured(MeasuredReason),
    Warn(WarnReason),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum FindingRow {
    Measured {
        device_id: String,
        sortie_id: String,
        evidence_id: String,
        metric: Metric,
        area_id: Option<String>,
        verdict: Verdict,
        value: f64,
        unit: Unit,
        threshold: Option<f64>,
        comparison: Option<Comparison>,
        basis: Basis,
        source: SourceId,
        /// Absent on a passing finding.
        #[serde(skip_serializing_if = "Option::is_none")]
        cause: Option<CellReason>,
        reason: MeasuredWhy,
        action: Action,
    },
    Unjudged {
        device_id: String,
        sortie_id: String,
        evidence_id: String,
        metric: Metric,
        area_id: Option<String>,
        verdict: Verdict,
        reason: UnjudgedReason,
        needs: Option<Capability>,
        reference_value: Option<f64>,
        action: Action,
    },
    Unavailable {
        device_id: String,
        sortie_id: String,
        evidence_id: String,
        metric: Metric,
        area_id: Option<String>,
        verdict: Verdict,
        state: Unavailable,
        input: MissingInput,
    },
}

impl FindingRow {
    pub fn verdict(&self) -> Verdict {
        match self {
            Self::Measured { verdict, .. }
            | Self::Unjudged { verdict, .. }
            | Self::Unavailable { verdict, .. } => *verdict,
        }
    }

    pub fn area_id(&self) -> Option<&str> {
        match self {
            Self::Measured { area_id, .. }
            | Self::Unjudged { area_id, .. }
            | Self::Unavailable { area_id, .. } => area_id.as_deref(),
        }
    }

    pub fn needs(&self) -> Option<Capability> {
        match self {
            Self::Unjudged { needs, .. } => *needs,
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Reinspect {
    /// (lon, lat), open.
    pub area: Vec<(f64, f64)>,
    pub altitude_m: f64,
    pub line_spacing_m: f64,
    pub angle_deg: f64,
    pub photo_distance_m: f64,
    pub gimbal_pitch_deg: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReshootCost {
    pub missed_shutter_total: usize,
    pub est_flight_min: Option<f64>,
    pub flight_time_reason: Option<FlightTimeReason>,
    pub est_batteries: Option<u32>,
    pub battery_reason: Option<BatteryReason>,
    pub remaining_m2: Option<u64>,
    pub reinspect: Option<Reinspect>,
    pub closed: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AreaRow {
    pub device_id: String,
    pub sortie_id: String,
    pub evidence_id: String,
    pub area_m2: u64,
    pub at_ms: Option<i64>,
    pub lead_finding_id: String,
    pub finding_total: usize,
    pub verdict: Verdict,
    #[serde(flatten)]
    pub reshoot: Option<ReshootCost>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NotFlownRow {
    pub device_id: String,
    pub sortie_id: String,
    pub evidence_id: String,
    pub area_m2: u64,
    pub line_first: i64,
    pub line_last: i64,
    pub action: Action,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PhotoIssueRow {
    pub device_id: String,
    pub sortie_id: String,
    pub evidence_id: String,
    pub at_ms: i64,
    pub reason: PhotoIssueReason,
    pub value: Option<f64>,
    pub excluded: bool,
    pub limit: Option<f64>,
    pub area_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member: Option<usize>,
}

/// Why a reinspection flight did not confirm all its cells, or could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum ReflightReason {
    Check(CheckReason),
    Unjudged(UnjudgedReason),
    Warn(WarnReason),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReflightRow {
    pub device_id: String,
    pub sortie_id: String,
    pub evidence_id: String,
    pub started_at_ms: i64,
    pub state: CheckState,
    pub reason: Option<ReflightReason>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlanPiece {
    pub area_id: String,
    pub reinspect: Reinspect,
    pub entry: (f64, f64),
    pub exit: (f64, f64),
    pub approach: bool,
    pub depart: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlanFlight {
    pub vehicle_device_id: String,
    pub vehicle_sysid: Option<u32>,
    pub speed_m_s: f64,
    pub launch_rank: u32,
    pub landing_rank: u32,
    pub layer_m: Option<f64>,
    pub return_to: Option<(f64, f64)>,
    pub est_flight_min: f64,
    pub est_batteries: Option<u32>,
    pub battery_reason: Option<BatteryReason>,
    pub pieces: Vec<PlanPiece>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanState {
    Planned,
    NotPlanned,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlanRow {
    pub device_id: String,
    pub sortie_id: String,
    pub evidence_id: String,
    pub vehicles: usize,
    pub state: PlanState,
    pub reason: Option<ReinspectionPlanReason>,
    pub open_area_total: usize,
    pub route_min: Option<f64>,
    pub flights: Vec<PlanFlight>,
    pub makespan_min: Option<f64>,
    pub total_min: Option<f64>,
    pub est_batteries: Option<u32>,
    /// Comma-joined per flight, for tool rows that hold scalars.
    pub flight_minutes: String,
    pub flight_batteries: Option<String>,
    pub launch_order: String,
    pub landing_order: String,
    pub flight_area_totals: String,
}

/// A polygon: the exterior ring, then the holes; (lon, lat), open.
pub type LonLatPolygon = Vec<Vec<(f64, f64)>>;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JudgmentMap {
    pub judged_area: Option<Vec<LonLatPolygon>>,
    pub photos: Vec<MapPhoto>,
    pub areas: Vec<MapArea>,
    pub not_flown: Vec<MapNotFlown>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MapPhoto {
    pub evidence_id: String,
    pub at_ms: i64,
    pub usable: bool,
    pub footprint: Option<Vec<(f64, f64)>>,
    pub gnss_fix: Option<GnssFixType>,
    pub h_acc_m: Option<f64>,
    pub exposure: ExposureSource,
    pub alt_rel_m: Option<f64>,
    pub gimbal_pitch_deg: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sortie_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MapArea {
    pub evidence_id: String,
    pub verdict: Verdict,
    pub polygon: LonLatPolygon,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MapNotFlown {
    pub evidence_id: String,
    pub polygons: Vec<LonLatPolygon>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum MemberCapability {
    Read {
        capability: Capability,
        state: CapabilityState,
        reason: Option<CapabilityReason>,
    },
    Unavailable {
        capability: Capability,
        state: Unavailable,
        input: MissingInput,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GroupMember {
    pub device_id: String,
    pub sortie_ids: Vec<String>,
    /// The service fills it.
    pub expanded_sortie_ids: Vec<String>,
    pub survey_id: Option<String>,
    pub line_first: Option<i64>,
    pub line_last: Option<i64>,
    pub line_total: Option<i64>,
    pub target_gsd_cm: Option<f64>,
    pub target_gsd_source: Option<TargetGsdSource>,
    pub scale_grade: Option<u32>,
    pub front_overlap_pct: Option<f64>,
    pub side_overlap_pct: Option<f64>,
    pub camera_source: HeaderCameraSource,
    pub camera_hfov_deg: Option<f64>,
    pub camera_pointing: CameraPointing,
    pub georeferencing: Georeferencing,
    pub capabilities: Vec<MemberCapability>,
    /// The service fills it.
    pub reinspection_flights_not_in_group: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AreaShotRow {
    pub area_id: String,
    pub device_id: String,
    pub sortie_id: String,
}
