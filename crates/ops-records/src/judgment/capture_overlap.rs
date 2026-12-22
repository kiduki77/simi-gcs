//! Overlaps measured from the photo masks on the terrain: per line band the forward overlap of the
//! line's pairs in original shutter order, per pair of neighbour lines the side overlap along the
//! line in slabs, and the line metrics.
//!
//! A pair is two shutter-order neighbours of one sortie, and covers the stretch of its line band
//! between their nadirs. A cell's forward overlap is the largest usable pair over the band it lies
//! in; pairs across neighbour lines do not count. Side overlap is painted between the two centre
//! lines. Cell values are whole percents (lower floored, upper ceiled) with a state that says what
//! the value means; each carries a margin (percentage points) from position, attitude and height
//! errors.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::cell_layers::{BandState, CellBand, Measured};
use super::geometry::{
    AttemptedSpan, PlanLine, PlanLines, PrincipalAxisGrid, Window, Xy, along_range, photo_reach_m,
    py_hypot,
};
use super::ground_photos::{GroundCells, PhotoKey, PhotoSight};
use super::ground_surface::median;
use super::photo_usability::{JudgedPhoto, PhotoReading};
use super::vocabulary::PhotoIssueReason;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairKind {
    Usable,
    Excluded,
    PoseUnknown,
    EventsMissing,
}

