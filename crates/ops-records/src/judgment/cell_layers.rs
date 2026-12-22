//! The cell layer each check raises on the ledger: observation count, overlap, line metrics,
//! photo metric warnings, recorded facts (GNSS, shutter), the cell GSD, and layers that only
//! paint cannot-judge.
//!
//! A value is judged as a range. All of the range on the reshoot side is a reshoot, all of it on
//! the pass side a pass, a range across the line a warning. Values are `f32` because the old
//! engine kept them in `float32` arrays, and a Python float met those arrays as `float32`.
//!
//! The old engine's blur, image metric and reconstruction layers are not here: their inputs (photo
//! metrics, the quick 3D reconstruction) do not exist in Simi.

use super::geometry::{PrincipalAxisGrid, Window};
use super::ledger::Layer;
use super::thresholds::{MetricRule, ReshootLine, rule_of};
use super::vocabulary::{
    CellReason, Comparison, Metric, ReshootCause, UnjudgedReason, Verdict, WarnReason,
};

/// The state of an overlap cell. Only `Measured` and `ExcludedOnly` carry a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BandState {
    Unmeasured,
    Measured,
    /// Every pair covering the cell holds an excluded photo.
    ExcludedOnly,
    /// Every pair covering the cell holds a photo of unknown pose.
    PoseUnknownOnly,
    /// No pair or neighbour line to measure.
    NotApplicable,
    /// Only pairs across a missing shutter event cover the cell.
    EventsMissingOnly,
}

/// Per cell an overlap state and whole-percent nominal, lower and upper values.
#[derive(Debug, Clone, PartialEq)]
pub struct CellBand {
    pub state: Vec<BandState>,
    pub nominal: Vec<u8>,
    pub lower: Vec<u8>,
    pub upper: Vec<u8>,
}

/// A nominal value and the half width of its uncertainty.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Measured {
    pub value: f64,
    pub margin: f64,
}

impl Measured {
    pub fn lower(self) -> f64 {
        self.value - self.margin
    }

    pub fn upper(self) -> f64 {
        self.value + self.margin
    }
}

/// Cells of a grid window (row-major in the window) and the value seen there.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowValue<T> {
    pub window: Window,
    pub cells: Vec<bool>,
    pub value: T,
}

/// Per cell the lower, nominal and upper of the smallest GSD (cm) among the usable photos that saw
/// it. `NaN` where no photo saw it.
#[derive(Debug, Clone, PartialEq)]
pub struct CellGsd {
    pub best: Vec<f32>,
    pub nominal: Vec<f32>,
    pub worst: Vec<f32>,
}

fn rule(metric: Metric) -> MetricRule {
    rule_of(metric).unwrap_or_else(|| panic!("{metric:?} has a threshold row"))
}

fn lines(rule: &MetricRule) -> (f64, ReshootLine) {
    match (rule.pass_line, rule.reshoot_line) {
        (Some(pass), Some(reshoot)) => (pass.value, reshoot),
        _ => panic!("{:?} has a pass and a reshoot line", rule.metric),
    }
}

/// An empty layer: no cell graded, reason `within_uncertainty`, no value.
fn blank(metric: Metric, rule: Option<MetricRule>, cells: usize, reason: CellReason) -> Layer {
    Layer {
        metric,
        rank: vec![None; cells],
        reason: vec![reason; cells],
        value: vec![f32::NAN; cells],
        rule,
        marks_ran: true,
    }
}

const UNCERTAIN: CellReason = CellReason::WithinUncertainty;
const THRESHOLD: CellReason = CellReason::Threshold;

/// Global cell indexes of the window cells that are set and inside the extent.
fn window_cells<'a>(
    grid: &'a PrincipalAxisGrid,
    window: &'a Window,
    cells: &'a [bool],
    inside: &'a [bool],
) -> impl Iterator<Item = usize> + 'a {
    cells
        .iter()
        .enumerate()
        .filter(|(_, on)| **on)
        .map(move |(k, _)| {
            let row = window.rows.start + k / window.width();
            row * grid.nx + window.cols.start + k % window.width()
        })
        .filter(move |&c| inside[c])
}

/// Observation counts: upper, nominal and lower bound of usable photos, and the upper bound of
/// every photo, usable or not.
#[derive(Debug, Clone, Copy)]
pub struct ObservationCounts<'a> {
    pub upper: &'a [u16],
    pub nominal: &'a [u16],
    pub lower: &'a [u16],
    pub any_upper: &'a [u16],
}

