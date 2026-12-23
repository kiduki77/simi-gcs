//! The judgment's geometry, independent of thresholds: the frame, the plan lines and extent, the
//! judged photos, and how many photos saw each cell, on the terrain when it is known and on the
//! home plane otherwise.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::capture_overlap::{CaptureOverlap, LineMeasure, line_measures, measure_overlap};
use super::exposure::{ExposureState, combined, confirm_exposures};
use super::geometry::camera_pointing;
use super::geometry::{
    CaptureCamera, JudgmentExtent, LocalMetricFrame, PlanLines, PlanUnavailable, Polygon,
    PrincipalAxisGrid, Region, ReinspectionLayout, SortieAttempt, Xy, footprint_bound, grid_along,
    judgment_extent, merge_plan_lines, plan_lines, principal_angle, window_m2,
};
use super::gimbal_yaw::gimbal_yaw_frame_conflicts;
use super::ground_photos::{
    CellCounts, GroundJudgment, PhotoKey, footprint_grounds, judge_on_ground, place_on_ground,
};
use super::ground_surface::{GroundSurface, TerrainReading};
use super::inputs::{JudgmentInputs, PlanUnit};
use super::material::SortieMaterial;
use super::photo_usability::{
    JudgedPhoto, PhotoReading, PhotoRulings, RtkBlock, SortieReading, exclude_rtk_unfixed,
    flag_photos, judge_photos, photo_limits, read_photos, rtk_block, rule_photos, shutter_chains,
    widened_nadir_footprint,
};
use super::py::py_sum;
use super::vocabulary::{
    CameraPointing, CapabilityReason, CapabilityState, ExposureConfirmation, ExposureSource,
    Georeferencing, UnjudgedReason,
};

/// The pose error at a shutter: 1° with a gimbal sample within 0.5 s, else 4.5° (a turn past the
/// rule's limit could have gone unseen).
pub const POSE_SIGMA_MEASURED_DEG: f64 = 1.0;
pub const POSE_SIGMA_LOOSE_DEG: f64 = 4.5;
pub const GIMBAL_INTERPOLATION_HZ: f64 = 2.0;

/// The plan lines of the judged units, or why there are none.
#[derive(Debug, Clone, PartialEq)]
pub enum Lines {
    /// A unit has no camera.
    NoCamera,
    Unavailable(PlanUnavailable),
    Lines(PlanLines),
}

