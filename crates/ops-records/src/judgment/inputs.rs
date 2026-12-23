//! What one judgment reads: the plan units with their sorties, the ground, the reinspection
//! flights that refill the sortie, and the planner the reshoot zones are timed and routed with.
//! The service (G6-09c) gathers them; nothing here reads a store.

use super::geometry::{CaptureCamera, CapturePlan, ReinspectionLayout};
use super::ground_surface::GroundSurface;
use super::material::SortieMaterial;
use super::vocabulary::{Georeferencing, ReinspectionPlanReason};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SortieRef {
    pub device_id: String,
    pub sortie_id: String,
}

/// The plan a sortie flew, as it was uploaded.
#[derive(Debug, Clone, PartialEq)]
pub struct FlownPlan {
    /// `reinspection` holds exactly when `reinspects` does.
    pub plan: CapturePlan,
    /// ArduPilot numbers home as mission item 0, so its item numbers run one ahead of the steps.
    pub ardupilot: bool,
    /// The fingerprint of the uploaded plan.
    pub payload_sha256: String,
    /// The source sortie when the plan is a reinspection mission (its lineage edge `reinspects`).
    pub reinspects: Option<SortieRef>,
}

impl FlownPlan {
    pub fn new(
        mut plan: CapturePlan,
        ardupilot: bool,
        payload_sha256: String,
        reinspects: Option<SortieRef>,
    ) -> Self {
        plan.reinspection = reinspects.is_some();
        Self {
            plan,
            ardupilot,
            payload_sha256,
            reinspects,
        }
    }

    /// The plan step a reached mission item names; `None` for ArduPilot's home item.
    pub fn step_of(&self, seq: i64) -> Option<usize> {
        let step = if self.ardupilot { seq - 1 } else { seq };
        usize::try_from(step).ok()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SortieFlight {
    pub sortie: SortieRef,
    pub material: SortieMaterial,
}

/// Sorties that flew one plan with one camera: a battery-resume chain, earlier sortie first.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanUnit {
    pub sorties: Vec<SortieFlight>,
    pub plan: Option<FlownPlan>,
    pub camera: Option<CaptureCamera>,
}

/// A reinspection flight whose records were read.
#[derive(Debug, Clone, PartialEq)]
pub struct ReinspectionFlight {
    pub sortie: SortieRef,
    pub material: SortieMaterial,
    pub plan: Option<FlownPlan>,
    pub camera: Option<CaptureCamera>,
    pub ground: Option<GroundSurface>,
}

/// A flight of the sortie's reinspection mission.
#[derive(Debug, Clone, PartialEq)]
pub enum Reflight {
    Read(Box<ReinspectionFlight>),
    /// The records could not be read. Only this flight answers `not_available`.
    Unreadable {
        sortie: SortieRef,
        started_at_us: i64,
    },
}

/// The newest reinspection flights to judge, and how many hang off the sortie in all.
#[derive(Debug, Clone, PartialEq)]
pub struct Reflights {
    pub flights: Vec<Reflight>,
    pub total: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JudgmentInputs {
    /// The sortie the answer is for: the first sortie of the first unit in a group judgment.
    pub sortie: SortieRef,
    /// One unit for a sortie's own judgment; several for a group judgment.
    pub units: Vec<PlanUnit>,
    /// A judgment of a chosen group, answered with its members.
    pub grouped: bool,
    /// The terrain over the extent. Without it, observations stand on the home plane.
    pub ground: Option<GroundSurface>,
    /// Only when judging a reinspection flight as part of its source sortie.
    pub reinspection_layout: Option<ReinspectionLayout>,
    /// A reinspection flight takes its source sortie's; `None` reads the plan intent.
    pub georeferencing: Option<Georeferencing>,
    /// The vehicle's registry entry has RTK (sortie judgments only).
    pub rtk_registered: bool,
    pub reflights: Option<Reflights>,
    /// The capture records name an orbit or facade profile. The site analyzer (G6-20) judges
    /// those photos; here every geometric check answers `profile_not_supported`.
    pub world_capture: bool,
}

impl JudgmentInputs {
    pub fn sorties(&self) -> impl Iterator<Item = &SortieFlight> {
        self.units.iter().flat_map(|u| &u.sorties)
    }

    pub(crate) fn materials(&self) -> Vec<&SortieMaterial> {
        self.sorties().map(|s| &s.material).collect()
    }

    /// The judged sortie's position among all sorties.
    pub(crate) fn mine(&self) -> usize {
        self.sorties()
            .position(|s| s.sortie == self.sortie)
            .expect("the judged sortie is one of the units' sorties")
    }

    /// The sortie this flight belongs to: the source of its reinspection mission, or itself.
    pub fn root(&self) -> SortieRef {
        self.units[0]
            .plan
            .as_ref()
            .and_then(|p| p.reinspects.clone())
            .unwrap_or_else(|| self.sortie.clone())
    }
}

/// A reshoot shape and how to fly it, as the planner's route time reads it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReshootFlight {
    pub altitude_m: f64,
    pub line_spacing_m: f64,
    pub angle_deg: f64,
    pub photo_distance_m: f64,
    pub speed_m_s: Option<f64>,
    /// `(lon, lat)`.
    pub home: (f64, f64),
}

/// One remaining reshoot zone of a fleet request.
#[derive(Debug, Clone, PartialEq)]
pub struct FleetZone {
    pub number: usize,
    /// `(lon, lat)`, open.
    pub ring: Vec<(f64, f64)>,
    pub altitude_m: f64,
    pub line_spacing_m: f64,
    pub angle_deg: f64,
    pub photo_distance_m: f64,
    /// The elevation of the home `altitude_m` stands on; unknown without terrain.
    pub home_elevation_m: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FleetRequest<'a> {
    pub zones: Vec<FleetZone>,
    /// One home `(lon, lat)` per vehicle; the zones are shared among this many.
    pub homes: Vec<(f64, f64)>,
    pub speed_m_s: Option<f64>,
    pub home_elevations_m: Vec<Option<f64>>,
    /// The terrain the judgment read, for transit layers above it.
    pub ground: Option<&'a GroundSurface>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FleetPiece {
    pub number: usize,
    pub ring: Vec<(f64, f64)>,
    pub entry: (f64, f64),
    pub exit: (f64, f64),
    pub approach: bool,
    pub depart: bool,
    /// The shooting altitude above this vehicle's home.
    pub altitude_m: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FleetFlight {
    /// Index into [`FleetRequest::homes`].
    pub vehicle: usize,
    pub layer_m: Option<f64>,
    pub pieces: Vec<FleetPiece>,
    pub minutes: f64,
    pub return_to: Option<(f64, f64)>,
    pub speed_m_s: f64,
    pub launch_rank: u32,
    pub landing_rank: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FleetAnswer {
    Planned(Vec<FleetFlight>),
    /// The lanes exceed the mission item limit; the slowest vehicle's minutes on that route.
    TooLarge {
        minutes: f64,
    },
    Rejected(ReinspectionPlanReason),
}

/// The mission planner, as the judgment uses it. The service wires the survey planner (G6-09c).
pub trait ReinspectionPlanner {
    /// Minutes to fly one reshoot shape; `None` when the planner rejects it.
    fn route_minutes(&self, ring: &[(f64, f64)], flight: &ReshootFlight) -> Option<f64>;

    /// Routes sharing the remaining zones among the request's vehicles.
    fn plan_fleet(&self, request: &FleetRequest<'_>) -> FleetAnswer;
}
