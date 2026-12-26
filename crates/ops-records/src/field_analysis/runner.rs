//! One analysis's stages once its photos are held: Geometry, the Preview registration within the
//! budget, the predictor, and the request. An auto run that meets a blocked guard stops where it
//! is and keeps what it made, so the stopped step runs again after the clear.
//!
//! COLMAP steps and predictor runs are children of one guarded loop ([`Inner::step`]): sampled
//! every [`GUARD_POLL`], killed when a vehicle may fly or a deletion releases the run.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use capture_quality::{
    AssessInput, CellPrediction, GroundModel, PREDICTOR_WIRE_VERSION, PredictorParams,
    PredictorRequest, PreviewParams, QualityMap, RequestHeader, RequestImage, RequestRegion,
    SfmEvidence, SparseModel, Weights, assess, ground_bounds, plan_reshoot,
};
use ops_api::Blocker;
use record_api::capture::CaptureSet;
use simi_geo::{LonLat, ValidPolygon};
use tokio::sync::{mpsc, oneshot};
use world_api::reshoot::{AnalysisStage, ReshootBasis, ReshootBudget, ReshootRequest};

use super::colmap::{self, PROJECT_INI};
use super::predictor::{self, Answer};
use super::{
    AnalysisNote, ColmapBuild, End, FieldAnalysis, FieldMode, FieldState, FieldTrigger, Inner,
    Limits, LonLatBounds, MachineKind, PosePrior, PredictorStep, Priority, SfmReadError, SfmStep,
    SfmSubcommand, StageRecord, StepExit, group,
};

/// The probe extracts this many photos first, by shutter number, or every photo when fewer.
const PROBE_PHOTOS: usize = 20;
/// Preview registration takes at most this many photos.
const MAX_PREVIEW_PHOTOS: usize = 5000;
/// The probe's time per photo times this covers extraction, matching and mapping (Q2, a guess).
const FACTOR_CPU: f64 = 4.0;
const FACTOR_GPU: f64 = 3.0;
/// How often a step's child is sampled and the guard asked.
pub(super) const GUARD_POLL: Duration = Duration::from_secs(2);
const GIB: u64 = 1 << 30;

/// The photos of the run, joined, under the names COLMAP is given.
pub(super) struct Joined {
    pub(super) set: CaptureSet,
    /// Every photo by sortie, then shutter number.
    pub(super) images: Vec<String>,
    pub(super) priors: Vec<PosePrior>,
}

