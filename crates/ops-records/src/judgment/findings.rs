//! The findings: what each area's cells say, layer by layer and by the checks that did not run,
//! and what the whole sortie says. The list keeps the sortie-wide findings, then each listed
//! area's lead finding, then the rest, up to the list's cap.

use std::collections::HashSet;

use super::answer::{FindingRow, MeasuredWhy, MissingInput, Unavailable};
use super::capture_geometry::CaptureGeometry;
use super::geometry::PlanLines;
use super::ledger::{AreaCells, ClosedLedger, Layer};
use super::photo_usability::{MIN_SHUTTER_ALT_M, Systematic};
use super::py::py_round;
use super::sun::sun_elevation_deg;
use super::thresholds::rule_of;
use super::vocabulary::{
    Basis, Capability, CellReason, Comparison, MeasuredReason, Metric, SourceId, Unit,
    UnjudgedReason, Verdict, WarnReason,
};

pub const MAX_LISTED_RESHOOT_AREAS: usize = 30;
pub const MAX_LISTED_OTHER_AREAS: usize = 10;
pub const MAX_LISTED_FINDINGS: usize = 54;

/// The weakest basis rank: a cannot-judge finding sorts after every measured one of its grade.
const UNJUDGED_STRENGTH: usize = 6;

#[derive(Debug, Clone, PartialEq)]
pub enum Said {
    Measured {
        value: f64,
        unit: Unit,
        threshold: Option<f64>,
        comparison: Option<Comparison>,
        basis: Basis,
        source: SourceId,
        cause: CellReason,
    },
    Unjudged {
        reason: UnjudgedReason,
        needs: Option<Capability>,
    },
}

/// A finding before it is numbered. `strength` and `cells` order an area's findings.
#[derive(Debug, Clone, PartialEq)]
pub struct Finding {
    pub rank: Verdict,
    pub strength: usize,
    pub cells: usize,
    pub metric: Metric,
    pub said: Said,
}

impl Finding {
    fn unjudged(
        metric: Metric,
        reason: UnjudgedReason,
        needs: Option<Capability>,
        cells: usize,
    ) -> Self {
        Self {
            rank: Verdict::CannotJudge,
            strength: UNJUDGED_STRENGTH,
            cells,
            metric,
            said: Said::Unjudged { reason, needs },
        }
    }

    /// A sortie-wide cannot-judge finding; `needs` only when that capability is missing.
    pub fn sortie_unjudged(
        metric: Metric,
        reason: UnjudgedReason,
        needs: Option<Capability>,
        available: &HashSet<Capability>,
    ) -> Self {
        Self::unjudged(metric, reason, needs.filter(|n| !available.contains(n)), 0)
    }

    /// A sortie-wide measured finding: pass or warn against the metric's pass line.
    pub fn sortie_measure(
        metric: Metric,
        value: f64,
        threshold: f64,
        passed: bool,
        cause: CellReason,
    ) -> Self {
        let rule = rule_of(metric).expect("a measured metric has a rule");
        let line = rule
            .pass_line
            .expect("a sortie-wide metric has a pass line");
        Self {
            rank: if passed { Verdict::Pass } else { Verdict::Warn },
            strength: 0,
            cells: 0,
            metric,
            said: Said::Measured {
                value,
                unit: rule.unit,
                threshold: Some(threshold),
                comparison: Some(rule.comparison),
                basis: line.basis,
                source: line.source,
                cause,
            },
        }
    }

    /// The area finding of a reinspection seam: its area (m²), against no threshold.
    pub fn area_estimate(cells: usize, cell_m2: f64, cause: CellReason) -> Self {
        Self {
            rank: Verdict::Warn,
            strength: Basis::Estimate as usize,
            cells,
            metric: Metric::ObservationCount,
            said: Said::Measured {
                value: (cells as f64 * cell_m2).round_ties_even(),
                unit: Unit::M2,
                threshold: None,
                comparison: None,
                basis: Basis::Estimate,
                source: SourceId::OurEstimate,
                cause,
            },
        }
    }

