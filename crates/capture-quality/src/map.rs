//! The quality map: the capture site cut into square cells, each judged on what the analysis
//! stages saw of it.

use record_api::capture::CaptureSet;
use serde::{Deserialize, Serialize};
use simi_geo::ValidPolygon;
use utoipa::ToSchema;
use world_api::CaptureTargets;
use world_api::reshoot::{AnalysisStage, GeoPoint, ReshootReason};

use crate::colmap::SparseModel;
use crate::ground::GroundModel;
use crate::predictor::CellPrediction;
use crate::tables::Weights;

pub struct AssessInput<'a> {
    pub captures: &'a CaptureSet,
    /// The ground the capture was planned to cover.
    pub site: &'a ValidPolygon,
    pub targets: &'a CaptureTargets,
    /// Present when Preview registration ran.
    pub sfm: Option<SfmEvidence<'a>>,
    /// Present when a predictor ran.
    pub predicted: Option<&'a [CellPrediction]>,
    pub weights: &'a Weights,
}

pub struct SfmEvidence<'a> {
    pub model: &'a SparseModel,
    /// The photo names registration was given, when it was not every photo: a photo it was not
    /// given keeps its recorded-pose views.
    pub attempted: Option<&'a [String]>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct QualityMap {
    /// The `weights@N.toml` version the scores come from.
    pub weights: u32,
    /// The stages that ran, in order.
    pub stages: Vec<AnalysisStage>,
    pub targets: CaptureTargets,
    pub grid: GridSpec,
    /// The cells whose centre lies in the site, row-major from the south-west.
    pub cells: Vec<CellQuality>,
    /// Photos the map counts.
    pub counted: u32,
    pub skipped: Vec<SkippedImage>,
    pub sfm: Option<SfmSummary>,
}

/// Square cells on the UTM-K plane (EPSG:5179).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GridSpec {
    /// The south-west corner of cell (0, 0), UTM-K metres.
    pub origin_x: f64,
    pub origin_y: f64,
    pub cell_m: f64,
    pub cols: u32,
    pub rows: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CellQuality {
    pub col: u32,
    pub row: u32,
    pub at: GeoPoint,
    /// Above the ellipsoid. `null` where the ground model has no data: such a cell scores 0
    /// and cannot be planned.
    pub ground_h_m: Option<f64>,
    /// Counted photos that see the cell centre.
    pub views: u32,
    /// Photos left out for low confidence that would have seen it.
    pub excluded_views: u32,
    /// The widest angle between two views, degrees.
    pub angle_spread_deg: f64,
    /// View pairs whose angle lies in the targets' stereo window.
    pub stereo_pairs_in_window: u32,
    /// The smallest angle between a view and the ground normal, degrees.
    pub incidence_deg: Option<f64>,
    /// The finest view, metres per pixel.
    pub gsd_m_per_px: Option<f64>,
    /// Mean reprojection error of the sparse points near the cell.
    pub reproj_px: Option<f64>,
    /// Sparse points near the cell.
    pub track_count: Option<u32>,
    /// Median depth uncertainty of those points from their baseline to depth ratio, metres.
    pub depth_uncertainty_m: Option<f64>,
    pub predicted: Option<f64>,
    /// 0 (unusable) to 1 (meets every target).
    pub score: f64,
    /// Why the cell falls short, the most important first.
    pub reasons: Vec<ReshootReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SkippedImage {
    pub name: String,
    pub reason: SkipReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    LowConfidence,
    NoPosition,
    NoAttitude,
    NoGimbal,
    NoCalibration,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SfmSummary {
    pub registered: u32,
    /// Photos registration was given and did not register, by name.
    pub unregistered: Vec<String>,
    /// The residual RMS of the sparse model fitted to the recorded positions, metres. `null`
    /// when it could not be fitted, and then no sparse point is placed in a cell.
    pub alignment_rms_m: Option<f64>,
}

/// Judges the capture against its targets with every stage the input carries.
pub fn assess(input: &AssessInput<'_>, ground: &dyn GroundModel) -> QualityMap {
    let _ = (input, ground);
    todo!()
}