/// What the run is made from besides its photos.
pub(super) struct RunPlan {
    pub(super) site: ValidPolygon,
    pub(super) basis: ReshootBasis,
    pub(super) intent_digest: String,
    pub(super) round: u16,
    /// Every sortie of the run with its landing: the 12 h waits end 12 h after the last.
    pub(super) landed_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Sfm {
    /// Not looked at yet.
    Ahead,
    /// The probe ran: seconds per photo.
    Probed(f64),
    /// The photos to register are chosen; the steps done so far.
    Chosen {
        narrowed: bool,
        done: u8,
    },
    Over,
}

/// What a run made so far. An auto run that defers keeps it and goes on from it.
pub(super) struct Progress {
    pub(super) joined: Arc<Joined>,
    pub(super) plan: Arc<RunPlan>,
    ground: Option<Arc<dyn GroundModel + Send + Sync>>,
    /// Run time spent; deferral and the photo wait do not count.
    active_ms: u64,
    /// The build a full run uses: CUDA until it fails to start.
    build: ColmapBuild,
    sfm: Sfm,
    chosen: Vec<String>,
    stats: StepStats,
    evidence: bool,
    predicted: bool,
    /// The predictor rung to try next, from 0: an out-of-memory run moves it down.
    rung: usize,
    /// Predictor starts so far; each is its own attempt.
    attempts: u32,
}

#[derive(Debug, Clone, Copy, Default)]
struct StepStats {
    elapsed_ms: u64,
    peak_ram: Option<u64>,
    peak_vram: Option<u64>,
    long_edge_px: Option<u32>,
    build: Option<ColmapBuild>,
}

/// Why a run stopped short of its end.
pub(super) enum Stop {
    /// An auto run met a blocked guard.
    Deferred(Vec<Blocker>),
    End(End),
}

impl From<End> for Stop {
    fn from(end: End) -> Stop {
        Stop::End(end)
    }
}

/// A child of the guarded loop.
enum Child {
    Sfm(SfmStep),
    Predictor(PredictorStep),
}

/// How one step ended.
enum Ran {
    Exit(StepExit),
    StartFailed,
    /// An auto run's guard blocked; the child is gone.
    Blocked(Vec<Blocker>),
    /// A deletion released a sortie of the run; the child is gone.
    Released,
}

impl Progress {
    pub(super) fn new(joined: Arc<Joined>, plan: Arc<RunPlan>, machine: MachineKind) -> Progress {
        Progress {
            joined,
            plan,
            ground: None,
            active_ms: 0,
            build: match machine {
                MachineKind::Gpu => ColmapBuild::Cuda,
                MachineKind::Cpu => ColmapBuild::Cpu,
            },
            sfm: Sfm::Ahead,
            chosen: Vec::new(),
            stats: StepStats::default(),
            evidence: false,
            predicted: false,
            rung: 0,
            attempts: 0,
        }
    }
}

fn note(analysis: &mut FieldAnalysis, note: AnalysisNote) {
    if !analysis.notes.contains(&note) {
        analysis.notes.push(note);
    }
}

/// The predictor is over for this run, with `end`.
fn predictor_over(
    analysis: &mut FieldAnalysis,
    progress: &mut Progress,
    end: AnalysisNote,
) -> Result<(), Stop> {
    progress.predicted = true;
    note(analysis, end);
    Ok(())
}

/// The ground Geometry and the plan read: the site's box grown by as far as a reshoot candidate
/// reaches past it, or the site's own box when the planner cannot use the camera and so plans
/// nothing.
fn ground_box(plan: &RunPlan, budget: &ReshootBudget) -> LonLatBounds {
    match ground_bounds(&plan.site, &plan.basis, budget, Weights::v1()) {
        Some((south_west, north_east)) => LonLatBounds {
            south_west,
            north_east,
        },
        None => site_bounds(&plan.site),
    }
}

fn site_bounds(site: &ValidPolygon) -> LonLatBounds {
    let ring = site.ring();
    let fold = |pick: fn(&LonLat) -> f64, min: bool| {
        ring.iter().map(pick).fold(
            if min {
                f64::INFINITY
            } else {
                f64::NEG_INFINITY
            },
            |a, b| if min { a.min(b) } else { a.max(b) },
        )
    };
    LonLatBounds {
        south_west: LonLat {
            lon: fold(|p| p.lon, true),
            lat: fold(|p| p.lat, true),
        },
        north_east: LonLat {
            lon: fold(|p| p.lon, false),
            lat: fold(|p| p.lat, false),
        },
    }
}

struct Assess {
    joined: Arc<Joined>,
    plan: Arc<RunPlan>,
    ground: Arc<dyn GroundModel + Send + Sync>,
    model: Option<(SparseModel, Option<Vec<String>>)>,
    predicted: Option<Vec<capture_quality::CellPrediction>>,
}

impl Assess {
    fn run(&self) -> QualityMap {
        let evidence = self.model.as_ref().map(|(model, attempted)| SfmEvidence {
            model,
            attempted: attempted.as_deref(),
        });
        assess(
            &AssessInput {
                captures: &self.joined.set,
                site: &self.plan.site,
                targets: &self.plan.basis.targets,
                sfm: evidence,
                predicted: self.predicted.as_deref(),
                weights: Weights::v1(),
            },
            self.ground.as_ref(),
        )
    }
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(work).await.ok()
}

/// Whether the cell at (`col`, `row`) or one of its 8 neighbours falls short.
fn weak_cells(map: &QualityMap) -> HashSet<(u32, u32)> {
    let mut weak = HashSet::new();
    for cell in map.cells.iter().filter(|cell| !cell.reasons.is_empty()) {
        for dc in -1i64..=1 {
            for dr in -1i64..=1 {
                let (col, row) = (i64::from(cell.col) + dc, i64::from(cell.row) + dr);
                if let (Ok(col), Ok(row)) = (u32::try_from(col), u32::try_from(row)) {
                    weak.insert((col, row));
                }
            }
        }
    }
    weak
}

/// The photos that see a weak cell or its neighbour, each judged alone.
fn narrowed(input: &Assess, map: &QualityMap) -> Vec<String> {
    let weak = weak_cells(map);
    if weak.is_empty() {
        return Vec::new();
    }
    let joined = &input.joined;
    let mut seeing = HashSet::new();
    for record in &joined.set.records {
        let alone = CaptureSet {
            records: vec![record.clone()],
            calibrations: joined.set.calibrations.clone(),
        };
        let map = assess(
            &AssessInput {
                captures: &alone,
                site: &input.plan.site,
                targets: &input.plan.basis.targets,
                sfm: None,
                predicted: None,
                weights: Weights::v1(),
            },
            input.ground.as_ref(),
        );
        let sees = map.cells.iter().any(|cell| {
            cell.views + cell.excluded_views > 0 && weak.contains(&(cell.col, cell.row))
        });
        if sees {
            seeing.insert(record.image.name.clone());
        }
    }
    joined
        .images
        .iter()
        .filter(|image| seeing.contains(*image))
        .cloned()
        .collect()
}

impl Inner {
    /// Runs the analysis from where `progress` stands to its request.
    pub(super) async fn run(
        &self,
        analysis: &mut FieldAnalysis,
        progress: &mut Progress,
    ) -> Result<(), Stop> {
        if analysis.quality_map.is_none() || analysis.stages.is_empty() {
            self.geometry(analysis, progress).await?;
        }
        if progress.ground.is_none() {
            progress.ground = Some(self.ground(analysis, &progress.plan).await);
        }
        if !matches!(progress.sfm, Sfm::Over) {
            self.preview(analysis, progress).await?;
        }
        if !progress.predicted {
            self.predictor(analysis, progress).await?;
        }
        self.plan(analysis, progress).await
    }

