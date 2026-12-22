//! The world capture quality report (spec MIS-34): how well the planned photos see the site's
//! ground. Each photo is a pinhole camera at its planned position, altitude, heading and gimbal
//! pitch. A sample of the ground inside the site, at the terrain's height (G4-05), is seen by a
//! photo when it falls inside the image and the photo is no coarser there than a nadir photo of
//! the target GSD is at its corners. The slant range sets the GSD; the ground is taken as level
//! under each sample, and nothing on it hides it.
//!
//! Overlaps are measured on the planned photos: front overlap from the distance between
//! consecutive photos on a line, side overlap from the distance between lines, each against the
//! band a photo counts. `Roof` and `Facade` come with structure capture ([`super::structure`]):
//! walls are sampled ring by ring, and a wall sample counts a photo only from in front of it.
//!
//! **Profiles.** A capture that combines profiles ([`super::profiles`]) is judged on the photos of
//! every profile together, each place photographed once counted once. Each surface names how much
//! each profile's photos saw of it.

use i_overlay::core::fill_rule::FillRule;
use i_overlay::core::overlay_rule::OverlayRule;
use i_overlay::float::single::SingleFloatOverlay;
use serde::{Deserialize, Serialize};
use simi_geo::{Utmk, ValidPolygon};
use utoipa::ToSchema;
use world_api::CaptureTargets;

use super::plan_point;
use super::profiles::ProfileTag;
use super::world_capture::{PassPhoto, PassPlan};
use crate::plan::{PlanPoint, SurveyCamera};

/// Ground samples across the site's longer side.
pub const QUALITY_CELLS: f64 = 100.0;
/// The finest sample spacing, for small sites.
const MIN_SPACING_M: f64 = 0.5;
/// How far under a target an overlap may fall and still meet it.
pub const OVERLAP_TOLERANCE: f64 = 0.01;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CaptureQuality {
    /// `ground` when a grid profile flies, `roof` and `facade` when building rings fly.
    pub surfaces: Vec<SurfaceStat>,
    /// Where the site's ground is seen by fewer photos than the target, each the outer ring of
    /// one area.
    pub gaps: Vec<Vec<PlanPoint>>,
    pub expected_photos: u32,
    /// No gap, every overlap within 1 % of its target or above, and for building rings every wall
    /// sample seen by `min_views` photos and every ring's median GSD at the target or finer.
    pub meets_targets: bool,
    /// The wall rings, each judged on the band of wall it is planned for.
    #[serde(default)]
    pub rings: Vec<RingStat>,
}

/// One wall ring of one building, sampled on its band of wall.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RingStat {
    /// The building's place among the capture's building profiles, from 0.
    pub building: u32,
    /// From the lowest, from 0.
    pub ring: u32,
    /// The finest GSD this ring's photos give each sample of its band: minimum, median and
    /// maximum. `null` when they see none.
    pub gsd_m_per_px: Option<(f64, f64, f64)>,
    /// Along the ring, from the photo distance against one photo's width on the wall.
    pub front_overlap: f64,
    /// With the ring above it, or below it for the top ring. `null` when one ring covers the
    /// wall.
    pub vertical_overlap: Option<f64>,
    /// The fewest photos, of every pass, that see one sample of its band.
    pub min_views: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SurfaceStat {
    pub kind: SurfaceKind,
    /// The finest GSD at each sample seen at all: minimum, median and maximum. `null` when no
    /// sample is seen.
    pub gsd_m_per_px: Option<(f64, f64, f64)>,
    /// The lowest of the passes' front overlaps. For walls and roofs, along the rings and rows.
    pub front_overlap: f64,
    /// The lowest of the passes' side overlaps. For walls, between rings and rows one above the
    /// other, 1 when one band covers the wall. For roofs 0: one ring per building sees a roof.
    pub side_overlap: f64,
    /// The fewest photos that see one sample.
    pub min_views: u32,
    /// Every profile the capture flies, in flight order, and what its photos saw of this surface.
    pub profiles: Vec<ProfileViews>,
}

