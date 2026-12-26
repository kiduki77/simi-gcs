//! G6-21 GPU rows P16 and P22 of `designs/G6-21.md`, run on the sim PC with
//! `cargo test -p simi-predictor --test gpu -- --include-ignored`. A missing GPU, model or photo
//! fails; nothing skips.
//!
//! - `SIMI_PREDICTOR_MODELS` names the directory of the exported `backbone.onnx`, `dino.onnx`
//!   and `head.onnx`, whose sha256s `predictor@1.toml` pins.
//! - `SIMI_PISTACHIO_ROOT` names the archive root holding the 16 `public_pistachio_oblique`
//!   photos at the paths of `export/reference/pistachio_request.json`.
//! - `ORT_DYLIB_PATH` names the pinned ONNX Runtime GPU library when it is not on the path.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use capture_quality::{
    PredictorOutcome, PredictorParams, PredictorRequest, PredictorResult, RegionError,
};
use sha2::{Digest, Sha256};

const REQUEST: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/export/reference/pistachio_request.json"
);
/// The PyTorch pipeline's raw errors on the CPU in fp32, per region of the request.
const REFERENCE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/export/reference/pistachio_errors.json"
);
const MODELS: [&str; 3] = ["backbone.onnx", "dino.onnx", "head.onnx"];
/// fp16 drift after the score map, per region.
const MAX_SCORE_DIFF: f64 = 0.05;
/// P16 after amendment A5: fp16 drift may push a few regions past
/// `MAX_SCORE_DIFF` or across a scoring threshold, but no more than this share.
const MAX_OFF_SHARE: f64 = 0.02;
/// No region may move further than this, so a gross port defect still fails.
const MAX_SCORE_DIFF_ANY: f64 = 0.25;
const MAX_MEAN_SCORE_DIFF: f64 = 0.01;
const MIN_COMPARED: usize = 100;
const MIN_SPEARMAN: f64 = 0.95;

fn env_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(
        std::env::var_os(name).unwrap_or_else(|| panic!("{name} names a directory; see gpu.rs")),
    );
    assert!(dir.is_dir(), "{name}: {} is a directory", dir.display());
    dir
}