    async fn ground(
        &self,
        analysis: &mut FieldAnalysis,
        plan: &RunPlan,
    ) -> Arc<dyn GroundModel + Send + Sync> {
        let budget = (self.parts.settings)().reshoot;
        let answer = self.parts.ground.over(ground_box(plan, &budget)).await;
        if answer.partial {
            note(analysis, AnalysisNote::TerrainPartial);
        }
        answer.ground
    }

    /// Asks the guard before a stage or a step. An auto run stops; a full manual run goes on
    /// throttled.
    async fn gate(&self, analysis: &mut FieldAnalysis) -> Result<(), Stop> {
        if self.is_released(analysis.id) {
            return Err(End::Abandoned.into());
        }
        match analysis.trigger {
            FieldTrigger::Auto => {
                let blockers = self.auto_blockers();
                if !blockers.is_empty() {
                    return Err(Stop::Deferred(blockers));
                }
            }
            FieldTrigger::Manual => {
                if analysis.mode == FieldMode::Full {
                    let blockers = self.manual_blockers();
                    if !blockers.is_empty() {
                        self.throttle(analysis, &blockers).await;
                    }
                }
            }
        }
        Ok(())
    }

    fn assess_input(&self, progress: &Progress) -> Assess {
        Assess {
            joined: Arc::clone(&progress.joined),
            plan: Arc::clone(&progress.plan),
            ground: progress
                .ground
                .clone()
                .expect("the ground is read before a stage assesses"),
            model: None,
            predicted: None,
        }
    }

    async fn geometry(
        &self,
        analysis: &mut FieldAnalysis,
        progress: &mut Progress,
    ) -> Result<(), Stop> {
        self.gate(analysis).await?;
        self.set_state(analysis, FieldState::Geometry).await;
        if progress.ground.is_none() {
            progress.ground = Some(self.ground(analysis, &progress.plan).await);
        }
        let started = self.mono_ms();
        let input = self.assess_input(progress);
        let map = blocking(move || input.run())
            .await
            .ok_or(Stop::End(End::Storage))?;
        let elapsed_ms = self.mono_ms().saturating_sub(started);
        progress.active_ms += elapsed_ms;
        analysis.stages.push(StageRecord {
            stage: AnalysisStage::Geometry,
            build: None,
            elapsed_ms,
            peak_ram_bytes: None,
            peak_vram_bytes: None,
            long_edge_px: None,
            photos: map.counted,
        });
        analysis.quality_map = Some(map);
        self.save_with_map(analysis).await;
        Ok(())
    }

    fn remaining_ms(&self, analysis: &FieldAnalysis, progress: &Progress) -> u64 {
        (u64::from(analysis.budget_s) * 1000).saturating_sub(progress.active_ms)
    }