/// What one profile's photos saw of one surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ProfileViews {
    pub profile: ProfileTag,
    /// The surface's samples at least one of its photos sees.
    pub samples_seen: u32,
    /// Its photos' sightings of the surface's samples, summed.
    pub views: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceKind {
    Ground,
    Roof,
    Facade,
}

/// One planned photo: where the camera is, above sea level, and where it looks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Photo {
    pub at: Utmk,
    pub amsl_m: f64,
    /// Degrees clockwise from north.
    pub heading_deg: f64,
    /// −90 looks down.
    pub pitch_deg: f64,
    pub profile: ProfileTag,
}

/// The ground samples inside the site: cell centres of a square grid over its bounding box.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct QualityGrid {
    min: Utmk,
    spacing_m: f64,
    cols: usize,
    rows: usize,
    /// Per cell, row-major from the south-west: the sample's index, when inside the site.
    index: Vec<Option<usize>>,
    samples: Vec<Utmk>,
    /// One per sample, above sea level, once read.
    ground: Vec<f64>,
}

impl QualityGrid {
    pub(crate) fn over(site: &ValidPolygon) -> QualityGrid {
        let plane = site.plane();
        let (mut min, mut max) = (plane[0], plane[0]);
        for p in plane {
            min = Utmk {
                x: min.x.min(p.x),
                y: min.y.min(p.y),
            };
            max = Utmk {
                x: max.x.max(p.x),
                y: max.y.max(p.y),
            };
        }
        let spacing_m = ((max.x - min.x).max(max.y - min.y) / QUALITY_CELLS).max(MIN_SPACING_M);
        let cols = ((max.x - min.x) / spacing_m).ceil().max(1.0) as usize;
        let rows = ((max.y - min.y) / spacing_m).ceil().max(1.0) as usize;
        let mut index = vec![None; cols * rows];
        let mut samples = Vec::new();
        for row in 0..rows {
            for col in 0..cols {
                let at = Utmk {
                    x: min.x + (col as f64 + 0.5) * spacing_m,
                    y: min.y + (row as f64 + 0.5) * spacing_m,
                };
                if site.covers(at) {
                    index[row * cols + col] = Some(samples.len());
                    samples.push(at);
                }
            }
        }
        QualityGrid {
            min,
            spacing_m,
            cols,
            rows,
            index,
            samples,
            ground: Vec::new(),
        }
    }

    pub(crate) fn points(&self) -> impl Iterator<Item = Utmk> + '_ {
        self.samples.iter().copied()
    }

    pub(crate) fn len(&self) -> usize {
        self.samples.len()
    }

    /// `ground` has one height per [`Self::points`], in order.
    pub(crate) fn with_ground(self, ground: Vec<f64>) -> QualityGrid {
        QualityGrid { ground, ..self }
    }

    fn cell_range(&self, lo: f64, hi: f64, origin: f64, count: usize) -> std::ops::Range<usize> {
        let first = ((lo - origin) / self.spacing_m - 0.5).floor().max(0.0) as usize;
        let last = (((hi - origin) / self.spacing_m - 0.5).ceil() + 1.0).max(0.0) as usize;
        first.min(count)..last.min(count)
    }
}

/// A pass's front and side overlap as flown: the median distance between consecutive photos on
/// one line and between neighbouring lines, against the band one photo counts.
pub(crate) fn pass_overlap(pass: &PassPlan, photos: &[PassPhoto]) -> (f64, f64) {
    let mut steps: Vec<f64> = photos
        .windows(2)
        .filter(|pair| pair[0].line.is_some() && pair[0].line == pair[1].line)
        .map(|pair| (pair[1].at.x - pair[0].at.x).hypot(pair[1].at.y - pair[0].at.y))
        .collect();
    let mut gaps: Vec<f64> = pass
        .offsets
        .windows(2)
        .map(|pair| (pair[1] - pair[0]).abs())
        .collect();
    let overlap =
        |values: &mut Vec<f64>, band: f64| median(values).map_or(0.0, |step| 1.0 - step / band);
    (
        overlap(&mut steps, pass.band.along_m()),
        overlap(&mut gaps, pass.band.across_m),
    )
}