    pub fn render(
        &self,
        ids: (&str, &str),
        evidence_id: String,
        area_number: Option<usize>,
    ) -> FindingRow {
        let (device_id, sortie_id) = (ids.0.to_owned(), ids.1.to_owned());
        let area_id = area_number.map(|n| format!("area-{n}"));
        match &self.said {
            Said::Unjudged { .. } if self.metric == Metric::Blur => FindingRow::Unavailable {
                device_id,
                sortie_id,
                evidence_id,
                metric: self.metric,
                area_id,
                verdict: Verdict::CannotJudge,
                state: Unavailable::Unavailable,
                input: MissingInput::Blur,
            },
            Said::Unjudged { reason, needs } => FindingRow::Unjudged {
                device_id,
                sortie_id,
                evidence_id,
                metric: self.metric,
                area_id,
                verdict: Verdict::CannotJudge,
                reason: *reason,
                needs: *needs,
                reference_value: None,
                action: reason.action(),
            },
            Said::Measured {
                value,
                unit,
                threshold,
                comparison,
                basis,
                source,
                cause,
            } => {
                let verdict = self.rank;
                let warn = || {
                    WarnReason::from_word(cause.word()).expect("a warning cause is a warn reason")
                };
                let reason = match verdict {
                    Verdict::Pass => MeasuredWhy::Measured(MeasuredReason::WithinLimit),
                    Verdict::Warn => MeasuredWhy::Warn(warn()),
                    _ if *comparison == Some(Comparison::Min) => {
                        MeasuredWhy::Measured(MeasuredReason::BelowMinimum)
                    }
                    _ => MeasuredWhy::Measured(MeasuredReason::AboveMaximum),
                };
                FindingRow::Measured {
                    device_id,
                    sortie_id,
                    evidence_id,
                    metric: self.metric,
                    area_id,
                    verdict,
                    value: py_round(*value, 2),
                    unit: *unit,
                    threshold: threshold.map(|t| py_round(t, 2)),
                    comparison: *comparison,
                    basis: *basis,
                    source: *source,
                    cause: (verdict != Verdict::Pass).then_some(*cause),
                    reason,
                    action: verdict
                        .measured_action()
                        .expect("a measured grade has an action"),
                }
            }
        }
    }
}

fn window_cells(area: &AreaCells, nx: usize) -> impl Iterator<Item = (usize, usize)> + '_ {
    let w = area.window.width();
    area.cells
        .iter()
        .enumerate()
        .filter(|(_, on)| **on)
        .map(move |(k, _)| {
            (
                k,
                (area.window.rows.start + k / w) * nx + area.window.cols.start + k % w,
            )
        })
}

