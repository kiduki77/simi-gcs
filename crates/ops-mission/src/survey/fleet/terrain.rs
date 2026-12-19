//! The ground the fleet survey checks against: one window of heights around the site, read once
//! before the search (old `survey_terrain.py`). A height is the highest of the four posts around
//! the point, since obstacle clearance must not read low. Outside the window there is no height,
//! never zero.

use sha2::{Digest, Sha256};
use simi_geo::LonLat;

use super::dynamics::Xyz;
use super::geom::Frame;

/// Heights on a lon/lat grid of cells, the first row the northern edge, each post at its cell's
/// centre. `NaN` marks a post without a height.
#[derive(Debug, Clone, PartialEq)]
pub struct SurveyTerrain {
    pub west: f64,
    pub north: f64,
    pub step_lon: f64,
    pub step_lat: f64,
    pub rows: usize,
    pub cols: usize,
    /// Row-major from the north-west corner, metres above the source's geoid.
    pub heights: Vec<f64>,
    /// Named in the result, for example `Copernicus DEM GLO-30`.
    pub source: String,
    /// `dsm` or `dtm`.
    pub surface_kind: String,
    /// Post spacing; paths are sampled every half of it.
    pub resolution_m: f64,
}

impl SurveyTerrain {
    /// The highest post of the cell around `p`, or `None` outside the window or at a void post.
    pub fn ground(&self, p: LonLat) -> Option<f64> {
        let c = (p.lon - self.west) / self.step_lon - 0.5;
        let r = (self.north - p.lat) / self.step_lat - 0.5;
        let (rows, cols) = (self.rows as f64, self.cols as f64);
        if !((-0.5..=cols - 0.5).contains(&c) && (-0.5..=rows - 0.5).contains(&r)) {
            return None;
        }
        let (r0, c0) = (r.floor().max(0.0) as usize, c.floor().max(0.0) as usize);
        let (r1, c1) = ((r0 + 1).min(self.rows - 1), (c0 + 1).min(self.cols - 1));
        let mut top = f64::NEG_INFINITY;
        for row in r0..=r1 {
            for col in c0..=c1 {
                let h = self.heights[row * self.cols + col];
                if h.is_nan() {
                    return None;
                }
                top = top.max(h);
            }
        }
        Some(top)
    }

    /// Short fingerprint of the window for the plan's input hash.
    pub(crate) fn fingerprint(&self) -> String {
        let mut hash = Sha256::new();
        for h in &self.heights {
            hash.update(h.to_le_bytes());
        }
        let digest = hex::encode(hash.finalize());
        format!(
            "{}|{:.6},{:.6}|{}",
            self.source,
            self.west,
            self.north,
            &digest[..16]
        )
    }
}

/// The lowest clearance over the ground along a path, and where.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TerrainClearance {
    pub(crate) clearance_m: f64,
}

/// Samples every half post along each leg: waypoints alone miss a ridge between them. Altitudes
/// are above the reference home's ground. `None` when a sample has no ground.
pub(crate) fn path_clearance(
    terrain: &SurveyTerrain,
    path: &[Xyz],
    reference_ground_m: f64,
    frame: &Frame,
) -> Option<TerrainClearance> {
    let step = 1.0f64.max(terrain.resolution_m / 2.0);
    let mut worst: Option<f64> = None;
    for w in path.windows(2) {
        let (a, b) = (w[0], w[1]);
        let count = 1.0f64.max(((b.p.x - a.p.x).hypot(b.p.y - a.p.y) / step).ceil()) as usize;
        for i in 0..=count {
            let t = i as f64 / count as f64;
            let at = frame.lonlat(super::geom::xy(
                a.p.x + t * (b.p.x - a.p.x),
                a.p.y + t * (b.p.y - a.p.y),
            ));
            let ground = terrain.ground(at)?;
            let clearance = a.z + t * (b.z - a.z) - (ground - reference_ground_m);
            if worst.is_none_or(|w| clearance < w) {
                worst = Some(clearance);
            }
        }
    }
    worst.map(|clearance_m| TerrainClearance { clearance_m })
}