fn sha_hex(path: &Path) -> String {
    let bytes = std::fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The exported models, checked against the pins.
fn pinned_models() -> PathBuf {
    let models = env_dir("SIMI_PREDICTOR_MODELS");
    let pins = &PredictorParams::v1().models;
    for (name, pin) in MODELS.iter().zip([&pins.backbone, &pins.dino, &pins.head]) {
        assert_eq!(
            &sha_hex(&models.join(name)),
            pin,
            "{name} is the pinned export"
        );
    }
    models
}

fn ranks(values: &[f64]) -> Vec<f64> {
    let mut order: Vec<usize> = (0..values.len()).collect();
    order.sort_by(|a, b| values[*a].total_cmp(&values[*b]));
    let mut ranks = vec![0.0; values.len()];
    let mut i = 0;
    while i < order.len() {
        let mut j = i;
        while j + 1 < order.len() && values[order[j + 1]] == values[order[i]] {
            j += 1;
        }
        let rank = (i + j) as f64 / 2.0;
        for k in &order[i..=j] {
            ranks[*k] = rank;
        }
        i = j + 1;
    }
    ranks
}

fn spearman(a: &[f64], b: &[f64]) -> f64 {
    let (ra, rb) = (ranks(a), ranks(b));
    let n = ra.len() as f64;
    let (ma, mb) = (ra.iter().sum::<f64>() / n, rb.iter().sum::<f64>() / n);
    let cov: f64 = ra.iter().zip(&rb).map(|(x, y)| (x - ma) * (y - mb)).sum();
    let va: f64 = ra.iter().map(|x| (x - ma).powi(2)).sum();
    let vb: f64 = rb.iter().map(|y| (y - mb).powi(2)).sum();
    cov / (va * vb).sqrt()
}

#[test]
#[ignore = "needs the sim PC GPU, SIMI_PREDICTOR_MODELS and SIMI_PISTACHIO_ROOT"]
fn onnx_export_matches_pytorch_scores() {
    let models = pinned_models();
    let archive = env_dir("SIMI_PISTACHIO_ROOT");
    let request: PredictorRequest =
        serde_json::from_slice(&std::fs::read(REQUEST).unwrap()).unwrap();
    assert_eq!(request.images.len(), 16, "the 16-photo pistachio subset");
    let table = PredictorParams::v1();
    assert_eq!(request.models, table.models);
    let reference: Vec<RegionError> =
        serde_json::from_slice(&std::fs::read(REFERENCE).unwrap()).unwrap();

    let work = tempfile::TempDir::new().unwrap();
    std::fs::write(
        work.path().join("request.json"),
        serde_json::to_vec(&request).unwrap(),
    )
    .unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_simi-predictor"))
        .arg("--dir")
        .arg(work.path())
        .arg("--archive-root")
        .arg(&archive)
        .arg("--models")
        .arg(&models)
        .status()
        .unwrap();
    let outcome: PredictorOutcome =
        serde_json::from_slice(&std::fs::read(work.path().join("outcome.json")).unwrap()).unwrap();
    assert!(status.success(), "exit {status}: {:?}", outcome.result);
    let PredictorResult::Ok { regions, .. } = outcome.result else {
        panic!("{:?}", outcome.result);
    };

    let score = |e: f64| {
        let map = table.score_map;
        ((map.e_bad - e) / (map.e_bad - map.e_good)).clamp(0.0, 1.0)
    };
    let onnx: HashMap<u32, Option<f64>> = regions.iter().map(|r| (r.id, r.error)).collect();
    assert_eq!(onnx.len(), reference.len(), "every region once");
    let (mut ours, mut theirs) = (Vec::new(), Vec::new());
    let (mut off, mut diff_sum) = (Vec::new(), 0.0);
    for want in &reference {
        let got = onnx
            .get(&want.id)
            .unwrap_or_else(|| panic!("region {} missing", want.id));
        match (got, want.error) {
            (Some(got), Some(want_e)) => {
                let (a, b) = (score(*got), score(want_e));
                let diff = (a - b).abs();
                assert!(
                    diff <= MAX_SCORE_DIFF_ANY,
                    "region {}: ONNX {a}, PyTorch {b}",
                    want.id
                );
                if diff > MAX_SCORE_DIFF {
                    off.push(format!("region {}: ONNX {a}, PyTorch {b}", want.id));
                }
                diff_sum += diff;
                ours.push(*got);
                theirs.push(want_e);
            }
            (None, None) => {}
            (got, want_e) => off.push(format!(
                "region {}: ONNX {got:?}, PyTorch {want_e:?}",
                want.id
            )),
        }
    }
    let share = off.len() as f64 / reference.len() as f64;
    assert!(share <= MAX_OFF_SHARE, "{share} of regions off: {off:#?}");
    assert!(
        ours.len() >= MIN_COMPARED,
        "{} regions compared",
        ours.len()
    );
    let mean = diff_sum / ours.len() as f64;
    assert!(mean <= MAX_MEAN_SCORE_DIFF, "mean score diff {mean}");
    let rho = spearman(&ours, &theirs);
    assert!(rho >= MIN_SPEARMAN, "Spearman {rho}");
}

#[test]
#[ignore = "needs the sim PC GPU and SIMI_PREDICTOR_MODELS"]
fn models_load_with_cpu_fallback_disabled() {
    let models = pinned_models();
    let table = PredictorParams::v1();
    // 5472 x 3648 pistachio photos: the long edge is the width.
    for level in &table.levels {
        let width = i64::from(level.long_edge_px / 14 * 14);
        let height = i64::from(level.long_edge_px * 3648 / 5472 / 14 * 14);
        let views = i64::from(level.views_per_chunk);
        let dims: [(&str, &[(&str, i64)]); 3] = [
            (
                "dino.onnx",
                &[("views", views), ("height", height), ("width", width)],
            ),
            (
                "backbone.onnx",
                &[
                    ("views", views),
                    ("rows", height / 14),
                    ("columns", width / 14),
                ],
            ),
            (
                "head.onnx",
                &[
                    ("regions", 7),
                    ("views", i64::from(table.max_views_per_region)),
                ],
            ),
        ];
        for (name, dims) in dims {
            if let Err(error) = simi_predictor::session::cuda_session(&models.join(name), dims) {
                panic!(
                    "{name} at {} px does not load on CUDA alone: {error}",
                    level.long_edge_px
                );
            }
        }
    }
    assert!(
        simi_predictor::session::cuda_session(&models.join("backbone.onnx"), &[]).is_err(),
        "without the dimensions the shape nodes need the CPU, and the fallback is off"
    );
}