    async fn preview(
        &self,
        analysis: &mut FieldAnalysis,
        progress: &mut Progress,
    ) -> Result<(), Stop> {
        self.gate(analysis).await?;
        if progress.sfm == Sfm::Ahead {
            if let Err(problem) = self.colmap_ready() {
                note(analysis, problem);
                progress.sfm = Sfm::Over;
                return Ok(());
            }
            if progress.joined.images.len() > MAX_PREVIEW_PHOTOS {
                note(analysis, AnalysisNote::TooManyPhotosForPreview);
                progress.sfm = Sfm::Over;
                return Ok(());
            }
        }
        self.set_state(analysis, FieldState::PreviewSfm).await;
        loop {
            match progress.sfm {
                Sfm::Ahead => {
                    let k = progress.joined.images.len().min(PROBE_PHOTOS);
                    let probe = progress.joined.images[..k].to_vec();
                    let started = self.mono_ms();
                    let Some(exit) = self
                        .extract(analysis, progress, SfmSubcommand::FeatureExtractor, &probe)
                        .await?
                    else {
                        progress.sfm = Sfm::Over;
                        return Ok(());
                    };
                    if exit != StepExit::Success {
                        self.step_failed(analysis, progress, exit);
                        return Ok(());
                    }
                    let seconds = self.mono_ms().saturating_sub(started) as f64 / 1000.0;
                    progress.sfm = Sfm::Probed(seconds / k.max(1) as f64);
                }
                Sfm::Probed(per_photo) => {
                    let remaining = self.remaining_ms(analysis, progress) as f64 / 1000.0;
                    let remaining = remaining - self.predictor_reserve_s(analysis, remaining);
                    let factor = match self.build_of(analysis, progress) {
                        ColmapBuild::Cuda => FACTOR_GPU,
                        ColmapBuild::Cpu => FACTOR_CPU,
                    };
                    let fits = |n: usize| per_photo * n as f64 * factor <= remaining;
                    if fits(progress.joined.images.len()) {
                        progress.chosen = progress.joined.images.clone();
                        progress.sfm = Sfm::Chosen {
                            narrowed: false,
                            done: 0,
                        };
                        continue;
                    }
                    let input = self.assess_input(progress);
                    let map = analysis
                        .quality_map
                        .clone()
                        .expect("Geometry ran before the preview");
                    let narrowed = blocking(move || narrowed(&input, &map))
                        .await
                        .unwrap_or_default();
                    if !narrowed.is_empty() && fits(narrowed.len()) {
                        note(analysis, AnalysisNote::OverBudgetNarrowed);
                        progress.chosen = narrowed;
                        progress.sfm = Sfm::Chosen {
                            narrowed: true,
                            done: 0,
                        };
                    } else {
                        note(analysis, AnalysisNote::OverBudgetGeometryOnly);
                        progress.sfm = Sfm::Over;
                        return Ok(());
                    }
                }
                Sfm::Chosen { narrowed, done } => {
                    let subcommand = match done {
                        0 => SfmSubcommand::FeatureExtractor,
                        1 => SfmSubcommand::SpatialMatcher,
                        2 => SfmSubcommand::GlobalMapper,
                        _ => {
                            self.blend_model(analysis, progress, narrowed).await;
                            return Ok(());
                        }
                    };
                    let images = progress.chosen.clone();
                    let Some(exit) = self
                        .extract(analysis, progress, subcommand, &images)
                        .await?
                    else {
                        progress.sfm = Sfm::Over;
                        return Ok(());
                    };
                    if exit != StepExit::Success {
                        self.step_failed(analysis, progress, exit);
                        return Ok(());
                    }
                    if subcommand == SfmSubcommand::FeatureExtractor {
                        let work_dir = self.work_dir(analysis.id);
                        let priors: Vec<PosePrior> = progress
                            .joined
                            .priors
                            .iter()
                            .filter(|prior| images.contains(&prior.image))
                            .cloned()
                            .collect();
                        if let Err(error) = self.parts.runner.write_priors(&work_dir, &priors) {
                            tracing::warn!(?error, "pose priors not written");
                        }
                    }
                    progress.sfm = Sfm::Chosen {
                        narrowed,
                        done: done + 1,
                    };
                }
                Sfm::Over => return Ok(()),
            }
        }
    }

    fn step_failed(&self, analysis: &mut FieldAnalysis, progress: &mut Progress, exit: StepExit) {
        note(
            analysis,
            match exit {
                StepExit::TimedOut => AnalysisNote::SfmTimedOut,
                StepExit::OverMemory => AnalysisNote::SfmOverMemory,
                StepExit::Success | StepExit::Failed { .. } => AnalysisNote::SfmFailed,
            },
        );
        progress.sfm = Sfm::Over;
    }

    async fn blend_model(
        &self,
        analysis: &mut FieldAnalysis,
        progress: &mut Progress,
        narrowed: bool,
    ) {
        progress.sfm = Sfm::Over;
        let model = match self.parts.runner.model(&self.work_dir(analysis.id)) {
            Ok(model) if !model.images.is_empty() => model,
            Ok(_) | Err(SfmReadError::Missing) => {
                note(analysis, AnalysisNote::SfmNoModel);
                return;
            }
            Err(SfmReadError::Corrupt(problem)) => {
                tracing::warn!(%problem, "sparse model unreadable");
                note(analysis, AnalysisNote::SfmFailed);
                return;
            }
        };
        let mut input = self.assess_input(progress);
        input.model = Some((model, narrowed.then(|| progress.chosen.clone())));
        let Some(map) = blocking(move || input.run()).await else {
            return;
        };
        let stats = progress.stats;
        analysis.stages.push(StageRecord {
            stage: AnalysisStage::PreviewSfm,
            build: stats.build,
            elapsed_ms: stats.elapsed_ms,
            peak_ram_bytes: stats.peak_ram,
            peak_vram_bytes: stats.peak_vram,
            long_edge_px: stats.long_edge_px,
            photos: u32::try_from(progress.chosen.len()).unwrap_or(u32::MAX),
        });
        analysis.quality_map = Some(map);
        progress.evidence = true;
        self.save_with_map(analysis).await;
    }