/// Per layer, the worst grade it gave the area's cells, one finding per reason; then the checks
/// that did not run there. Sorted worst first, strongest basis first, most cells first, with the
/// first finding of the area's own grade in front.
pub fn area_findings(
    area: &AreaCells,
    ledger: &ClosedLedger,
    available: &HashSet<Capability>,
) -> Vec<Finding> {
    let nx = ledger.grid().nx;
    let inside = ledger.inside();
    let mut out = Vec::new();
    for layer in ledger.layers() {
        let cells: Vec<usize> = window_cells(area, nx)
            .map(|(_, g)| g)
            .filter(|&g| layer.rank[g].is_some() && inside[g])
            .collect();
        let Some(worst) = cells.iter().filter_map(|&g| layer.rank[g]).max() else {
            continue;
        };
        if worst == Verdict::Pass {
            continue;
        }
        let at: Vec<usize> = cells
            .into_iter()
            .filter(|&g| layer.rank[g] == Some(worst))
            .collect();
        if area.small_patch && worst == Verdict::Reshoot {
            out.push(measured(layer, &at, Verdict::Warn, CellReason::SmallPatch));
            continue;
        }
        let mut counts: Vec<(CellReason, usize)> = Vec::new();
        for &g in &at {
            let reason = layer.reason[g];
            match counts.iter_mut().find(|(r, _)| *r == reason) {
                Some((_, n)) => *n += 1,
                None => counts.push((reason, 1)),
            }
        }
        counts.sort_by_key(|c| std::cmp::Reverse(c.1));
        for (reason, n) in counts {
            let here: Vec<usize> = at
                .iter()
                .copied()
                .filter(|&g| layer.reason[g] == reason)
                .collect();
            if worst == Verdict::CannotJudge {
                let reason = UnjudgedReason::from_word(reason.word())
                    .expect("a cannot-judge cell reason is an unjudged reason");
                out.push(Finding::unjudged(layer.metric, reason, None, n));
            } else {
                out.push(measured(layer, &here, worst, reason));
            }
        }
    }
    for missing in ledger.not_run() {
        let count = window_cells(area, nx)
            .filter(|&(_, g)| missing.cells[g])
            .count();
        if count > 0 {
            let needs = missing.why.needs.filter(|n| !available.contains(n));
            out.push(Finding::unjudged(
                missing.metric,
                missing.why.reason,
                needs,
                count,
            ));
        }
    }
    out.sort_by(|a, b| {
        b.rank
            .cmp(&a.rank)
            .then(a.strength.cmp(&b.strength))
            .then(b.cells.cmp(&a.cells))
    });
    if let Some(lead) = out.iter().position(|f| f.rank == area.verdict) {
        let first = out.remove(lead);
        out.insert(0, first);
    }
    out
}

fn measured(layer: &Layer, at: &[usize], rank: Verdict, reason: CellReason) -> Finding {
    let rule = layer.rule.expect("a grading layer has a rule");
    let pass = rule.pass_line.expect("a grading layer has a pass line");
    let reshoot = rule.reshoot_line.map(|l| {
        let basis = Basis::from_word(l.basis.word()).expect("a reshoot basis is a basis");
        (l.value, basis, l.source)
    });
    let small = reason == CellReason::SmallPatch;
    let (value, basis, source) = match reshoot {
        Some(line) if (rank == Verdict::Reshoot && !small) || small => line,
        _ => (pass.value, pass.basis, pass.source),
    };
    let values: Vec<f32> = at
        .iter()
        .map(|&g| layer.value[g])
        .filter(|v| !v.is_nan())
        .collect();
    let high = (rule.comparison == Comparison::Min) == (rank == Verdict::Reshoot);
    let pick = if values.is_empty() {
        value
    } else if high {
        f64::from(values.iter().copied().fold(f32::NEG_INFINITY, f32::max))
    } else {
        f64::from(values.iter().copied().fold(f32::INFINITY, f32::min))
    };
    Finding {
        rank,
        strength: basis as usize,
        cells: at.len(),
        metric: layer.metric,
        said: Said::Measured {
            value: pick,
            unit: rule.unit,
            threshold: Some(value),
            comparison: Some(rule.comparison),
            basis,
            source,
            cause: reason,
        },
    }
}

/// A photo metric shifted across the whole sortie within its limit.
pub fn systematic_warn(s: &Systematic) -> Finding {
    let metric = s.metric.metric();
    let rule = rule_of(metric).expect("a photo metric has a rule");
    let line = rule
        .exclude_line
        .expect("a photo metric has an exclude line");
    Finding {
        rank: Verdict::Warn,
        strength: 0,
        cells: 0,
        metric,
        said: Said::Measured {
            value: py_round(s.value, 2),
            unit: rule.unit,
            threshold: Some(s.limit),
            comparison: Some(rule.comparison),
            basis: line.basis,
            source: line.source,
            cause: CellReason::AltitudeFrameInconsistent,
        },
    }
}

