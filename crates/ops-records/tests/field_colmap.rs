//! G6-20 on the pinned CPU COLMAP: the product's `ColmapRunner` (each subcommand's
//! `project.ini`, the pose priors, the keypoint count, the `sparse/0` model and its image names)
//! registers rendered nadir photos of a textured ground on a machine with no GPU.
//!
//! `field-analysis.yml` runs these on Windows with `SIMI_COLMAP_CPU` naming the `bin/colmap.exe`
//! of the release the pin file names. The analysis runs on tokio's paused clock up to the Preview
//! registration, then on the real clock, so the budget is spent in real seconds.

mod field_support;
mod support;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use capture_quality::SparseModel;
use field_support::*;
use ops_records::field_analysis::{
    AnalysisNote, ColmapBuild, ColmapInstall, ColmapPin, ColmapRunner, FieldAnalysis, FieldState,
    PosePrior, SfmChild, SfmReadError, SfmRunner, SfmStartError, SfmStep,
};
use simi_store::rusqlite::Connection;
use support::captures::{ARMED_FC, Exif, S, jpeg};
use world_api::reshoot::AnalysisStage;

const S1: &str = "3-20261208T101500Z";
const DIGEST: &str = "intent-a";
const PIN: &str = include_str!("../../../deploy/windows/colmap.version");
const WIDTH: usize = 640;
const HEIGHT: usize = 480;
/// COLMAP's first guess for a photo with no focal length in its EXIF: 1.2 times the long edge.
const FOCAL_PX: f64 = 1.2 * WIDTH as f64;

/// The pinned CPU build, checked against the pin file. The analyser checks both builds before a
/// run; this machine has no GPU, so the CUDA slot holds the CPU build and never runs.
fn pinned_cpu_build() -> ColmapInstall {
    let exe = PathBuf::from(
        std::env::var_os("SIMI_COLMAP_CPU")
            .expect("SIMI_COLMAP_CPU names the pinned CPU build's bin/colmap.exe"),
    );
    let pin = ColmapPin::parse(PIN).unwrap();
    assert_eq!(
        sha_hex(&std::fs::read(&exe).unwrap()),
        pin.cpu_sha256,
        "{} is the pinned CPU build",
        exe.display()
    );
    ColmapInstall {
        cuda_executable: exe.clone(),
        cpu_executable: exe,
        pin: ColmapPin {
            version: pin.version,
            cuda_sha256: pin.cpu_sha256.clone(),
            cpu_sha256: pin.cpu_sha256,
        },
    }
}

/// What the product's runner read back after the mapper.
#[derive(Debug, Default, Clone)]
struct Read {
    /// `ColmapRunner::extracted`: photos with keypoints in the database.
    extracted: u32,
    pose_priors: u32,
    /// Keypoints per photo in the database.
    keypoints_mean: f64,
    /// `ColmapRunner::model`: the image names of `sparse/0`.
    registered: Vec<String>,
}

/// The product's runner, with every step it started and what it read after the mapper, each
/// with when.
#[derive(Default)]
struct Recorded {
    steps: Mutex<Vec<(SfmStep, Instant)>>,
    read: Mutex<Option<(Read, Instant)>>,
}

impl SfmRunner for Recorded {
    fn start(&self, step: SfmStep) -> Result<Box<dyn SfmChild>, SfmStartError> {
        self.steps
            .lock()
            .unwrap()
            .push((step.clone(), Instant::now()));
        ColmapRunner.start(step)
    }

    fn extracted(&self, work_dir: &Path) -> Result<u32, SfmReadError> {
        ColmapRunner.extracted(work_dir)
    }

