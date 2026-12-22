//! The terrain the judgment stands photos on: latitude-longitude height rasters (DEM, DSM), their
//! nodata filled with a terrain sigma per sample, bilinear heights, and the ground height at the
//! arm point checked against GNSS.
//!
//! The caller reads the rasters from the terrain catalog and hands them in. Cells are projected on
//! the DSM first; the arm reference reads the DEM first.
//!
//! Heights are `f32` where the old engine kept them in `float32` arrays, so a cell sees the value
//! the old engine saw.

use super::geometry::{M_PER_DEG, py_hypot, tan_half};
use super::material::SortieMaterial;
use super::thresholds::UNKNOWN_RELIEF_RATIO;
use super::vocabulary::{CapabilityReason, CapabilityState, SurfaceKind};

/// Coarser terrain smears buildings and cliffs and widens the judgment margins (a guess).
pub const COARSE_RESOLUTION_M: f64 = 10.0;
pub const ARM_CHECK_SIGMAS: f64 = 3.0;

/// Heights in metres at the corners of a latitude-longitude grid. Row 0 is the south edge and
/// column 0 the west edge; `NaN` is nodata.
#[derive(Debug, Clone, PartialEq)]
pub struct GroundRaster {
    pub dataset_id: String,
    pub dataset_version: String,
    pub resolution_m: f64,
    /// The dataset's vertical sigma.
    pub sigma_m: f64,
    pub south: f64,
    pub west: f64,
    pub north: f64,
    pub east: f64,
    rows: usize,
    cols: usize,
    heights: Vec<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RasterError {
    /// Fewer than two rows or columns, or a height count that is not rows x cols.
    Shape,
    EmptyBounds,
}

impl GroundRaster {
    #[expect(clippy::too_many_arguments, reason = "the raster's own fields")]
    pub fn new(
        dataset_id: String,
        dataset_version: String,
        resolution_m: f64,
        sigma_m: f64,
        [south, west, north, east]: [f64; 4],
        rows: usize,
        cols: usize,
        heights: Vec<f32>,
    ) -> Result<Self, RasterError> {
        if rows < 2 || cols < 2 || heights.len() != rows * cols {
            return Err(RasterError::Shape);
        }
        if !(south < north && west < east) {
            return Err(RasterError::EmptyBounds);
        }
        Ok(GroundRaster {
            dataset_id,
            dataset_version,
            resolution_m,
            sigma_m,
            south,
            west,
            north,
            east,
            rows,
            cols,
            heights,
        })
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn cols(&self) -> usize {
        self.cols
    }

    /// Row-major from the south-west corner.
    pub fn heights(&self) -> &[f32] {
        &self.heights
    }

    /// Fractional (row, col) of a point.
    fn index(&self, lat: f64, lon: f64) -> (f64, f64) {
        (
            (lat - self.south) / (self.north - self.south) * (self.rows - 1) as f64,
            (lon - self.west) / (self.east - self.west) * (self.cols - 1) as f64,
        )
    }

    fn covers(&self, lat: f64, lon: f64) -> bool {
        lat >= self.south && lat <= self.north && lon >= self.west && lon <= self.east
    }
}

/// A DEM, a DSM or both.
#[derive(Debug, Clone, PartialEq)]
pub enum GroundSurface {
    Dem(GroundRaster),
    Dsm(GroundRaster),
    Both {
        dem: GroundRaster,
        dsm: GroundRaster,
    },
}

impl GroundSurface {
    /// `None` when neither raster is there: the judgment then stands on the home plane.
    pub fn new(dem: Option<GroundRaster>, dsm: Option<GroundRaster>) -> Option<Self> {
        match (dem, dsm) {
            (Some(dem), Some(dsm)) => Some(Self::Both { dem, dsm }),
            (Some(dem), None) => Some(Self::Dem(dem)),
            (None, Some(dsm)) => Some(Self::Dsm(dsm)),
            (None, None) => None,
        }
    }

    pub fn dem(&self) -> Option<&GroundRaster> {
        match self {
            Self::Dem(dem) | Self::Both { dem, .. } => Some(dem),
            Self::Dsm(_) => None,
        }
    }

    pub fn dsm(&self) -> Option<&GroundRaster> {
        match self {
            Self::Dsm(dsm) | Self::Both { dsm, .. } => Some(dsm),
            Self::Dem(_) => None,
        }
    }