fn median(values: &mut [f64]) -> Option<f64> {
    values.sort_by(f64::total_cmp);
    values.get(values.len() / 2).copied()
}

/// The pinhole camera every photo is, and how far from a sample it may be and still count it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Lens {
    half_w: f64,
    half_h: f64,
    /// Metres per pixel per metre of range.
    gsd_per_m: f64,
    pub range_max: f64,
}

impl Lens {
    pub(crate) fn new(camera: &SurveyCamera, targets: &CaptureTargets) -> Lens {
        let focal = camera.focal_length_mm;
        let half_w = camera.sensor_width_mm / (2.0 * focal);
        let half_h = camera.sensor_height_mm / (2.0 * focal);
        let gsd_per_m = camera.sensor_width_mm / f64::from(camera.image_width_px) / focal;
        let gsd_max = targets.gsd_m_per_px * (1.0 + half_w * half_w + half_h * half_h).sqrt();
        Lens {
            half_w,
            half_h,
            gsd_per_m,
            range_max: gsd_max / gsd_per_m,
        }
    }

    /// The photo's GSD at the point `d` from it (east, north, up), when the point is in the image
    /// and close enough to count.
    pub(crate) fn gsd_at(&self, photo: &Photo, d: [f64; 3]) -> Option<f64> {
        let (psi, theta) = (photo.heading_deg.to_radians(), photo.pitch_deg.to_radians());
        let forward = [
            psi.sin() * theta.cos(),
            psi.cos() * theta.cos(),
            theta.sin(),
        ];
        let right = [psi.cos(), -psi.sin(), 0.0];
        let up = [
            -psi.sin() * theta.sin(),
            -psi.cos() * theta.sin(),
            theta.cos(),
        ];
        let range = dot(d, d).sqrt();
        let depth = dot(d, forward);
        if range > self.range_max || depth <= 0.0 {
            return None;
        }
        if (dot(d, right) / depth).abs() > self.half_w || (dot(d, up) / depth).abs() > self.half_h {
            return None;
        }
        Some(range * self.gsd_per_m)
    }
}

pub(crate) fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// The minimum, median and maximum of the finite values.
pub(crate) fn spread(values: &[f64]) -> Option<(f64, f64, f64)> {
    let mut seen: Vec<f64> = values.iter().copied().filter(|g| g.is_finite()).collect();
    seen.sort_by(f64::total_cmp);
    match (seen.first(), seen.last()) {
        (Some(min), Some(max)) => Some((*min, seen[seen.len() / 2], *max)),
        _ => None,
    }
}

/// The samples' sightings by every profile's photos together, and each profile's part.
pub(crate) struct Seen {
    pub views: Vec<u32>,
    pub finest: Vec<f64>,
    pub profiles: Vec<ProfileViews>,
}

/// `count` gives each of `len` samples' sightings by some photos and the finest GSD they give it.
/// It runs once on each profile's photos of `photos`, and the sightings add up.
pub(crate) fn seen_by(
    len: usize,
    photos: &[Photo],
    profiles: &[ProfileTag],
    count: impl Fn(&[Photo]) -> (Vec<u32>, Vec<f64>),
) -> Seen {
    let mut seen = Seen {
        views: vec![0; len],
        finest: vec![f64::INFINITY; len],
        profiles: Vec::with_capacity(profiles.len()),
    };
    for &profile in profiles {
        let own: Vec<Photo> = photos
            .iter()
            .filter(|photo| photo.profile == profile)
            .copied()
            .collect();
        let (views, finest) = count(&own);
        for (i, (v, f)) in views.iter().zip(&finest).enumerate() {
            seen.views[i] += v;
            seen.finest[i] = seen.finest[i].min(*f);
        }
        seen.profiles.push(ProfileViews {
            profile,
            samples_seen: u32::try_from(views.iter().filter(|v| **v > 0).count())
                .unwrap_or(u32::MAX),
            views: views.iter().map(|v| u64::from(*v)).sum(),
        });
    }
    seen
}

