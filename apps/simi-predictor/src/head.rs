//! The head's inputs: per region, its query vector and each view's features, padded to a fixed
//! view count with a mask, under the names upstream's `RegionInputs` gives them.

use ndarray::{Array2, Array3, Axis};
use serde::Deserialize;

/// The head output the field reads: the raw predicted error per region.
pub const HEAD_OUTPUT: &str = "total";

/// The widths of the head's inputs (`quality_predictor.pt`, its `training_config`): the Pi3X
/// point and confidence tokens and DINO's, the pose and quality geometry with the current-view
/// evidence, the patch RGB mean and deviation, and the query with the region evidence.
pub const TOKEN_DIM: usize = 1024;
pub const POSE_DIM: usize = 10;
pub const QUALITY_DIM: usize = 8;
pub const RGB_DIM: usize = 6;
pub const QUERY_DIM: usize = 32;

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
        let n = regions.len();
        let mut inputs = HeadInputs {
            point_features: Array3::zeros((n, views, TOKEN_DIM)),
            confidence_features: Array3::zeros((n, views, TOKEN_DIM)),
            dino_features: Array3::zeros((n, views, TOKEN_DIM)),
            pose_geometry_features: Array3::zeros((n, views, POSE_DIM)),
            quality_geometry_features: Array3::zeros((n, views, QUALITY_DIM)),
            rgb_stats: Array3::zeros((n, views, RGB_DIM)),
            query_features: Array2::zeros((n, QUERY_DIM)),
            view_mask: Array2::from_elem((n, views), false),
        };
        for (region, features) in regions.iter().enumerate() {
            if features.views.is_empty() {
                return Err(InputError::NoViews { region });
            }
            if features.views.len() > views {
                return Err(InputError::TooManyViews { region });
            }
            let dimension = |field| InputError::Dimension { region, field };
            if features.query.len() != QUERY_DIM {
                return Err(dimension("query"));
            }
            inputs
                .query_features
                .row_mut(region)
                .assign(&ndarray::ArrayView1::from(&features.query));
            for (view, values) in features.views.iter().enumerate() {
                let slots: [(&'static str, &Vec<f32>, &mut Array3<f32>); 6] = [
                    ("point", &values.point, &mut inputs.point_features),
                    (
                        "confidence",
                        &values.confidence,
                        &mut inputs.confidence_features,
                    ),
                    ("dino", &values.dino, &mut inputs.dino_features),
                    (
                        "pose_geometry",
                        &values.pose_geometry,
                        &mut inputs.pose_geometry_features,
                    ),
                    (
                        "quality_geometry",
                        &values.quality_geometry,
                        &mut inputs.quality_geometry_features,
                    ),
                    ("rgb_stats", &values.rgb_stats, &mut inputs.rgb_stats),
                ];
                for (field, source, target) in slots {
                    let mut regions = target.index_axis_mut(Axis(0), region);
                    let mut lane = regions.index_axis_mut(Axis(0), view);
                    if source.len() != lane.len() {
                        return Err(dimension(field));
                    }
                    lane.assign(&ndarray::ArrayView1::from(source));
                }
                inputs.view_mask[[region, view]] = true;
            }
        }
        Ok(inputs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(fill: f32) -> ViewFeatures {
        ViewFeatures {
            point: vec![fill; TOKEN_DIM],
            confidence: vec![fill; TOKEN_DIM],
            dino: vec![fill; TOKEN_DIM],
            pose_geometry: vec![fill; POSE_DIM],
            quality_geometry: vec![fill; QUALITY_DIM],
            rgb_stats: vec![fill; RGB_DIM],
        }
    }

    #[test]
    fn real_views_come_first_and_the_rest_is_zero() {
        let regions = vec![
            RegionFeatures {
                query: vec![1.0; QUERY_DIM],
                views: vec![view(2.0), view(3.0)],
            },
            RegionFeatures {
                query: vec![4.0; QUERY_DIM],
                views: vec![view(5.0)],
            },
        ];
        let inputs = HeadInputs::pad(&regions, 3).unwrap();
        assert_eq!(inputs.view_mask.row(0).to_vec(), [true, true, false]);
        assert_eq!(inputs.view_mask.row(1).to_vec(), [true, false, false]);
        assert_eq!(inputs.point_features[[0, 1, 7]], 3.0);
        assert_eq!(inputs.rgb_stats[[1, 1, 0]], 0.0);
        assert_eq!(inputs.query_features[[1, 0]], 4.0);
    }

    #[test]
    fn bad_regions_are_refused() {
        let empty = RegionFeatures {
            query: vec![0.0; QUERY_DIM],
            views: Vec::new(),
        };
        assert_eq!(
            HeadInputs::pad(&[empty], 2),
            Err(InputError::NoViews { region: 0 })
        );
        let many = RegionFeatures {
            query: vec![0.0; QUERY_DIM],
            views: vec![view(0.0); 3],
        };
        assert_eq!(
            HeadInputs::pad(&[many], 2),
            Err(InputError::TooManyViews { region: 0 })
        );
        let mut short = view(0.0);
        short.pose_geometry.pop();
        let short = RegionFeatures {
            query: vec![0.0; QUERY_DIM],
            views: vec![short],
        };
        assert_eq!(
            HeadInputs::pad(&[short], 2),
            Err(InputError::Dimension {
                region: 0,
                field: "pose_geometry"
            })
        );
    }
}
