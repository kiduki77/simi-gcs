//! The answer's rows: the header, checks, capabilities, areas, findings, photos and the map, for
//! a sortie and for a group with its members.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use sha2::{Digest, Sha256};

use super::super::answer::{
    AreaRow, AreaShotRow, CapabilityRow, CheckRow, FindingRow, GroupMember, HeaderCameraSource,
    JudgmentMap, LaterCheckRow, LonLatPolygon, MapArea, MapNotFlown, MapPhoto, MemberCapability,
    MissingInput, NotFlownRow, PhotoIssueRow, PlanFlight, PlanPiece, PlanRow, PlanState,
    ReflightReason, ReflightRow, Reinspect, RequirementGapRow, ReshootCost, SortieJudgment,
    Unavailable,
};
use super::super::capabilities::{
    CapabilityReading, later_checks, read_capabilities, requirement_gaps,
};
use super::super::capture_geometry::{CaptureGeometry, Lines};
use super::super::exposure::{combined, confirm_exposures};
use super::super::findings::{Finding, Slot, listed, share_5plus};
use super::super::geometry::{
    CaptureCamera, LocalMetricFrame, PlanLines, Polygon, Region, planned_shutters,
};
use super::super::inputs::{FleetFlight, SortieRef};
use super::super::photo_usability::{JudgedPhoto, PhotoMetric, photo_limits};
use super::super::py::{PyJson, py_g, py_round};
use super::super::reinspection::battery_count;
use super::super::thresholds::{THRESHOLD_SET_DIGEST, rule_of, scale_grade};
use super::super::vocabulary::{
    CameraPointing, Capability, CapabilityState, CheckName, CheckReason, CheckState, Comparison,
    ExposureConfirmation, ExposureSource, HeadVerdict, JudgedGrade, PhotoIssueReason, Profile,
    Site, SurfaceKind, TimeBasis, UnjudgedReason, Verdict, WarnReason,
};
use super::{
    ANALYZER, CLOSED_BELOW_M2, Closure, Cost, JudgedArea, Judging, MAX_REINSPECTION_FLIGHTS,
    PlanOutcome, Vehicle, battery_reason, check_reason, plan_reason, planned, strictest_target,
    target_gsd,
};

const MAX_LISTED_NOT_FLOWN: usize = 5;
const MAX_LISTED_PHOTO_ISSUES: usize = 12;
const MAX_MAP_AREAS: usize = 200;

/// Why a reinspection flight confirmed only part of its cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PartialReason {
    Unjudged(UnjudgedReason),
    Warn(WarnReason),
}

pub(crate) struct ReflightState {
    pub sortie: SortieRef,
    pub number: usize,
    pub started_at_us: i64,
    pub found: Result<Option<PartialReason>, CheckReason>,
}

type State = (CheckState, Option<CheckReason>);

pub(super) struct Answer<'a, 'b> {
    pub judging: &'b Judging<'a>,
    pub ledger: &'b super::ZonedLedger,
    pub judged: &'b [JudgedArea],
    pub missing: &'b [[f64; 2]],
    pub closure: Option<&'b Closure>,
    pub remaining: Option<&'b BTreeMap<usize, u64>>,
    pub costs: &'b BTreeMap<usize, Cost>,
    pub plans: &'b (Vec<Vehicle>, Vec<PlanOutcome>),
    pub sortie_wide: &'b [Finding],
}

fn second_ms(at_us: i64) -> i64 {
    at_us.div_euclid(1_000_000) * 1000
}

fn lonlat7(frame: &LocalMetricFrame, [x, y]: [f64; 2]) -> (f64, f64) {
    let (lon, lat) = frame.lonlat(x, y);
    (py_round(lon, 7), py_round(lat, 7))
}

fn round7((lon, lat): (f64, f64)) -> (f64, f64) {
    (py_round(lon, 7), py_round(lat, 7))
}

fn polygon_lonlat(frame: &LocalMetricFrame, polygon: &Polygon) -> LonLatPolygon {
    std::iter::once(&polygon.exterior)
        .chain(&polygon.holes)
        .map(|ring| ring.iter().map(|&p| lonlat7(frame, p)).collect())
        .collect()
}

fn read_state(state: CheckState, reason: Option<CheckReason>) -> State {
    (state, reason)
}

/// The group's state of a check read per sortie: pending if any is, not available only if all
/// are, else partial with the first sortie's reason.
fn combine_states(states: &[State]) -> State {
    let unfinished: Vec<&State> = states
        .iter()
        .filter(|s| s.0 != CheckState::Checked)
        .collect();
    if unfinished.is_empty() {
        return (CheckState::Checked, None);
    }
    if let Some(pending) = unfinished.iter().find(|s| s.0 == CheckState::Pending) {
        return **pending;
    }
    if unfinished.len() == states.len()
        && unfinished.iter().all(|s| s.0 == CheckState::NotAvailable)
    {
        return *unfinished[0];
    }
    (CheckState::Partial, unfinished[0].1)
}

fn id_offsets(counts: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(counts.len());
    let mut total = 0;
    for &c in counts {
        out.push(total);
        total += c;
    }
    out
}

fn unavailable_capability(capability: Capability) -> Option<MissingInput> {
    match capability {
        Capability::ExposureTime | Capability::ImageMetrics => Some(MissingInput::PhotoMetrics),
        Capability::Thumbnails => Some(MissingInput::QuickReconstruction),
        _ => None,
    }
}

fn camera_json(camera: Option<&CaptureCamera>) -> PyJson {
    let Some(c) = camera else {
        return PyJson::Null;
    };
    let mount = match c.mount {
        super::super::geometry::CameraMount::Gimbal => "gimbal",
        super::super::geometry::CameraMount::Fixed => "fixed",
    };
    PyJson::Dict(BTreeMap::from([
        ("hfov_deg".into(), PyJson::Float(c.hfov_deg)),
        ("vfov_deg".into(), PyJson::Float(c.vfov_deg)),
        (
            "image_width_px".into(),
            c.image_width_px
                .map_or(PyJson::Null, |w| PyJson::Int(i64::from(w))),
        ),
        ("mount".into(), PyJson::str(mount)),
        ("source".into(), PyJson::str(c.source.source().word())),
        ("vfov_assumed".into(), PyJson::Bool(c.vfov_assumed)),
        (
            "focal_length_mm".into(),
            PyJson::opt_float(c.focal_length_mm),
        ),
    ]))
}

