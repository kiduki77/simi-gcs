//! One judgment from the ledger and the photos on the ground (spec REC-13, REC-14): the cell
//! layers into the ledger, the areas with their findings, the reinspection flights that refill
//! them, the reshoot flights and fleet plans from the planner port, and the answer.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::answer::SortieJudgment;
use super::capabilities::{CapabilityReading, battery_rate_pct_per_min, read_capabilities};
use super::capture_geometry::{CaptureGeometry, Lines, PhotoCells, compute_geometry};
use super::cell_layers::{
    Measured, ObservationCounts, WindowValue, flagged_layer, gsd_layer, line_layer,
    observation_layer, overlap_layer, painted_layer, photo_layer,
};
use super::findings::{Finding, area_findings, sortie_findings};
use super::geometry::{
    CaptureCamera, PlanLines, PlanUnitValues, Polygon, PrincipalAxisGrid, Xy, planned_shutters,
    py_hypot, span_strip,
};
use super::ground_surface::median;
use super::inputs::{
    FleetAnswer, FleetFlight, FleetRequest, FleetZone, JudgmentInputs, PlanUnit, Reflight,
    ReinspectionFlight, ReinspectionPlanner, ReshootFlight, SortieRef,
};
use super::ledger::{AreaCells, ClosedLedger, NotRun, VerdictLedger, ZonedLedger};
use super::material::SortieMaterial;
use super::photo_usability::{JudgedPhoto, PhotoMetric};
use super::py::py_sum;
use super::reinspection::{
    AreaClosure, FlightCover, RESHOOT_MARGIN_M, SurveyLines, battery_count, carried, close_area,
    reshoot_rings,
};
use super::thresholds::{RUGGED_RELIEF_RATIO, rule_of, scale_grade};
use super::vocabulary::{
    BatteryReason, Capability, CapabilityReason, CapabilityState, CellReason, CheckReason,
    ExposureConfirmation, FlightTimeReason, Metric, Profile, ReinspectionPlanReason,
    TargetGsdSource, UnjudgedReason, Verdict, WarnReason,
};

mod rows;

pub const ANALYZER: &str = "gcs-judgment-12";
/// The horizontal accuracy taken when no usable photo reported one.
pub const UNKNOWN_H_ACC_M: f64 = 2.5;
const COMMAND_TIME_METHOD: &str = "companion_cmd";
pub const MAX_REINSPECTION_FLIGHTS: usize = 5;
pub const MAX_REINSPECTION_VEHICLES: usize = 4;
/// A reshoot area left smaller than this after the reinspection flights is closed: it lies within
/// the GNSS error.
pub const CLOSED_BELOW_M2: u64 = 25;
const DEFAULT_FRONT_OVERLAP: f64 = 0.8;
const DEFAULT_SIDE_OVERLAP: f64 = 0.7;

/// The judgment of a sortie, or of a group when `inputs.grouped`.
pub fn judge(inputs: &JudgmentInputs, planner: &dyn ReinspectionPlanner) -> SortieJudgment {
    let geometry = compute_geometry(inputs, false);
    Judging::new(inputs, &geometry, planner).answer()
}

/// One area of the ledger, numbered: reshoot first, larger first.
#[derive(Debug, Clone)]
pub(crate) struct JudgedArea {
    pub number: usize,
    pub cells: AreaCells,
    pub polygon: Option<Polygon>,
    pub findings: Vec<Finding>,
    pub at_us: Option<i64>,
    pub missed_shutters: usize,
}

impl JudgedArea {
    pub fn verdict(&self) -> Verdict {
        self.cells.verdict
    }
}

/// What a reshoot area costs: minutes, batteries and the reshoot shape. A closed area costs
/// nothing.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Cost {
    pub minutes: Option<f64>,
    pub time_reason: Option<FlightTimeReason>,
    pub batteries: Option<u32>,
    pub battery_reason: Option<BatteryReason>,
    pub reinspect: Option<Shape>,
}

impl Cost {
    const CLOSED: Self = Self {
        minutes: Some(0.0),
        time_reason: None,
        batteries: Some(0),
        battery_reason: None,
        reinspect: None,
    };
}

/// The reshoot shape and how to fly it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Shape {
    pub area: Vec<(f64, f64)>,
    pub altitude_m: f64,
    pub line_spacing_m: f64,
    pub angle_deg: f64,
    pub photo_distance_m: f64,
    pub gimbal_pitch_deg: Option<f64>,
}

pub(crate) struct Closure {
    pub rows: Vec<rows::ReflightState>,
    pub areas: BTreeMap<usize, AreaClosure>,
}

pub(crate) struct Vehicle {
    pub device_id: String,
    pub sysid: Option<u32>,
    pub home: (f64, f64),
    pub rate: Result<f64, CapabilityReason>,
    pub elevation_m: Option<f64>,
}

pub(crate) struct PlanOutcome {
    pub vehicles: usize,
    pub found: FleetAnswer,
    pub zones: Vec<FleetZone>,
    pub pitch: HashMap<usize, Option<f64>>,
}

struct Judging<'a> {
    inputs: &'a JudgmentInputs,
    geometry: &'a CaptureGeometry,
    planner: &'a dyn ReinspectionPlanner,
    lines: Option<&'a PlanLines>,
    camera: Option<CaptureCamera>,
    capabilities: Vec<CapabilityReading>,
    available: HashSet<Capability>,
    relief: Option<f64>,
    rugged: bool,
}

impl<'a> Judging<'a> {
    fn new(
        inputs: &'a JudgmentInputs,
        geometry: &'a CaptureGeometry,
        planner: &'a dyn ReinspectionPlanner,
    ) -> Self {
        let units = &inputs.units;
        let lines = geometry.lines.lines();
        let cameras: Vec<Option<CaptureCamera>> = geometry
            .unit_of_sortie
            .iter()
            .map(|&u| units[u].camera)
            .collect();
        let capabilities = read_capabilities(
            &inputs.materials(),
            &cameras,
            &geometry.exposure,
            geometry.yaw_conflict,
            &geometry.terrain,
        );
        let available = available(&capabilities);
        let relief = geometry
            .ground
            .as_ref()
            .zip(lines)
            .and_then(|(ground, lines)| {
                let altitudes = lines.units.iter().map(|u| u.altitude_m).collect();
                super::ground_photos::site_relief_ratio(&ground.cells, median(altitudes)?)
            });
        Self {
            inputs,
            geometry,
            planner,
            lines,
            camera: limiting_camera(&units.iter().map(|u| u.camera).collect::<Vec<_>>()),
            capabilities,
            available,
            relief,
            rugged: relief.is_some_and(|r| r >= RUGGED_RELIEF_RATIO),
        }
    }

