//! The quality map: the capture site cut into square cells, each judged on what the analysis
//! stages saw of it.

use std::collections::{HashMap, HashSet};

use record_api::capture::CaptureSet;
use serde::{Deserialize, Serialize};
use simi_geo::drone::{Geodetic, LocalNed};
use simi_geo::{LonLat, ValidPolygon};
use utoipa::ToSchema;
use world_api::CaptureTargets;
use world_api::reshoot::{AnalysisStage, GeoPoint, ReshootReason};

use crate::colmap::SparseModel;
use crate::geometry::{self, Bounds, Grid, Photo, ViewStats, Weakness, stats};
use crate::ground::GroundModel;
use crate::predictor::CellPrediction;
use crate::sfm::{self, PointStats};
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

/// Square cells on the UTM-K plane (EPSG:5179). `QualityGridSpec` in OpenAPI, apart from the
/// mission planner's `GridSpec`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = QualityGridSpec)]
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
    let weights = input.weights;
    let targets = input.targets;
    let frame = site_frame(input.site);
    let grid = Grid::over(input.site, ground, &frame, weights);
    let (photos, skipped) = geometry::photos(input.captures, &frame, weights);
    let bounds = Bounds {
        max_gsd_m: targets.gsd_m_per_px * weights.geometry.max_gsd_ratio,
        max_incidence_deg: weights.geometry.max_incidence_deg,
    };
    let sightings = geometry::sightings(&grid, &photos, &bounds);

    let mut stages = vec![AnalysisStage::Geometry];
    let mut counts: Vec<bool> = photos.iter().map(|p| p.weak.is_none()).collect();
    let mut sfm = None;
    let mut points = None;
    if let Some(evidence) = &input.sfm {
        stages.push(AnalysisStage::PreviewSfm);
        let (summary, stats) = preview_sfm(evidence, input, &grid, &frame, &photos, &mut counts);
        sfm = Some(summary);
        points = stats;
    }
    let predicted = input.predicted.map(|p| {
        stages.push(AnalysisStage::Predictor);
        predictions(&grid, p)
    });

    let cells = grid
        .cells
        .iter()
        .enumerate()
        .map(|(c, cell)| {
            let views = &sightings[c];
            let counted = stats(
                views.iter().filter(|v| counts[v.photo]),
                targets.stereo_angle_deg,
            );
            let weak: Vec<Weakness> = views.iter().filter_map(|v| photos[v.photo].weak).collect();
            let judged = Judged {
                ground: cell.ground.is_some(),
                views: counted,
                weak: &weak,
                points: points.as_ref().map(|p: &Vec<PointStats>| p[c]),
                predicted: predicted.as_ref().and_then(|p| p[c]),
            };
            let (score, reasons) = judged.score(targets, weights, sfm_radius(&grid, weights));
            CellQuality {
                col: cell.col,
                row: cell.row,
                at: GeoPoint {
                    lat: cell.at.lat,
                    lon: cell.at.lon,
                },
                ground_h_m: cell.ground.map(Geodetic::h_m),
                views: counted.views,
                excluded_views: weak.len() as u32,
                angle_spread_deg: counted.spread_deg,
                stereo_pairs_in_window: counted.stereo_pairs,
                incidence_deg: counted.incidence_deg,
                gsd_m_per_px: counted.gsd_m,
                reproj_px: judged.points.and_then(|p| p.reproj_px),
                track_count: judged.points.map(|p| p.count),
                depth_uncertainty_m: judged.points.and_then(|p| p.sigma_m),
                predicted: judged.predicted,
                score,
                reasons,
            }
        })
        .collect();

    QualityMap {
        weights: weights.version,
        stages,
        targets: *targets,
        grid: grid.spec,
        cells,
        counted: photos.iter().filter(|p| p.weak.is_none()).count() as u32,
        skipped,
        sfm,
    }
}

