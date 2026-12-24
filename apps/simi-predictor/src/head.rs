//! The head's inputs: per region, its query vector and each view's features, padded to a fixed
//! view count with a mask, under the names upstream's `RegionInputs` gives them.

use ndarray::{Array2, Array3};
use serde::Deserialize;

/// The head output the field reads: the raw predicted error per region.
pub const HEAD_OUTPUT: &str = "total";

/// One view of a region.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewFeatures {
    pub point: Vec<f32>,
    pub confidence: Vec<f32>,
    pub dino: Vec<f32>,
    pub pose_geometry: Vec<f32>,
    pub quality_geometry: Vec<f32>,
    pub rgb_stats: Vec<f32>,
}

/// One region's query vector and its usable views, at least one.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegionFeatures {
    pub query: Vec<f32>,
    pub views: Vec<ViewFeatures>,
}

/// `[regions, views, dim]` per view feature, `[regions, dim]` for the query, and
/// `[regions, views]` true where a view is real.
#[derive(Debug, Clone, PartialEq)]
pub struct HeadInputs {
    pub point_features: Array3<f32>,
    pub confidence_features: Array3<f32>,
    pub dino_features: Array3<f32>,
    pub pose_geometry_features: Array3<f32>,
    pub quality_geometry_features: Array3<f32>,
    pub rgb_stats: Array3<f32>,
    pub query_features: Array2<f32>,
    pub view_mask: Array2<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputError {
    NoViews { region: usize },
    TooManyViews { region: usize },
    Dimension { region: usize, field: &'static str },
}

impl HeadInputs {
    /// Pads every region to `views` views. Pure: no session, no file.
    pub fn pad(regions: &[RegionFeatures], views: usize) -> Result<HeadInputs, InputError> {
        let _ = (regions, views);
        todo!("G6-21: pad region features into the head's tensors")
    }
}