    fn answer(self) -> SortieJudgment {
        let geometry = self.geometry;
        let inputs = self.inputs;
        let profile_unsupported = inputs.world_capture || oblique(self.lines);
        let ledger = build_ledger(
            geometry,
            self.lines,
            self.camera.as_ref(),
            &self.capabilities,
            self.rugged,
            Profile::PublicSurvey.required(),
            None,
            profile_unsupported,
        );
        let (zoned, found) = ledger.areas();
        let missing = missing_shutters(geometry, self.lines);
        let materials: Vec<&SortieMaterial> = if inputs.grouped {
            inputs.materials()
        } else {
            vec![self.material()]
        };
        let mut judged = judged_areas(
            found,
            &zoned,
            geometry,
            &missing,
            &materials,
            &self.available,
        );
        let own_sigma = self.lines.map(|l| position_sigma_m(geometry, l, 0));
        let closure = self.closure(&zoned, &mut judged, own_sigma);
        let camera_known = self.camera.is_some();
        let blur = blur_not_run(self.camera.as_ref(), &self.available, geometry);
        let material = self.material();
        let rtk_unused = inputs.rtk_registered && material.gnss_rtk_fixed_share == Some(0.0);
        let sortie_wide = sortie_findings(
            geometry,
            camera_known,
            (blur.reason, blur.needs),
            missing.len(),
            self.rugged,
            &self.available,
            rtk_unused,
            profile_unsupported,
        );
        let cell_m2 = zoned.ledger().grid().cell_m2();
        let remaining: Option<BTreeMap<usize, u64>> = closure.as_ref().map(|c| {
            c.areas
                .iter()
                .map(|(&n, closed)| {
                    let m2 = (closed.remaining.iter().filter(|r| **r).count() as f64 * cell_m2)
                        .round_ties_even() as u64;
                    (n, if m2 >= CLOSED_BELOW_M2 { m2 } else { 0 })
                })
                .collect()
        });
        let (costs, zone_sortie, speed) =
            self.costs(&zoned, &judged, closure.as_ref(), remaining.as_ref());
        let plans = self.plans(&costs, &zone_sortie, speed);
        rows::Answer {
            judging: &self,
            ledger: &zoned,
            judged: &judged,
            missing: &missing,
            closure: closure.as_ref(),
            remaining: remaining.as_ref(),
            costs: &costs,
            plans: &plans,
            sortie_wide: &sortie_wide,
        }
        .render()
    }