fn sha16(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The fingerprint of what the judgment read: the bundles, the plan, the camera, the terrain and
/// the thresholds. A group judgment never shares a sortie's id.
fn analysis_id(
    digests: &[&str],
    plan_sha: Option<&str>,
    camera: Option<&CaptureCamera>,
    terrain: &[(String, String)],
    others: &[(Option<&str>, Option<&CaptureCamera>)],
    group: bool,
) -> String {
    let opt_str = |s: Option<&str>| s.map_or(PyJson::Null, PyJson::str);
    let mut basis = vec![
        PyJson::str(ANALYZER),
        PyJson::List(digests.iter().map(|d| PyJson::str(d)).collect()),
        opt_str(plan_sha),
        camera_json(camera),
        PyJson::List(
            terrain
                .iter()
                .map(|(id, version)| PyJson::List(vec![PyJson::str(id), PyJson::str(version)]))
                .collect(),
        ),
        PyJson::str(THRESHOLD_SET_DIGEST),
        PyJson::Null,
    ];
    if !others.is_empty() {
        basis.push(PyJson::List(
            others
                .iter()
                .map(|(sha, camera)| PyJson::List(vec![opt_str(*sha), camera_json(*camera)]))
                .collect(),
        ));
    }
    if group {
        basis.push(PyJson::str("sortie-group"));
    }
    sha16(&PyJson::List(basis).dumps())
}

/// The fingerprint of the reshoot areas (number, window origin, cells, causes) on the stage-one
/// id: it stays while only warning areas change.
fn reshoot_areas_id(stage_one: &str, areas: &[(usize, &super::AreaCells, Vec<String>)]) -> String {
    let mut basis = vec![PyJson::str(stage_one)];
    for (number, cells, causes) in areas {
        let (h, w) = (cells.window.rows.len(), cells.window.width());
        let mut packed = vec![0u8; cells.cells.len().div_ceil(8)];
        for (k, &on) in cells.cells.iter().enumerate() {
            if on {
                packed[k / 8] |= 0x80 >> (k % 8);
            }
        }
        packed.extend_from_slice(format!("({h}, {w})").as_bytes());
        let (r0, c0) = cells.origin();
        basis.push(PyJson::List(vec![
            PyJson::Int(*number as i64),
            PyJson::List(vec![PyJson::Int(r0 as i64), PyJson::Int(c0 as i64)]),
            PyJson::str(&hex(&packed)),
            PyJson::List(causes.iter().map(|c| PyJson::str(c)).collect()),
        ]));
    }
    sha16(&PyJson::List(basis).dumps())
}

impl Answer<'_, '_> {
    fn geometry(&self) -> &CaptureGeometry {
        self.judging.geometry
    }

    fn ids(&self) -> (String, String) {
        let s = &self.judging.inputs.sortie;
        (s.device_id.clone(), s.sortie_id.clone())
    }

    fn grouped(&self) -> bool {
        self.judging.inputs.grouped
    }

    pub(super) fn render(self) -> SortieJudgment {
        let judging = self.judging;
        let inputs = judging.inputs;
        let geometry = self.geometry();
        let closed = self.ledger.ledger();
        let grid = closed.grid();
        let (device_id, sortie_id) = self.ids();
        let ids = (device_id.as_str(), sortie_id.as_str());

        let meta: Vec<(usize, Verdict, usize)> = self
            .judged
            .iter()
            .map(|a| (a.number, a.verdict(), a.findings.len()))
            .collect();
        let (listed_index, picked) = listed(&meta, self.sortie_wide.len());
        let mut lead: HashMap<usize, String> = HashMap::new();
        let mut findings: Vec<FindingRow> = Vec::new();
        for (index, (number, slot)) in picked.iter().enumerate() {
            let evidence = format!("finding-{}", index + 1);
            let finding = match *slot {
                Slot::Sortie(i) => &self.sortie_wide[i],
                Slot::Area { area, finding } => {
                    if finding == 0 {
                        lead.insert(area, evidence.clone());
                    }
                    &self.judged[area].findings[finding]
                }
            };
            findings.push(finding.render(ids, evidence, *number));
        }
        let listed_numbers: BTreeSet<usize> = listed_index
            .iter()
            .map(|&i| self.judged[i].number)
            .collect();
        let areas: Vec<AreaRow> = listed_index
            .iter()
            .map(|&i| self.area_row(&self.judged[i], &lead[&i]))
            .collect();

        let materials = inputs.materials();
        let material = judging.material();
        let lines = judging.lines;
        let units = &inputs.units;
        let target = lines.and_then(strictest_target);
        let digests: Vec<&str> = materials.iter().map(|m| m.bundle_digest.as_str()).collect();
        let plan_sha = units[0].plan.as_ref().map(|p| p.payload_sha256.as_str());
        let others: Vec<(Option<&str>, Option<&CaptureCamera>)> = units[1..]
            .iter()
            .map(|u| {
                (
                    u.plan.as_ref().map(|p| p.payload_sha256.as_str()),
                    u.camera.as_ref(),
                )
            })
            .collect();
        let stage_one = analysis_id(
            &digests,
            plan_sha,
            units[0].camera.as_ref(),
            &geometry.terrain.datasets,
            &others,
            self.grouped(),
        );
        let reshoot_areas: Vec<(usize, &super::AreaCells, Vec<String>)> = self
            .judged
            .iter()
            .filter(|a| a.verdict() == Verdict::Reshoot)
            .map(|a| (a.number, &a.cells, self.reshoot_causes(&a.cells)))
            .collect();
        let pointings: Vec<CameraPointing> = (0..units.len())
            .map(|u| {
                geometry.pointings[geometry
                    .unit_of_sortie
                    .iter()
                    .position(|&s| s == u)
                    .expect("a unit has a sortie")]
            })
            .collect();
        let (camera_source, camera_pointing, camera_hfov) = camera_header(
            &units.iter().map(|u| u.camera).collect::<Vec<_>>(),
            &pointings,
        );
        let counted: Vec<&JudgedPhoto> = if self.grouped() {
            geometry.group_photos.iter().flatten().collect()
        } else {
            geometry.photos().iter().collect()
        };
        let not_flown_area: f64 = geometry
            .extent
            .iter()
            .flat_map(|e| &e.not_flown)
            .map(|n| n.area.area())
            .filter(|&a| a >= 1.0)
            .sum();
        let costs_total = self.flight_min_total();
        let checks = self.checks();
        let capabilities = self.capability_rows(&judging.capabilities);
        let requirement_gaps =
            requirement_gaps(geometry.rtk_block.is_some(), &judging.capabilities)
                .into_iter()
                .map(|(requirement, reading)| RequirementGapRow {
                    device_id: device_id.clone(),
                    sortie_id: sortie_id.clone(),
                    evidence_id: format!("need-{}", requirement.word()),
                    requirement,
                    capability: reading.capability,
                    capability_state: reading.state,
                })
                .collect();
        let header_intent = lines.and_then(|l| {
            if l.units.iter().any(|u| u.intent.is_none()) {
                None
            } else {
                l.units[0].intent.as_ref()
            }
        });
        let seam_closed = lines
            .filter(|l| l.units.len() > 1)
            .map(PlanLines::surveys_closed);
        let later = later_checks(header_intent, &geometry.exposure, seam_closed)
            .into_iter()
            .map(|c| LaterCheckRow {
                device_id: device_id.clone(),
                sortie_id: sortie_id.clone(),
                evidence_id: format!("later-{}", c.item.word()),
                item: c.item,
                relevant: c.relevant,
                why: c.why,
            })
            .collect();
        let shapes: HashMap<usize, &Polygon> = self
            .judged
            .iter()
            .filter_map(|a| a.polygon.as_ref().map(|p| (a.number, p)))
            .collect();
        let blocked: BTreeSet<Capability> = findings
            .iter()
            .filter(|f| f.verdict() == Verdict::CannotJudge)
            .filter_map(FindingRow::needs)
            .collect();
        let blocked_capabilities: Vec<Capability> = Capability::ALL
            .iter()
            .copied()
            .filter(|c| blocked.contains(c))
            .collect();
        let root = inputs.root();
        let reflights = self.reflight_rows();
        let plan_rows = self.plan_rows();
        let judged_area_m2 = (closed.inside().iter().filter(|i| **i).count() as f64
            * grid.cell_m2())
        .round_ties_even() as u64;
        let mut answer = SortieJudgment {
            device_id: device_id.clone(),
            sortie_id: sortie_id.clone(),
            root_device_id: root.device_id,
            root_sortie_id: root.sortie_id,
            group_sortie_ids: units[0]
                .sorties
                .iter()
                .map(|s| s.sortie.sortie_id.clone())
                .collect(),
            state: super::super::answer::Judged::Judged,
            analysis_id: stage_one.clone(),
            reshoot_areas_id: reshoot_areas_id(&stage_one, &reshoot_areas),
            analyzer: ANALYZER,
            flight_started_at_ms: second_ms(if self.grouped() {
                materials
                    .iter()
                    .map(|m| m.armed_at_us)
                    .min()
                    .expect("a group has sorties")
            } else {
                material.armed_at_us
            }),
            time_basis: if materials.iter().all(|m| m.utc_fit) {
                TimeBasis::FcUtcFit
            } else {
                TimeBasis::FirstEpoch
            },
            profile: Profile::PublicSurvey,
            target_gsd_cm: target.map(|t| py_round(t.0, 2)),
            target_gsd_source: target.map(|t| t.1),
            scale_grade: target.and_then(|t| scale_grade(t.0)).map(|g| g.0),
            site: if judging.rugged {
                Site::Rugged
            } else {
                Site::Normal
            },
            site_relief_ratio: judging.relief.map(|r| py_round(r, 2)),
            georeferencing: geometry.georeferencing,
            judged_grade: judged_grade(closed.judged_rank(), closed.inside()),
            judged_area_m2,
            pass_area_m2: self.ledger.area_m2(Verdict::Pass),
            warn_area_m2: self.ledger.area_m2(Verdict::Warn),
            cannot_judge_area_m2: self.ledger.area_m2(Verdict::CannotJudge),
            reshoot_area_m2: self.ledger.area_m2(Verdict::Reshoot),
            not_flown_area_m2: not_flown_area.round_ties_even() as u64,
            area_total: self.judged.len(),
            reshoot_area_total: reshoot_areas.len(),
            reshoot_est_flight_min_total: costs_total.map(|m| py_round(m, 1)),
            observed_5plus_pct: geometry
                .counts
                .as_ref()
                .map(|c| share_5plus(geometry, &c.nominal)),
            surface_kind: geometry
                .terrain
                .surface_kind
                .unwrap_or(SurfaceKind::HomePlane),
            terrain_dataset_id: geometry
                .ground
                .as_ref()
                .and(inputs.ground.as_ref())
                .map(|g| g.projection().1.dataset_id.clone()),
            terrain_resolution_m: geometry.terrain.resolution_m.map(|r| py_round(r, 1)),
            grid_resolution_m: py_round(grid.resolution_m, 1),
            shutters_planned: geometry.extent.as_ref().zip(lines).map(|(e, l)| {
                e.attempted
                    .iter()
                    .map(|s| planned_shutters(l, s).len())
                    .sum()
            }),
            missed_shutter_total: geometry.extent.as_ref().map(|_| self.missing.len()),
            shutter_seq_gap_total: geometry.seq_gap_total,
            trigger_reports: geometry.exposure.trigger_reports,
            exposures_confirmed: geometry.exposure.exposures_confirmed,
            capture_files: geometry.exposure.capture_files,
            exposure_confirmation: geometry.exposure.confirmation,
            camera_source,
            camera_pointing,
            camera_hfov_deg: camera_hfov.map(|h| py_round(h, 1)),
            photo_total: counted.len(),
            usable_photo_total: counted.iter().filter(|p| p.usable()).count(),
            excluded_photo_total: counted.iter().filter(|p| p.excluded).count(),
            held_photo_total: counted.iter().filter(|p| p.held && !p.excluded).count(),
            photo_issue_total: counted.iter().filter(|p| p.issue.is_some()).count(),
            reinspection_flight_total: inputs.reflights.as_ref().map_or(0, |r| r.total),
            remaining_reshoot_area_total: self
                .remaining
                .map(|r| r.values().filter(|m| **m > 0).count()),
            remaining_reshoot_area_m2: self.remaining.map(|r| r.values().sum()),
            checks,
            capabilities,
            requirement_gaps,
            areas,
            findings,
            not_flown: self.not_flown_rows(),
            later_checks: later,
            photo_issues: self.photo_issue_rows(&shapes, &listed_numbers),
            reinspection_flights: reflights,
            reinspection_plans: plan_rows,
            map: self.map(&listed_numbers),
            blocked_capabilities,
            verdict: HeadVerdict::Pass,
            members: self.grouped().then(|| self.members(&pointings)),
            area_shot_by: self
                .grouped()
                .then(|| self.area_shot_by(&shapes, &listed_numbers)),
        };
        answer.verdict = head_verdict(&answer);
        answer
    }

    fn reshoot_causes(&self, area: &super::AreaCells) -> Vec<String> {
        let closed = self.ledger.ledger();
        let nx = closed.grid().nx;
        let w = area.window.width();
        let mut causes = BTreeSet::new();
        for layer in closed.layers() {
            for (k, &on) in area.cells.iter().enumerate() {
                let g = (area.window.rows.start + k / w) * nx + area.window.cols.start + k % w;
                if on && layer.rank[g] == Some(Verdict::Reshoot) {
                    causes.insert(format!(
                        "{}:{}",
                        layer.metric.word(),
                        layer.reason[g].word()
                    ));
                }
            }
        }
        causes.into_iter().collect()
    }

    fn area_row(&self, area: &JudgedArea, lead: &str) -> AreaRow {
        let (device_id, sortie_id) = self.ids();
        let cell_m2 = self.ledger.ledger().grid().cell_m2();
        let cells = area.cells.cells.iter().filter(|c| **c).count();
        let reshoot = (area.verdict() == Verdict::Reshoot).then(|| {
            let cost = &self.costs[&area.number];
            let remaining_m2 = self.remaining.map(|r| r[&area.number]);
            ReshootCost {
                missed_shutter_total: area.missed_shutters,
                est_flight_min: cost.minutes.map(|m| py_round(m, 1)),
                flight_time_reason: cost.time_reason,
                est_batteries: cost.batteries,
                battery_reason: cost.battery_reason,
                remaining_m2,
                reinspect: cost.reinspect.as_ref().map(|s| Reinspect {
                    area: s.area.iter().copied().map(round7).collect(),
                    altitude_m: py_round(s.altitude_m, 1),
                    line_spacing_m: py_round(s.line_spacing_m, 1),
                    angle_deg: py_round(s.angle_deg, 1),
                    photo_distance_m: py_round(s.photo_distance_m, 1),
                    gimbal_pitch_deg: s.gimbal_pitch_deg.map(|p| py_round(p, 1)),
                }),
                closed: remaining_m2.map(|m| m < CLOSED_BELOW_M2),
            }
        });
        AreaRow {
            device_id,
            sortie_id,
            evidence_id: format!("area-{}", area.number),
            area_m2: ((cells as f64 * cell_m2).round_ties_even() as u64).max(1),
            at_ms: area.at_us.map(second_ms),
            lead_finding_id: lead.to_owned(),
            finding_total: area.findings.len(),
            verdict: area.verdict(),
            reshoot,
        }
    }

    fn flight_min_total(&self) -> Option<f64> {
        if let Some(first) = self.plans.1.first() {
            let flights = planned(&first.found);
            let makespan = flights
                .iter()
                .map(|f| py_round(f.minutes, 1))
                .fold(None, |m: Option<f64>, x| Some(m.map_or(x, |m| m.max(x))));
            return makespan.or(match first.found {
                super::FleetAnswer::TooLarge { minutes } => Some(py_round(minutes, 1)),
                _ => None,
            });
        }
        (!self.costs.is_empty() && self.costs.values().all(|c| c.reinspect.is_none()))
            .then_some(0.0)
    }

    fn checks(&self) -> Vec<CheckRow> {
        let judging = self.judging;
        let inputs = judging.inputs;
        let geometry = self.geometry();
        let camera = judging.camera.as_ref();
        let lines = judging.lines;
        let exposure = if geometry.exposure.confirmation == ExposureConfirmation::Confirmed {
            read_state(CheckState::Checked, None)
        } else {
            read_state(CheckState::Partial, Some(CheckReason::ExposureUnconfirmed))
        };
        let completeness = if geometry.seq_gap_total.is_some() {
            read_state(CheckState::Checked, None)
        } else {
            read_state(CheckState::Partial, Some(CheckReason::ShutterSeqMissing))
        };
        let gnss = gnss_state(geometry);
        let mut per: [Vec<State>; 4] = Default::default();
        let sorties: Vec<_> = if self.grouped() {
            inputs.sorties().enumerate().collect()
        } else {
            vec![(
                geometry.mine,
                inputs
                    .sorties()
                    .nth(geometry.mine)
                    .expect("the judged sortie"),
            )]
        };
        for (i, sortie) in sorties {
            let material = &sortie.material;
            let gone = material
                .shutters
                .as_ref()
                .err()
                .map(|e| read_state(CheckState::NotAvailable, Some(e.reason())));
            let own = if self.grouped() {
                inputs.units[geometry.unit_of_sortie[i]].camera
            } else {
                judging.camera
            };
            per[0].push(gone.unwrap_or_else(|| {
                footprints_state(own.as_ref(), geometry.yaw_conflict, material)
            }));
            per[1].push(gone.unwrap_or(exposure));
            per[2].push(gone.unwrap_or(completeness));
            per[3].push(gone.unwrap_or(gnss));
        }
        let combine = |states: &[State]| {
            if states.len() == 1 {
                states[0]
            } else {
                combine_states(states)
            }
        };
        let (device_id, sortie_id) = self.ids();
        CheckName::ALL
            .iter()
            .map(|&check| {
                let read = |state: State| CheckRow::Read {
                    device_id: device_id.clone(),
                    sortie_id: sortie_id.clone(),
                    check,
                    state: state.0,
                    reason: state.1,
                };
                let unavailable = |input| CheckRow::Unavailable {
                    device_id: device_id.clone(),
                    sortie_id: sortie_id.clone(),
                    check,
                    state: Unavailable::Unavailable,
                    input,
                };
                match check {
                    CheckName::Extent => read(extent_state(geometry, camera)),
                    CheckName::Footprints => read(combine(&per[0])),
                    CheckName::Terrain => read(terrain_state(geometry)),
                    CheckName::Exposure => read(combine(&per[1])),
                    CheckName::Geometry => read(geometry_state(geometry, lines, camera)),
                    CheckName::Completeness => read(combine(&per[2])),
                    CheckName::Gnss => read(combine(&per[3])),
                    CheckName::PhotoQuality => unavailable(MissingInput::PhotoMetrics),
                    CheckName::Reconstruction => unavailable(MissingInput::QuickReconstruction),
                    CheckName::CourseEnds => read((
                        CheckState::NotAvailable,
                        Some(CheckReason::SurveyPolygonUnknown),
                    )),
                    CheckName::Video => unavailable(MissingInput::VideoSamples),
                    CheckName::Detections => unavailable(MissingInput::Detections),
                }
            })
            .collect()
    }

    fn capability_rows(&self, readings: &[CapabilityReading]) -> Vec<CapabilityRow> {
        let (device_id, sortie_id) = self.ids();
        readings
            .iter()
            .map(|r| {
                let evidence_id = format!("cap-{}", r.capability.word());
                match unavailable_capability(r.capability) {
                    Some(input) => CapabilityRow::Unavailable {
                        device_id: device_id.clone(),
                        sortie_id: sortie_id.clone(),
                        evidence_id,
                        capability: r.capability,
                        state: Unavailable::Unavailable,
                        input,
                    },
                    None => CapabilityRow::Read {
                        device_id: device_id.clone(),
                        sortie_id: sortie_id.clone(),
                        evidence_id,
                        capability: r.capability,
                        state: r.state,
                        reason: r.reason,
                        measure: r.measure.map(|m| py_round(m, 2)),
                        unit: r.unit,
                    },
                }
            })
            .collect()
    }

    fn not_flown_rows(&self) -> Vec<NotFlownRow> {
        let (device_id, sortie_id) = self.ids();
        self.geometry()
            .extent
            .iter()
            .flat_map(|e| &e.not_flown)
            .filter(|n| n.area.area() >= 1.0)
            .take(MAX_LISTED_NOT_FLOWN)
            .enumerate()
            .map(|(i, n)| NotFlownRow {
                device_id: device_id.clone(),
                sortie_id: sortie_id.clone(),
                evidence_id: format!("unflown-{}", i + 1),
                area_m2: n.area.area().round_ties_even() as u64,
                line_first: n.line_first,
                line_last: n.line_last,
                action: super::super::vocabulary::Action::ResumeMission,
                member: self.grouped().then_some(n.unit),
            })
            .collect()
    }

    /// The photo limits of a unit, per issue.
    fn limits(&self, unit: usize) -> HashMap<PhotoIssueReason, f64> {
        let Some(lines) = self.judging.lines else {
            return HashMap::new();
        };
        let values = &lines.units[unit];
        let limits = photo_limits(&values.camera, values.altitude_m);
        PhotoMetric::ALL
            .iter()
            .map(|&m| (m.issue(), *limits.get(m)))
            .collect()
    }

    /// Per sortie, the photos renumbered across the group (a sortie's own numbers otherwise).
    fn numbered(&self) -> Vec<(usize, u32)> {
        let geometry = self.geometry();
        if !self.grouped() {
            return vec![(geometry.mine, 0)];
        }
        let counts: Vec<u32> = geometry
            .group_photos
            .iter()
            .map(|photos| photos.iter().map(|p| p.number).max().unwrap_or(0))
            .collect();
        id_offsets(&counts).into_iter().enumerate().collect()
    }

    fn named(&self, sortie: usize) -> (String, String, Option<usize>) {
        if !self.grouped() {
            let (d, s) = self.ids();
            return (d, s, None);
        }
        let flight = self.judging.inputs.sorties().nth(sortie).expect("a sortie");
        (
            flight.sortie.device_id.clone(),
            flight.sortie.sortie_id.clone(),
            Some(self.geometry().unit_of_sortie[sortie]),
        )
    }

    fn photo_issue_rows(
        &self,
        shapes: &HashMap<usize, &Polygon>,
        listed: &BTreeSet<usize>,
    ) -> Vec<PhotoIssueRow> {
        let geometry = self.geometry();
        let mut found = Vec::new();
        for (sortie, offset) in self.numbered() {
            let limits = self.limits(geometry.unit_of_sortie[sortie]);
            for p in geometry.group_photos[sortie]
                .iter()
                .filter(|p| p.issue.is_some())
            {
                let area = area_of(p.nadir, shapes, listed);
                let severity = issue_severity(p, &limits);
                found.push((
                    sortie,
                    p,
                    p.number + offset,
                    area,
                    severity,
                    issue_limit(p, &limits),
                ));
            }
        }
        found.sort_by(|a, b| {
            (!a.1.excluded)
                .cmp(&!b.1.excluded)
                .then(b.4.total_cmp(&a.4))
                .then(a.2.cmp(&b.2))
        });
        found.truncate(MAX_LISTED_PHOTO_ISSUES);
        found.sort_by_key(|f| f.2);
        found
            .into_iter()
            .map(|(sortie, p, number, area, _, limit)| {
                let (device_id, sortie_id, member) = self.named(sortie);
                PhotoIssueRow {
                    device_id,
                    sortie_id,
                    evidence_id: format!("photo-{number}"),
                    at_ms: second_ms(p.at_us),
                    reason: p.issue.expect("filtered to issues"),
                    value: p.value.map(|v| py_round(v, 2)),
                    excluded: p.excluded,
                    limit: limit.map(|l| py_round(l, 2)),
                    area_id: area.map(|a| format!("area-{a}")),
                    member,
                }
            })
            .collect()
    }

    fn reflight_rows(&self) -> Vec<ReflightRow> {
        let Some(closure) = self.closure else {
            return Vec::new();
        };
        closure
            .rows
            .iter()
            .take(MAX_REINSPECTION_FLIGHTS)
            .map(|row| {
                let (state, reason) = match row.found {
                    Err(reason) => (
                        CheckState::NotAvailable,
                        Some(ReflightReason::Check(reason)),
                    ),
                    Ok(None) => (CheckState::Checked, None),
                    Ok(Some(PartialReason::Unjudged(r))) => {
                        (CheckState::Partial, Some(ReflightReason::Unjudged(r)))
                    }
                    Ok(Some(PartialReason::Warn(r))) => {
                        (CheckState::Partial, Some(ReflightReason::Warn(r)))
                    }
                };
                ReflightRow {
                    device_id: row.sortie.device_id.clone(),
                    sortie_id: row.sortie.sortie_id.clone(),
                    evidence_id: format!("reflight-{}", row.number),
                    started_at_ms: second_ms(row.started_at_us),
                    state,
                    reason,
                }
            })
            .collect()
    }

    fn plan_rows(&self) -> Vec<PlanRow> {
        let (vehicles, plans) = self.plans;
        let (device_id, sortie_id) = self.ids();
        plans
            .iter()
            .map(|plan| {
                let flights: Vec<PlanFlight> = planned(&plan.found)
                    .iter()
                    .map(|f| plan_flight(f, &vehicles[f.vehicle], plan))
                    .collect();
                let minutes: Vec<f64> = flights.iter().map(|f| f.est_flight_min).collect();
                let batteries: Option<Vec<u32>> = flights.iter().map(|f| f.est_batteries).collect();
                let batteries = batteries.filter(|b| !b.is_empty());
                let order = |rank: fn(&PlanFlight) -> u32| {
                    let mut ranked: Vec<(u32, usize)> = flights
                        .iter()
                        .enumerate()
                        .map(|(i, f)| (rank(f), i + 1))
                        .collect();
                    ranked.sort_unstable();
                    ranked
                        .iter()
                        .map(|(_, i)| i.to_string())
                        .collect::<Vec<_>>()
                        .join(",")
                };
                let reason = plan_reason(&plan.found);
                PlanRow {
                    device_id: device_id.clone(),
                    sortie_id: sortie_id.clone(),
                    evidence_id: format!("plan-{}", plan.vehicles),
                    vehicles: plan.vehicles,
                    state: if reason.is_some() {
                        PlanState::NotPlanned
                    } else {
                        PlanState::Planned
                    },
                    reason,
                    open_area_total: plan.zones.len(),
                    route_min: match plan.found {
                        super::FleetAnswer::TooLarge { minutes } => Some(py_round(minutes, 1)),
                        _ => None,
                    },
                    makespan_min: minutes
                        .iter()
                        .copied()
                        .fold(None, |m: Option<f64>, x| Some(m.map_or(x, |m| m.max(x)))),
                    total_min: (!minutes.is_empty())
                        .then(|| py_round(super::py_sum(minutes.iter().copied()), 1)),
                    est_batteries: batteries.as_ref().map(|b| b.iter().sum()),
                    flight_minutes: minutes
                        .iter()
                        .map(|&m| py_g(m))
                        .collect::<Vec<_>>()
                        .join(","),
                    flight_batteries: batteries
                        .map(|b| b.iter().map(u32::to_string).collect::<Vec<_>>().join(",")),
                    launch_order: order(|f| f.launch_rank),
                    landing_order: order(|f| f.landing_rank),
                    flight_area_totals: flights
                        .iter()
                        .map(|f| {
                            f.pieces
                                .iter()
                                .map(|p| &p.area_id)
                                .collect::<BTreeSet<_>>()
                                .len()
                                .to_string()
                        })
                        .collect::<Vec<_>>()
                        .join(","),
                    flights,
                }
            })
            .collect()
    }

    fn map(&self, listed: &BTreeSet<usize>) -> JudgmentMap {
        let geometry = self.geometry();
        let frame = &geometry.frame;
        let mut photos = Vec::new();
        for (sortie, offset) in self.numbered() {
            let sources = &geometry.sources_by_sortie[sortie];
            for p in &geometry.group_photos[sortie] {
                let (device_id, sortie_id, member) = self.named(sortie);
                let grouped = self.grouped();
                photos.push(MapPhoto {
                    evidence_id: format!("photo-{}", p.number + offset),
                    at_ms: p.at_us.div_euclid(1000),
                    usable: p.usable(),
                    footprint: p
                        .footprint
                        .map(|f| f.iter().map(|&c| lonlat7(frame, c)).collect()),
                    gnss_fix: p.gnss.and_then(|g| g.fix_type),
                    h_acc_m: p.gnss.and_then(|g| g.h_acc_m).map(|h| py_round(h, 2)),
                    exposure: sources
                        .get(&p.number)
                        .copied()
                        .unwrap_or(ExposureSource::TriggerOnly),
                    alt_rel_m: p.alt_rel_m.map(|a| py_round(a, 1)),
                    gimbal_pitch_deg: p.gimbal_pitch_deg.map(|g| py_round(g, 1)),
                    member,
                    device_id: grouped.then_some(device_id),
                    sortie_id: grouped.then_some(sortie_id),
                });
            }
        }
        let mut shapes: Vec<&JudgedArea> =
            self.judged.iter().filter(|a| a.polygon.is_some()).collect();
        shapes.sort_by_key(|a| (!listed.contains(&a.number), a.number));
        shapes.truncate(MAX_MAP_AREAS);
        shapes.sort_by_key(|a| a.number);
        let extent = geometry.extent.as_ref();
        let parts = |region: &Region| -> Vec<LonLatPolygon> {
            region
                .parts
                .iter()
                .map(|p| polygon_lonlat(frame, p))
                .collect()
        };
        JudgmentMap {
            judged_area: extent.map(|e| parts(&e.area)),
            photos,
            areas: shapes
                .into_iter()
                .map(|a| MapArea {
                    evidence_id: format!("area-{}", a.number),
                    verdict: a.verdict(),
                    polygon: polygon_lonlat(frame, a.polygon.as_ref().expect("filtered to shapes")),
                })
                .collect(),
            not_flown: extent
                .iter()
                .flat_map(|e| &e.not_flown)
                .filter(|n| n.area.area() >= 1.0)
                .enumerate()
                .filter(|(_, n)| !n.area.parts.is_empty())
                .map(|(i, n)| MapNotFlown {
                    evidence_id: format!("unflown-{}", i + 1),
                    polygons: parts(&n.area),
                })
                .take(MAX_LISTED_NOT_FLOWN)
                .collect(),
        }
    }

    fn members(&self, pointings: &[CameraPointing]) -> Vec<GroupMember> {
        let judging = self.judging;
        let inputs = judging.inputs;
        let geometry = self.geometry();
        inputs
            .units
            .iter()
            .enumerate()
            .map(|(index, unit)| {
                let values = judging.lines.map(|l| &l.units[index]);
                let intent = values.and_then(|v| v.intent.as_ref());
                let target = target_gsd(values);
                let owned: Vec<&super::super::material::SortieMaterial> =
                    unit.sorties.iter().map(|s| &s.material).collect();
                let states: Vec<_> = owned
                    .iter()
                    .map(|m| {
                        confirm_exposures(
                            m.shutters(),
                            m.capture_file_total,
                            m.photo_pairing.as_ref(),
                        )
                    })
                    .collect();
                let readings = read_capabilities(
                    &owned,
                    &vec![unit.camera; owned.len()],
                    &combined(&states),
                    geometry.yaw_conflict,
                    &geometry.terrain,
                );
                GroupMember {
                    device_id: unit.sorties[0].sortie.device_id.clone(),
                    sortie_ids: unit
                        .sorties
                        .iter()
                        .map(|s| s.sortie.sortie_id.clone())
                        .collect(),
                    expanded_sortie_ids: Vec::new(),
                    survey_id: intent.map(|i| i.survey_id.clone()),
                    line_first: intent.map(|i| i.line_first),
                    line_last: intent.map(|i| i.line_last),
                    line_total: intent.map(|i| i.line_total),
                    target_gsd_cm: target.map(|t| py_round(t.0, 2)),
                    target_gsd_source: target.map(|t| t.1),
                    scale_grade: target.and_then(|t| scale_grade(t.0)).map(|g| g.0),
                    front_overlap_pct: intent.map(|i| py_round(i.front_overlap * 100.0, 1)),
                    side_overlap_pct: intent.map(|i| py_round(i.side_overlap * 100.0, 1)),
                    camera_source: unit.camera.map_or(HeaderCameraSource::Unknown, |c| {
                        header_source(c.source.source())
                    }),
                    camera_hfov_deg: unit.camera.map(|c| py_round(c.hfov_deg, 1)),
                    camera_pointing: pointings[index],
                    georeferencing: intent
                        .map_or(super::super::vocabulary::Georeferencing::Gcp, |i| {
                            i.georeferencing
                        }),
                    capabilities: readings
                        .iter()
                        .map(|r| match unavailable_capability(r.capability) {
                            Some(input) => MemberCapability::Unavailable {
                                capability: r.capability,
                                state: Unavailable::Unavailable,
                                input,
                            },
                            None => MemberCapability::Read {
                                capability: r.capability,
                                state: r.state,
                                reason: r.reason,
                            },
                        })
                        .collect(),
                    reinspection_flights_not_in_group: 0,
                }
            })
            .collect()
    }

    /// Per listed area, the sorties whose usable photos cover at least one cell of it.
    fn area_shot_by(
        &self,
        shapes: &HashMap<usize, &Polygon>,
        listed: &BTreeSet<usize>,
    ) -> Vec<AreaShotRow> {
        let geometry = self.geometry();
        let cell_m2 = self.ledger.ledger().grid().cell_m2();
        let mut rows = Vec::new();
        for (sortie, photos) in geometry.group_photos.iter().enumerate() {
            let footprints: Vec<Region> = photos
                .iter()
                .filter(|p| p.usable())
                .filter_map(|p| p.footprint)
                .map(|f| Polygon::new(f.to_vec()).into())
                .collect();
            if footprints.is_empty() {
                continue;
            }
            let (device_id, sortie_id, _) = self.named(sortie);
            for number in listed {
                let Some(zone) = shapes.get(number) else {
                    continue;
                };
                let zone: Region = (*zone).clone().into();
                if footprints
                    .iter()
                    .any(|f| f.intersection(&zone).area() >= cell_m2)
                {
                    rows.push(AreaShotRow {
                        area_id: format!("area-{number}"),
                        device_id: device_id.clone(),
                        sortie_id: sortie_id.clone(),
                    });
                }
            }
        }
        rows
    }
}

fn plan_flight(flight: &FleetFlight, vehicle: &Vehicle, plan: &PlanOutcome) -> PlanFlight {
    let zone = |n: usize| {
        plan.zones
            .iter()
            .find(|z| z.number == n)
            .expect("a piece names a zone")
    };
    let pieces = flight
        .pieces
        .iter()
        .map(|p| {
            let z = zone(p.number);
            PlanPiece {
                area_id: format!("area-{}", p.number),
                reinspect: Reinspect {
                    area: p.ring.iter().copied().map(round7).collect(),
                    altitude_m: py_round(p.altitude_m, 1),
                    line_spacing_m: z.line_spacing_m,
                    angle_deg: z.angle_deg,
                    photo_distance_m: z.photo_distance_m,
                    gimbal_pitch_deg: plan.pitch[&p.number],
                },
                entry: round7(p.entry),
                exit: round7(p.exit),
                approach: p.approach,
                depart: p.depart,
            }
        })
        .collect();
    let (batteries, reason) = match vehicle.rate {
        Ok(rate) => (Some(battery_count(flight.minutes, rate)), None),
        Err(r) => (None, Some(battery_reason(r))),
    };
    PlanFlight {
        vehicle_device_id: vehicle.device_id.clone(),
        vehicle_sysid: vehicle.sysid,
        speed_m_s: py_round(flight.speed_m_s, 1),
        launch_rank: flight.launch_rank,
        landing_rank: flight.landing_rank,
        layer_m: flight.layer_m.map(|l| py_round(l, 1)),
        return_to: flight.return_to.map(round7),
        est_flight_min: py_round(flight.minutes, 1),
        est_batteries: batteries,
        battery_reason: reason,
        pieces,
    }
}

fn header_source(source: super::super::vocabulary::CameraSource) -> HeaderCameraSource {
    match source {
        super::super::vocabulary::CameraSource::Registry => HeaderCameraSource::Registry,
        super::super::vocabulary::CameraSource::RegistryAfterFlight => {
            HeaderCameraSource::RegistryAfterFlight
        }
        super::super::vocabulary::CameraSource::Unknown => HeaderCameraSource::Unknown,
    }
}

/// The header's camera: `mixed` with no pointing or field of view when the units' cameras differ;
/// else the least trusted pointing.
fn camera_header(
    cameras: &[Option<CaptureCamera>],
    pointings: &[CameraPointing],
) -> (HeaderCameraSource, Option<CameraPointing>, Option<f64>) {
    let Some(first) = cameras[0] else {
        return (HeaderCameraSource::Unknown, Some(pointings[0]), None);
    };
    let solid: Vec<CaptureCamera> = cameras.iter().flatten().copied().collect();
    let same = |a: &CaptureCamera, b: &CaptureCamera| {
        CaptureCamera {
            source: first.source,
            ..*a
        } == CaptureCamera {
            source: first.source,
            ..*b
        }
    };
    if solid.iter().any(|c| !same(c, &first)) {
        return (HeaderCameraSource::Mixed, None, None);
    }
    let source = if solid
        .iter()
        .any(|c| c.source == super::super::geometry::RegistrySource::RegistryAfterFlight)
    {
        HeaderCameraSource::RegistryAfterFlight
    } else {
        HeaderCameraSource::Registry
    };
    let rank = |p: &CameraPointing| match p {
        CameraPointing::MeasuredGimbal => 0,
        CameraPointing::BodyFixed => 1,
        CameraPointing::AssumedNadir => 2,
    };
    let mut weakest = pointings[0];
    for p in pointings {
        if rank(p) > rank(&weakest) {
            weakest = *p;
        }
    }
    (source, Some(weakest), Some(first.hfov_deg))
}

fn judged_grade(judged: &[Option<Verdict>], inside: &[bool]) -> Option<JudgedGrade> {
    let worst = judged
        .iter()
        .zip(inside)
        .filter(|(_, i)| **i)
        .filter_map(|(r, _)| *r)
        .filter(|&r| r != Verdict::CannotJudge)
        .max()?;
    JudgedGrade::from_word(worst.word())
}

fn head_verdict(answer: &SortieJudgment) -> HeadVerdict {
    let listed: BTreeSet<Verdict> = answer.areas.iter().map(|a| a.verdict).collect();
    let sortie_wide: BTreeSet<Verdict> = answer
        .findings
        .iter()
        .filter(|f| f.area_id().is_none())
        .map(FindingRow::verdict)
        .collect();
    let either = |v| listed.contains(&v) || sortie_wide.contains(&v);
    if answer.reshoot_area_m2 > 0 || listed.contains(&Verdict::Reshoot) {
        HeadVerdict::Reshoot
    } else if answer.not_flown_area_m2 > 0 {
        HeadVerdict::Incomplete
    } else if answer.cannot_judge_area_m2 > 0
        || answer.judged_area_m2 == 0
        || either(Verdict::CannotJudge)
    {
        HeadVerdict::CannotJudge
    } else if answer.warn_area_m2 > 0 || either(Verdict::Warn) {
        HeadVerdict::Warn
    } else {
        HeadVerdict::Pass
    }
}

fn area_of(
    point: Option<[f64; 2]>,
    shapes: &HashMap<usize, &Polygon>,
    listed: &BTreeSet<usize>,
) -> Option<usize> {
    let point = point?;
    listed.iter().copied().find(|n| {
        shapes
            .get(n)
            .is_some_and(|p| Region::from((*p).clone()).covers(point))
    })
}

fn issue_limit(photo: &JudgedPhoto, limits: &HashMap<PhotoIssueReason, f64>) -> Option<f64> {
    photo.value?;
    photo.issue.and_then(|i| limits.get(&i).copied())
}

fn issue_severity(photo: &JudgedPhoto, limits: &HashMap<PhotoIssueReason, f64>) -> f64 {
    let (Some(value), Some(limit)) = (
        photo.value,
        photo.issue.and_then(|i| limits.get(&i).copied()),
    ) else {
        return f64::INFINITY;
    };
    if limit == 0.0 {
        return f64::INFINITY;
    }
    let metric = PhotoMetric::ALL
        .iter()
        .find(|m| Some(m.issue()) == photo.issue)
        .map(|m| m.metric());
    if metric
        .and_then(rule_of)
        .is_some_and(|r| r.comparison == Comparison::Min)
    {
        return if value > 0.0 {
            limit / value
        } else {
            f64::INFINITY
        };
    }
    value / limit
}

fn extent_state(geometry: &CaptureGeometry, camera: Option<&CaptureCamera>) -> State {
    if camera.is_none() {
        return (CheckState::NotAvailable, Some(CheckReason::CameraUnknown));
    }
    if let Lines::Unavailable(reason) = &geometry.lines {
        return (CheckState::NotAvailable, Some(check_reason(reason)));
    }
    match &geometry.extent {
        None => (CheckState::NotAvailable, Some(CheckReason::ExtentUnknown)),
        Some(e) if e.single_line => (CheckState::Partial, Some(CheckReason::SingleLine)),
        Some(e) if e.seam.is_some() => {
            (CheckState::Partial, Some(CheckReason::SeamWithOtherSortie))
        }
        Some(_) => (CheckState::Checked, None),
    }
}

fn geometry_state(
    geometry: &CaptureGeometry,
    lines: Option<&PlanLines>,
    camera: Option<&CaptureCamera>,
) -> State {
    let (Some(lines), Some(extent)) = (lines, &geometry.extent) else {
        return (CheckState::NotAvailable, Some(CheckReason::ExtentUnknown));
    };
    let partial = |reason| (CheckState::Partial, Some(reason));
    if lines.oblique() == Some(true) {
        return partial(CheckReason::ObliquePlan);
    }
    if geometry.ground.is_none() {
        return partial(
            geometry
                .terrain
                .reason
                .map_or(CheckReason::TerrainNotLoaded, |r| check_reason(&r)),
        );
    }
    if geometry.yaw_conflict {
        return partial(CheckReason::GimbalYawFrameConflict);
    }
    if camera.is_none_or(|c| c.image_width_px.is_none()) {
        return partial(CheckReason::CameraUnknown);
    }
    if geometry.rulings.systematic.iter().any(|s| s.blocks) {
        return partial(CheckReason::AltitudeFrameInconsistent);
    }
    if extent.single_line {
        return partial(CheckReason::SingleLine);
    }
    (CheckState::Checked, None)
}

fn gnss_state(geometry: &CaptureGeometry) -> State {
    if !geometry
        .group_photos
        .iter()
        .flatten()
        .any(|p| p.gnss.is_some())
    {
        return (
            CheckState::NotAvailable,
            Some(CheckReason::NoGnssQualityChannel),
        );
    }
    if geometry.rtk_block.is_some() {
        return (CheckState::Partial, Some(CheckReason::CheckNotRun));
    }
    (CheckState::Checked, None)
}

fn terrain_state(geometry: &CaptureGeometry) -> State {
    let terrain = &geometry.terrain;
    let reason = terrain.reason.map(|r| check_reason(&r));
    match terrain.state {
        CapabilityState::Available => (CheckState::Checked, None),
        CapabilityState::Degraded => (CheckState::Partial, reason),
        _ => (CheckState::NotAvailable, reason),
    }
}

fn footprints_state(
    camera: Option<&CaptureCamera>,
    yaw_conflict: bool,
    material: &super::super::material::SortieMaterial,
) -> State {
    let partial = |reason| (CheckState::Partial, Some(reason));
    let Some(camera) = camera else {
        return (CheckState::NotAvailable, Some(CheckReason::CameraUnknown));
    };
    if yaw_conflict {
        return partial(CheckReason::GimbalYawFrameConflict);
    }
    if camera.vfov_assumed {
        return partial(CheckReason::CameraVfovAssumed);
    }
    if let Some(pairing) = &material.photo_pairing {
        if !pairing.unpaired_photos.is_empty() {
            return partial(CheckReason::PhotosWithoutShutter);
        }
        if !pairing.shutters_without_photo.is_empty() {
            return partial(CheckReason::ShuttersWithoutPhoto);
        }
    }
    (CheckState::Checked, None)
}