    /// Photos land on the surface (DSM) first: overlap over roofs and tree tops is what counts.
    pub fn projection(&self) -> (SurfaceKind, &GroundRaster) {
        match self {
            Self::Dsm(dsm) | Self::Both { dsm, .. } => (SurfaceKind::Dsm, dsm),
            Self::Dem(dem) => (SurfaceKind::Dem, dem),
        }
    }

    /// The arm reference reads the bare ground (DEM) first.
    fn reference(&self) -> (SurfaceKind, &GroundRaster) {
        match self {
            Self::Dem(dem) | Self::Both { dem, .. } => (SurfaceKind::Dem, dem),
            Self::Dsm(dsm) => (SurfaceKind::Dsm, dsm),
        }
    }

    /// `(dataset id, version)` of the DEM, then the DSM.
    pub fn datasets(&self) -> Vec<(String, String)> {
        [self.dem(), self.dsm()]
            .into_iter()
            .flatten()
            .map(|r| (r.dataset_id.clone(), r.dataset_version.clone()))
            .collect()
    }
}

/// A raster with its nodata filled and a terrain sigma per sample. `NaN` where nothing could fill.
#[derive(Debug, Clone, PartialEq)]
pub struct GroundHeights {
    raster: GroundRaster,
    pub heights: Vec<f32>,
    pub sigma: Vec<f32>,
    pub filled: Vec<bool>,
}

/// A bilinear height, the largest sigma of the four corners, and whether a filled sample is among
/// them. `NaN` off the raster.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GroundSample {
    pub height: f64,
    pub sigma: f32,
    pub filled: bool,
}

impl GroundHeights {
    pub fn raster(&self) -> &GroundRaster {
        &self.raster
    }

    pub fn sample(&self, lat: f64, lon: f64) -> GroundSample {
        bilinear(
            &self.raster,
            &self.heights,
            &self.sigma,
            &self.filled,
            lat,
            lon,
        )
    }
}

fn bilinear(
    raster: &GroundRaster,
    heights: &[f32],
    sigma: &[f32],
    filled: &[bool],
    lat: f64,
    lon: f64,
) -> GroundSample {
    let (rows, cols) = (raster.rows, raster.cols);
    let (fr, fc) = raster.index(lat, lon);
    let outside = fr < 0.0 || fr > (rows - 1) as f64 || fc < 0.0 || fc > (cols - 1) as f64;
    let r0 = clamp_index(fr.floor(), rows - 2);
    let c0 = clamp_index(fc.floor(), cols - 2);
    let tr = (fr - r0 as f64).clamp(0.0, 1.0);
    let tc = (fc - c0 as f64).clamp(0.0, 1.0);
    let at = |r: usize, c: usize| r * cols + c;
    let corners = [
        at(r0, c0),
        at(r0, c0 + 1),
        at(r0 + 1, c0),
        at(r0 + 1, c0 + 1),
    ];
    let h = corners.map(|k| f64::from(heights[k]));
    let height = h[0] * (1.0 - tr) * (1.0 - tc)
        + h[1] * (1.0 - tr) * tc
        + h[2] * tr * (1.0 - tc)
        + h[3] * tr * tc;
    let s = corners.map(|k| sigma[k]);
    let corner_sigma = nan_max32(nan_max32(s[0], s[1]), nan_max32(s[2], s[3]));
    let any_filled = corners.iter().any(|&k| filled[k]);
    let height = if outside { f64::NAN } else { height };
    GroundSample {
        height,
        sigma: if height.is_nan() {
            f32::NAN
        } else {
            corner_sigma
        },
        filled: any_filled && !outside,
    }
}

fn clamp_index(value: f64, max: usize) -> usize {
    (value as i64).clamp(0, max as i64) as usize
}

/// NumPy's `maximum`: NaN wins.
fn nan_max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.max(b)
    }
}

fn nan_max32(a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() {
        f32::NAN
    } else {
        a.max(b)
    }
}

/// Where the arm point stands (AMSL). A photo's camera altitude is this plus its relative
/// altitude.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ArmReference {
    pub elevation_m: f64,
    pub sigma_m: f64,
    pub source: ArmSource,
    /// GNSS and terrain disagreed by more than 3 sigma, so GNSS was taken.
    pub inconsistent: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArmSource {
    Dem,
    /// The lowest DSM sample around the arm point.
    DsmMin,
    Gnss,
}