    fn material(&self) -> &'a SortieMaterial {
        &self
            .inputs
            .sorties()
            .nth(self.geometry.mine)
            .expect("the judged sortie")
            .material
    }

    fn closure(
        &self,
        ledger: &ZonedLedger,
        judged: &mut [JudgedArea],
        own_sigma: Option<f64>,
    ) -> Option<Closure> {
        let reflights = self.inputs.reflights.as_ref().filter(|r| r.total > 0)?;
        let geometry = self.geometry;
        let closed = ledger.ledger();
        let required = closed.ran_anywhere(Profile::PublicSurvey.required());
        let own = own_sigma.unwrap_or(0.0);
        let reshoot: Vec<bool> = closed
            .inside()
            .iter()
            .zip(closed.rank())
            .map(|(&i, &r)| i && r == Some(Verdict::Reshoot))
            .collect();
        let mut rows = Vec::new();
        let mut flights = Vec::new();
        for (index, flight) in reflights.flights.iter().enumerate() {
            let number = index + 1;
            let spacing = self
                .lines
                .map(|l| reshoot_spacing(&l.units[self.unit_of_root(flight)]));
            let found = self.judge_reflight(flight, &reshoot, &required, spacing, own);
            if let Ok((cover, _)) = &found {
                flights.push(cover.clone());
            }
            if number > MAX_REINSPECTION_FLIGHTS {
                continue;
            }
            let (sortie, started_at_us) = match flight {
                Reflight::Read(read) => (read.sortie.clone(), read.material.armed_at_us),
                Reflight::Unreadable {
                    sortie,
                    started_at_us,
                } => (sortie.clone(), *started_at_us),
            };
            rows.push(rows::ReflightState {
                sortie,
                number,
                started_at_us,
                found: found.map(|(_, partial)| partial),
            });
        }
        let others: Vec<bool> = closed
            .inside()
            .iter()
            .zip(&reshoot)
            .map(|(&i, &r)| i && !r)
            .collect();
        let mut areas = BTreeMap::new();
        for area in judged
            .iter_mut()
            .filter(|a| a.verdict() == Verdict::Reshoot)
        {
            let closing = close_area(
                &area.cells,
                closed.grid(),
                &geometry.frame,
                &others,
                &flights,
            );
            let seam = closing.seam.iter().filter(|s| **s).count();
            if !area.findings.is_empty() && seam > 0 {
                area.findings.push(Finding::area_estimate(
                    seam,
                    closed.grid().cell_m2(),
                    CellReason::ReflightSeam,
                ));
            }
            areas.insert(area.number, closing);
        }
        Some(Closure { rows, areas })
    }

    /// The plan unit whose line spacing a reinspection flight takes: that of the sortie it refills.
    fn unit_of_root(&self, flight: &Reflight) -> usize {
        let Reflight::Read(read) = flight else {
            return 0;
        };
        let root = read
            .plan
            .as_ref()
            .and_then(|p| p.reinspects.clone())
            .unwrap_or_else(|| read.sortie.clone());
        self.inputs
            .sorties()
            .position(|s| s.sortie == root)
            .map_or(0, |i| self.geometry.unit_of_sortie[i])
    }

    /// The flight judged whole on its own plan and extent, against the required checks the
    /// original judgment ran. A cell it covers is inside its extent and passed or warned.
    fn judge_reflight(
        &self,
        flight: &Reflight,
        reshoot: &[bool],
        required: &[Metric],
        spacing_m: Option<f64>,
        original_sigma_m: f64,
    ) -> Result<(FlightCover, Option<rows::PartialReason>), CheckReason> {
        let Reflight::Read(read) = flight else {
            return Err(CheckReason::ReflightUnreadable);
        };
        let ReinspectionFlight {
            sortie,
            material,
            plan,
            camera,
            ground,
        } = read.as_ref();
        let shutters = material.shutters.as_ref().map_err(|e| e.reason())?;
        if shutters.is_empty() {
            return Err(CheckReason::NoShutterEvents);
        }
        let Some(camera) = camera else {
            return Err(CheckReason::CameraUnknown);
        };
        let original = self.geometry;
        let inputs = JudgmentInputs {
            sortie: sortie.clone(),
            units: vec![PlanUnit {
                sorties: vec![super::inputs::SortieFlight {
                    sortie: sortie.clone(),
                    material: material.clone(),
                }],
                plan: plan.clone(),
                camera: Some(*camera),
            }],
            grouped: false,
            ground: ground.clone(),
            reinspection_layout: Some(super::geometry::ReinspectionLayout { spacing_m }),
            georeferencing: Some(original.georeferencing),
            rtk_registered: false,
            reflights: None,
            world_capture: false,
        };
        let geometry = compute_geometry(&inputs, true);
        let lines = match &geometry.lines {
            Lines::Lines(lines) => lines,
            Lines::Unavailable(reason) => {
                return Err(check_reason(reason));
            }
            Lines::NoCamera => return Err(CheckReason::CameraUnknown),
        };
        let (Some(_), Some(counts)) = (&geometry.extent, &geometry.counts) else {
            return Err(CheckReason::ExtentUnknown);
        };
        if let Some(block) = geometry.rtk_block {
            let cover = FlightCover {
                grid: geometry.grid,
                frame: geometry.frame,
                inside: geometry.inside.clone(),
                covered: vec![false; geometry.inside.len()],
                margin_m: 0.0,
            };
            let reason = match block {
                super::photo_usability::RtkBlock::NoRtkFix => UnjudgedReason::NoRtkFix,
                super::photo_usability::RtkBlock::RtkPartialFix => UnjudgedReason::RtkPartialFix,
            };
            return Ok((cover, Some(rows::PartialReason::Unjudged(reason))));
        }
        let counts = match &original.counts {
            None => counts.clone(),
            Some(theirs) => {
                let add = |own: &[u16], theirs: &[u16]| -> Vec<u16> {
                    let moved = carried(
                        theirs,
                        &original.grid,
                        &original.frame,
                        &geometry.grid,
                        &geometry.frame,
                        None,
                        0,
                    );
                    own.iter()
                        .zip(moved)
                        .map(|(a, b)| a.wrapping_add(b))
                        .collect()
                };
                super::ground_photos::CellCounts {
                    upper: add(&counts.upper, &theirs.upper),
                    nominal: add(&counts.nominal, &theirs.nominal),
                    lower: add(&counts.lower, &theirs.lower),
                    any_upper: add(&counts.any_upper, &theirs.any_upper),
                }
            }
        };
        let capabilities = read_capabilities(
            &[material],
            &[Some(*camera)],
            &geometry.exposure,
            geometry.yaw_conflict,
            &geometry.terrain,
        );
        let ledger = build_ledger(
            &geometry,
            Some(lines),
            Some(camera),
            &capabilities,
            self.rugged,
            required,
            Some(&counts),
            oblique(Some(lines)),
        );
        let (zoned, _) = ledger.areas();
        let covered = zoned.passed_or_warned();
        let margin = py_hypot(&[original_sigma_m, position_sigma_m(&geometry, lines, 0)]);
        let moved = carried(
            reshoot,
            &original.grid,
            &original.frame,
            &geometry.grid,
            &geometry.frame,
            None,
            false,
        );
        let inside = zoned.ledger().inside();
        let mine: Vec<bool> = inside.iter().zip(&moved).map(|(&i, &m)| i && m).collect();
        let partial = partial_reason(&zoned, &geometry, &mine, &covered);
        Ok((
            FlightCover {
                grid: geometry.grid,
                frame: geometry.frame,
                inside: inside.to_vec(),
                covered,
                margin_m: margin,
            },
            partial,
        ))
    }

    fn costs(
        &self,
        ledger: &ZonedLedger,
        judged: &[JudgedArea],
        closure: Option<&Closure>,
        remaining: Option<&BTreeMap<usize, u64>>,
    ) -> (
        BTreeMap<usize, Cost>,
        HashMap<usize, SortieRef>,
        Option<f64>,
    ) {
        let inputs = self.inputs;
        let units = &inputs.units;
        let geometry = self.geometry;
        let grid = ledger.ledger().grid();
        let rates: Vec<Result<f64, CapabilityReason>> = units
            .iter()
            .map(|u| {
                battery_rate_pct_per_min(&u.sorties.iter().map(|s| &s.material).collect::<Vec<_>>())
            })
            .collect();
        let mut costs = BTreeMap::new();
        let mut zone_sortie = HashMap::new();
        let mut speed: Option<f64> = None;
        for area in judged.iter().filter(|a| a.verdict() == Verdict::Reshoot) {
            if remaining.is_some_and(|r| r[&area.number] == 0) {
                costs.insert(area.number, Cost::CLOSED);
                continue;
            }
            let lines = self.lines.expect("a reshoot area has plan lines");
            let unit = cost_unit(&area.cells, geometry, lines);
            let sigma = position_sigma_m(geometry, lines, unit);
            let widen = RESHOOT_MARGIN_M.max(py_hypot(&[sigma, sigma]) + grid.resolution_m);
            let first = &units[unit].sorties[0];
            let home = if inputs.grouped {
                &first.material
            } else {
                self.material()
            };
            zone_sortie.insert(
                area.number,
                if inputs.grouped {
                    first.sortie.clone()
                } else {
                    inputs.sortie.clone()
                },
            );
            if speed.is_none() {
                speed = lines.units[unit]
                    .cruise_speed_m_s
                    .or_else(|| median_speed(home));
            }
            let cells = match closure {
                None => area.cells.cells.clone(),
                Some(c) => c.areas[&area.number].remaining.clone(),
            };
            costs.insert(
                area.number,
                self.cost(
                    grid,
                    &area.cells,
                    &cells,
                    widen,
                    lines,
                    unit,
                    home,
                    &rates[unit],
                ),
            );
        }
        (costs, zone_sortie, speed)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the old engine's cost takes them all"
    )]
    fn cost(
        &self,
        grid: &PrincipalAxisGrid,
        area: &AreaCells,
        cells: &[bool],
        widen_m: f64,
        lines: &PlanLines,
        unit: usize,
        material: &SortieMaterial,
        rate: &Result<f64, CapabilityReason>,
    ) -> Cost {
        let geometry = self.geometry;
        let values = &lines.units[unit];
        let front = values
            .intent
            .as_ref()
            .map_or(DEFAULT_FRONT_OVERLAP, |i| i.front_overlap);
        let spacing = reshoot_spacing(values);
        let survey = SurveyLines {
            angle_deg: lines.angle_deg_of(unit),
            spacing_m: spacing,
            along_pad_m: values.photo_length_m / 2.0,
        };
        let rings = reshoot_rings(grid, &area.window, cells, &geometry.frame, widen_m, survey);
        let pointing = geometry.pointings[geometry
            .unit_of_sortie
            .iter()
            .position(|&u| u == unit)
            .expect("a unit has a sortie")];
        let pitch = (pointing != super::vocabulary::CameraPointing::BodyFixed)
            .then(|| values.intent.as_ref().map_or(-90.0, |i| i.gimbal_pitch_deg));
        let shape = Shape {
            area: rings[0].clone(),
            altitude_m: values.altitude_m,
            line_spacing_m: spacing,
            angle_deg: survey.angle_deg,
            photo_distance_m: values.photo_length_m * (1.0 - front),
            gimbal_pitch_deg: pitch,
        };
        let Some(first) = material.path.first() else {
            return Cost {
                minutes: None,
                time_reason: Some(FlightTimeReason::HomeUnknown),
                batteries: None,
                battery_reason: Some(BatteryReason::FlightTimeUnknown),
                reinspect: Some(shape),
            };
        };
        let round = super::py::py_round;
        let flight = ReshootFlight {
            altitude_m: round(shape.altitude_m, 1),
            line_spacing_m: round(shape.line_spacing_m, 1),
            angle_deg: round(shape.angle_deg, 1),
            photo_distance_m: round(shape.photo_distance_m, 1),
            speed_m_s: values.cruise_speed_m_s.or_else(|| median_speed(material)),
            home: (first.lon, first.lat),
        };
        let timed: Vec<Option<f64>> = rings
            .iter()
            .map(|ring| self.planner.route_minutes(ring, &flight))
            .collect();
        let Some(minutes) = timed.into_iter().collect::<Option<Vec<f64>>>() else {
            return Cost {
                minutes: None,
                time_reason: Some(FlightTimeReason::PlannerRejected),
                batteries: None,
                battery_reason: Some(BatteryReason::FlightTimeUnknown),
                reinspect: Some(shape),
            };
        };
        let minutes = py_sum(minutes);
        match rate {
            Err(reason) => Cost {
                minutes: Some(minutes),
                time_reason: None,
                batteries: None,
                battery_reason: Some(battery_reason(*reason)),
                reinspect: Some(shape),
            },
            Ok(rate) => Cost {
                minutes: Some(minutes),
                time_reason: None,
                batteries: Some(battery_count(minutes, *rate)),
                battery_reason: None,
                reinspect: Some(shape),
            },
        }
    }

    /// Plans sharing the open reshoot zones among one vehicle, then two, up to the vehicles
    /// that flew the judged sorties.
    fn plans(
        &self,
        costs: &BTreeMap<usize, Cost>,
        zone_sortie: &HashMap<usize, SortieRef>,
        speed: Option<f64>,
    ) -> (Vec<Vehicle>, Vec<PlanOutcome>) {
        let shapes: Vec<(usize, &Shape)> = costs
            .iter()
            .filter_map(|(&n, c)| c.reinspect.as_ref().map(|s| (n, s)))
            .collect();
        if shapes.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let inputs = self.inputs;
        let sorties: Vec<&super::inputs::SortieFlight> = inputs.sorties().collect();
        let arms: &[super::ground_surface::ArmReference] = match &self.geometry.ground {
            Some(g) if g.arms.len() == sorties.len() => &g.arms,
            _ => &[],
        };
        let mut vehicles: Vec<Vehicle> = Vec::new();
        for (index, sortie) in sorties.iter().enumerate() {
            let device = &sortie.sortie.device_id;
            let Some(first) = sortie.material.path.first() else {
                continue;
            };
            if vehicles.iter().any(|v| &v.device_id == device) {
                continue;
            }
            let own: Vec<&SortieMaterial> = sorties
                .iter()
                .filter(|s| &s.sortie.device_id == device)
                .map(|s| &s.material)
                .collect();
            vehicles.push(Vehicle {
                device_id: device.clone(),
                sysid: sortie.material.sysid,
                home: (first.lon, first.lat),
                rate: battery_rate_pct_per_min(&own),
                elevation_m: arms.get(index).map(|a| a.elevation_m),
            });
        }
        let zone_elevation = |number: usize| {
            let sortie = zone_sortie.get(&number)?;
            let index = sorties.iter().position(|s| &s.sortie == sortie)?;
            arms.get(index).map(|a| a.elevation_m)
        };
        let round = super::py::py_round;
        let zones: Vec<FleetZone> = shapes
            .iter()
            .map(|&(number, s)| FleetZone {
                number,
                ring: s
                    .area
                    .iter()
                    .map(|&(x, y)| (round(x, 7), round(y, 7)))
                    .collect(),
                altitude_m: round(s.altitude_m, 1),
                line_spacing_m: round(s.line_spacing_m, 1),
                angle_deg: round(s.angle_deg, 1),
                photo_distance_m: round(s.photo_distance_m, 1),
                home_elevation_m: zone_elevation(number),
            })
            .collect();
        let pitch: HashMap<usize, Option<f64>> = shapes
            .iter()
            .map(|&(n, s)| (n, s.gimbal_pitch_deg.map(|p| round(p, 1))))
            .collect();
        let ground = inputs.ground.as_ref();
        let mut plans = Vec::new();
        for count in 1..=vehicles.len().min(MAX_REINSPECTION_VEHICLES) {
            let chosen = &vehicles[..count];
            let found = self.planner.plan_fleet(&FleetRequest {
                zones: zones.clone(),
                homes: chosen.iter().map(|v| v.home).collect(),
                speed_m_s: speed,
                home_elevations_m: chosen.iter().map(|v| v.elevation_m).collect(),
                ground,
            });
            plans.push(PlanOutcome {
                vehicles: count,
                found,
                zones: zones.clone(),
                pitch: pitch.clone(),
            });
        }
        (vehicles, plans)
    }
}