    /// The rung the predictor would start at, or why it does not run: a full run on a GPU
    /// machine with the helper, the setting on, and the free VRAM of a rung.
    fn predictor_rung(&self, analysis: &FieldAnalysis) -> Result<usize, AnalysisNote> {
        if analysis.mode == FieldMode::Throttled {
            return Err(AnalysisNote::PredictorSkippedThrottled);
        }
        if !(self.parts.settings)().predictor {
            return Err(AnalysisNote::PredictorDisabled);
        }
        let (Some(predictor), MachineKind::Gpu) = (&self.parts.predictor, analysis.machine) else {
            return Err(AnalysisNote::PredictorUnavailable);
        };
        let free = self.parts.machine.free_vram().unwrap_or(0);
        predictor
            .levels()
            .iter()
            .position(|level| level.vram_bytes <= free)
            .ok_or(AnalysisNote::PredictorLowVram)
    }

    /// The seconds Preview leaves for the predictor out of `remaining`: its estimate at the rung
    /// it would start at, when it will run and the estimate fits.
    fn predictor_reserve_s(&self, analysis: &FieldAnalysis, remaining: f64) -> f64 {
        let (Ok(rung), Some(predictor), Some(map)) = (
            self.predictor_rung(analysis),
            &self.parts.predictor,
            &analysis.quality_map,
        ) else {
            return 0.0;
        };
        let estimate = f64::from(map.counted) * predictor.levels()[rung].s_per_photo;
        if estimate <= remaining { estimate } else { 0.0 }
    }

    /// The photos Geometry counted, by their archive paths, and the cells with ground.
    fn predictor_input(
        &self,
        analysis: &FieldAnalysis,
        progress: &Progress,
    ) -> (Vec<RequestImage>, Vec<RequestRegion>) {
        let map = analysis
            .quality_map
            .as_ref()
            .expect("Geometry ran before the predictor");
        let skipped: HashSet<&str> = map.skipped.iter().map(|s| s.name.as_str()).collect();
        let images = progress
            .joined
            .set
            .records
            .iter()
            .filter(|record| !skipped.contains(record.image.name.as_str()))
            .map(|record| RequestImage {
                path: colmap::archive_name(&record.image.name),
                record: record.clone(),
            })
            .collect();
        let regions = map
            .cells
            .iter()
            .filter_map(|cell| Some((cell, cell.ground_h_m?)))
            .zip(0u32..)
            .map(|((cell, ground_h_ellipsoid_m), id)| RequestRegion {
                id,
                at: cell.at,
                ground_h_ellipsoid_m,
                size_m: map.grid.cell_m,
            })
            .collect();
        (images, regions)
    }