/// The `terrain` capability.
#[derive(Debug, Clone, PartialEq)]
pub struct TerrainReading {
    pub state: CapabilityState,
    pub reason: Option<CapabilityReason>,
    pub surface_kind: Option<SurfaceKind>,
    pub resolution_m: Option<f64>,
    pub datasets: Vec<(String, String)>,
}

/// sigma_terrain = max(dataset sigma, half the height range of the 3x3 neighbours). Nodata takes
/// the mean of the valid neighbours one cell away, else of those within `fill_radius_m`, and a
/// sample filled from that far takes the range there as its sigma.
pub fn ground_heights(raster: &GroundRaster, fill_radius_m: f64) -> GroundHeights {
    let (rows, cols) = (raster.rows, raster.cols);
    let original: Vec<f64> = raster.heights.iter().map(|&h| f64::from(h)).collect();
    let valid: Vec<bool> = original.iter().map(|h| !h.is_nan()).collect();
    let (near_mean, near_any) = box_mean(&original, &valid, rows, cols, 1);
    let one_cell: Vec<bool> = (0..original.len())
        .map(|k| !valid[k] && near_any[k])
        .collect();
    let mut heights: Vec<f64> = (0..original.len())
        .map(|k| {
            if one_cell[k] {
                near_mean[k]
            } else {
                original[k]
            }
        })
        .collect();
    let radius = ((fill_radius_m / raster.resolution_m).ceil() as usize).max(1);
    let (wide_mean, wide_any) = box_mean(&original, &valid, rows, cols, radius);
    let wide: Vec<bool> = (0..heights.len())
        .map(|k| heights[k].is_nan() && wide_any[k])
        .collect();
    for k in 0..heights.len() {
        if wide[k] {
            heights[k] = wide_mean[k];
        }
    }
    let (low, high) = box_extremes(&original, &valid, rows, cols, radius);
    let known: Vec<bool> = heights.iter().map(|h| !h.is_nan()).collect();
    let (local_low, local_high) = box_extremes(&heights, &known, rows, cols, 1);
    let sigma: Vec<f32> = (0..heights.len())
        .map(|k| {
            let mut sigma = nan_max(raster.sigma_m, (local_high[k] - local_low[k]) / 2.0);
            if wide[k] {
                sigma = nan_max(sigma, high[k] - low[k]);
            }
            if heights[k].is_nan() {
                f32::NAN
            } else {
                sigma as f32
            }
        })
        .collect();
    GroundHeights {
        raster: raster.clone(),
        heights: heights.iter().map(|&h| h as f32).collect(),
        sigma,
        filled: (0..one_cell.len())
            .map(|k| one_cell[k] || wide[k])
            .collect(),
    }
}

/// The mean of the valid values in the (2r+1)² box around each sample, and whether there was one.
fn box_mean(
    values: &[f64],
    valid: &[bool],
    rows: usize,
    cols: usize,
    radius: usize,
) -> (Vec<f64>, Vec<bool>) {
    let mut mean = vec![f64::NAN; values.len()];
    let mut any = vec![false; values.len()];
    for r in 0..rows {
        for c in 0..cols {
            let (mut total, mut count) = (0.0, 0.0);
            for rr in r.saturating_sub(radius)..(r + radius + 1).min(rows) {
                for cc in c.saturating_sub(radius)..(c + radius + 1).min(cols) {
                    let k = rr * cols + cc;
                    if valid[k] {
                        total += values[k];
                        count += 1.0;
                    }
                }
            }
            if count > 0.5 {
                mean[r * cols + c] = total / f64::max(count, 1.0);
                any[r * cols + c] = true;
            }
        }
    }
    (mean, any)
}

/// The lowest and highest valid value in the (2r+1)² box, taken as `f32` as OpenCV's erode and
/// dilate saw them. `NaN` where the box holds none.
fn box_extremes(
    values: &[f64],
    valid: &[bool],
    rows: usize,
    cols: usize,
    radius: usize,
) -> (Vec<f64>, Vec<f64>) {
    let mut low = vec![f64::NAN; values.len()];
    let mut high = vec![f64::NAN; values.len()];
    for r in 0..rows {
        for c in 0..cols {
            let (mut lo, mut hi) = (f32::INFINITY, f32::NEG_INFINITY);
            for rr in r.saturating_sub(radius)..(r + radius + 1).min(rows) {
                for cc in c.saturating_sub(radius)..(c + radius + 1).min(cols) {
                    let k = rr * cols + cc;
                    if valid[k] {
                        let v = values[k] as f32;
                        lo = lo.min(v);
                        hi = hi.max(v);
                    }
                }
            }
            if hi.is_finite() {
                low[r * cols + c] = f64::from(lo);
                high[r * cols + c] = f64::from(hi);
            }
        }
    }
    (low, high)
}