/// A plan-unavailable word as the check reason it reads as.
pub(crate) fn check_reason<T: serde::Serialize>(value: &T) -> CheckReason {
    let word = serde_json::to_value(value).expect("a word serializes");
    CheckReason::from_word(word.as_str().expect("a word is a string"))
        .expect("the word is a check reason")
}

fn available(capabilities: &[CapabilityReading]) -> HashSet<Capability> {
    capabilities
        .iter()
        .filter(|r| r.state == CapabilityState::Available)
        .map(|r| r.capability)
        .collect()
}

fn battery_reason(reason: CapabilityReason) -> BatteryReason {
    if reason == CapabilityReason::NoBatteryChannel {
        BatteryReason::NoBatteryChannel
    } else {
        BatteryReason::BatteryRateUnreliable
    }
}

/// The camera checks that look at one camera use: of several units, one without a pixel count,
/// else one with an assumed vertical field of view, else the first.
pub(crate) fn limiting_camera(cameras: &[Option<CaptureCamera>]) -> Option<CaptureCamera> {
    cameras[0]?;
    let solid: Vec<CaptureCamera> = cameras.iter().flatten().copied().collect();
    solid
        .iter()
        .find(|c| c.image_width_px.is_none())
        .or_else(|| solid.iter().find(|c| c.vfov_assumed))
        .or(solid.first())
        .copied()
}

pub(crate) fn reshoot_spacing(values: &PlanUnitValues) -> f64 {
    let side = values
        .intent
        .as_ref()
        .map_or(DEFAULT_SIDE_OVERLAP, |i| i.side_overlap);
    values.photo_width_m * (1.0 - side)
}

pub(crate) fn median_speed(material: &SortieMaterial) -> Option<f64> {
    median(
        material
            .path
            .iter()
            .filter_map(|s| s.speed_m_s)
            .filter(|&s| s > 1.0)
            .collect(),
    )
}

/// The target GSD (cm) and where it came from.
pub(crate) fn target_gsd(unit: Option<&PlanUnitValues>) -> Option<(f64, TargetGsdSource)> {
    let unit = unit?;
    if let Some(intent) = &unit.intent {
        return Some((
            intent.target_gsd_m_per_px * 100.0,
            TargetGsdSource::PlanIntent,
        ));
    }
    let width = unit.camera.image_width_px?;
    Some((
        2.0 * unit.altitude_m * (unit.camera.hfov_deg.to_radians() / 2.0).tan() / f64::from(width)
            * 100.0,
        TargetGsdSource::PlanAltitude,
    ))
}

