//! The geometry under the capture judgment, ported from the old engine so a cell here is the
//! cell it judged: the local metric frame, where photos land on the ground, the principal-axis
//! cell grid with GDAL's rasterization, the plan lines and the judgment extent, and how many
//! photo bounds cover each cell.
//!
//! Every coordinate is frame metres, x east and y north of the frame origin.

mod camera;
mod cells;
mod extent;
mod grid;
mod hull;
mod plan;
mod region;

pub use camera::{
    CameraAxes, CameraMount, CameraPose, CaptureCamera, GimbalAttitude, GimbalFrame, GroundOffset,
    HORIZON_MARGIN_DEG, Quaternion, RegistrySource, camera_axes, camera_pointing, euler_zyx,
    footprint_offsets, ground_offset, nadir_footprint_size_m, pixel_ray, tan_half,
};
pub use extent::{
    AttemptedSpan, JudgmentExtent, NotFlown, SortieAttempt, judgment_extent, photo_reach_m,
    planned_shutters, span_strip,
};
pub use grid::{
    CELL_VISIT_BUDGET, Counts, MAX_CELLS, MIN_RESOLUTION_M, PrincipalAxisGrid, Window, grid_along,
    principal_angle, window_m2,
};
pub use plan::{
    CONNECTOR_MAX_FOOTPRINTS, CapturePlan, GroupRefusal, GroupUnit, LineSides, OBLIQUE_PLAN_DEG,
    PARALLEL_DEG, PlanIntent, PlanLine, PlanLines, PlanStep, PlanUnavailable, PlanUnitValues,
    ReinspectionLayout, SAME_SWEEP_M, SWEEP_WRAP_DEG, along_range, group_refusal,
    intended_off_nadir_deg, line_sides, merge_plan_lines, plan_lines,
};
pub use region::{Polygon, Region};

use super::thresholds::UNKNOWN_RELIEF_RATIO;

/// Frame metres: `[x east, y north]`.
pub type Xy = [f64; 2];

pub const M_PER_DEG: f64 = 111_320.0;

/// Python's `math.hypot` and `math.dist`: the correctly rounded length of a vector. A platform
/// `hypot` can be a unit in the last place off (the Windows C runtime is), which moves a value
/// that sits on a comparison.
pub fn py_hypot(values: &[f64]) -> f64 {
    if values.iter().any(|v| v.is_infinite()) {
        return f64::INFINITY;
    }
    // Squares and their sum as double-doubles, then one Newton step on the residual.
    let (mut hi, mut lo) = (0.0f64, 0.0f64);
    for &v in values {
        let square = v * v;
        let square_err = v.mul_add(v, -square);
        let sum = hi + square;
        let back = sum - hi;
        lo += (hi - (sum - back)) + (square - back) + square_err;
        hi = sum;
    }
    let h = (hi + lo).sqrt();
    if h == 0.0 || !h.is_finite() {
        return h;
    }
    let residual = (-h).mul_add(h, hi) + lo;
    h + residual / (2.0 * h)
}

/// Latitude and longitude to plane metres around an origin and back. Within one flight this
/// approximation is close enough.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalMetricFrame {
    pub lat: f64,
    pub lon: f64,
}

impl LocalMetricFrame {
    pub fn xy(&self, lat: f64, lon: f64) -> Xy {
        [
            (lon - self.lon) * self.lat.to_radians().cos() * M_PER_DEG,
            (lat - self.lat) * M_PER_DEG,
        ]
    }

    /// `(lon, lat)`.
    pub fn lonlat(&self, x: f64, y: f64) -> (f64, f64) {
        (
            self.lon + x / (self.lat.to_radians().cos() * M_PER_DEG),
            self.lat + y / M_PER_DEG,
        )
    }
}

/// The bound of a photo's ground quad that a cell count uses, when the terrain is unknown: the
/// ground may lie 30 % of the height lower or higher, and the pose and position errors widen or
/// narrow the quad. With the yaw unknown the upper bound is the quad turned every way and there
/// is no lower bound.
pub fn footprint_bound(
    footprint: &[Xy; 4],
    nadir: Xy,
    height_m: f64,
    h_acc_m: f64,
    sigma_deg: f64,
    yaw_unknown: bool,
    upper: bool,
) -> Region {
    let shift = py_hypot(&[h_acc_m, height_m * sigma_deg.to_radians().tan()]);
    let factor = if upper {
        1.0 + UNKNOWN_RELIEF_RATIO
    } else {
        1.0 / (1.0 + UNKNOWN_RELIEF_RATIO)
    };
    if yaw_unknown {
        if !upper {
            return Region::default();
        }
        let reach = footprint
            .iter()
            .map(|&c| region::dist(nadir, c))
            .fold(0.0, f64::max);
        return region::circle(nadir, reach * factor + shift).into();
    }
    let scaled = region::scaled(footprint, factor, nadir);
    region::mitre_buffer(&scaled, if upper { shift } else { -shift })
}
