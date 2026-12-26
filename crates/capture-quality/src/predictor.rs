use record_api::capture::{CaptureRecord, ImageRef};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use world_api::reshoot::GeoPoint;

/// A learned judgment of how well the ground will reconstruct. G6-21 implements it in a helper
/// process; this crate only blends what it returns.
pub trait QualityPredictor {
    fn predict(
        &self,
        images: &[ImageRef],
        records: &[CaptureRecord],
    ) -> Result<Vec<CellPrediction>, PredictorError>;
}

/// One predicted place. `score` runs from 0 (will reconstruct badly) to 1 (well).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CellPrediction {
    pub at: GeoPoint,
    pub score: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PredictorError {
    #[error("no GPU")]
    NoGpu,
    #[error("out of GPU memory")]
    OutOfMemory,
    #[error("predictor failed: {0}")]
    Failed(String),
}

/// The `version` of [`PredictorRequest`] and [`PredictorOutcome`] this build writes and reads.
pub const PREDICTOR_WIRE_VERSION: u32 = 1;

/// What the field analyser (G6-21) and Studio's office analysis (S2-31) write to
/// `predictor/request.json` for one helper run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PredictorRequest {
    pub version: u32,
    /// Distinct for every start of the helper within one analysis; the outcome echoes it.
    pub attempt: u32,
    pub models: ModelPins,
    pub level: PredictorLevel,
    pub images: Vec<RequestImage>,
    pub regions: Vec<RequestRegion>,
}

/// Lowercase hex sha256 of each model file under the helper's `models/` directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPins {
    /// `backbone.onnx`.
    pub backbone: String,
    /// `dino.onnx`.
    pub dino: String,
    /// `head.onnx`.
    pub head: String,
}

/// One rung of the resolution ladder in `predictor@1.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PredictorLevel {
    pub long_edge_px: u32,
    pub views_per_chunk: u32,
    /// Free VRAM this rung needs.
    pub vram_bytes: u64,
    /// The helper's time per photo at this rung, seconds.
    pub s_per_photo: f64,
}

/// One photo: its path relative to the archive root, and its capture record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestImage {
    pub path: String,
    pub record: CaptureRecord,
}

/// One place to score: a quality-map cell centre with its ground height.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestRegion {
    pub id: u32,
    pub at: GeoPoint,
    pub ground_h_ellipsoid_m: f64,
    pub size_m: f64,
}

/// What the helper writes to `predictor/outcome.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PredictorOutcome {
    pub version: u32,
    pub attempt: u32,
    pub result: PredictorResult,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum PredictorResult {
    Ok {
        level: PredictorLevel,
        /// Every requested region exactly once.
        regions: Vec<RegionError>,
        peak_vram_bytes: Option<u64>,
    },
    NoCuda,
    OutOfMemory,
    ModelMismatch {
        file: String,
    },
    BadRequest {
        detail: String,
    },
    Failed {
        detail: String,
    },
}

/// The predicted normalized reconstruction error of one region; larger is worse. `null` when
/// no view of the region was usable.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegionError {
    pub id: u32,
    pub error: Option<f64>,
}