pub(crate) fn strictest_target(lines: &PlanLines) -> Option<(f64, TargetGsdSource)> {
    let mut best: Option<(f64, TargetGsdSource)> = None;
    for unit in &lines.units {
        if let Some(t) = target_gsd(Some(unit))
            && best.is_none_or(|b| t.0 < b.0)
        {
            best = Some(t);
        }
    }
    best
}

/// How far a unit's photos may sit off on the ground: the GNSS horizontal accuracy (median of the
/// usable photos) and the pose error carried down from the plan altitude.
pub(crate) fn position_sigma_m(geometry: &CaptureGeometry, lines: &PlanLines, unit: usize) -> f64 {
    let accuracies: Vec<f64> = geometry
        .group_photos
        .iter()
        .zip(&geometry.unit_of_sortie)
        .filter(|(_, u)| **u == unit)
        .flat_map(|(photos, _)| photos)
        .filter(|p| p.usable())
        .filter_map(|p| p.gnss.and_then(|g| g.h_acc_m))
        .collect();
    let h_acc = median(accuracies).unwrap_or(UNKNOWN_H_ACC_M);
    let first = geometry
        .unit_of_sortie
        .iter()
        .position(|&u| u == unit)
        .expect("a unit has a sortie");
    let sigma_deg = geometry.pose_sigmas_deg[first];
    py_hypot(&[
        h_acc,
        lines.units[unit].altitude_m * sigma_deg.to_radians().tan(),
    ])
}

/// The unit covering most of the area; on a tie the one with the stricter target GSD.
fn cost_unit(area: &AreaCells, geometry: &CaptureGeometry, lines: &PlanLines) -> usize {
    if lines.units.len() == 1 {
        return 0;
    }
    let nx = geometry.grid.nx;
    let w = area.window.width();
    let covered: Vec<usize> = geometry
        .unit_cells
        .iter()
        .map(|cells| {
            area.cells
                .iter()
                .enumerate()
                .filter(|&(k, on)| {
                    *on && cells
                        [(area.window.rows.start + k / w) * nx + area.window.cols.start + k % w]
                })
                .count()
        })
        .collect();
    let most = covered.iter().copied().max().unwrap_or(0);
    let strictness = |u: usize| target_gsd(Some(&lines.units[u])).map_or(f64::INFINITY, |t| t.0);
    let mut best: Option<usize> = None;
    for u in (0..covered.len()).filter(|&u| covered[u] == most) {
        if best.is_none_or(|b| strictness(u) < strictness(b)) {
            best = Some(u);
        }
    }
    best.unwrap_or(0)
}

/// The most common reason a usable photo has no blur measured. Without the photo metrics every
/// photo misses its exposure time.
fn blur_not_run(
    camera: Option<&CaptureCamera>,
    available: &HashSet<Capability>,
    geometry: &CaptureGeometry,
) -> NotRun {
    if camera.is_none() {
        return NotRun {
            reason: UnjudgedReason::CameraUnknown,
            needs: Some(Capability::CameraSensor),
        };
    }
    let usable = geometry
        .group_photos
        .iter()
        .flatten()
        .any(JudgedPhoto::usable);
    let exposure_unknown = usable || !available.contains(&Capability::ExposureTime);
    if exposure_unknown {
        NotRun {
            reason: UnjudgedReason::ExposureUnknown,
            needs: (!available.contains(&Capability::ExposureTime))
                .then_some(Capability::ExposureTime),
        }
    } else {
        NotRun {
            reason: UnjudgedReason::CheckNotRun,
            needs: None,
        }
    }
}

fn oblique(lines: Option<&PlanLines>) -> bool {
    lines.is_some_and(|l| l.oblique() == Some(true))
}

fn why_not_run(
    geometry: &CaptureGeometry,
    profile_unsupported: bool,
    camera: Option<&CaptureCamera>,
    capabilities: &[CapabilityReading],
) -> HashMap<Metric, NotRun> {
    let available = available(capabilities);
    let needing = |reason: UnjudgedReason, candidates: &[Capability]| NotRun {
        reason,
        needs: candidates.iter().copied().find(|c| !available.contains(c)),
    };
    let plain = |reason| NotRun {
        reason,
        needs: None,
    };
    let geometric = if profile_unsupported {
        plain(UnjudgedReason::ProfileNotSupported)
    } else if geometry.ground.is_none() {
        needing(UnjudgedReason::TerrainUnknown, &[Capability::Terrain])
    } else if geometry.yaw_conflict {
        needing(
            UnjudgedReason::GimbalYawFrameInconsistent,
            &[Capability::GimbalAttitude],
        )
    } else {
        plain(UnjudgedReason::CheckNotRun)
    };
    let single = geometry.extent.as_ref().is_some_and(|e| e.single_line);
    let course = if profile_unsupported {
        plain(UnjudgedReason::ProfileNotSupported)
    } else if geometry.ground.is_none() {
        needing(UnjudgedReason::TerrainUnknown, &[Capability::Terrain])
    } else if camera.is_none_or(|c| c.image_width_px.is_none()) {
        needing(UnjudgedReason::CameraUnknown, &[Capability::CameraSensor])
    } else {
        plain(UnjudgedReason::CheckNotRun)
    };
    HashMap::from([
        (
            Metric::Gsd,
            if camera.is_some() {
                needing(UnjudgedReason::CheckNotRun, &[Capability::Terrain])
            } else {
                needing(UnjudgedReason::CameraUnknown, &[Capability::CameraSensor])
            },
        ),
        (Metric::ForwardOverlap, geometric),
        (
            Metric::SideOverlap,
            if single {
                plain(UnjudgedReason::SingleLine)
            } else {
                geometric
            },
        ),
        (Metric::ForwardOverlapVsPlan, geometric),
        (Metric::CourseGsdVsPlan, course),
        (
            Metric::ExposureConfirmation,
            needing(
                geometry
                    .exposure
                    .reason
                    .unwrap_or(UnjudgedReason::ExposureUnconfirmed),
                &[
                    Capability::CaptureFiles,
                    Capability::ShutterSeq,
                    Capability::ShutterFeedback,
                ],
            ),
        ),
        (
            Metric::Terrain,
            needing(UnjudgedReason::TerrainUnknown, &[Capability::Terrain]),
        ),
        (Metric::Blur, blur_not_run(camera, &available, geometry)),
        (
            Metric::ObservationCount,
            needing(UnjudgedReason::CameraUnknown, &[Capability::CameraSensor]),
        ),
    ])
}