/// The lowest sun over the shutters taken in the air, at the middle of the extent.
pub fn sun_finding(geometry: &CaptureGeometry, rugged: bool) -> Option<Finding> {
    let times: Vec<i64> = geometry
        .group_photos
        .iter()
        .flatten()
        .filter(|p| p.alt_rel_m.is_none_or(|a| a >= MIN_SHUTTER_ALT_M))
        .map(|p| p.at_us)
        .collect();
    if times.is_empty() {
        return None;
    }
    let centre = geometry
        .extent
        .as_ref()
        .and_then(|e| e.area.centroid())
        .unwrap_or([0.0, 0.0]);
    let (lon, lat) = geometry.frame.lonlat(centre[0], centre[1]);
    let lowest = times
        .iter()
        .map(|&at| sun_elevation_deg(at, lat, lon))
        .fold(f64::INFINITY, f64::min);
    let lowest = py_round(lowest, 2);
    let line = rule_of(Metric::SunElevation)
        .and_then(|r| r.on_site(rugged).pass_line)
        .expect("the sun elevation has a pass line");
    Some(Finding::sortie_measure(
        Metric::SunElevation,
        lowest,
        line.value,
        lowest >= line.value,
        CellReason::BelowMinimum,
    ))
}

/// The share (%) of extent cells seen by five photos or more, nominally.
pub fn share_5plus(geometry: &CaptureGeometry, nominal: &[u16]) -> f64 {
    let keep = rule_of(Metric::ObservationCount)
        .and_then(|r| r.pass_line)
        .expect("the observation count has a pass line")
        .value;
    let inside = geometry.inside.iter().filter(|i| **i).count();
    if inside == 0 {
        return 0.0;
    }
    let seen = geometry
        .inside
        .iter()
        .zip(nominal)
        .filter(|(i, n)| **i && f64::from(**n) >= keep)
        .count();
    py_round(100.0 * seen as f64 / inside as f64, 1)
}

pub fn share_finding(geometry: &CaptureGeometry) -> Option<Finding> {
    let counts = geometry.counts.as_ref()?;
    if !geometry.inside.contains(&true) {
        return None;
    }
    let line = rule_of(Metric::Observed5plusShare)
        .and_then(|r| r.pass_line)
        .expect("the 5+ share has a pass line");
    let share = share_5plus(geometry, &counts.nominal);
    Some(Finding::sortie_measure(
        Metric::Observed5plusShare,
        share,
        line.value,
        share >= line.value,
        CellReason::BelowMinimum,
    ))
}

