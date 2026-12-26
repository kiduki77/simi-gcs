//! Post-landing capture quality (G6-19): a quality map of the ground a capture was meant to cover,
//! and the reshoot request that would fix its worst places. Pure computation. The field GCS
//! (G6-20) and Studio's office analysis (S2-31) both run it, so the same input makes the same
//! request on either side.
//!
//! - [`assess`] builds the [`QualityMap`] from the photos' recorded poses (`Geometry`), a
//!   COLMAP sparse model when Preview registration ran (`PreviewSfm`), and predictor scores when
//!   a predictor ran (`Predictor`).
//! - [`plan_reshoot`] turns the map's worst places into a [`world_api::reshoot::ReshootRequest`]
//!   that fits a budget. G4-34 judges it; nothing here decides what may fly.
//! - [`colmap`] reads a COLMAP 4.x sparse model; [`tables`] holds `weights@1.toml` and
//!   `preview@1.toml`, and `predictor@1.toml` (G6-21).

pub mod colmap;
mod geometry;
mod ground;
mod map;
mod predictor;
mod reshoot;
mod sfm;
pub mod tables;

pub use colmap::{SparseModel, read_sparse};
pub use ground::GroundModel;
pub use map::{
    AssessInput, CellQuality, GridSpec, QualityMap, SfmEvidence, SfmSummary, SkipReason,
    SkippedImage, assess,
};
pub use predictor::{
    CellPrediction, ModelPins, PREDICTOR_WIRE_VERSION, PredictorError, PredictorLevel,
    PredictorOutcome, PredictorRequest, PredictorResult, QualityPredictor, RegionError,
    RequestImage, RequestRegion,
};
pub use reshoot::{RequestHeader, ground_bounds, plan_reshoot};
pub use tables::{PredictorParams, PreviewParams, ScoreMap, Weights};
