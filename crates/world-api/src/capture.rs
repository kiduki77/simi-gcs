//! What a capture must achieve. Mission planning (G4-08) plans toward these targets and the
//! post-landing analysis (G6-19) judges the photos against the same ones.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CaptureTargets {
    /// Ground sample distance to reach, metres per pixel.
    pub gsd_m_per_px: f64,
    /// Forward overlap between consecutive photos, 0 to 1.
    pub front_overlap: f64,
    /// Overlap between neighbouring strips, 0 to 1.
    pub side_overlap: f64,
    /// Photos that must see each surface point.
    pub min_views: u8,
    /// The range of angles between two views of a point that counts toward stereo, degrees.
    pub stereo_angle_deg: (f64, f64),
}