pub fn observation_layer(
    counts: ObservationCounts,
    inside: &[bool],
    pose_unknown: &[bool],
) -> Layer {
    let rule = rule(Metric::ObservationCount);
    let (keep, drop) = lines(&rule);
    let grade = |count: u16| {
        let count = f64::from(count);
        if count < drop.value {
            Verdict::Reshoot
        } else if count < keep {
            Verdict::Warn
        } else {
            Verdict::Pass
        }
    };
    let mut layer = blank(
        Metric::ObservationCount,
        Some(rule),
        inside.len(),
        UNCERTAIN,
    );
    for cell in 0..inside.len() {
        let (upper, lower) = (counts.upper[cell], counts.lower[cell]);
        let (high, low) = (grade(upper), grade(lower));
        let certain_fail = f64::from(upper) < drop.value;
        let (rank, reason) = if certain_fail {
            let reason = if counts.any_upper[cell] == 0 {
                ReshootCause::NoImages
            } else if upper == 0 {
                ReshootCause::ImagesUnusable
            } else {
                ReshootCause::Threshold
            };
            (Verdict::Reshoot, reason.into())
        } else if high == low {
            let reason = if high == Verdict::Warn {
                WarnReason::BelowMinimum.into()
            } else {
                UNCERTAIN
            };
            (high, reason)
        } else {
            (Verdict::Warn, UNCERTAIN)
        };
        // A photo of unknown pose could have seen this ground, so it is not certainly unseen.
        let hidden = certain_fail && pose_unknown[cell];
        layer.rank[cell] = inside[cell].then_some(if hidden { Verdict::CannotJudge } else { rank });
        layer.reason[cell] = if hidden {
            UnjudgedReason::PoseUnknown.into()
        } else {
            reason
        };
        layer.value[cell] = match (hidden, certain_fail) {
            (true, _) => f32::NAN,
            (false, true) => f32::from(upper),
            (false, false) => f32::from(counts.nominal[cell]),
        };
    }
    layer
}

/// A measured cell is graded by its range. A cell whose covering pairs all hold an excluded photo
/// has no overlap value and only warns (`photo_excluded_nearby`); the observation count judges it.
/// A cell covered only by photos of unknown pose, or only by pairs across a missing shutter event,
/// is cannot-judge. A cell with no pair or neighbour line to measure counts as checked.
pub fn overlap_layer(metric: Metric, band: &CellBand, rugged: bool, inside: &[bool]) -> Layer {
    let rule = rule(metric).on_site(rugged);
    let (keep, drop) = lines(&rule);
    let mut layer = blank(metric, Some(rule), inside.len(), UNCERTAIN);
    for cell in 0..inside.len() {
        let (lower, upper) = (f64::from(band.lower[cell]), f64::from(band.upper[cell]));
        let (fail, passed) = (upper < drop.value, lower >= keep);
        let (graded, graded_reason) = if fail {
            (Verdict::Reshoot, THRESHOLD)
        } else if passed {
            (Verdict::Pass, UNCERTAIN)
        } else if lower >= drop.value {
            (Verdict::Warn, WarnReason::RuggedSiteDerived.into())
        } else {
            (Verdict::Warn, UNCERTAIN)
        };
        let state = if inside[cell] {
            band.state[cell]
        } else {
            BandState::Unmeasured
        };
        if matches!(state, BandState::Measured | BandState::ExcludedOnly) {
            layer.value[cell] = f32::from(band.nominal[cell]);
        }
        layer.reason[cell] = graded_reason;
        layer.rank[cell] = match state {
            BandState::Measured => Some(graded),
            BandState::NotApplicable => Some(Verdict::Pass),
            BandState::ExcludedOnly => {
                layer.reason[cell] = WarnReason::PhotoExcludedNearby.into();
                Some(Verdict::Warn)
            }
            BandState::PoseUnknownOnly => {
                layer.reason[cell] = UnjudgedReason::PoseUnknown.into();
                Some(Verdict::CannotJudge)
            }
            BandState::EventsMissingOnly => {
                layer.reason[cell] = UnjudgedReason::ShutterEventsMissing.into();
                Some(Verdict::CannotJudge)
            }
            BandState::Unmeasured => None,
        };
    }
    layer
}

/// A line metric (compared to a maximum) graded by its range and painted on the line's strip.
/// Where strips overlap the worse grade stays.
pub fn line_layer(
    metric: Metric,
    strips: &[WindowValue<Measured>],
    grid: &PrincipalAxisGrid,
    inside: &[bool],
) -> Layer {
    let rule = rule(metric);
    let (keep, drop) = lines(&rule);
    let mut layer = blank(metric, Some(rule), inside.len(), UNCERTAIN);
    for strip in strips {
        let measured = strip.value;
        let (level, why) = if measured.lower() >= drop.value {
            (Verdict::Reshoot, THRESHOLD)
        } else if measured.upper() < keep {
            (Verdict::Pass, UNCERTAIN)
        } else {
            (Verdict::Warn, UNCERTAIN)
        };
        for cell in window_cells(grid, &strip.window, &strip.cells, inside) {
            if layer.rank[cell].is_none_or(|rank| rank < level) {
                layer.rank[cell] = Some(level);
                layer.reason[cell] = why;
                layer.value[cell] = measured.value as f32;
            }
        }
    }
    layer
}