impl Lines {
    pub fn lines(&self) -> Option<&PlanLines> {
        match self {
            Self::Lines(lines) => Some(lines),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CaptureGeometry {
    pub frame: LocalMetricFrame,
    pub lines: Lines,
    pub extent: Option<JudgmentExtent>,
    pub grid: PrincipalAxisGrid,
    pub inside: Vec<bool>,
    /// `None` when the observations could not be counted.
    pub counts: Option<CellCounts>,
    pub pose_unknown: Vec<bool>,
    pub seam: Vec<bool>,
    /// Per sortie, in sortie order.
    pub group_photos: Vec<Vec<JudgedPhoto>>,
    /// The judged sortie's position among the sorties.
    pub mine: usize,
    pub exposure: ExposureState,
    pub pointings: Vec<CameraPointing>,
    pub yaw_conflict: bool,
    /// Counted on the terrain. `None` on the home plane.
    pub ground: Option<GroundJudgment>,
    pub terrain: TerrainReading,
    pub readings: Vec<PhotoReading>,
    pub rulings: PhotoRulings,
    /// `None` without terrain, for an oblique mission, or with the gimbal yaw untrusted.
    pub overlap: Option<CaptureOverlap>,
    /// Per line index: the measured forward overlap and photo GSD (on the terrain only).
    pub line_measures: BTreeMap<usize, LineMeasure>,
    /// Skipped flight controller shutter numbers; `None` when no shutter had one.
    pub seq_gap_total: Option<u64>,
    pub georeferencing: Georeferencing,
    /// Why camera positions cannot be the reference in an RTK job without GCPs.
    pub rtk_block: Option<RtkBlock>,
    pub unit_of_sortie: Vec<usize>,
    pub pose_sigmas_deg: Vec<f64>,
    /// With several plan units, the cells each unit's lines judged.
    pub unit_cells: Vec<Vec<bool>>,
    /// In a group judgment, the cells seen by usable photos of sorties whose exposures are not
    /// confirmed. `None` outside a group judgment.
    pub unconfirmed: Option<Vec<bool>>,
    pub sources_by_sortie: Vec<BTreeMap<u32, ExposureSource>>,
}

impl CaptureGeometry {
    pub fn photos(&self) -> &[JudgedPhoto] {
        &self.group_photos[self.mine]
    }

    /// Photos left out of the observations: `(sortie, number)`.
    pub fn excluded(&self) -> BTreeSet<PhotoKey> {
        self.group_photos
            .iter()
            .enumerate()
            .flat_map(|(s, photos)| {
                photos
                    .iter()
                    .filter(|p| p.excluded)
                    .map(move |p| (s, p.number))
            })
            .collect()
    }
}

/// The frame origin: the arm point, else the first shutter position.
pub fn judgment_frame(material: &SortieMaterial) -> LocalMetricFrame {
    if let Some(first) = material.path.first() {
        return LocalMetricFrame {
            lat: first.lat,
            lon: first.lon,
        };
    }
    material.shutters().iter().find_map(|s| s.pose).map_or(
        LocalMetricFrame { lat: 0.0, lon: 0.0 },
        |p| LocalMetricFrame {
            lat: p.lat,
            lon: p.lon,
        },
    )
}

fn pose_sigma_deg(pointing: CameraPointing, unit: &PlanUnit) -> f64 {
    match pointing {
        CameraPointing::BodyFixed => POSE_SIGMA_MEASURED_DEG,
        CameraPointing::MeasuredGimbal
            if unit.sorties.iter().all(|s| {
                s.material.gimbal_observed_rate_hz.unwrap_or(0.0) >= GIMBAL_INTERPOLATION_HZ
            }) =>
        {
            POSE_SIGMA_MEASURED_DEG
        }
        _ => POSE_SIGMA_LOOSE_DEG,
    }
}

fn is_reinspection(unit: &PlanUnit) -> bool {
    unit.plan.as_ref().is_some_and(|p| p.reinspects.is_some())
}

fn merged_lines(
    units: &[PlanUnit],
    frame: LocalMetricFrame,
    layouts: &[Option<ReinspectionLayout>],
) -> Lines {
    let mut parts = Vec::with_capacity(units.len());
    let cameras: Option<Vec<&CaptureCamera>> = units.iter().map(|u| u.camera.as_ref()).collect();
    let Some(cameras) = cameras else {
        return Lines::NoCamera;
    };
    for ((unit, camera), layout) in units.iter().zip(cameras).zip(layouts) {
        let plan = unit.plan.as_ref().map(|p| &p.plan);
        match plan_lines(plan, camera, frame, *layout) {
            Ok(part) => parts.push(part),
            Err(reason) => return Lines::Unavailable(reason),
        }
    }
    Lines::Lines(merge_plan_lines(parts))
}

fn plan_georeferencing(lines: &Lines) -> Georeferencing {
    let rtk = lines.lines().is_some_and(|lines| {
        lines.units.iter().any(|u| {
            u.intent
                .as_ref()
                .is_some_and(|i| i.georeferencing == Georeferencing::RtkNoGcp)
        })
    });
    if rtk {
        Georeferencing::RtkNoGcp
    } else {
        Georeferencing::Gcp
    }
}

fn extent_of(
    units: &[PlanUnit],
    lines: &Lines,
    group_photos: &[Vec<JudgedPhoto>],
    reinspection: bool,
) -> Option<JudgmentExtent> {
    let lines = lines.lines()?;
    let mut photos = group_photos.iter();
    let mut attempts = Vec::with_capacity(units.len());
    for unit in units {
        let plan = unit.plan.as_ref()?;
        attempts.push(
            unit.sorties
                .iter()
                .map(|s| SortieAttempt {
                    reached_steps: s
                        .material
                        .reached
                        .iter()
                        .filter_map(|r| plan.step_of(r.seq))
                        .collect(),
                    shutter_points: photos
                        .next()
                        .expect("one photo list per sortie")
                        .iter()
                        .filter_map(|p| p.nadir)
                        .collect(),
                })
                .collect(),
        );
    }
    let extent = judgment_extent(lines, &attempts);
    // A trimmed extent smaller than one photo cannot be judged. Reinspection flights fly small
    // shapes, so any attempted line counts for them.
    let smallest = if reinspection {
        1.0
    } else {
        lines
            .units
            .iter()
            .map(|u| u.photo_width_m * u.photo_length_m)
            .fold(f64::INFINITY, f64::min)
    };
    (extent.area.area() >= smallest).then_some(extent)
}

fn seq_gap_total(materials: &[&SortieMaterial]) -> Option<u64> {
    let mut total = 0;
    let mut numbered = false;
    for material in materials {
        let mut seqs: Vec<i64> = material.shutters().iter().filter_map(|s| s.seq).collect();
        seqs.sort_unstable();
        numbered |= !seqs.is_empty();
        total += seqs
            .windows(2)
            .filter(|w| w[1] - w[0] > 1)
            .map(|w| (w[1] - w[0] - 1) as u64)
            .sum::<u64>();
    }
    numbered.then_some(total)
}

/// The flight controller numbers of shutters in sorties whose photos have no shutter events to
/// pair with.
fn unrecorded_seqs(
    materials: &[&SortieMaterial],
    states: &[ExposureState],
) -> HashMap<PhotoKey, i64> {
    let mut out = HashMap::new();
    for (sortie, (material, state)) in materials.iter().zip(states).enumerate() {
        if state.reason != Some(UnjudgedReason::ShutterEventsMissing) {
            continue;
        }
        for shutter in material.shutters() {
            if let Some(seq) = shutter.seq {
                out.insert((sortie, shutter.number), seq);
            }
        }
    }
    out
}

/// Why the count did not stand on the terrain: no terrain, or no arm elevation to stand on.
pub fn terrain_off(ground: Option<&GroundSurface>) -> TerrainReading {
    let (reason, datasets) = match ground {
        None => (CapabilityReason::TerrainNotLoaded, Vec::new()),
        Some(ground) => (CapabilityReason::ArmElevationUnknown, ground.datasets()),
    };
    TerrainReading {
        state: CapabilityState::Unavailable,
        reason: Some(reason),
        surface_kind: None,
        resolution_m: None,
        datasets,
    }
}

fn region_points(region: &Region) -> Vec<Xy> {
    region
        .parts
        .iter()
        .flat_map(|p| std::iter::once(&p.exterior).chain(&p.holes))
        .flatten()
        .copied()
        .collect()
}

fn count(grid: &PrincipalAxisGrid, regions: &[Region]) -> Vec<u16> {
    grid.count(regions.iter().flat_map(|r| &r.parts)).cells
}

/// Observation counts on the home plane. `usable` pairs each usable photo with its sortie's pose
/// sigma (degrees).
fn counts_on_home_plane(
    area: &Region,
    usable: &[(&JudgedPhoto, f64)],
    group_photos: &[Vec<JudgedPhoto>],
    sigmas: &[f64],
    yaw_unknown: bool,
) -> (PrincipalAxisGrid, Vec<bool>, CellCounts) {
    let bound = |p: &JudgedPhoto, sigma: f64, upper: bool| {
        let footprint = p.footprint.expect("a usable photo has a footprint");
        let nadir = p.nadir.expect("a photo with a footprint has a nadir");
        let h_acc = p.gnss.and_then(|g| g.h_acc_m).unwrap_or(0.0);
        footprint_bound(
            &footprint,
            nadir,
            p.alt_rel_m.unwrap_or(0.0),
            h_acc,
            sigma,
            yaw_unknown,
            upper,
        )
    };
    let seen: Vec<(&JudgedPhoto, f64)> = group_photos
        .iter()
        .zip(sigmas)
        .flat_map(|(photos, &sigma)| {
            photos
                .iter()
                .filter(|p| p.footprint.is_some())
                .map(move |p| (p, sigma))
        })
        .collect();
    let uppers: Vec<Region> = usable.iter().map(|&(p, s)| bound(p, s, true)).collect();
    let lowers: Vec<Region> = usable.iter().map(|&(p, s)| bound(p, s, false)).collect();
    let any_uppers: Vec<Region> = seen.iter().map(|&(p, s)| bound(p, s, true)).collect();
    let nominal: Vec<Region> = usable
        .iter()
        .filter_map(|(p, _)| p.footprint)
        .map(|f| Polygon::new(f.to_vec()).into())
        .collect();
    let angle = principal_angle(area);
    let windows = py_sum(
        uppers
            .iter()
            .chain(&lowers)
            .chain(&any_uppers)
            .chain(&nominal)
            .map(|r| {
                let points = region_points(r);
                if points.is_empty() {
                    0.0
                } else {
                    window_m2(angle, &points)
                }
            }),
    );
    let grid = grid_along(area, windows / 0.8, 0.0);
    let counts = CellCounts {
        upper: count(&grid, &uppers),
        nominal: count(&grid, &nominal),
        lower: count(&grid, &lowers),
        any_upper: count(&grid, &any_uppers),
    };
    let inside = grid.mask(area);
    (grid, inside, counts)
}

/// Cells seen by usable photos of sorties whose exposures are not confirmed; every cell when no
/// sortie is confirmed.
fn unconfirmed_cells(
    grid: &PrincipalAxisGrid,
    ground: Option<&GroundJudgment>,
    group_photos: &[Vec<JudgedPhoto>],
    states: &[ExposureState],
) -> Vec<bool> {
    if states
        .iter()
        .all(|s| s.confirmation != ExposureConfirmation::Confirmed)
    {
        return vec![true; grid.cell_total()];
    }
    let cells_of = PhotoCells::new(grid, ground, group_photos);
    let mut cells = vec![false; grid.cell_total()];
    for (sortie, (photos, state)) in group_photos.iter().zip(states).enumerate() {
        if state.confirmation == ExposureConfirmation::Confirmed {
            continue;
        }
        for photo in photos.iter().filter(|p| p.usable()) {
            if let Some((window, seen)) = cells_of.of(sortie, photo.number) {
                paint(&mut cells, grid, &window, &seen);
            }
        }
    }
    cells
}

/// `cells |= seen` over the window.
pub(crate) fn paint(
    cells: &mut [bool],
    grid: &PrincipalAxisGrid,
    window: &super::geometry::Window,
    seen: &[bool],
) {
    for (k, &on) in seen.iter().enumerate() {
        if on {
            let row = window.rows.start + k / window.width();
            let col = window.cols.start + k % window.width();
            cells[row * grid.nx + col] = true;
        }
    }
}

/// The cells a photo saw: its nominal mask on the terrain, its ground quad on the home plane.
pub(crate) struct PhotoCells<'a> {
    grid: &'a PrincipalAxisGrid,
    sights: Option<HashMap<PhotoKey, (&'a super::geometry::Window, &'a [bool])>>,
    footprints: HashMap<PhotoKey, [Xy; 4]>,
}

impl<'a> PhotoCells<'a> {
    pub(crate) fn new(
        grid: &'a PrincipalAxisGrid,
        ground: Option<&'a GroundJudgment>,
        group_photos: &[Vec<JudgedPhoto>],
    ) -> Self {
        let sights = ground.map(|g| {
            g.cells
                .sights
                .iter()
                .map(|s| ((s.sortie, s.number), (&s.window, s.seen.as_slice())))
                .collect()
        });
        let footprints = if ground.is_some() {
            HashMap::new()
        } else {
            group_photos
                .iter()
                .enumerate()
                .flat_map(|(s, photos)| {
                    photos
                        .iter()
                        .filter_map(move |p| p.footprint.map(|f| ((s, p.number), f)))
                })
                .collect()
        };
        Self {
            grid,
            sights,
            footprints,
        }
    }

    pub(crate) fn of(
        &self,
        sortie: usize,
        number: u32,
    ) -> Option<(super::geometry::Window, Vec<bool>)> {
        if let Some(sights) = &self.sights {
            return sights
                .get(&(sortie, number))
                .map(|(w, seen)| ((*w).clone(), seen.to_vec()));
        }
        let footprint = self.footprints.get(&(sortie, number))?;
        self.grid.window_mask(&Polygon::new(footprint.to_vec()))
    }
}

/// `exclude_held` takes out even the photos a sortie-wide deviation would keep. Only a
/// reinspection flight judged for its source sortie asks for it.
pub fn compute_geometry(inputs: &JudgmentInputs, exclude_held: bool) -> CaptureGeometry {
    let units = &inputs.units;
    let materials = inputs.materials();
    let frame = judgment_frame(&units[0].sorties[0].material);
    let unit_of_sortie: Vec<usize> = units
        .iter()
        .enumerate()
        .flat_map(|(u, unit)| std::iter::repeat_n(u, unit.sorties.len()))
        .collect();
    let unit_pointings: Vec<CameraPointing> = units
        .iter()
        .map(|unit| {
            camera_pointing(
                unit.camera.as_ref(),
                unit.sorties[0].material.gimbal_measured,
            )
        })
        .collect();
    let cameras: Vec<Option<CaptureCamera>> =
        unit_of_sortie.iter().map(|&u| units[u].camera).collect();
    let pointings: Vec<CameraPointing> =
        unit_of_sortie.iter().map(|&u| unit_pointings[u]).collect();
    let sigmas: Vec<f64> = unit_of_sortie
        .iter()
        .map(|&u| pose_sigma_deg(unit_pointings[u], &units[u]))
        .collect();
    let solid: Vec<CaptureCamera> = cameras.iter().flatten().copied().collect();
    let layouts: Vec<Option<ReinspectionLayout>> = units
        .iter()
        .map(|unit| {
            inputs
                .reinspection_layout
                .or_else(|| is_reinspection(unit).then_some(ReinspectionLayout { spacing_m: None }))
        })
        .collect();
    let reinspection = layouts.iter().any(Option::is_some);
    let lines = merged_lines(units, frame, &layouts);
    let mut group_photos: Vec<Vec<JudgedPhoto>> = materials
        .iter()
        .enumerate()
        .map(|(i, m)| match &m.shutters {
            Ok(shutters) => {
                judge_photos(shutters, cameras[i].as_ref(), pointings[i], &frame, &m.path)
            }
            Err(_) => Vec::new(),
        })
        .collect();
    let yaw_conflict = materials
        .iter()
        .filter_map(|m| m.shutters.as_ref().ok())
        .any(|shutters| gimbal_yaw_frame_conflicts(shutters));
    let states: Vec<ExposureState> = materials
        .iter()
        .map(|m| confirm_exposures(m.shutters(), m.capture_file_total, m.photo_pairing.as_ref()))
        .collect();
    let exposure = combined(&states);
    let mine = inputs.mine();
    let extent = extent_of(units, &lines, &group_photos, reinspection);
    let georeferencing = inputs
        .georeferencing
        .unwrap_or_else(|| plan_georeferencing(&lines));
    let sources_by_sortie: Vec<BTreeMap<u32, ExposureSource>> =
        states.iter().map(|s| s.sources.clone()).collect();
    let seq_gaps = seq_gap_total(&materials);

    let (Some(extent), Lines::Lines(plan), false) = (extent.clone(), &lines, solid.is_empty())
    else {
        let grid = PrincipalAxisGrid {
            angle_rad: 0.0,
            u0: 0.0,
            v0: 0.0,
            resolution_m: 1.0,
            nx: 1,
            ny: 1,
        };
        let blocked = rtk_block(
            georeferencing,
            &group_photos,
            extent.as_ref().map(|e| &e.area),
        );
        return CaptureGeometry {
            frame,
            lines,
            extent: None,
            grid,
            inside: vec![false],
            counts: None,
            pose_unknown: vec![false],
            seam: vec![false],
            group_photos,
            mine,
            exposure,
            pointings,
            yaw_conflict,
            ground: None,
            terrain: terrain_off(inputs.ground.as_ref()),
            readings: Vec::new(),
            rulings: PhotoRulings::default(),
            overlap: None,
            line_measures: BTreeMap::new(),
            seq_gap_total: seq_gaps,
            georeferencing,
            rtk_block: blocked,
            unit_of_sortie,
            pose_sigmas_deg: sigmas,
            unit_cells: Vec::new(),
            unconfirmed: None,
            sources_by_sortie,
        };
    };
    let owned: Vec<SortieMaterial> = materials.iter().map(|m| (*m).clone()).collect();
    let placed = inputs
        .ground
        .as_ref()
        .and_then(|g| place_on_ground(&owned, &solid, &pointings, &frame, g, &sigmas));
    let grounds = placed
        .as_ref()
        .map(|p| footprint_grounds(p, &solid, &frame));
    let oblique = plan.oblique() == Some(true);
    let mut readings = Vec::new();
    let mut rulings = PhotoRulings::default();
    if !oblique {
        let sorties: Vec<SortieReading> = owned
            .iter()
            .enumerate()
            .map(|(i, m)| SortieReading {
                material: m,
                photos: &group_photos[i],
                pointing: pointings[i],
                unit: unit_of_sortie[i],
                sigma_deg: sigmas[i],
                pose_measured: sigmas[i] == POSE_SIGMA_MEASURED_DEG,
            })
            .collect();
        readings = read_photos(&sorties, plan, &frame, grounds.as_ref(), yaw_conflict);
        let limits: Vec<_> = unit_of_sortie
            .iter()
            .map(|&u| photo_limits(&plan.units[u].camera, plan.units[u].altitude_m))
            .collect();
        rulings = rule_photos(&readings, &limits, exclude_held);
        group_photos = flag_photos(&group_photos, &rulings);
    }
    // Without GCPs the camera positions are the accuracy: float and single-point photos cannot
    // be the reference.
    let blocked = rtk_block(georeferencing, &group_photos, Some(&extent.area));
    if georeferencing == Georeferencing::RtkNoGcp && blocked.is_none() {
        group_photos = exclude_rtk_unfixed(&group_photos);
    }
    let usable_numbers: Vec<Vec<u32>> = group_photos
        .iter()
        .zip(&states)
        .map(|(photos, state)| {
            photos
                .iter()
                .filter(|p| p.usable() && !state.unexposed.contains(&p.number))
                .map(|p| p.number)
                .collect()
        })
        .collect();
    let on_ground = placed
        .as_ref()
        .zip(inputs.ground.as_ref())
        .map(|(placed, ground)| {
            judge_on_ground(
                placed,
                &usable_numbers,
                &solid,
                &frame,
                &extent.area,
                ground,
                yaw_conflict,
            )
        });
    let mut overlap = None;
    let mut measures = BTreeMap::new();
    if let Some(on_ground) = on_ground.as_ref().filter(|_| !oblique) {
        if !yaw_conflict {
            overlap = Some(measure_overlap(
                &on_ground.cells,
                &readings,
                &shutter_chains(&owned, &group_photos),
                plan,
                &extent.attempted,
                &unrecorded_seqs(&materials, &states),
            ));
        }
        let excluded: BTreeSet<PhotoKey> = group_photos
            .iter()
            .enumerate()
            .flat_map(|(s, photos)| {
                photos
                    .iter()
                    .filter(|p| p.excluded)
                    .map(move |p| (s, p.number))
            })
            .collect();
        let pairs = overlap
            .as_ref()
            .map(|o| o.pairs.as_slice())
            .unwrap_or_default();
        measures = line_measures(&readings, pairs, &excluded, plan);
    }
    let (grid, inside, counts) = match &on_ground {
        Some(g) => (g.cells.grid, g.cells.inside.clone(), g.cells.counts.clone()),
        None => {
            let usable: Vec<(&JudgedPhoto, f64)> = group_photos
                .iter()
                .zip(&states)
                .zip(&sigmas)
                .flat_map(|((photos, state), &sigma)| {
                    photos
                        .iter()
                        .filter(|p| p.usable() && !state.unexposed.contains(&p.number))
                        .map(move |p| (p, sigma))
                })
                .collect();
            counts_on_home_plane(&extent.area, &usable, &group_photos, &sigmas, yaw_conflict)
        }
    };
    let hidden: Vec<Polygon> = group_photos
        .iter()
        .enumerate()
        .flat_map(|(s, photos)| {
            let unit = &plan.units[unit_of_sortie[s]];
            photos
                .iter()
                .filter(|p| {
                    p.issue
                        .is_some_and(|i| i == super::vocabulary::PhotoIssueReason::PoseUnknown)
                })
                .filter_map(|p| p.nadir)
                .map(|n| {
                    Polygon::new(
                        widened_nadir_footprint(
                            n,
                            &unit.camera,
                            unit.altitude_m,
                            POSE_SIGMA_LOOSE_DEG,
                        )
                        .to_vec(),
                    )
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let pose_unknown = if hidden.is_empty() {
        vec![false; grid.cell_total()]
    } else {
        grid.mask(&Region::union_all(hidden))
    };
    let seam = extent
        .seam
        .as_ref()
        .map_or_else(|| vec![false; grid.cell_total()], |s| grid.mask(s));
    let terrain = on_ground.as_ref().map_or_else(
        || terrain_off(inputs.ground.as_ref()),
        |g| g.terrain.clone(),
    );
    let unit_cells = if units.len() > 1 {
        extent.unit_areas.iter().map(|a| grid.mask(a)).collect()
    } else {
        Vec::new()
    };
    let unconfirmed = inputs
        .grouped
        .then(|| unconfirmed_cells(&grid, on_ground.as_ref(), &group_photos, &states));
    CaptureGeometry {
        frame,
        lines: lines.clone(),
        extent: Some(extent),
        grid,
        inside,
        counts: Some(counts),
        pose_unknown,
        seam,
        group_photos,
        mine,
        exposure,
        pointings,
        yaw_conflict,
        ground: on_ground,
        terrain,
        readings,
        rulings,
        overlap,
        line_measures: measures,
        seq_gap_total: seq_gaps,
        georeferencing,
        rtk_block: blocked,
        unit_of_sortie,
        pose_sigmas_deg: sigmas,
        unit_cells,
        unconfirmed,
        sources_by_sortie,
    }
}