/// The DEM height at the arm point, or the lowest DSM sample around it when only a DSM is there.
/// GNSS wins when it disagrees with the terrain by more than 3·hypot(v_acc, dataset sigma).
pub fn arm_reference(material: &SortieMaterial, ground: &GroundSurface) -> Option<ArmReference> {
    let (lat, lon) = material.arm_point()?;
    let (kind, raster) = ground.reference();
    let (terrain, source) = if kind == SurfaceKind::Dem {
        (bilinear_at(raster, lat, lon), ArmSource::Dem)
    } else {
        (min_around(raster, lat, lon), ArmSource::DsmMin)
    };
    let gnss = material.arm_alt_amsl_m;
    let v_acc = median_v_acc(material);
    let Some(terrain) = terrain else {
        return Some(ArmReference {
            elevation_m: gnss?,
            sigma_m: v_acc?,
            source: ArmSource::Gnss,
            inconsistent: false,
        });
    };
    if let (Some(gnss), Some(v_acc)) = (gnss, v_acc)
        && (gnss - terrain).abs() > ARM_CHECK_SIGMAS * py_hypot(&[v_acc, raster.sigma_m])
    {
        return Some(ArmReference {
            elevation_m: gnss,
            sigma_m: v_acc,
            source: ArmSource::Gnss,
            inconsistent: true,
        });
    }
    Some(ArmReference {
        elevation_m: terrain,
        sigma_m: raster.sigma_m,
        source,
        inconsistent: false,
    })
}

/// `known` and `filled` are, per cell inside the judgment extent, whether the terrain was read and
/// whether a filled height went into it.
pub fn read_terrain(
    ground: Option<&GroundSurface>,
    arms: &[Option<ArmReference>],
    known: &[bool],
    filled: &[bool],
) -> TerrainReading {
    let Some(ground) = ground.filter(|_| known.iter().any(|&k| k)) else {
        return TerrainReading {
            state: CapabilityState::Unavailable,
            reason: Some(CapabilityReason::TerrainNotLoaded),
            surface_kind: None,
            resolution_m: None,
            datasets: ground.map(GroundSurface::datasets).unwrap_or_default(),
        };
    };
    let (kind, raster) = ground.projection();
    let reason = if arms.iter().any(Option::is_none) {
        Some(CapabilityReason::ArmElevationUnknown)
    } else if arms.iter().flatten().any(|a| a.inconsistent) {
        Some(CapabilityReason::ArmElevationInconsistent)
    } else if raster.resolution_m > COARSE_RESOLUTION_M {
        Some(CapabilityReason::TerrainCoarse)
    } else if filled.iter().any(|&f| f) {
        Some(CapabilityReason::TerrainNodataFilled)
    } else {
        None
    };
    TerrainReading {
        state: if reason.is_none() {
            CapabilityState::Available
        } else {
            CapabilityState::Degraded
        },
        reason,
        surface_kind: Some(kind),
        resolution_m: Some(raster.resolution_m),
        datasets: ground.datasets(),
    }
}

/// The terrain box to read, `[west, south, east, north]`: the shutters and arm points widened by
/// half a photo width at the highest shutter, over ground as low as the relief guess allows.
pub fn terrain_bbox(materials: &[SortieMaterial], hfov_deg: f64) -> Option<[f64; 4]> {
    let (mut lats, mut lons, mut heights) = (Vec::new(), Vec::new(), Vec::new());
    for material in materials {
        if let Some((lat, lon)) = material.arm_point() {
            lats.push(lat);
            lons.push(lon);
        }
        for pose in material.shutters().iter().filter_map(|s| s.pose.as_ref()) {
            lats.push(pose.lat);
            lons.push(pose.lon);
            heights.push(pose.alt_rel_m);
        }
    }
    if lats.is_empty() {
        return None;
    }
    let highest = heights.iter().copied().fold(None, |m: Option<f64>, h| {
        Some(m.map_or(h, |m| if h > m { h } else { m }))
    });
    let reach = (1.0 + UNKNOWN_RELIEF_RATIO) * highest.unwrap_or(0.0) * tan_half(hfov_deg) + 10.0;
    let mean_lat = lats.iter().sum::<f64>() / lats.len() as f64;
    let pad_lat = reach / M_PER_DEG;
    let pad_lon = reach / (M_PER_DEG * mean_lat.to_radians().cos());
    let min = |v: &[f64]| v.iter().copied().fold(f64::INFINITY, f64::min);
    let max = |v: &[f64]| v.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    Some([
        min(&lons) - pad_lon,
        min(&lats) - pad_lat,
        max(&lons) + pad_lon,
        max(&lats) + pad_lat,
    ])
}