/// Every layer the judgment measures into the ledger, closed on the required checks. `counts`
/// replaces the observation counts (a reinspection flight counts the original photos too).
#[expect(
    clippy::too_many_arguments,
    reason = "every layer the ledger closes on reads one of them"
)]
pub(crate) fn build_ledger(
    geometry: &CaptureGeometry,
    lines: Option<&PlanLines>,
    camera: Option<&CaptureCamera>,
    capabilities: &[CapabilityReading],
    rugged: bool,
    required: &[Metric],
    counts: Option<&super::ground_photos::CellCounts>,
    profile_unsupported: bool,
) -> ClosedLedger {
    let grid = &geometry.grid;
    let inside = &geometry.inside;
    let mut ledger = VerdictLedger::new(*grid, inside.clone());
    if let Some(counts) = counts.or(geometry.counts.as_ref()) {
        ledger.raise_layer(observation_layer(
            ObservationCounts {
                upper: &counts.upper,
                nominal: &counts.nominal,
                lower: &counts.lower,
                any_upper: &counts.any_upper,
            },
            inside,
            &geometry.pose_unknown,
        ));
    }
    if geometry.seam.contains(&true) {
        ledger.raise_layer(painted_layer(
            &geometry.seam,
            Metric::SideOverlap,
            CellReason::SeamWithOtherSortie,
        ));
    }
    if let Some(ground) = &geometry.ground {
        ledger.mark_ran(Metric::Terrain, &ground.cells.terrain_known);
        if let Some(lines) = lines {
            let gsd = ground.cells.gsd_cm.as_ref();
            let limits: Vec<Option<f64>> = lines
                .units
                .iter()
                .map(|u| {
                    target_gsd(Some(u))
                        .and_then(|t| scale_grade(t.0))
                        .map(|g| g.1)
                })
                .collect();
            if limits.len() == 1 {
                if let Some(layer) = limits[0].and_then(|limit| gsd_layer(gsd, inside, limit, None))
                {
                    ledger.raise_layer(layer);
                }
            } else {
                let mut effective = vec![f64::INFINITY; inside.len()];
                for (limit, cells) in limits.iter().zip(&geometry.unit_cells) {
                    if let Some(limit) = limit {
                        for (e, &on) in effective.iter_mut().zip(cells) {
                            if on {
                                *e = e.min(*limit);
                            }
                        }
                    }
                }
                let mut distinct: Vec<f64> = effective
                    .iter()
                    .copied()
                    .filter(|e| e.is_finite())
                    .collect();
                distinct.sort_by(f64::total_cmp);
                distinct.dedup();
                for limit in distinct {
                    let only: Vec<bool> = effective.iter().map(|&e| e == limit).collect();
                    if let Some(layer) = gsd_layer(gsd, inside, limit, Some(&only)) {
                        ledger.raise_layer(layer);
                    }
                }
            }
        }
    }
    if let Some(overlap) = &geometry.overlap {
        ledger.raise_layer(overlap_layer(
            Metric::ForwardOverlap,
            &overlap.forward,
            rugged,
            inside,
        ));
        if let Some(side) = &overlap.side {
            ledger.raise_layer(overlap_layer(Metric::SideOverlap, side, rugged, inside));
        }
    }
    if let (Some(lines), Some(_)) = (lines, camera) {
        for layer in line_layers(geometry, lines) {
            ledger.raise_layer(layer);
        }
        for layer in photo_layers(geometry, lines) {
            ledger.raise_layer(layer);
        }
        for layer in record_layers(geometry) {
            ledger.raise_layer(layer);
        }
    }
    if let Some(unconfirmed) = &geometry.unconfirmed {
        let confirmed: Vec<bool> = unconfirmed.iter().map(|u| !u).collect();
        ledger.mark_ran(Metric::ExposureConfirmation, &confirmed);
    } else if geometry.exposure.confirmation == ExposureConfirmation::Confirmed {
        ledger.mark_ran(Metric::ExposureConfirmation, inside);
    }
    ledger.close(
        required,
        &why_not_run(geometry, profile_unsupported, camera, capabilities),
    )
}

fn strip_cells(
    grid: &PrincipalAxisGrid,
    strip: &Polygon,
) -> Option<(super::geometry::Window, Vec<bool>)> {
    if strip.exterior.len() < 3 || strip.area() == 0.0 {
        return None;
    }
    grid.window_mask(strip)
}

fn plan_forward_pct(lines: &PlanLines, unit: usize) -> Option<f64> {
    let values = &lines.units[unit];
    if let Some(intent) = &values.intent {
        return Some(100.0 * intent.front_overlap);
    }
    let trigger = median(
        lines
            .lines
            .iter()
            .filter(|l| l.unit == unit)
            .map(|l| l.trigger_m)
            .collect(),
    )?;
    (values.photo_length_m > trigger && trigger > 0.0)
        .then(|| 100.0 * (1.0 - trigger / values.photo_length_m))
}

fn spans_by_line(geometry: &CaptureGeometry) -> HashMap<usize, super::geometry::AttemptedSpan> {
    geometry
        .extent
        .iter()
        .flat_map(|e| &e.attempted)
        .map(|s| (s.line, *s))
        .collect()
}

fn line_layers(geometry: &CaptureGeometry, lines: &PlanLines) -> Vec<super::ledger::Layer> {
    if geometry.extent.is_none() || geometry.line_measures.is_empty() {
        return Vec::new();
    }
    let spans = spans_by_line(geometry);
    let forwards: Vec<Option<f64>> = (0..lines.units.len())
        .map(|u| plan_forward_pct(lines, u))
        .collect();
    let targets: Vec<Option<f64>> = lines
        .units
        .iter()
        .map(|u| target_gsd(Some(u)).map(|t| t.0))
        .collect();
    let (mut shortfall, mut coarse) = (Vec::new(), Vec::new());
    for (number, measure) in &geometry.line_measures {
        let Some(span) = spans.get(number) else {
            continue;
        };
        let Some((window, cells)) = strip_cells(&geometry.grid, &span_strip(lines, span)) else {
            continue;
        };
        let unit = lines.lines[span.line].unit;
        if let (Some(forward), Some(plan)) = (measure.forward_pct, forwards[unit]) {
            shortfall.push(WindowValue {
                window: window.clone(),
                cells: cells.clone(),
                value: Measured {
                    value: plan - forward.value,
                    margin: forward.margin,
                },
            });
        }
        if let (Some(gsd), Some(target)) = (measure.gsd_cm, targets[unit]) {
            coarse.push(WindowValue {
                window,
                cells,
                value: Measured {
                    value: 100.0 * (gsd.value / target - 1.0),
                    margin: 100.0 * gsd.margin / target,
                },
            });
        }
    }
    let mut layers = Vec::new();
    if !shortfall.is_empty() {
        layers.push(line_layer(
            Metric::ForwardOverlapVsPlan,
            &shortfall,
            &geometry.grid,
            &geometry.inside,
        ));
    }
    if !coarse.is_empty() {
        layers.push(line_layer(
            Metric::CourseGsdVsPlan,
            &coarse,
            &geometry.grid,
            &geometry.inside,
        ));
    }
    layers
}

fn push_limit(
    by_limit: &mut Vec<(f64, Vec<WindowValue<f64>>)>,
    limit: f64,
    piece: WindowValue<f64>,
) {
    match by_limit.iter_mut().find(|(l, _)| *l == limit) {
        Some((_, pieces)) => pieces.push(piece),
        None => by_limit.push((limit, vec![piece])),
    }
}