    /// The predictor over the map so far, from the rung the free VRAM allows, one rung down
    /// after each out-of-memory run. Every end but a blend is one note; an auto run's block
    /// stops the run, and the step starts again from its rung after the clear.
    async fn predictor(
        &self,
        analysis: &mut FieldAnalysis,
        progress: &mut Progress,
    ) -> Result<(), Stop> {
        let first = match self.predictor_rung(analysis) {
            Ok(first) => first,
            Err(skip) => return predictor_over(analysis, progress, skip),
        };
        let predictor = Arc::clone(
            self.parts
                .predictor
                .as_ref()
                .expect("a rung means a predictor"),
        );
        let (images, regions) = self.predictor_input(analysis, progress);
        if regions.len() > PredictorParams::v1().max_regions as usize {
            return predictor_over(analysis, progress, AnalysisNote::PredictorOverBudget);
        }
        if images.is_empty() || regions.is_empty() {
            return predictor_over(analysis, progress, AnalysisNote::PredictorNoScores);
        }
        let levels = predictor.levels().to_vec();
        let mut rung = first.max(progress.rung);
        let mut stats = StepStats::default();
        let mut staged = false;
        loop {
            let Some(level) = levels.get(rung).copied() else {
                return predictor_over(analysis, progress, AnalysisNote::PredictorOverMemory);
            };
            let estimate_ms = (images.len() as f64 * level.s_per_photo * 1000.0).ceil();
            let remaining = self.remaining_ms(analysis, progress);
            if remaining == 0 || estimate_ms > remaining as f64 {
                return predictor_over(analysis, progress, AnalysisNote::PredictorOverBudget);
            }
            self.gate(analysis).await?;
            if analysis.mode == FieldMode::Throttled {
                return predictor_over(analysis, progress, AnalysisNote::PredictorSkippedThrottled);
            }
            if !staged {
                if rung > 0 {
                    note(analysis, AnalysisNote::PredictorReducedResolution);
                }
                self.set_state(analysis, FieldState::Predictor).await;
                staged = true;
            }
            progress.attempts += 1;
            let dir = self.work_dir(analysis.id).join("predictor");
            if let Err(error) = std::fs::remove_file(dir.join(predictor::OUTCOME))
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(%error, "an earlier predictor outcome stays");
                return predictor_over(analysis, progress, AnalysisNote::PredictorFailed);
            }
            let request = PredictorRequest {
                version: PREDICTOR_WIRE_VERSION,
                attempt: progress.attempts,
                models: PredictorParams::v1().models.clone(),
                level,
                images: images.clone(),
                regions: regions.clone(),
            };
            let resources = self.parts.machine.resources();
            let step = PredictorStep {
                executable: predictor.executable(),
                dir: dir.clone(),
                archive_root: self.archive_root().to_owned(),
                request: request.clone(),
                limits: Limits {
                    memory_bytes: Some((resources.ram_bytes / 2).min(16 * GIB)),
                    wall_time: Some(Duration::from_millis(remaining)),
                },
            };
            let started = self.mono_ms();
            let ran = self
                .step(analysis, &mut stats, Child::Predictor(step))
                .await;
            let elapsed = self.mono_ms().saturating_sub(started);
            progress.active_ms += elapsed;
            stats.elapsed_ms += elapsed;
            let exit = match ran {
                Ran::Released => return Err(End::Abandoned.into()),
                Ran::Blocked(blockers) => match analysis.trigger {
                    FieldTrigger::Auto => {
                        progress.rung = rung;
                        return Err(Stop::Deferred(blockers));
                    }
                    FieldTrigger::Manual => {
                        self.throttle(analysis, &blockers).await;
                        return predictor_over(
                            analysis,
                            progress,
                            AnalysisNote::PredictorSkippedThrottled,
                        );
                    }
                },
                Ran::StartFailed => {
                    return predictor_over(analysis, progress, AnalysisNote::PredictorUnavailable);
                }
                Ran::Exit(exit) => exit,
            };
            let outcome = predictor.outcome(&dir);
            match predictor::answer(&request, exit, outcome) {
                Answer::OutOfMemory => {
                    rung += 1;
                    progress.rung = rung;
                }
                Answer::Over(end) => return predictor_over(analysis, progress, end),
                Answer::Scores {
                    predictions,
                    peak_vram_bytes,
                } => {
                    progress.predicted = true;
                    stats.peak_vram = peak_vram_bytes;
                    stats.long_edge_px = Some(level.long_edge_px);
                    let photos = u32::try_from(images.len()).unwrap_or(u32::MAX);
                    self.blend_predictions(analysis, progress, predictions, stats, photos)
                        .await;
                    return Ok(());
                }
            }
        }
    }

    /// The map again with the predictions, over the sparse model when Preview blended one.
    async fn blend_predictions(
        &self,
        analysis: &mut FieldAnalysis,
        progress: &Progress,
        predictions: Vec<CellPrediction>,
        stats: StepStats,
        photos: u32,
    ) {
        let mut input = self.assess_input(progress);
        if progress.evidence {
            match self.parts.runner.model(&self.work_dir(analysis.id)) {
                Ok(model) => {
                    let narrowed = analysis.notes.contains(&AnalysisNote::OverBudgetNarrowed);
                    input.model = Some((model, narrowed.then(|| progress.chosen.clone())));
                }
                Err(error) => {
                    tracing::warn!(?error, "sparse model unreadable for the predictor blend");
                    note(analysis, AnalysisNote::PredictorFailed);
                    return;
                }
            }
        }
        input.predicted = Some(predictions);
        let Some(map) = blocking(move || input.run()).await else {
            note(analysis, AnalysisNote::PredictorFailed);
            return;
        };
        analysis.stages.push(StageRecord {
            stage: AnalysisStage::Predictor,
            build: None,
            elapsed_ms: stats.elapsed_ms,
            peak_ram_bytes: stats.peak_ram,
            peak_vram_bytes: stats.peak_vram,
            long_edge_px: stats.long_edge_px,
            photos,
        });
        analysis.quality_map = Some(map);
        self.save_with_map(analysis).await;
    }