/// The tangent frame every direction is measured in: at the middle of the site's bounding box.
fn site_frame(site: &ValidPolygon) -> LocalNed {
    let ring = site.ring();
    let (lon, lat) = ring.iter().fold(
        (
            (f64::INFINITY, f64::NEG_INFINITY),
            (f64::INFINITY, f64::NEG_INFINITY),
        ),
        |(lon, lat), p| {
            (
                (lon.0.min(p.lon), lon.1.max(p.lon)),
                (lat.0.min(p.lat), lat.1.max(p.lat)),
            )
        },
    );
    let centre = Geodetic::new((lat.0 + lat.1) / 2.0, (lon.0 + lon.1) / 2.0, 0.0)
        .expect("a valid polygon lies on the earth");
    LocalNed::new(centre)
}

fn sfm_radius(grid: &Grid, weights: &Weights) -> f64 {
    weights.sfm.radius_m.max(grid.spec.cell_m)
}

/// Marks unregistered photos as not counting, and places the sparse points when the model fits
/// the recorded positions.
fn preview_sfm(
    evidence: &SfmEvidence<'_>,
    input: &AssessInput<'_>,
    grid: &Grid,
    frame: &LocalNed,
    photos: &[Photo],
    counts: &mut [bool],
) -> (SfmSummary, Option<Vec<PointStats>>) {
    let model = evidence.model;
    let registered: HashMap<&str, usize> = model
        .images
        .iter()
        .enumerate()
        .map(|(n, i)| (i.name.as_str(), n))
        .collect();
    let attempted: Option<HashSet<&str>> = evidence
        .attempted
        .map(|names| names.iter().map(String::as_str).collect());
    let was_attempted = |name: &str| attempted.as_ref().is_none_or(|a| a.contains(name));

    let mut unregistered: Vec<String> = input
        .captures
        .records
        .iter()
        .map(|r| r.image.name.as_str())
        .filter(|name| was_attempted(name) && !registered.contains_key(name))
        .map(str::to_owned)
        .collect();
    unregistered.sort();
    unregistered.dedup();

    let mut pairs = Vec::new();
    for (n, photo) in photos.iter().enumerate() {
        match registered.get(photo.name.as_str()) {
            Some(&image) => {
                if counts[n] {
                    pairs.push((model.images[image].centre(), photo.ned));
                }
            }
            None if was_attempted(&photo.name) => counts[n] = false,
            None => {}
        }
    }
    let fit = sfm::align(&pairs).filter(|f| f.rms_m <= input.weights.sfm.max_alignment_rms_m);
    let stats = fit.as_ref().map(|fit| {
        let placed = sfm::place(model, fit, frame, &input.weights.sfm);
        sfm::cell_stats(grid, &placed, sfm_radius(grid, input.weights))
    });
    let summary = SfmSummary {
        registered: model.images.len() as u32,
        unregistered,
        alignment_rms_m: fit.map(|f| f.rms_m),
    };
    (summary, stats)
}

/// Per cell, the mean of the predictions that fall in it. A score outside 0 to 1 is no
/// prediction.
fn predictions(grid: &Grid, predicted: &[CellPrediction]) -> Vec<Option<f64>> {
    let mut sums = vec![(0.0, 0u32); grid.cells.len()];
    for p in predicted {
        if !(0.0..=1.0).contains(&p.score) {
            continue;
        }
        let Some(at) = simi_geo::tm::to_utmk_in_area(LonLat {
            lon: p.at.lon,
            lat: p.at.lat,
        }) else {
            continue;
        };
        if let Some(c) = grid.cell_at(at) {
            sums[c].0 += p.score;
            sums[c].1 += 1;
        }
    }
    sums.into_iter()
        .map(|(sum, n)| (n > 0).then(|| sum / f64::from(n)))
        .collect()
}

/// Everything one cell is scored on.
struct Judged<'a> {
    ground: bool,
    views: ViewStats,
    weak: &'a [Weakness],
    points: Option<PointStats>,
    predicted: Option<f64>,
}