fn photo_layers(geometry: &CaptureGeometry, lines: &PlanLines) -> Vec<super::ledger::Layer> {
    let rulings = &geometry.rulings;
    let excluded = geometry.excluded();
    let spans = spans_by_line(geometry);
    let cells_of = PhotoCells::new(
        &geometry.grid,
        geometry.ground.as_ref(),
        &geometry.group_photos,
    );
    let mut layers = Vec::new();
    for metric in PhotoMetric::ALL {
        let mut painted = Vec::new();
        for flag in &rulings.flags {
            if flag.metric != metric
                || !flag.painted
                || excluded.contains(&(flag.sortie, flag.number))
            {
                continue;
            }
            if let Some((window, cells)) = cells_of.of(flag.sortie, flag.number) {
                push_limit(
                    &mut painted,
                    flag.limit,
                    WindowValue {
                        window,
                        cells,
                        value: flag.value,
                    },
                );
            }
        }
        let mut skewed = Vec::new();
        for skew in &rulings.skewed {
            if skew.metric != metric {
                continue;
            }
            let Some(span) = spans.get(&skew.line) else {
                continue;
            };
            if let Some((window, cells)) = strip_cells(&geometry.grid, &span_strip(lines, span)) {
                push_limit(
                    &mut skewed,
                    skew.limit,
                    WindowValue {
                        window,
                        cells,
                        value: skew.value,
                    },
                );
            }
        }
        let mut limits: Vec<f64> = painted.iter().chain(&skewed).map(|(l, _)| *l).collect();
        limits.sort_by(f64::total_cmp);
        limits.dedup();
        let take = |by: &[(f64, Vec<WindowValue<f64>>)], limit: f64| {
            by.iter()
                .find(|(l, _)| *l == limit)
                .map(|(_, p)| p.clone())
                .unwrap_or_default()
        };
        for limit in limits {
            layers.push(photo_layer(
                metric.metric(),
                limit,
                &take(&painted, limit),
                &take(&skewed, limit),
                &geometry.grid,
                &geometry.inside,
            ));
        }
    }
    layers
}

fn record_layers(geometry: &CaptureGeometry) -> Vec<super::ledger::Layer> {
    let line = |metric| {
        rule_of(metric)
            .and_then(|r| r.pass_line)
            .expect("a record metric has a pass line")
            .value
    };
    let (satellites_line, hdop_line) = (line(Metric::GnssSatellites), line(Metric::GnssHdop));
    let cells_of = PhotoCells::new(
        &geometry.grid,
        geometry.ground.as_ref(),
        &geometry.group_photos,
    );
    let (mut satellites, mut hdop, mut commanded) = (Vec::new(), Vec::new(), Vec::new());
    for (sortie, photos) in geometry.group_photos.iter().enumerate() {
        for photo in photos {
            let mut flags: Vec<(u8, f64)> = Vec::new();
            if let Some(n) = photo.gnss.and_then(|g| g.satellites)
                && f64::from(n) < satellites_line
            {
                flags.push((0, f64::from(n)));
            }
            if let Some(h) = photo.gnss.and_then(|g| g.hdop)
                && h > hdop_line
            {
                flags.push((1, h));
            }
            if photo.time_method.as_deref() == Some(COMMAND_TIME_METHOD) {
                flags.push((2, 1.0));
            }
            if flags.is_empty() || !photo.usable() {
                continue;
            }
            let Some((window, cells)) = cells_of.of(sortie, photo.number) else {
                continue;
            };
            for (which, value) in flags {
                let piece = WindowValue {
                    window: window.clone(),
                    cells: cells.clone(),
                    value,
                };
                [&mut satellites, &mut hdop, &mut commanded][usize::from(which)].push(piece);
            }
        }
    }
    let mut layers = Vec::new();
    if !satellites.is_empty() {
        layers.push(flagged_layer(
            Metric::GnssSatellites,
            &satellites,
            &geometry.grid,
            &geometry.inside,
            false,
        ));
    }
    if !hdop.is_empty() {
        layers.push(flagged_layer(
            Metric::GnssHdop,
            &hdop,
            &geometry.grid,
            &geometry.inside,
            false,
        ));
    }
    if !commanded.is_empty() {
        layers.push(flagged_layer(
            Metric::ShutterTimeSource,
            &commanded,
            &geometry.grid,
            &geometry.inside,
            true,
        ));
    }
    layers
}

/// Reshoot first, larger first; findings only for the listed areas.
fn judged_areas(
    mut found: Vec<AreaCells>,
    ledger: &ZonedLedger,
    geometry: &CaptureGeometry,
    missing: &[Xy],
    materials: &[&SortieMaterial],
    available: &HashSet<Capability>,
) -> Vec<JudgedArea> {
    let closed = ledger.ledger();
    let grid = closed.grid();
    let order = |v: Verdict| match v {
        Verdict::Reshoot => 0,
        Verdict::CannotJudge => 1,
        _ => 2,
    };
    let count = |a: &AreaCells| a.cells.iter().filter(|c| **c).count();
    found.sort_by(|a, b| {
        order(a.verdict)
            .cmp(&order(b.verdict))
            .then(count(b).cmp(&count(a)))
    });
    let reshoot: Vec<usize> = (0..found.len())
        .filter(|&i| found[i].verdict == Verdict::Reshoot)
        .take(super::findings::MAX_LISTED_RESHOOT_AREAS)
        .collect();
    let others: Vec<usize> = (0..found.len())
        .filter(|&i| found[i].verdict != Verdict::Reshoot)
        .take(super::findings::MAX_LISTED_OTHER_AREAS)
        .collect();
    let missing_cells: Vec<(usize, usize)> = missing
        .iter()
        .filter_map(|&p| inside_cell(grid, closed.inside(), p))
        .collect();
    found
        .into_iter()
        .enumerate()
        .map(|(i, cells)| {
            let polygon = grid
                .polygons_of(&cells.window, &cells.cells)
                .into_iter()
                .max_by(|a, b| a.area().total_cmp(&b.area()));
            let findings = if reshoot.contains(&i) || others.contains(&i) {
                area_findings(&cells, closed, available)
            } else {
                Vec::new()
            };
            let missed = if cells.verdict == Verdict::Reshoot {
                missed(&cells, &missing_cells)
            } else {
                0
            };
            let at_us = polygon
                .as_ref()
                .and_then(|p| nearest_pass(p, materials, geometry));
            JudgedArea {
                number: i + 1,
                cells,
                polygon,
                findings,
                at_us,
                missed_shutters: missed,
            }
        })
        .collect()
}

fn missed(area: &AreaCells, cells: &[(usize, usize)]) -> usize {
    let (r0, c0) = area.origin();
    let (h, w) = (area.window.rows.len(), area.window.width());
    cells
        .iter()
        .filter(|&&(r, c)| {
            r >= r0 && c >= c0 && r - r0 < h && c - c0 < w && area.cells[(r - r0) * w + c - c0]
        })
        .count()
}