    fn model(&self, work_dir: &Path) -> Result<SparseModel, SfmReadError> {
        let model = ColmapRunner.model(work_dir);
        if let Ok(found) = &model {
            let database = Connection::open(work_dir.join("database.db")).unwrap();
            let pose_priors: u32 = database
                .query_row("SELECT COUNT(*) FROM pose_priors", [], |row| row.get(0))
                .unwrap();
            let keypoints_mean: f64 = database
                .query_row("SELECT AVG(rows) FROM keypoints", [], |row| row.get(0))
                .unwrap();
            let read = Read {
                extracted: ColmapRunner.extracted(work_dir).unwrap(),
                pose_priors,
                keypoints_mean,
                registered: found
                    .images
                    .iter()
                    .map(|image| image.name.clone())
                    .collect(),
            };
            *self.read.lock().unwrap() = Some((read, Instant::now()));
        }
        model
    }

    fn write_priors(&self, work_dir: &Path, priors: &[PosePrior]) -> Result<(), SfmReadError> {
        ColmapRunner.write_priors(work_dir, priors)
    }
}

fn lattice(ix: i64, iy: i64, octave: u64) -> f64 {
    let mut h = (ix as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ (iy as u64).wrapping_mul(0xc2b2_ae3d_27d4_eb4f)
        ^ octave.wrapping_mul(0x1656_67b1_9e37_79f9);
    h ^= h >> 29;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 32;
    (h >> 11) as f64 / (1u64 << 53) as f64
}

fn value_noise(x: f64, y: f64, cell_m: f64, octave: u64) -> f64 {
    let (fx, fy) = (x / cell_m, y / cell_m);
    let (ix, iy) = (fx.floor(), fy.floor());
    let smooth = |t: f64| t * t * (3.0 - 2.0 * t);
    let (tx, ty) = (smooth(fx - ix), smooth(fy - iy));
    let (ix, iy) = (ix as i64, iy as i64);
    let lerp = |a: f64, b: f64, t: f64| a + (b - a) * t;
    lerp(
        lerp(lattice(ix, iy, octave), lattice(ix + 1, iy, octave), tx),
        lerp(
            lattice(ix, iy + 1, octave),
            lattice(ix + 1, iy + 1, octave),
            tx,
        ),
        ty,
    )
}

/// The ground's brightness `x` metres east and `y` metres north of the site's corner: blobs from
/// 0.35 m to 5.6 m, a few pixels to a few tens of pixels at 50 m.
fn ground(x: f64, y: f64) -> u8 {
    let (mut sum, mut weights) = (0.0, 0.0);
    for (octave, cell_m) in [0.35, 0.7, 1.4, 2.8, 5.6].into_iter().enumerate() {
        let weight = f64::sqrt(cell_m);
        sum += weight * value_noise(x, y, cell_m, octave as u64);
        weights += weight;
    }
    let stretched = (sum / weights - 0.5) * 3.0 + 0.5;
    (stretched.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// A nadir photo from `AGL_M` over `(x, y)`, its top to the north, or to the south when
/// `southbound`. A featureless photo is one flat grey.
fn render(x: f64, y: f64, southbound: bool, featureless: bool) -> Vec<u8> {
    let mut pixels = vec![128u8; WIDTH * HEIGHT];
    if !featureless {
        let metres = AGL_M / FOCAL_PX;
        let flip = if southbound { -1.0 } else { 1.0 };
        for v in 0..HEIGHT {
            for u in 0..WIDTH {
                let right = (u as f64 + 0.5 - WIDTH as f64 / 2.0) * metres;
                let down = (v as f64 + 0.5 - HEIGHT as f64 / 2.0) * metres;
                pixels[v * WIDTH + u] = ground(x + flip * right, y - flip * down);
            }
        }
    }
    let mut encoded = Vec::new();
    jpeg_encoder::Encoder::new(&mut encoded, 92)
        .encode(
            &pixels,
            WIDTH as u16,
            HEIGHT as u16,
            jpeg_encoder::ColorType::Luma,
        )
        .unwrap();
    // The rig's EXIF segment, then the encoded image after its own start marker.
    let mut photo = jpeg(&Exif::exposure_only());
    photo.truncate(photo.len() - 2);
    photo.extend_from_slice(&encoded[2..]);
    photo
}

/// One planned photo: where, and whether it shows the ground.
struct Shot {
    x: f64,
    y: f64,
    southbound: bool,
    featureless: bool,
}

/// The sortie of `shots` in order, every photo rendered, 4 s apart.
fn flight(shots: &[Shot]) -> Flight {
    let photos: Vec<Photo> = shots
        .iter()
        .enumerate()
        .map(|(i, shot)| Photo {
            path: format!("photos/{:04}.jpg", i + 1),
            seq: i as u32 + 1,
            fc: ARMED_FC + 5 * S + i as u64 * 4 * S,
            x: shot.x,
            y: shot.y,
        })
        .collect();
    let paths: Vec<String> = photos.iter().map(|photo| photo.path.clone()).collect();
    let mut flight = Flight::world(S1, 0, photos);
    for (path, shot) in paths.iter().zip(shots) {
        let file = flight.files.get_mut(path).unwrap();
        assert_eq!(file.0, "capture");
        file.1 = render(shot.x, shot.y, shot.southbound, shot.featureless);
    }
    flight
}

/// Lines north and south, `per_line` photos each, `spacing_m` apart along a line.
fn lines(xs: &[f64], per_line: usize, y0: f64, spacing_m: f64) -> Vec<Shot> {
    let mut shots = Vec::new();
    for (n, &x) in xs.iter().enumerate() {
        let southbound = n % 2 == 1;
        for k in 0..per_line {
            let k = if southbound { per_line - 1 - k } else { k };
            shots.push(Shot {
                x,
                y: y0 + k as f64 * spacing_m,
                southbound,
                featureless: false,
            });
        }
    }
    shots
}

/// Flies `flight` and runs its auto analysis to its end, on the real clock from the Preview
/// registration on. Answers the analysis and the real seconds the registration and the rest took.
async fn analysed(field: &Field, flight: &Flight) -> (FieldAnalysis, Duration) {
    let preview = field.holds().hold(FieldState::PreviewSfm);
    field.fly(flight, capture_plan(DIGEST)).await;
    tokio::select! {
        () = preview.reached() => {}
        done = field.until_done(S1) => panic!("no Preview registration: {done:?}"),
    }
    let started = Instant::now();
    tokio::time::resume();
    preview.release();
    let done = field.until_done(S1).await;
    (done, started.elapsed())
}

const FAILURES: [AnalysisNote; 9] = [
    AnalysisNote::SfmTimedOut,
    AnalysisNote::SfmOverMemory,
    AnalysisNote::SfmFailed,
    AnalysisNote::SfmNoModel,
    AnalysisNote::OverBudgetGeometryOnly,
    AnalysisNote::OverBudgetNarrowed,
    AnalysisNote::ColmapMissing,
    AnalysisNote::ColmapMismatch,
    AnalysisNote::ColmapSchemaUnknown,
];

#[tokio::test(start_paused = true)]
#[ignore = "needs the pinned CPU COLMAP in SIMI_COLMAP_CPU; field-analysis.yml runs it"]
async fn cpu_only_analysis_completes_within_budget() {
    let install = pinned_cpu_build();
    let colmap = Arc::new(Recorded::default());
    let field = field_with_runner(None, |pinned| *pinned = install, colmap.clone()).await;
    // Eight lines of 16 photos over the site; the sixth leaves out 60 m, so 120 photos.
    let xs: Vec<f64> = (0..8).map(|n| -5.0 + 18.5 * f64::from(n)).collect();
    let gap = 16 * 5 + 6..16 * 5 + 14;
    let shots: Vec<Shot> = lines(&xs, 16, -10.0, 7.5)
        .into_iter()
        .enumerate()
        .filter(|(n, _)| !gap.contains(n))
        .map(|(_, shot)| shot)
        .collect();
    assert_eq!(shots.len(), 120);
    let s1 = flight(&shots);

    let (done, took) = analysed(&field, &s1).await;
    println!("{} photos analysed in {took:?}: {done:?}", shots.len());
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    assert!(
        took <= Duration::from_secs(u64::from(done.budget_s)),
        "{took:?} is within the {} s budget",
        done.budget_s
    );
    let stages: Vec<AnalysisStage> = done.stages.iter().map(|stage| stage.stage).collect();
    assert_eq!(
        stages,
        [AnalysisStage::Geometry, AnalysisStage::PreviewSfm],
        "Geometry, then the Preview registration; no predictor without a GPU"
    );
    let preview = &done.stages[1];
    assert_eq!(preview.build, Some(ColmapBuild::Cpu));
    assert_eq!(preview.long_edge_px, Some(1000));
    assert_eq!(preview.photos, 120, "every photo fits the budget");
    for failure in FAILURES {
        assert!(!done.notes.contains(&failure), "{:?}", done.notes);
    }
    assert!(done.notes.contains(&AnalysisNote::PredictorUnavailable));
    assert!(
        done.quality_map
            .as_ref()
            .is_some_and(|map| map.stages.contains(&AnalysisStage::PreviewSfm))
    );
    assert!(
        done.request.is_some() || done.notes.contains(&AnalysisNote::NoReshootNeeded),
        "the run ends with a request or says none is needed: {:?}",
        done.notes
    );

    let steps = colmap.steps.lock().unwrap().clone();
    let (read, mapped) = colmap
        .read
        .lock()
        .unwrap()
        .clone()
        .expect("the mapper's model was read");
    let ends = steps.iter().skip(1).map(|(_, at)| *at).chain([mapped]);
    for ((step, started), ended) in steps.iter().zip(ends) {
        println!(
            "{:?} of {} photos took {:?}",
            step.subcommand,
            step.images.len(),
            ended - *started
        );
    }
    println!("{read:?}");
    assert!(
        steps
            .iter()
            .all(|(step, _)| step.build == ColmapBuild::Cpu && !step.use_gpu),
        "the CPU build only: {steps:?}"
    );
    assert_eq!(read.extracted, 120, "every photo has keypoints");
    assert_eq!(read.pose_priors, 120, "every photo has its pose prior");
    assert!(
        read.keypoints_mean >= 1000.0,
        "the rendered ground gives SIFT features: {} a photo",
        read.keypoints_mean
    );
    let images: HashSet<String> = s1.images().into_iter().collect();
    assert!(
        read.registered.iter().all(|name| images.contains(name)),
        "the model names the photos as the analyser does: {:?}",
        read.registered
    );
    assert!(
        read.registered.len() >= 60,
        "most photos register: {} of 120",
        read.registered.len()
    );
}

#[tokio::test(start_paused = true)]
#[ignore = "needs the pinned CPU COLMAP in SIMI_COLMAP_CPU; field-analysis.yml runs it"]
async fn images_bin_lists_registered_only() {
    let install = pinned_cpu_build();
    let colmap = Arc::new(Recorded::default());
    let field = field_with_runner(None, |pinned| *pinned = install, colmap.clone()).await;
    // Three lines of five photos over the middle of the site, then three flat grey photos among
    // them that COLMAP can never register.
    let mut shots = lines(&[30.0, 48.5, 67.0], 5, 30.0, 7.5);
    for y in [37.5, 45.0, 52.5] {
        shots.push(Shot {
            x: 48.5,
            y,
            southbound: false,
            featureless: true,
        });
    }
    let s1 = flight(&shots);
    let grey: HashSet<String> = s1.images()[15..].iter().cloned().collect();
    let textured: HashSet<String> = s1.images()[..15].iter().cloned().collect();

    let (done, _) = analysed(&field, &s1).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    let (read, _) = colmap
        .read
        .lock()
        .unwrap()
        .clone()
        .expect("the mapper's model was read");
    println!("{read:?}");
    assert_eq!(
        read.extracted, 15,
        "a grey photo is in the database without keypoints"
    );
    assert!(!read.registered.is_empty());
    for name in &read.registered {
        assert!(!grey.contains(name), "{name} cannot register");
        assert!(textured.contains(name), "{name} is a photo of the run");
    }
    assert!(
        done.stages
            .iter()
            .any(|stage| stage.stage == AnalysisStage::PreviewSfm)
    );
}
