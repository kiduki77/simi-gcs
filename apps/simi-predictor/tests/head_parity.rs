//! G6-21 row P15 of `designs/G6-21.md`: the committed `head.onnx` on OpenFlyScan's
//! `expo_west_sample_inputs` reproduces the PyTorch head's raw errors.
//!
//! The fixture is the eight Expo West regions upstream ships (Apache-2.0), converted to JSON by
//! `export/`, with `total`, the scores of `expo_west_sample_scores.npy`. The test builds its own
//! CPU session; the crate itself has only the CUDA constructor. `predictor.yml` sets
//! `ORT_DYLIB_PATH` to a CPU ONNX Runtime on ubuntu.

use ort::session::Session;
use ort::value::Tensor;
use serde::Deserialize;
use simi_predictor::head::{HEAD_OUTPUT, HeadInputs, RegionFeatures};

const HEAD: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/models/head.onnx");
const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/expo_west.json");
/// Same fp32 math on the CPU.
const TOLERANCE: f32 = 1e-4;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    /// The padded view count of the upstream arrays.
    views: usize,
    regions: Vec<RegionFeatures>,
    /// PyTorch's raw error per region, in order.
    total: Vec<f32>,
}

#[test]
fn head_onnx_matches_pytorch_scores() {
    let fixture: Fixture = serde_json::from_slice(
        &std::fs::read(FIXTURE).unwrap_or_else(|error| panic!("{FIXTURE}: {error}")),
    )
    .unwrap();
    assert_eq!(fixture.regions.len(), 8, "eight Expo West regions");
    assert_eq!(fixture.total.len(), fixture.regions.len());
    let inputs = HeadInputs::pad(&fixture.regions, fixture.views).unwrap();
    assert_eq!(inputs.view_mask.dim(), (8, fixture.views));
    for (n, region) in fixture.regions.iter().enumerate() {
        let real = inputs.view_mask.row(n).iter().filter(|real| **real).count();
        assert_eq!(
            real,
            region.views.len(),
            "region {n}: one mask bit per view"
        );
    }

    let environment = ort::init().build().unwrap();
    let mut builder = Session::builder(&environment).unwrap();
    let mut session = builder.commit_from_file(HEAD).unwrap();
    let outputs = session
        .run(ort::inputs! {
            "point_features" => Tensor::from_array(inputs.point_features.clone()).unwrap(),
            "confidence_features" => Tensor::from_array(inputs.confidence_features.clone()).unwrap(),
            "dino_features" => Tensor::from_array(inputs.dino_features.clone()).unwrap(),
            "pose_geometry_features" => Tensor::from_array(inputs.pose_geometry_features.clone()).unwrap(),
            "quality_geometry_features" => Tensor::from_array(inputs.quality_geometry_features.clone()).unwrap(),
            "rgb_stats" => Tensor::from_array(inputs.rgb_stats.clone()).unwrap(),
            "query_features" => Tensor::from_array(inputs.query_features.clone()).unwrap(),
            "view_mask" => Tensor::from_array(inputs.view_mask.clone()).unwrap(),
        })
        .unwrap();
    let total = outputs[HEAD_OUTPUT].try_extract_array::<f32>().unwrap();
    let got: Vec<f32> = total.iter().copied().collect();
    assert_eq!(got.len(), fixture.total.len());
    for (n, (got, want)) in got.iter().zip(&fixture.total).enumerate() {
        assert!(
            (got - want).abs() <= TOLERANCE,
            "region {n}: ONNX {got}, PyTorch {want}"
        );
    }
}