/// The extent cell nearest a point, within two cells: a line end place lies on the extent edge.
fn inside_cell(grid: &PrincipalAxisGrid, inside: &[bool], point: Xy) -> Option<(usize, usize)> {
    let (row, col) = grid.cell_of(point[0], point[1])?;
    let window = super::geometry::Window {
        rows: row.saturating_sub(2)..(row + 3).min(grid.ny),
        cols: col.saturating_sub(2)..(col + 3).min(grid.nx),
    };
    let centres = grid.centres(&window);
    let w = window.width();
    let mut best: Option<(f64, usize)> = None;
    for (k, centre) in centres.iter().enumerate() {
        let (r, c) = (window.rows.start + k / w, window.cols.start + k % w);
        if !inside[r * grid.nx + c] {
            continue;
        }
        let d = py_hypot(&[centre[0] - point[0], centre[1] - point[1]]);
        if best.is_none_or(|(b, _)| d < b) {
            best = Some((d, k));
        }
    }
    best.map(|(_, k)| (window.rows.start + k / w, window.cols.start + k % w))
}

/// The time of the path sample nearest the middle of the area.
fn nearest_pass(
    polygon: &Polygon,
    materials: &[&SortieMaterial],
    geometry: &CaptureGeometry,
) -> Option<i64> {
    let centre = polygon.interior_point()?;
    let mut best: Option<(f64, i64)> = None;
    for sample in materials.iter().flat_map(|m| &m.path) {
        let [x, y] = geometry.frame.xy(sample.lat, sample.lon);
        let d = py_hypot(&[x - centre[0], y - centre[1]]);
        if best.is_none_or(|(b, _)| d < b) {
            best = Some((d, sample.at_us));
        }
    }
    best.map(|(_, at)| at)
}

/// Shutter places missed along each attempted line: gaps wider than 1.5 trigger distances
/// between the shutters on the line, the line ends included.
fn missing_shutters(geometry: &CaptureGeometry, lines: Option<&PlanLines>) -> Vec<Xy> {
    let (Some(extent), Some(lines)) = (&geometry.extent, lines) else {
        return Vec::new();
    };
    let shots: Vec<Vec<Xy>> = (0..lines.units.len())
        .map(|unit| {
            geometry
                .group_photos
                .iter()
                .zip(&geometry.unit_of_sortie)
                .filter(|(_, u)| **u == unit)
                .flat_map(|(photos, _)| photos.iter().filter_map(|p| p.nadir))
                .collect()
        })
        .collect();
    let mut until: Vec<super::geometry::AttemptedSpan> = Vec::new();
    for span in &extent.attempted {
        match until.iter_mut().find(|s| s.line == span.line) {
            Some(s) if span.until_m > s.until_m => *s = *span,
            Some(_) => {}
            None => until.push(*span),
        }
    }
    let skipped = |gap: f64, step: f64| ((gap / step - 0.5).floor()).max(0.0) as usize;
    let mut missing = Vec::new();
    for span in until {
        let line = &lines.lines[span.line];
        let step = line.trigger_m;
        if step <= 0.0 {
            continue;
        }
        let band = lines.unit_of(line).band_m();
        let mut along: Vec<f64> = shots[line.unit]
            .iter()
            .filter(|&&p| {
                let a = line.along(p);
                line.across(p).abs() <= band / 2.0
                    && -0.1 * line.length_m() <= a
                    && a <= 1.1 * line.length_m()
            })
            .map(|&p| line.along(p))
            .collect();
        along.sort_by(f64::total_cmp);
        let (Some(&first), Some(&last)) = (along.first(), along.last()) else {
            missing.extend(planned_shutters(lines, &span));
            continue;
        };
        let mut spots: Vec<f64> = (1..=skipped(first, step))
            .map(|i| first - step * i as f64)
            .collect();
        for pair in along.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            let n = skipped(b - a, step);
            spots.extend((1..=n).map(|i| a + (b - a) * i as f64 / (n + 1) as f64));
        }
        spots.extend((1..=skipped(span.until_m - last, step)).map(|i| last + step * i as f64));
        missing.extend(spots.into_iter().map(|t| line.point_at(t)));
    }
    missing
}

/// Why a reinspection flight did not confirm all the original reshoot cells it flew over.
fn partial_reason(
    ledger: &ZonedLedger,
    geometry: &CaptureGeometry,
    mine: &[bool],
    covered: &[bool],
) -> Option<rows::PartialReason> {
    use rows::PartialReason as P;
    if !mine.contains(&true) {
        return None;
    }
    if geometry.rulings.systematic.iter().any(|s| s.blocks) {
        return Some(P::Unjudged(UnjudgedReason::AltitudeFrameInconsistent));
    }
    let closed = ledger.ledger();
    let rank = closed.rank();
    let blocked: Vec<bool> = mine
        .iter()
        .zip(rank)
        .map(|(&m, &r)| m && r == Some(Verdict::CannotJudge))
        .collect();
    let mut worst: Option<(usize, UnjudgedReason)> = None;
    for missing in closed.not_run() {
        let n = missing
            .cells
            .iter()
            .zip(&blocked)
            .filter(|(a, b)| **a && **b)
            .count();
        let better = worst.is_none_or(|(c, r)| (n, missing.why.reason.word()) > (c, r.word()));
        if better {
            worst = Some((n, missing.why.reason));
        }
    }
    if let Some((n, reason)) = worst
        && n as f64 * closed.grid().cell_m2() >= CLOSED_BELOW_M2 as f64
    {
        return Some(P::Unjudged(reason));
    }
    if !geometry.rulings.systematic.is_empty() {
        return Some(P::Warn(WarnReason::AltitudeFrameInconsistent));
    }
    let here: Vec<bool> = covered.iter().zip(mine).map(|(&c, &m)| c && m).collect();
    if !here.contains(&true)
        || here
            .iter()
            .zip(rank)
            .any(|(&h, &r)| h && r == Some(Verdict::Pass))
    {
        return None;
    }
    let mut warned: Vec<(CellReason, usize)> = Vec::new();
    for layer in closed.layers() {
        for (k, &h) in here.iter().enumerate() {
            if h && layer.rank[k] == Some(Verdict::Warn) {
                let reason = layer.reason[k];
                match warned.iter_mut().find(|(r, _)| *r == reason) {
                    Some((_, n)) => *n += 1,
                    None => warned.push((reason, 1)),
                }
            }
        }
    }
    let mut top: Option<(CellReason, usize)> = None;
    for (reason, n) in warned {
        if top.is_none_or(|(_, t)| n > t) {
            top = Some((reason, n));
        }
    }
    top.map(|(reason, _)| P::Warn(WarnReason::from_word(reason.word()).expect("a warning reason")))
}

pub(crate) fn plan_reason(found: &FleetAnswer) -> Option<ReinspectionPlanReason> {
    match found {
        FleetAnswer::Planned(_) => None,
        FleetAnswer::TooLarge { .. } => Some(ReinspectionPlanReason::MissionTooLarge),
        FleetAnswer::Rejected(reason) => Some(*reason),
    }
}

pub(crate) fn planned(found: &FleetAnswer) -> &[FleetFlight] {
    match found {
        FleetAnswer::Planned(flights) => flights,
        _ => &[],
    }
}
