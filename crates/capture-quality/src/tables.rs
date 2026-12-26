//! The crate's data tables. Changing a value means a new file with the next version.

use std::sync::LazyLock;

use serde::Deserialize;

const WEIGHTS_V1: &str = include_str!("../weights@1.toml");
const PREVIEW_V1: &str = include_str!("../preview@1.toml");
const PREDICTOR_V1: &str = include_str!("../predictor@1.toml");

static WEIGHTS: LazyLock<Weights> =
    LazyLock::new(|| toml::from_str(WEIGHTS_V1).expect("weights@1.toml parses"));
static PREVIEW: LazyLock<PreviewParams> =
    LazyLock::new(|| toml::from_str(PREVIEW_V1).expect("preview@1.toml parses"));
static PREDICTOR: LazyLock<PredictorParams> =
    LazyLock::new(|| toml::from_str(PREDICTOR_V1).expect("predictor@1.toml parses"));

/// `weights@1.toml`: how cells are scored and how a reshoot is chosen.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Weights {
    pub version: u32,
    pub photos: PhotoWeights,
    pub grid: GridWeights,
    pub geometry: GeometryWeights,
    pub sfm: SfmWeights,
    pub score: ScoreWeights,
    pub plan: PlanWeights,
}

impl Weights {
    pub fn v1() -> &'static Weights {
        &WEIGHTS
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhotoWeights {
    pub min_overall: f32,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GridWeights {
    pub cells_across: u32,
    pub min_cell_m: f64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeometryWeights {
    pub max_gsd_ratio: f64,
    pub max_incidence_deg: f64,
    pub stereo_pairs_full: u32,
    pub spread_full_deg: f64,
    pub gsd_tolerance: f64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SfmWeights {
    pub radius_m: f64,
    pub reprojection_good_px: f64,
    pub reprojection_bad_px: f64,
    pub points_per_m2_full: f64,
    pub depth_good_ratio: f64,
    pub depth_bad_ratio: f64,
    pub min_sigma_px: f64,
    pub max_alignment_rms_m: f64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScoreWeights {
    pub views: f64,
    pub stereo: f64,
    pub gsd: f64,
    pub spread: f64,
    pub reprojection: f64,
    pub points: f64,
    pub depth: f64,
    pub predictor: f64,
    pub predicted_low: f64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanWeights {
    pub target_below: f64,
    pub max_place_m: f64,
    pub min_new_views: u8,
    pub min_cover: f64,
    pub oblique_pitch_deg: f64,
}

/// `preview@1.toml`: Preview registration on the field GCS (G6-20) and Studio's Preview mode
/// (S2-17).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewParams {
    pub version: u32,
    pub time_budget_s: u32,
    pub gpu: PreviewDevice,
    pub cpu: PreviewDevice,
}

impl PreviewParams {
    pub fn v1() -> &'static PreviewParams {
        &PREVIEW
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewDevice {
    pub long_edge_px: u32,
    pub match_neighbors: u32,
}

/// `predictor@1.toml`: the OpenFlyScan predictor's resolution ladder, how its raw error maps to
/// a cell score, the model pins, and the request caps (G6-21). The field runner and Studio read
/// it; it is the one place the model pins live.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PredictorParams {
    pub version: u32,
    /// Largest first.
    pub levels: Vec<crate::PredictorLevel>,
    pub score_map: ScoreMap,
    pub models: crate::ModelPins,
    pub max_regions: u32,
    pub max_views_per_region: u32,
}

impl PredictorParams {
    pub fn v1() -> &'static PredictorParams {
        &PREDICTOR
    }
}

/// `score = clamp((e_bad - e) / (e_bad - e_good), 0, 1)` for a raw error `e`.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScoreMap {
    pub e_good: f64,
    pub e_bad: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_parse_with_their_version() {
        assert_eq!(Weights::v1().version, 1);
        let preview = PreviewParams::v1();
        assert_eq!(preview.version, 1);
        assert!(preview.cpu.long_edge_px < preview.gpu.long_edge_px);
        let predictor = PredictorParams::v1();
        assert_eq!(predictor.version, 1);
        assert!(!predictor.levels.is_empty());
        assert!(
            predictor
                .levels
                .windows(2)
                .all(|pair| pair[0].long_edge_px > pair[1].long_edge_px
                    && pair[0].vram_bytes >= pair[1].vram_bytes),
            "largest first"
        );
        let pins = &predictor.models;
        for pin in [&pins.backbone, &pins.dino, &pins.head] {
            assert!(pin.len() == 64 && pin.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        }
        assert!(predictor.score_map.e_good < predictor.score_map.e_bad);
    }
}