/// Shutter-order neighbours of one sortie. Excluded or unknown-pose photos are not skipped to
/// make a new pair.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverlapPair {
    pub sortie: usize,
    /// Index into [`PlanLines::lines`].
    pub line: usize,
    pub first: u32,
    pub second: u32,
    pub kind: PairKind,
    /// `None` with a photo of unknown pose, or across missing shutter events.
    pub overlap_pct: Option<Measured>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LineMeasure {
    pub line: usize,
    /// The median forward overlap (%) of the usable pairs.
    pub forward_pct: Option<Measured>,
    /// The median centre GSD (cm) of the usable photos. `None` without a pixel count or photos.
    pub gsd_cm: Option<Measured>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CaptureOverlap {
    pub forward: CellBand,
    /// `None` with a single plan line.
    pub side: Option<CellBand>,
    pub pairs: Vec<OverlapPair>,
}

/// `chains` holds per sortie the photos in original shutter order, ground shutters left out.
/// `event_seqs` maps (sortie, shutter number) to the flight controller's number, only for sorties
/// whose photo files came without shutter events to tie them; a neighbour pair that skips a number
/// gets no forward overlap.
pub fn measure_overlap(
    cells: &GroundCells,
    readings: &[PhotoReading],
    chains: &[Vec<JudgedPhoto>],
    lines: &PlanLines,
    attempted: &[AttemptedSpan],
    event_seqs: &HashMap<PhotoKey, i64>,
) -> CaptureOverlap {
    let grid = &cells.grid;
    let sights: HashMap<PhotoKey, &PhotoSight> = cells
        .sights
        .iter()
        .map(|s| ((s.sortie, s.number), s))
        .collect();
    let pairs = pairs(grid, &sights, readings, chains, lines, event_seqs);
    let forward = forward(grid, &pairs, lines, attempted);
    let side = lines
        .spacing_m()
        .map(|_| side(grid, &cells.inside, &sights, readings, lines, attempted));
    CaptureOverlap {
        forward,
        side,
        pairs: pairs.into_iter().map(|(p, _)| p).collect(),
    }
}

/// Per line the measured forward overlap (median of the usable pairs) and the median GSD of the
/// usable photos. Pass only photos measured over terrain. The pixel angle comes from the camera of
/// the line's plan unit.
pub fn line_measures(
    readings: &[PhotoReading],
    pairs: &[OverlapPair],
    excluded: &BTreeSet<PhotoKey>,
    lines: &PlanLines,
) -> BTreeMap<usize, LineMeasure> {
    let ifov = |line: usize| lines.unit_of(&lines.lines[line]).camera.ifov();
    let mut forwards: BTreeMap<usize, Vec<Measured>> = BTreeMap::new();
    for pair in pairs {
        if let (PairKind::Usable, Some(pct)) = (pair.kind, pair.overlap_pct) {
            forwards.entry(pair.line).or_default().push(pct);
        }
    }
    let mut gsds: BTreeMap<usize, Vec<Measured>> = BTreeMap::new();
    for r in readings {
        if let Some(ifov) = ifov(r.line)
            && !excluded.contains(&(r.sortie, r.number))
            && r.height_m > 0.0
        {
            let gsd = r.height_m * ifov * 100.0;
            gsds.entry(r.line).or_default().push(Measured {
                value: gsd,
                margin: gsd * r.sigma_h_m / r.height_m,
            });
        }
    }
    let numbers: BTreeSet<usize> = forwards
        .keys()
        .chain(gsds.keys())
        .copied()
        .chain(readings.iter().map(|r| r.line))
        .collect();
    numbers
        .into_iter()
        .map(|line| {
            let measure = LineMeasure {
                line,
                forward_pct: median_measured(forwards.get(&line)),
                gsd_cm: median_measured(gsds.get(&line)),
            };
            (line, measure)
        })
        .collect()
}

/// The two ends (frame metres) of the stretch a pair covers along its line.
#[derive(Debug, Clone, Copy)]
struct Stretch {
    start: Xy,
    stop: Xy,
}

/// Shutter-order neighbours. A pair belongs to a line only when the nearest attached photos on
/// either side attach to that same line (no turn pairs).
fn pairs(
    grid: &PrincipalAxisGrid,
    sights: &HashMap<PhotoKey, &PhotoSight>,
    readings: &[PhotoReading],
    chains: &[Vec<JudgedPhoto>],
    lines: &PlanLines,
    event_seqs: &HashMap<PhotoKey, i64>,
) -> Vec<(OverlapPair, Stretch)> {
    let attached: HashMap<PhotoKey, &PhotoReading> =
        readings.iter().map(|r| ((r.sortie, r.number), r)).collect();
    let mut out = Vec::new();
    for (sortie, chain) in chains.iter().enumerate() {
        let found: Vec<Option<&PhotoReading>> = chain
            .iter()
            .map(|p| attached.get(&(sortie, p.number)).copied())
            .collect();
        let mut before = Vec::with_capacity(found.len());
        let mut last = None;
        for reading in &found {
            last = reading.or(last);
            before.push(last);
        }
        let mut after = vec![None; found.len()];
        last = None;
        for (k, reading) in found.iter().enumerate().rev() {
            last = reading.or(last);
            after[k] = last;
        }
        for i in 0..chain.len().saturating_sub(1) {
            let (a, b) = (&chain[i], &chain[i + 1]);
            let (Some(left), Some(right)) = (before[i], after[i + 1]) else {
                continue;
            };
            if left.line != right.line {
                continue;
            }
            let start = a.nadir.unwrap_or([left.x, left.y]);
            let stop = b.nadir.unwrap_or([right.x, right.y]);
            let stretch = Stretch { start, stop };
            let pair = |kind, overlap_pct| OverlapPair {
                sortie,
                line: left.line,
                first: a.number,
                second: b.number,
                kind,
                overlap_pct,
            };
            let unknown = Some(PhotoIssueReason::PoseUnknown);
            if a.issue == unknown || b.issue == unknown {
                out.push((pair(PairKind::PoseUnknown, None), stretch));
                continue;
            }
            if let (Some(sa), Some(sb)) = (
                event_seqs.get(&(sortie, a.number)),
                event_seqs.get(&(sortie, b.number)),
            ) && sb - sa > 1
            {
                out.push((pair(PairKind::EventsMissing, None), stretch));
                continue;
            }
            let (sa, sb) = (
                sights.get(&(sortie, a.number)).copied(),
                sights.get(&(sortie, b.number)).copied(),
            );
            let errors = (found[i].unwrap_or(left), found[i + 1].unwrap_or(right));
            let line = &lines.lines[left.line];
            let measured = Measured {
                value: 100.0 * share(sa, sb),
                margin: forward_margin(
                    grid,
                    sa,
                    start,
                    stop,
                    errors,
                    lines.unit_of(line).photo_length_m,
                ),
            };
            let usable = sa.is_some_and(|s| s.usable) && sb.is_some_and(|s| s.usable);
            let kind = if usable {
                PairKind::Usable
            } else {
                PairKind::Excluded
            };
            out.push((pair(kind, Some(measured)), stretch));
        }
    }
    out
}

/// |first ∩ second| / |first|. A photo without a mask (horizon, off the grid) saw no ground: 0.
fn share(a: Option<&PhotoSight>, b: Option<&PhotoSight>) -> f64 {
    let (Some(a), Some(b)) = (a, b) else {
        return 0.0;
    };
    let seen = a.seen.iter().filter(|&&s| s).count();
    if seen == 0 {
        return 0.0;
    }
    let Some(joint) = intersection(&a.window, &b.window) else {
        return 0.0;
    };
    let mut both = 0usize;
    for row in joint.rows.clone() {
        for col in joint.cols.clone() {
            if at(a, row, col) && at(b, row, col) {
                both += 1;
            }
        }
    }
    both as f64 / seen as f64
}

fn at(sight: &PhotoSight, row: usize, col: usize) -> bool {
    let w = &sight.window;
    sight.seen[(row - w.rows.start) * w.width() + (col - w.cols.start)]
}

/// 100·shift/L. The shift already holds the height error sigma_H, so no terrain term is added. L is
/// the first photo's mask length along the pair.
fn forward_margin(
    grid: &PrincipalAxisGrid,
    sight: Option<&PhotoSight>,
    start: Xy,
    stop: Xy,
    errors: (&PhotoReading, &PhotoReading),
    photo_length_m: f64,
) -> f64 {
    let (dx, dy) = (stop[0] - start[0], stop[1] - start[1]);
    let step = py_hypot(&[dx, dy]);
    let seen_total = sight.map_or(0, |s| s.seen.iter().filter(|&&v| v).count());
    let length = match sight {
        None => photo_length_m,
        Some(_) if seen_total == 0 => photo_length_m,
        Some(_) if step < 0.1 => (seen_total as f64 * grid.cell_m2()).sqrt(),
        Some(sight) => {
            let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
            for (centre, &seen) in grid.centres(&sight.window).iter().zip(&sight.seen) {
                if seen {
                    let along = ((centre[0] - start[0]) * dx + (centre[1] - start[1]) * dy) / step;
                    (lo, hi) = (lo.min(along), hi.max(along));
                }
            }
            hi - lo + grid.resolution_m
        }
    };
    let (a, b) = errors;
    let height = (a.height_m + b.height_m) / 2.0;
    let sigma_h = a.sigma_h_m.max(b.sigma_h_m);
    let shift = py_hypot(&[
        a.h_acc_m.max(b.h_acc_m),
        height * a.sigma_att_deg.max(b.sigma_att_deg).to_radians().tan(),
        sigma_h,
    ]);
    100.0 * shift / length.max(grid.resolution_m)
}

/// Each line band takes only its own pairs: usable pairs, then pairs with an excluded photo, then
/// pairs with an unknown pose, then pairs across missing shutter events, each only where the ones
/// before left no value.
fn forward(
    grid: &PrincipalAxisGrid,
    pairs: &[(OverlapPair, Stretch)],
    lines: &PlanLines,
    attempted: &[AttemptedSpan],
) -> CellBand {
    let mut band = empty_band(grid);
    for kind in [
        PairKind::Usable,
        PairKind::Excluded,
        PairKind::PoseUnknown,
        PairKind::EventsMissing,
    ] {
        for (pair, stretch) in pairs.iter().filter(|(p, _)| p.kind == kind) {
            let line = &lines.lines[pair.line];
            let (a, b) = (line.along(stretch.start), line.along(stretch.stop));
            let ends = if a <= b { (a, b) } else { (b, a) };
            let Some((window, cells)) = band_cells(grid, pair.line, ends, lines) else {
                continue;
            };
            match (pair.kind, pair.overlap_pct) {
                (PairKind::Usable, Some(pct)) => {
                    let [nominal, lower, upper] = percents(pct.value, pct.margin);
                    paint(
                        &mut band,
                        grid,
                        &window,
                        &cells,
                        |_| [nominal, lower, upper],
                        u8::max,
                    );
                }
                (PairKind::Excluded, Some(pct)) => {
                    let value = pct.value.clamp(0.0, 100.0).round_ties_even() as u8;
                    mark(
                        &mut band,
                        grid,
                        &window,
                        &cells,
                        BandState::ExcludedOnly,
                        value,
                    );
                }
                (PairKind::EventsMissing, _) => {
                    mark(
                        &mut band,
                        grid,
                        &window,
                        &cells,
                        BandState::EventsMissingOnly,
                        0,
                    );
                }
                _ => mark(
                    &mut band,
                    grid,
                    &window,
                    &cells,
                    BandState::PoseUnknownOnly,
                    0,
                ),
            }
        }
    }
    // A stretch of a line with no pair (no photos) has no forward overlap to measure: the
    // observation count and the side overlap judge it.
    for span in attempted {
        let (before, after) = photo_reach_m(lines, span);
        let Some((window, cells)) =
            band_cells(grid, span.line, (-before, span.until_m + after), lines)
        else {
            continue;
        };
        for (cell, &on) in window_cells(grid, &window).zip(&cells) {
            if on && band.state[cell] == BandState::Unmeasured {
                band.state[cell] = BandState::NotApplicable;
            }
        }
    }
    band
}

/// The cells of the line band (half way to each neighbour centre line, or half the line band
/// without one) between `ends` along the line.
fn band_cells(
    grid: &PrincipalAxisGrid,
    index: usize,
    ends: (f64, f64),
    lines: &PlanLines,
) -> Option<(Window, Vec<bool>)> {
    let line = &lines.lines[index];
    let (left, right) = (lines.half_m(index, 1), lines.half_m(index, -1));
    let corners = [ends.0, ends.1]
        .into_iter()
        .flat_map(|t| [offset(line, t, left), offset(line, t, -right)]);
    let window = grid.window_of(corners)?;
    let cells = grid
        .centres(&window)
        .iter()
        .map(|&c| {
            let (along, across) = (line.along(c), line.across(c));
            along >= ends.0 && along <= ends.1 && across >= -right && across <= left
        })
        .collect();
    Some((window, cells))
}

/// For each pair of spatial neighbour lines both attempted, the band between their centre lines.
/// A cell of the extent in no band is a half band with no neighbour planned.
fn side(
    grid: &PrincipalAxisGrid,
    inside: &[bool],
    sights: &HashMap<PhotoKey, &PhotoSight>,
    readings: &[PhotoReading],
    lines: &PlanLines,
    attempted: &[AttemptedSpan],
) -> CellBand {
    let mut band = empty_band(grid);
    let mut covered = vec![false; grid.cell_total()];
    let mut by_line: BTreeMap<usize, Vec<&PhotoReading>> = BTreeMap::new();
    for r in readings {
        by_line.entry(r.line).or_default().push(r);
    }
    let masks: HashMap<usize, Mask> = by_line
        .iter()
        .filter_map(|(&line, members)| {
            let sights: Vec<&PhotoSight> = members
                .iter()
                .filter_map(|r| sights.get(&(r.sortie, r.number)).copied())
                .collect();
            union(&sights).map(|mask| (line, mask))
        })
        .collect();
    let spans: HashMap<usize, &AttemptedSpan> = attempted.iter().map(|s| (s.line, s)).collect();
    let mut done: BTreeSet<(usize, usize)> = BTreeSet::new();
    for (k_index, k) in lines.lines.iter().enumerate() {
        let sides = &lines.sides()[k_index];
        for &j_index in sides.left.iter().chain(&sides.right) {
            let key = (k_index.min(j_index), k_index.max(j_index));
            let (Some(k_span), Some(j_span)) = (spans.get(&k_index), spans.get(&j_index)) else {
                continue;
            };
            if !done.insert(key) {
                continue;
            }
            let j = &lines.lines[j_index];
            let Some(common) = along_range(k, k_span.until_m, j, j_span.until_m) else {
                continue;
            };
            let offset_m = k.across(j.point_at(j.length_m() / 2.0));
            let (mk, mj) = (masks.get(&k_index), masks.get(&j_index));
            let Some(window) = band_window(grid, k, common, offset_m, [mk, mj]) else {
                continue;
            };
            let centres = grid.centres(&window);
            let (on_k, on_j) = (placed(mk, &window), placed(mj, &window));
            let slab_m = if k.trigger_m > 0.0 {
                k.trigger_m
            } else {
                lines.unit_of(k).photo_length_m / 5.0
            };
            let count = (((common.1 - common.0) / slab_m).ceil() as usize).max(1);
            let mut slab = Vec::with_capacity(centres.len());
            let mut valid = Vec::with_capacity(centres.len());
            let mut cells = Vec::with_capacity(centres.len());
            let (lo, hi) = (offset_m.min(0.0), offset_m.max(0.0));
            for &c in &centres {
                let (along, across) = (k.along(c), k.across(c));
                let s = ((along - common.0) / slab_m).floor() as i64;
                slab.push(s.clamp(0, count as i64 - 1) as usize);
                let v = along >= common.0 && along <= common.1;
                valid.push(v);
                cells.push(v && across >= lo && across <= hi);
            }
            let (mut both, mut seen_k, mut seen_j) = (
                vec![0.0f64; count],
                vec![0.0f64; count],
                vec![0.0f64; count],
            );
            for n in 0..centres.len() {
                if !valid[n] {
                    continue;
                }
                if on_k[n] {
                    seen_k[slab[n]] += 1.0;
                }
                if on_j[n] {
                    seen_j[slab[n]] += 1.0;
                }
                if on_k[n] && on_j[n] {
                    both[slab[n]] += 1.0;
                }
            }
            let mut members: Vec<&PhotoReading> =
                by_line.get(&k_index).cloned().unwrap_or_default();
            members.extend(by_line.get(&j_index).cloned().unwrap_or_default());
            let shift = pair_shift(&members);
            let per_slab: Vec<Option<[u8; 3]>> = (0..count)
                .map(|s| {
                    let share_k = (seen_k[s] > 0.0).then(|| both[s] / seen_k[s]);
                    let share_j = (seen_j[s] > 0.0).then(|| both[s] / seen_j[s]);
                    let share = match (share_k, share_j) {
                        (Some(a), Some(b)) => a.min(b),
                        (a, b) => a.or(b)?,
                    };
                    let seen = if seen_k[s] > 0.0 {
                        seen_k[s]
                    } else {
                        seen_j[s]
                    };
                    let width = (seen * grid.cell_m2() / slab_m).max(grid.resolution_m);
                    Some(percents(100.0 * share, 100.0 * shift / width))
                })
                .collect();
            for (cell, &on) in window_cells(grid, &window).zip(&cells) {
                covered[cell] |= on;
            }
            let measured: Vec<bool> = (0..centres.len())
                .map(|n| cells[n] && per_slab[slab[n]].is_some())
                .collect();
            paint(
                &mut band,
                grid,
                &window,
                &measured,
                |n| per_slab[slab[n]].unwrap_or_default(),
                u8::min,
            );
        }
    }
    for cell in 0..grid.cell_total() {
        if inside[cell] && !covered[cell] && band.state[cell] == BandState::Unmeasured {
            band.state[cell] = BandState::NotApplicable;
        }
    }
    band
}

/// The median of hypot(h_acc, H·tan sigma_att, sigma_H) inputs over the two lines' photos.
fn pair_shift(members: &[&PhotoReading]) -> f64 {
    let pick = |f: fn(&PhotoReading) -> f64| median(members.iter().map(|r| f(r)).collect());
    let (Some(h_acc), Some(height), Some(att), Some(sigma_h)) = (
        pick(|r| r.h_acc_m),
        pick(|r| r.height_m),
        pick(|r| r.sigma_att_deg),
        pick(|r| r.sigma_h_m),
    ) else {
        return 0.0;
    };
    py_hypot(&[h_acc, height * att.to_radians().tan(), sigma_h])
}

fn empty_band(grid: &PrincipalAxisGrid) -> CellBand {
    let n = grid.cell_total();
    CellBand {
        state: vec![BandState::Unmeasured; n],
        nominal: vec![0; n],
        lower: vec![0; n],
        upper: vec![0; n],
    }
}

/// Whole percents: nominal rounded, lower floored, upper ceiled, so rounding never moves a verdict
/// toward certain.
fn percents(value: f64, margin: f64) -> [u8; 3] {
    [
        value.clamp(0.0, 100.0).round_ties_even() as u8,
        (value - margin).clamp(0.0, 100.0).floor() as u8,
        (value + margin).clamp(0.0, 100.0).ceil() as u8,
    ]
}

/// Paints measured values `[nominal, lower, upper]` of each set window cell. A cell measured for
/// the first time takes the value; a measured cell combines (max or min).
fn paint(
    band: &mut CellBand,
    grid: &PrincipalAxisGrid,
    window: &Window,
    cells: &[bool],
    value: impl Fn(usize) -> [u8; 3],
    combine: fn(u8, u8) -> u8,
) {
    for (n, cell) in window_cells(grid, window).enumerate() {
        if !cells[n] {
            continue;
        }
        let [nominal, lower, upper] = value(n);
        if band.state[cell] == BandState::Measured {
            band.nominal[cell] = combine(band.nominal[cell], nominal);
            band.lower[cell] = combine(band.lower[cell], lower);
            band.upper[cell] = combine(band.upper[cell], upper);
        } else {
            (band.nominal[cell], band.lower[cell], band.upper[cell]) = (nominal, lower, upper);
        }
        band.state[cell] = BandState::Measured;
    }
}

/// Sets a state on cells with no measured value. Excluded pairs keep the largest value.
fn mark(
    band: &mut CellBand,
    grid: &PrincipalAxisGrid,
    window: &Window,
    cells: &[bool],
    code: BandState,
    value: u8,
) {
    for (n, cell) in window_cells(grid, window).enumerate() {
        if !cells[n] {
            continue;
        }
        let state = band.state[cell];
        let fresh = if code == BandState::ExcludedOnly {
            if state == BandState::ExcludedOnly {
                band.nominal[cell] = band.nominal[cell].max(value);
            }
            let fresh = matches!(
                state,
                BandState::Unmeasured | BandState::PoseUnknownOnly | BandState::NotApplicable
            );
            if fresh {
                band.nominal[cell] = value;
            }
            fresh
        } else {
            matches!(state, BandState::Unmeasured | BandState::NotApplicable)
        };
        if fresh {
            band.state[cell] = code;
        }
    }
}

/// The point `t` metres along the line and `across` metres to its left.
fn offset(line: &PlanLine, t: f64, across: f64) -> Xy {
    let ([x0, y0], [x1, y1]) = (line.start, line.end);
    let length = line.length_m().max(1e-9);
    let [x, y] = line.point_at(t);
    [
        x - across * (y1 - y0) / length,
        y + across * (x1 - x0) / length,
    ]
}

fn band_window(
    grid: &PrincipalAxisGrid,
    k: &PlanLine,
    common: (f64, f64),
    offset_m: f64,
    masks: [Option<&Mask>; 2],
) -> Option<Window> {
    let corners = [common.0, common.1]
        .into_iter()
        .flat_map(|t| [offset(k, t, 0.0), offset(k, t, offset_m)]);
    let windows: Vec<Window> = std::iter::once(grid.window_of(corners))
        .chain(masks.iter().map(|m| m.map(|m| m.window.clone())))
        .flatten()
        .collect();
    bounding(&windows)
}

/// The union of the usable photo masks of a line, on the window around them.
struct Mask {
    window: Window,
    seen: Vec<bool>,
}

fn union(sights: &[&PhotoSight]) -> Option<Mask> {
    let usable: Vec<&PhotoSight> = sights.iter().copied().filter(|s| s.usable).collect();
    let windows: Vec<Window> = usable.iter().map(|s| s.window.clone()).collect();
    let window = bounding(&windows)?;
    let mut seen = vec![false; window.len()];
    for s in usable {
        for (k, &on) in s.seen.iter().enumerate() {
            if on {
                let row = s.window.rows.start + k / s.window.width() - window.rows.start;
                let col = s.window.cols.start + k % s.window.width() - window.cols.start;
                seen[row * window.width() + col] = true;
            }
        }
    }
    Some(Mask { window, seen })
}

/// The mask laid on another window; outside it is false.
fn placed(mask: Option<&Mask>, window: &Window) -> Vec<bool> {
    let mut out = vec![false; window.len()];
    let Some(mask) = mask else {
        return out;
    };
    if let Some(inner) = intersection(&mask.window, window) {
        for row in inner.rows.clone() {
            for col in inner.cols.clone() {
                let from = (row - mask.window.rows.start) * mask.window.width()
                    + (col - mask.window.cols.start);
                out[(row - window.rows.start) * window.width() + (col - window.cols.start)] =
                    mask.seen[from];
            }
        }
    }
    out
}

fn bounding(windows: &[Window]) -> Option<Window> {
    let first = windows.first()?;
    Some(windows.iter().fold(first.clone(), |w, o| Window {
        rows: w.rows.start.min(o.rows.start)..w.rows.end.max(o.rows.end),
        cols: w.cols.start.min(o.cols.start)..w.cols.end.max(o.cols.end),
    }))
}

fn intersection(a: &Window, b: &Window) -> Option<Window> {
    let rows = a.rows.start.max(b.rows.start)..a.rows.end.min(b.rows.end);
    let cols = a.cols.start.max(b.cols.start)..a.cols.end.min(b.cols.end);
    (rows.start < rows.end && cols.start < cols.end).then_some(Window { rows, cols })
}

fn window_cells<'a>(
    grid: &'a PrincipalAxisGrid,
    window: &'a Window,
) -> impl Iterator<Item = usize> + 'a {
    window
        .rows
        .clone()
        .flat_map(move |row| window.cols.clone().map(move |col| row * grid.nx + col))
}

fn median_measured(values: Option<&Vec<Measured>>) -> Option<Measured> {
    let values = values.filter(|v| !v.is_empty())?;
    Some(Measured {
        value: median(values.iter().map(|m| m.value).collect())?,
        margin: median(values.iter().map(|m| m.margin).collect())?,
    })
}