    /// The request from sorties still held at the analysed generation, submitted, or none.
    async fn plan(
        &self,
        analysis: &mut FieldAnalysis,
        progress: &mut Progress,
    ) -> Result<(), Stop> {
        if self.is_released(analysis.id) || !self.still_held(analysis).await {
            return Err(End::Abandoned.into());
        }
        let map = analysis
            .quality_map
            .clone()
            .expect("Geometry ran before the plan");
        let stages: Vec<AnalysisStage> = analysis.stages.iter().map(|stage| stage.stage).collect();
        let key = group::group_key(&analysis.sorties);
        let id = group::request_id(
            &self.parts.gcs_id,
            &progress.plan.intent_digest,
            &key,
            Weights::v1().version,
            &stages,
            analysis.mode,
        );
        let request = match self.stored_request(id).await {
            Some(request) => Some(request),
            None => {
                let mut labels: Vec<String> = analysis.sorties.iter().map(group::label).collect();
                labels.sort();
                let header = RequestHeader {
                    id,
                    world: None,
                    capture: group::capture_id(&key),
                    round: progress.plan.round,
                    created_at: self.wall_ms(),
                    source: world_api::reshoot::RequestSource::GcsField {
                        gcs: self.parts.gcs_id.clone(),
                        sorties: labels,
                    },
                    basis: progress.plan.basis.clone(),
                };
                let budget = (self.parts.settings)().reshoot;
                let ground = progress
                    .ground
                    .clone()
                    .expect("the ground is read before the plan");
                let map = map.clone();
                let planned: Option<ReshootRequest> = blocking(move || {
                    plan_reshoot(&map, ground.as_ref(), &budget, &header, Weights::v1())
                })
                .await
                .flatten();
                planned.map(|mut request| {
                    request.analysis = stages.clone();
                    request
                })
            }
        };
        let Some(request) = request else {
            let short = map
                .cells
                .iter()
                .any(|cell| cell.score < Weights::v1().plan.target_below);
            note(
                analysis,
                if short {
                    AnalysisNote::NothingFitsBudget
                } else {
                    AnalysisNote::NoReshootNeeded
                },
            );
            self.finish(analysis, FieldState::Planned, None).await;
            return Ok(());
        };
        self.submit(analysis, request).await;
        Ok(())
    }

    /// The step's build: a throttled run always runs the CPU build.
    fn build_of(&self, analysis: &FieldAnalysis, progress: &Progress) -> ColmapBuild {
        match analysis.mode {
            FieldMode::Throttled => ColmapBuild::Cpu,
            FieldMode::Full => progress.build,
        }
    }

    fn step_of(
        &self,
        analysis: &FieldAnalysis,
        progress: &Progress,
        subcommand: SfmSubcommand,
        images: &[String],
    ) -> SfmStep {
        let build = self.build_of(analysis, progress);
        let resources = self.parts.machine.resources();
        let throttled = analysis.mode == FieldMode::Throttled;
        let device = match build {
            ColmapBuild::Cuda => &PreviewParams::v1().gpu,
            ColmapBuild::Cpu => &PreviewParams::v1().cpu,
        };
        let memory = if throttled {
            (resources.ram_bytes / 4).min(8 * GIB)
        } else {
            (resources.ram_bytes / 2).min(16 * GIB)
        };
        let work_dir = self.work_dir(analysis.id);
        SfmStep {
            subcommand,
            build,
            executable: self.parts.colmap.executable(build).to_owned(),
            project_ini: work_dir.join(PROJECT_INI),
            work_dir,
            images: images.to_vec(),
            threads: if throttled {
                (resources.cores / 2).max(1)
            } else {
                resources.cores.max(1)
            },
            use_gpu: !throttled && build == ColmapBuild::Cuda,
            priority: if throttled {
                Priority::BelowNormal
            } else {
                Priority::Normal
            },
            limits: Limits {
                memory_bytes: Some(memory),
                wall_time: Some(Duration::from_millis(self.remaining_ms(analysis, progress))),
            },
            long_edge_px: device.long_edge_px,
            match_neighbors: device.match_neighbors,
        }
    }

    /// Runs one step to its end, again on the CPU build when the CUDA build fails to start or
    /// when a full manual run is throttled midway. `None` when no budget is left or a step cannot
    /// start; an auto run's block or a release stops the run. The guard is asked before every
    /// child starts, as a vehicle may arm after the last poll of the step before.
    async fn extract(
        &self,
        analysis: &mut FieldAnalysis,
        progress: &mut Progress,
        subcommand: SfmSubcommand,
        images: &[String],
    ) -> Result<Option<StepExit>, Stop> {
        loop {
            self.gate(analysis).await?;
            if self.remaining_ms(analysis, progress) == 0 {
                return Ok(Some(StepExit::TimedOut));
            }
            let step = self.step_of(analysis, progress, subcommand, images);
            let (build, long_edge_px) = (step.build, step.long_edge_px);
            let started = self.mono_ms();
            let ran = self
                .step(analysis, &mut progress.stats, Child::Sfm(step))
                .await;
            let elapsed = self.mono_ms().saturating_sub(started);
            progress.active_ms += elapsed;
            progress.stats.elapsed_ms += elapsed;
            match ran {
                Ran::Released => return Err(End::Abandoned.into()),
                Ran::Blocked(blockers) => match analysis.trigger {
                    FieldTrigger::Auto => return Err(Stop::Deferred(blockers)),
                    FieldTrigger::Manual => {
                        self.throttle(analysis, &blockers).await;
                    }
                },
                Ran::StartFailed if build == ColmapBuild::Cuda => {
                    note(analysis, AnalysisNote::CudaUnavailable);
                    progress.build = ColmapBuild::Cpu;
                }
                Ran::StartFailed => return Ok(None),
                Ran::Exit(StepExit::Failed { .. })
                    if build == ColmapBuild::Cuda
                        && subcommand == SfmSubcommand::FeatureExtractor
                        && self
                            .parts
                            .runner
                            .extracted(&self.work_dir(analysis.id))
                            .unwrap_or(0)
                            == 0 =>
                {
                    note(analysis, AnalysisNote::CudaUnavailable);
                    progress.build = ColmapBuild::Cpu;
                }
                Ran::Exit(exit) => {
                    progress.stats.build = Some(build);
                    if subcommand == SfmSubcommand::FeatureExtractor {
                        progress.stats.long_edge_px = Some(long_edge_px);
                    }
                    return Ok(Some(exit));
                }
            }
        }
    }