impl Judged<'_> {
    fn score(
        &self,
        targets: &CaptureTargets,
        weights: &Weights,
        sfm_radius_m: f64,
    ) -> (f64, Vec<ReshootReason>) {
        if !self.ground {
            return (0.0, Vec::new());
        }
        let w = &weights.score;
        let g = &weights.geometry;
        let v = &self.views;
        let min_views = u32::from(targets.min_views.max(1));
        let mut parts = vec![
            (w.views, fraction(f64::from(v.views), f64::from(min_views))),
            (
                w.stereo,
                fraction(
                    f64::from(v.stereo_pairs),
                    f64::from(g.stereo_pairs_full.max(1)),
                ),
            ),
            (
                w.gsd,
                v.gsd_m
                    .map_or(0.0, |gsd| fraction(targets.gsd_m_per_px, gsd)),
            ),
            (w.spread, fraction(v.spread_deg, g.spread_full_deg)),
        ];
        let s = &weights.sfm;
        if let Some(points) = self.points {
            let area = std::f64::consts::PI * sfm_radius_m * sfm_radius_m;
            parts.push((
                w.reprojection,
                points.reproj_px.map_or(0.0, |e| {
                    ramp_down(e, s.reprojection_good_px, s.reprojection_bad_px)
                }),
            ));
            parts.push((
                w.points,
                fraction(f64::from(points.count), s.points_per_m2_full * area),
            ));
            parts.push((
                w.depth,
                points.sigma_m.map_or(0.0, |sigma| {
                    ramp_down(
                        sigma / targets.gsd_m_per_px,
                        s.depth_good_ratio,
                        s.depth_bad_ratio,
                    )
                }),
            ));
        }
        let total: f64 = parts.iter().map(|(w, _)| w).sum();
        let mut score = parts.iter().map(|(w, s)| w * s).sum::<f64>() / total;
        if let Some(p) = self.predicted {
            score = (1.0 - w.predictor) * score + w.predictor * p;
        }

        let mut reasons = Vec::new();
        if v.views == 0 {
            reasons.push(ReshootReason::Gap);
        } else if v.views < min_views {
            reasons.push(ReshootReason::FewViews {
                have: v.views.min(u32::from(u8::MAX)) as u8,
            });
        }
        let narrow =
            v.views >= 2 && v.stereo_pairs == 0 && v.spread_deg < targets.stereo_angle_deg.0;
        let deep = self
            .points
            .and_then(|p| p.sigma_m)
            .is_some_and(|sigma| sigma / targets.gsd_m_per_px >= s.depth_bad_ratio);
        if narrow || deep {
            reasons.push(ReshootReason::NarrowBaseline);
        }
        if v.gsd_m
            .is_some_and(|gsd| gsd > targets.gsd_m_per_px * (1.0 + g.gsd_tolerance))
        {
            reasons.push(ReshootReason::LowGsd);
        }
        if self
            .points
            .and_then(|p| p.reproj_px)
            .is_some_and(|e| e >= s.reprojection_bad_px)
        {
            reasons.push(ReshootReason::HighReprojection);
        }
        let short = !reasons.is_empty() || score < weights.plan.target_below;
        if short && !self.weak.is_empty() {
            let blurred = self.weak.iter().filter(|w| **w == Weakness::Image).count();
            reasons.push(if 2 * blurred >= self.weak.len() {
                ReshootReason::Blur
            } else {
                ReshootReason::PoseUncertain
            });
        }
        if self.predicted.is_some_and(|p| p < w.predicted_low) {
            reasons.push(ReshootReason::PredictedLowQuality);
        }
        (score, reasons)
    }
}

/// `value / full`, at most 1.
fn fraction(value: f64, full: f64) -> f64 {
    if full <= 0.0 {
        1.0
    } else {
        (value / full).clamp(0.0, 1.0)
    }
}

/// 1 at `good` or below, 0 at `bad` or above, straight between.
fn ramp_down(value: f64, good: f64, bad: f64) -> f64 {
    ((bad - value) / (bad - good)).clamp(0.0, 1.0)
}