fn median_v_acc(material: &SortieMaterial) -> Option<f64> {
    let values: Vec<f64> = material
        .shutters
        .as_deref()
        .ok()?
        .iter()
        .filter_map(|s| s.gnss.and_then(|g| g.v_acc_m))
        .collect();
    median(values)
}

/// Python's `statistics.median`.
pub(crate) fn median(mut values: Vec<f64>) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let n = values.len();
    Some(if n % 2 == 1 {
        values[n / 2]
    } else {
        (values[n / 2 - 1] + values[n / 2]) / 2.0
    })
}

fn bilinear_at(raster: &GroundRaster, lat: f64, lon: f64) -> Option<f64> {
    let zeros = vec![0.0; raster.heights.len()];
    let none = vec![false; raster.heights.len()];
    let value = bilinear(raster, &raster.heights, &zeros, &none, lat, lon).height;
    (!value.is_nan()).then_some(value)
}

/// A coarse DSM smears the canopy and roofs beside the pad onto the arm point. The lowest of the
/// 3x3 samples around it is closest to bare ground.
fn min_around(raster: &GroundRaster, lat: f64, lon: f64) -> Option<f64> {
    let (fr, fc) = raster.index(lat, lon);
    let (rows, cols) = (raster.rows, raster.cols);
    if !((0.0..=(rows - 1) as f64).contains(&fr) && (0.0..=(cols - 1) as f64).contains(&fc)) {
        return None;
    }
    let (r, c) = (fr.round_ties_even() as usize, fc.round_ties_even() as usize);
    let mut lowest: Option<f32> = None;
    for rr in r.saturating_sub(1)..(r + 2).min(rows) {
        for cc in c.saturating_sub(1)..(c + 2).min(cols) {
            let h = raster.heights[rr * cols + cc];
            if !h.is_nan() {
                lowest = Some(lowest.map_or(h, |l| l.min(h)));
            }
        }
    }
    lowest.map(f64::from)
}

impl GroundHeights {
    /// The samples (heights, sigma) of the raster window covering a frame-metre box
    /// `[min x, min y, max x, max y]`, row-major. `lonlat` turns frame metres to `(lon, lat)`.
    pub(crate) fn window(
        &self,
        lonlat: impl Fn(f64, f64) -> (f64, f64),
        b: [f64; 4],
    ) -> RasterWindow {
        let r = &self.raster;
        let (lon0, lat0) = lonlat(b[0], b[1]);
        let (lon1, lat1) = lonlat(b[2], b[3]);
        let row =
            |lat: f64| ((lat - r.south) / (r.north - r.south) * (r.rows - 1) as f64).floor() as i64;
        let col =
            |lon: f64| ((lon - r.west) / (r.east - r.west) * (r.cols - 1) as f64).floor() as i64;
        let clip = |v: i64, n: usize| v.clamp(0, n as i64 - 1);
        let (r0, r1) = (clip(row(lat0), r.rows), clip(row(lat1) + 1, r.rows));
        let (c0, c1) = (clip(col(lon0), r.cols), clip(col(lon1) + 1, r.cols));
        let mut out = RasterWindow {
            heights: Vec::new(),
            sigma: Vec::new(),
            covered: r.covers(lat0.min(lat1), lon0.min(lon1))
                && r.covers(lat0.max(lat1), lon0.max(lon1)),
        };
        for rr in r0..=r1 {
            for cc in c0..=c1 {
                out.heights
                    .push(self.heights[rr as usize * r.cols + cc as usize]);
                out.sigma
                    .push(self.sigma[rr as usize * r.cols + cc as usize]);
            }
        }
        out
    }
}

/// Raster samples under a box, and whether the raster reaches over the whole box.
pub(crate) struct RasterWindow {
    pub heights: Vec<f32>,
    pub sigma: Vec<f32>,
    pub covered: bool,
}