    /// One child under the poll: sampled, and for an auto or a full manual run, the guard asked.
    async fn step(&self, analysis: &FieldAnalysis, stats: &mut StepStats, child: Child) -> Ran {
        let vram = match &child {
            Child::Sfm(step) => {
                if let Err(error) = colmap::write_step_files(step, self.archive_root()) {
                    tracing::warn!(%error, "COLMAP step files not written");
                    return Ran::StartFailed;
                }
                step.build == ColmapBuild::Cuda
            }
            // The helper reports its own peak.
            Child::Predictor(_) => false,
        };
        let (kill_tx, mut kill_rx) = mpsc::channel::<oneshot::Sender<()>>(1);
        let mut child = match self.start_child(analysis.id, child, kill_tx) {
            Ok(child) => child,
            Err(started) => return started,
        };
        let pid = child.id();
        self.sample(pid, vram, stats);
        let guarded = analysis.trigger == FieldTrigger::Auto || analysis.mode == FieldMode::Full;
        let ran = {
            let mut wait = child.wait();
            loop {
                tokio::select! {
                    biased;
                    exit = &mut wait => break Ok(exit),
                    ack = kill_rx.recv() => break Err(Ok(ack)),
                    () = tokio::time::sleep(GUARD_POLL) => {
                        self.sample(pid, vram, stats);
                        if guarded {
                            let blockers = match analysis.trigger {
                                FieldTrigger::Auto => self.auto_blockers(),
                                FieldTrigger::Manual => self.manual_blockers(),
                            };
                            if !blockers.is_empty() {
                                break Err(Err(blockers));
                            }
                        }
                    }
                }
            }
        };
        let ran = match ran {
            Ok(exit) => Ran::Exit(exit),
            Err(Ok(ack)) => {
                child.kill().await;
                if let Some(ack) = ack {
                    let _ = ack.send(());
                }
                Ran::Released
            }
            Err(Err(blockers)) => {
                child.kill().await;
                Ran::Blocked(blockers)
            }
        };
        self.end_child(analysis.id);
        drop(child);
        // A release that came while the child ended still waits for this answer.
        while let Ok(ack) = kill_rx.try_recv() {
            let _ = ack.send(());
        }
        ran
    }

    /// Starts the step's child unless a deletion released the run, under the one lock a release
    /// takes, so no child starts on a released sortie.
    fn start_child(
        &self,
        analysis: i64,
        child: Child,
        kill: mpsc::Sender<oneshot::Sender<()>>,
    ) -> Result<Box<dyn super::SfmChild>, Ran> {
        let mut live = self.lock_live();
        if live.released.contains(&analysis) {
            return Err(Ran::Released);
        }
        let started = match child {
            Child::Sfm(step) => self.parts.runner.start(step),
            Child::Predictor(step) => match &self.parts.predictor {
                Some(predictor) => predictor.start(step),
                None => Err(super::SfmStartError::NotAllowed),
            },
        };
        match started {
            Ok(child) => {
                live.child = Some(super::Running { analysis, kill });
                Ok(child)
            }
            Err(error) => {
                tracing::warn!(?error, "step did not start");
                Err(Ran::StartFailed)
            }
        }
    }

    fn end_child(&self, analysis: i64) {
        let mut live = self.lock_live();
        if live
            .child
            .as_ref()
            .is_some_and(|running| running.analysis == analysis)
        {
            live.child = None;
        }
    }

    fn sample(&self, pid: Option<u32>, vram: bool, stats: &mut StepStats) {
        let Some(pid) = pid else {
            return;
        };
        let sample = self.parts.machine.sample(pid);
        stats.peak_ram = Some(stats.peak_ram.unwrap_or(0).max(sample.rss_bytes));
        if vram && let Some(used) = sample.vram_used_bytes {
            stats.peak_vram = Some(stats.peak_vram.unwrap_or(0).max(used));
        }
    }
}