/// Photo metric warnings at a limit: a photo kept in the observations that breaks or straddles the
/// limit warns the cells it saw (`within_uncertainty`), a line that is off as a whole warns its
/// strip (`line_systematic_deviation`). Where they overlap the larger value stays.
pub fn photo_layer(
    metric: Metric,
    limit: f64,
    photos: &[WindowValue<f64>],
    lines: &[WindowValue<f64>],
    grid: &PrincipalAxisGrid,
    inside: &[bool],
) -> Layer {
    let mut rule = rule(metric);
    rule.pass_line = rule.pass_line.map(|line| super::thresholds::Line {
        value: limit,
        ..line
    });
    let mut layer = blank(metric, Some(rule), inside.len(), UNCERTAIN);
    for (pieces, reason) in [
        (photos, None),
        (lines, Some(WarnReason::LineSystematicDeviation)),
    ] {
        for piece in pieces {
            for cell in window_cells(grid, &piece.window, &piece.cells, inside) {
                layer.rank[cell] = Some(Verdict::Warn);
                if let Some(reason) = reason {
                    layer.reason[cell] = reason.into();
                }
                layer.value[cell] = layer.value[cell].max(piece.value as f32);
            }
        }
    }
    layer
}

/// A fact the record states for certain (satellite count, HDOP, a shutter at command time) warns
/// the cells the photo saw. Overlapping cells keep the worse value, or with `add` the sum (as for
/// the count of command-time photos that saw a cell).
pub fn flagged_layer(
    metric: Metric,
    pieces: &[WindowValue<f64>],
    grid: &PrincipalAxisGrid,
    inside: &[bool],
    add: bool,
) -> Layer {
    let rule = rule(metric);
    let mut layer = blank(metric, Some(rule), inside.len(), violation(&rule));
    for piece in pieces {
        let size = piece.value as f32;
        for cell in window_cells(grid, &piece.window, &piece.cells, inside) {
            layer.rank[cell] = Some(Verdict::Warn);
            let value = &mut layer.value[cell];
            *value = match (add, rule.comparison) {
                (true, _) => (if value.is_nan() { 0.0 } else { *value }) + size,
                (false, Comparison::Min) => value.min(size),
                (false, Comparison::Max) => value.max(size),
            };
        }
    }
    layer
}

/// The cell GSD against the scale grade's limit. All of the range within the limit passes, all of
/// it past the limit is a reshoot, across it a warning. A cell no photo certainly saw (`worst` is
/// `NaN`) cannot pass. `None` when the camera's pixel count is unknown. With `only`, the limit
/// holds only on those cells, as plans of different limits share one judgment.
pub fn gsd_layer(
    gsd: Option<&CellGsd>,
    inside: &[bool],
    limit_cm: f64,
    only: Option<&[bool]>,
) -> Option<Layer> {
    let gsd = gsd?;
    let limit = limit_cm as f32;
    let mut layer = blank(
        Metric::Gsd,
        Some(rule(Metric::Gsd).with_limit(limit_cm)),
        inside.len(),
        UNCERTAIN,
    );
    for cell in 0..inside.len() {
        let best = gsd.best[cell];
        if !inside[cell] || best.is_nan() || only.is_some_and(|only| !only[cell]) {
            continue;
        }
        layer.rank[cell] = Some(if best > limit {
            layer.reason[cell] = THRESHOLD;
            Verdict::Reshoot
        } else if gsd.worst[cell] <= limit {
            Verdict::Pass
        } else {
            Verdict::Warn
        });
        let nominal = gsd.nominal[cell];
        layer.value[cell] = if nominal.is_nan() { best } else { nominal };
    }
    Some(layer)
}

/// A layer that only paints cannot-judge. It does not count as its check having run.
pub fn painted_layer(cells: &[bool], metric: Metric, reason: CellReason) -> Layer {
    Layer {
        rank: cells
            .iter()
            .map(|&on| on.then_some(Verdict::CannotJudge))
            .collect(),
        marks_ran: false,
        ..blank(metric, None, cells.len(), reason)
    }
}

fn violation(rule: &MetricRule) -> CellReason {
    match rule.comparison {
        Comparison::Min => WarnReason::BelowMinimum.into(),
        Comparison::Max => WarnReason::AboveMaximum.into(),
    }
}
