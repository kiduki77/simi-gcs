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