/// How many photos see each sample of the grid's ground, and the finest GSD each gets.
pub(crate) fn views(grid: &QualityGrid, photos: &[Photo], lens: &Lens) -> (Vec<u32>, Vec<f64>) {
    let range_max = lens.range_max;
    let mut views = vec![0u32; grid.len()];
    let mut finest = vec![f64::INFINITY; grid.len()];
    for photo in photos {
        let cols = grid.cell_range(
            photo.at.x - range_max,
            photo.at.x + range_max,
            grid.min.x,
            grid.cols,
        );
        let rows = grid.cell_range(
            photo.at.y - range_max,
            photo.at.y + range_max,
            grid.min.y,
            grid.rows,
        );
        for row in rows {
            for col in cols.clone() {
                let Some(i) = grid.index[row * grid.cols + col] else {
                    continue;
                };
                let sample = grid.samples[i];
                let d = [
                    sample.x - photo.at.x,
                    sample.y - photo.at.y,
                    grid.ground[i] - photo.amsl_m,
                ];
                if let Some(gsd) = lens.gsd_at(photo, d) {
                    views[i] += 1;
                    finest[i] = finest[i].min(gsd);
                }
            }
        }
    }
    (views, finest)
}

/// The report of `photos` over the grid's ground. `overlaps` are the grid passes' front and side
/// overlaps, `profiles` every profile the capture flies.
pub(crate) fn assess(
    grid: &QualityGrid,
    photos: &[Photo],
    camera: &SurveyCamera,
    targets: &CaptureTargets,
    overlaps: &[(f64, f64)],
    profiles: &[ProfileTag],
) -> CaptureQuality {
    let lens = Lens::new(camera, targets);
    let Seen {
        views,
        finest,
        profiles,
    } = seen_by(grid.len(), photos, profiles, |own| views(grid, own, &lens));
    let gsd_m_per_px = spread(&finest);
    let lowest = |pick: fn(&(f64, f64)) -> f64| {
        overlaps
            .iter()
            .map(pick)
            .min_by(f64::total_cmp)
            .unwrap_or(0.0)
    };
    let front_overlap = lowest(|o| o.0);
    let side_overlap = lowest(|o| o.1);
    let min_views = views.iter().copied().min().unwrap_or(0);
    let short: Vec<usize> = (0..grid.len())
        .filter(|&i| views[i] < u32::from(targets.min_views))
        .collect();
    let gaps = gap_rings(grid, &short);
    CaptureQuality {
        meets_targets: grid.len() > 0
            && gaps.is_empty()
            && front_overlap >= targets.front_overlap - OVERLAP_TOLERANCE
            && side_overlap >= targets.side_overlap - OVERLAP_TOLERANCE,
        surfaces: vec![SurfaceStat {
            kind: SurfaceKind::Ground,
            gsd_m_per_px,
            front_overlap,
            side_overlap,
            min_views,
            profiles,
        }],
        gaps,
        expected_photos: u32::try_from(photos.len()).unwrap_or(u32::MAX),
        rings: Vec::new(),
    }
}

/// The samples' cells joined into areas, each given by its outer ring.
fn gap_rings(grid: &QualityGrid, samples: &[usize]) -> Vec<Vec<PlanPoint>> {
    if samples.is_empty() {
        return Vec::new();
    }
    let half = grid.spacing_m / 2.0;
    // On the grid's own plane, so the union works near zero.
    let squares: Vec<Vec<[f64; 2]>> = samples
        .iter()
        .map(|&i| {
            let p = grid.samples[i];
            let (x, y) = (p.x - grid.min.x, p.y - grid.min.y);
            vec![
                [x - half, y - half],
                [x + half, y - half],
                [x + half, y + half],
                [x - half, y + half],
            ]
        })
        .collect();
    let none: Vec<Vec<[f64; 2]>> = Vec::new();
    squares
        .overlay(&none, OverlayRule::Subject, FillRule::NonZero)
        .into_iter()
        .filter_map(|shape| shape.into_iter().next())
        .map(|outer| {
            outer
                .into_iter()
                .map(|[x, y]| {
                    plan_point(Utmk {
                        x: x + grid.min.x,
                        y: y + grid.min.y,
                    })
                })
                .collect()
        })
        .collect()
}