/// What the whole sortie says beside the cells: checks that could not run at all, systematic
/// photo shifts, the sun, the 5+ share, missed shutters, skipped shutter numbers, an unused RTK
/// and camera positions that cannot be the reference.
#[expect(
    clippy::too_many_arguments,
    reason = "the old engine's sortie-wide rows read them all"
)]
pub fn sortie_findings(
    geometry: &CaptureGeometry,
    lines: Option<&PlanLines>,
    camera_known: bool,
    blur: (UnjudgedReason, Option<Capability>),
    missing: usize,
    rugged: bool,
    available: &HashSet<Capability>,
    rtk_unused: bool,
) -> Vec<Finding> {
    let unjudged =
        |metric, reason, needs| Finding::sortie_unjudged(metric, reason, needs, available);
    let mut rows = vec![unjudged(Metric::Blur, blur.0, blur.1)];
    if geometry.extent.is_none() {
        rows.push(if camera_known {
            unjudged(
                Metric::ObservationCount,
                UnjudgedReason::ExtentUnknown,
                None,
            )
        } else {
            unjudged(
                Metric::ObservationCount,
                UnjudgedReason::CameraUnknown,
                Some(Capability::CameraSensor),
            )
        });
    }
    if geometry.yaw_conflict {
        rows.push(unjudged(
            Metric::ObservationCount,
            UnjudgedReason::GimbalYawFrameInconsistent,
            Some(Capability::GimbalAttitude),
        ));
    }
    if lines.is_some_and(|l| l.oblique() == Some(true)) {
        rows.push(unjudged(
            Metric::CameraTilt,
            UnjudgedReason::ProfileNotSupported,
            None,
        ));
    }
    for s in &geometry.rulings.systematic {
        rows.push(if s.blocks {
            unjudged(
                s.metric.metric(),
                UnjudgedReason::AltitudeFrameInconsistent,
                None,
            )
        } else {
            systematic_warn(s)
        });
    }
    rows.extend(sun_finding(geometry, rugged));
    rows.extend(share_finding(geometry));
    if let Some(extent) = &geometry.extent {
        let flown: HashSet<usize> = extent.attempted.iter().map(|s| s.line).collect();
        if missing > flown.len() {
            rows.push(Finding::sortie_measure(
                Metric::ShutterCount,
                missing as f64,
                flown.len() as f64,
                false,
                CellReason::CountMismatch,
            ));
        }
    }
    if let Some(gaps) = geometry.seq_gap_total.filter(|g| *g > 0) {
        rows.push(Finding::sortie_measure(
            Metric::ShutterSeq,
            gaps as f64,
            0.0,
            false,
            CellReason::AboveMaximum,
        ));
    }
    if rtk_unused {
        let line = rule_of(Metric::RtkFixedShare)
            .and_then(|r| r.pass_line)
            .expect("the RTK fixed share has a pass line");
        rows.push(Finding::sortie_measure(
            Metric::RtkFixedShare,
            0.0,
            line.value,
            false,
            CellReason::RegisteredRtkUnused,
        ));
    }
    if let Some(block) = geometry.rtk_block {
        let reason = match block {
            super::photo_usability::RtkBlock::NoRtkFix => UnjudgedReason::NoRtkFix,
            super::photo_usability::RtkBlock::RtkPartialFix => UnjudgedReason::RtkPartialFix,
        };
        rows.push(unjudged(Metric::GnssFixType, reason, Some(Capability::Rtk)));
    }
    rows
}

/// Which finding goes where in the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    Sortie(usize),
    Area { area: usize, finding: usize },
}

/// The numbered list: `(area number, slot)` in evidence order. `areas` holds each area's number,
/// grade and findings in area order; only areas with findings are listed.
pub fn listed(
    areas: &[(usize, Verdict, usize)],
    sortie_wide: usize,
) -> (Vec<usize>, Vec<(Option<usize>, Slot)>) {
    let reshoot: Vec<usize> = areas
        .iter()
        .enumerate()
        .filter(|(_, a)| a.1 == Verdict::Reshoot)
        .map(|(i, _)| i)
        .take(MAX_LISTED_RESHOOT_AREAS)
        .collect();
    let others: Vec<usize> = areas
        .iter()
        .enumerate()
        .filter(|(_, a)| a.1 != Verdict::Reshoot)
        .map(|(i, _)| i)
        .take(MAX_LISTED_OTHER_AREAS)
        .collect();
    let mut picked_areas: Vec<usize> = reshoot.into_iter().chain(others).collect();
    picked_areas.sort_by_key(|&i| areas[i].0);
    picked_areas.truncate(MAX_LISTED_FINDINGS.saturating_sub(sortie_wide));
    let mut picked: Vec<(Option<usize>, Slot)> =
        (0..sortie_wide).map(|i| (None, Slot::Sortie(i))).collect();
    picked.extend(picked_areas.iter().map(|&i| {
        (
            Some(areas[i].0),
            Slot::Area {
                area: i,
                finding: 0,
            },
        )
    }));
    for &i in &picked_areas {
        picked.extend((1..areas[i].2).map(|f| {
            (
                Some(areas[i].0),
                Slot::Area {
                    area: i,
                    finding: f,
                },
            )
        }));
    }
    picked.truncate(MAX_LISTED_FINDINGS);
    picked.sort_by_key(|(number, _)| (number.is_some(), number.unwrap_or(0)));
    (picked_areas, picked)
}
