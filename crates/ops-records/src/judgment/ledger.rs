//! The cell ledger: per cell the grade, the checks that ran on it, and the layer each check
//! raised. Only a cell where every required check ran can pass. Areas are read grade by grade.
//!
//! A ledger starts with every cell inside the extent a pass that no check ran on. Closing it makes
//! a pass or warning cell that misses a required check a cannot-judge cell; a certain reshoot
//! stays. Grades rank pass < warn < cannot judge < reshoot: cannot judge can hide a reshoot, so it
//! is worse than a known warning.
//!
//! The ledger moves through three types, so a read that needs a closed ledger or its areas cannot
//! happen too early: [`VerdictLedger`] takes layers, [`ClosedLedger`] can keep the worse of
//! another ledger, [`ZonedLedger`] holds the areas.

mod morphology;

use std::collections::HashMap;

use super::geometry::{PrincipalAxisGrid, Window};
use super::thresholds::{JOIN_M, MetricRule, SMALL_PATCH_M2};
use super::vocabulary::{Capability, CellReason, Metric, UnjudgedReason, Verdict};

/// One check's grade per cell (`None` where it did not run), reason and raw value.
#[derive(Debug, Clone, PartialEq)]
pub struct Layer {
    pub metric: Metric,
    pub rank: Vec<Option<Verdict>>,
    pub reason: Vec<CellReason>,
    pub value: Vec<f32>,
    pub rule: Option<MetricRule>,
    /// A cell this layer grades counts as a cell its check ran on. Not so for a layer that only
    /// paints cannot-judge (pose unknown, seams).
    pub marks_ran: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotRun {
    pub reason: UnjudgedReason,
    pub needs: Option<Capability>,
}

impl NotRun {
    const UNKNOWN: Self = Self {
        reason: UnjudgedReason::CheckNotRun,
        needs: None,
    };
}

/// The cells inside the extent where a required check did not run, and why. One metric can
/// appear more than once, with a different reason for different cells.
#[derive(Debug, Clone, PartialEq)]
pub struct MissingCheck {
    pub metric: Metric,
    pub cells: Vec<bool>,
    pub why: NotRun,
}

/// One area: the grid window that holds it and the area's cells in that window.
#[derive(Debug, Clone, PartialEq)]
pub struct AreaCells {
    pub verdict: Verdict,
    pub window: Window,
    pub cells: Vec<bool>,
    /// A reshoot piece small enough to be read as a warning.
    pub small_patch: bool,
}

impl AreaCells {
    /// `(row, col)` of the window's first cell.
    pub fn origin(&self) -> (usize, usize) {
        (self.window.rows.start, self.window.cols.start)
    }
}

/// A ledger taking layers.
#[derive(Debug, Clone)]
pub struct VerdictLedger {
    grid: PrincipalAxisGrid,
    inside: Vec<bool>,
    /// `None` outside the extent.
    rank: Vec<Option<Verdict>>,
    /// Bit `metric as u32` is set on a cell where that check ran.
    ran: Vec<u32>,
    layers: Vec<Layer>,
}

/// A ledger whose required checks are closed.
#[derive(Debug, Clone)]
pub struct ClosedLedger {
    open: VerdictLedger,
    not_run: Vec<MissingCheck>,
    /// The grade before closing, small reshoot patches read as warnings. The grade of what was
    /// judged reads only this. `None` outside the extent and where a layer painted cannot-judge.
    judged_rank: Vec<Option<Verdict>>,
}

/// A closed ledger whose areas were read.
#[derive(Debug, Clone)]
pub struct ZonedLedger {
    closed: ClosedLedger,
    small_patches: Vec<bool>,
}

fn bit(metric: Metric) -> u32 {
    1 << metric as u32
}

impl VerdictLedger {
    pub fn new(grid: PrincipalAxisGrid, inside: Vec<bool>) -> Self {
        assert_eq!(inside.len(), grid.cell_total(), "one inside flag per cell");
        let rank = inside
            .iter()
            .map(|&inside| inside.then_some(Verdict::Pass))
            .collect();
        Self {
            ran: vec![0; inside.len()],
            grid,
            inside,
            rank,
            layers: Vec::new(),
        }
    }

    pub fn raise_layer(&mut self, layer: Layer) {
        for (cell, &graded) in layer.rank.iter().enumerate() {
            let (Some(graded), Some(rank)) = (graded, self.rank[cell].as_mut()) else {
                continue;
            };
            *rank = (*rank).max(graded);
            if layer.marks_ran {
                self.ran[cell] |= bit(layer.metric);
            }
        }
        self.layers.push(layer);
    }

    pub fn mark_ran(&mut self, metric: Metric, cells: &[bool]) {
        for (cell, &on) in cells.iter().enumerate() {
            if on && self.inside[cell] {
                self.ran[cell] |= bit(metric);
            }
        }
    }

    /// The metrics among `metrics` that ran on any cell inside the extent.
    pub fn ran_anywhere(&self, metrics: &[Metric]) -> Vec<Metric> {
        let ran = self
            .ran
            .iter()
            .zip(&self.inside)
            .filter(|(_, inside)| **inside)
            .fold(0, |all, (ran, _)| all | ran);
        metrics
            .iter()
            .copied()
            .filter(|&metric| ran & bit(metric) != 0)
            .collect()
    }

    /// Cells inside the extent that no layer painted cannot-judge.
    pub fn layer_judged(&self) -> Vec<bool> {
        self.rank
            .iter()
            .map(|rank| rank.is_some_and(|rank| rank != Verdict::CannotJudge))
            .collect()
    }

    /// A cell where a required check did not run becomes cannot-judge, unless it is already worse.
    /// `why_not_run` says why per metric; a metric it does not name did not run for no known reason.
    pub fn close(
        mut self,
        required: &[Metric],
        why_not_run: &HashMap<Metric, NotRun>,
    ) -> ClosedLedger {
        let judged_rank = self
            .rank
            .iter()
            .map(|&rank| rank.filter(|&rank| rank != Verdict::CannotJudge))
            .collect();
        let mut not_run = Vec::new();
        for &metric in required {
            let missing: Vec<bool> = self
                .inside
                .iter()
                .zip(&self.ran)
                .map(|(&inside, &ran)| inside && ran & bit(metric) == 0)
                .collect();
            if !missing.contains(&true) {
                continue;
            }
            for (rank, _) in self.rank.iter_mut().zip(&missing).filter(|(_, m)| **m) {
                *rank = (*rank).max(Some(Verdict::CannotJudge));
            }
            not_run.push(MissingCheck {
                metric,
                cells: missing,
                why: why_not_run.get(&metric).copied().unwrap_or(NotRun::UNKNOWN),
            });
        }
        ClosedLedger {
            open: self,
            not_run,
            judged_rank,
        }
    }
}

impl ClosedLedger {
    pub fn grid(&self) -> &PrincipalAxisGrid {
        &self.open.grid
    }

    pub fn inside(&self) -> &[bool] {
        &self.open.inside
    }

    /// `None` outside the extent.
    pub fn rank(&self) -> &[Option<Verdict>] {
        &self.open.rank
    }

    pub fn ran(&self) -> &[u32] {
        &self.open.ran
    }

    pub fn layers(&self) -> &[Layer] {
        &self.open.layers
    }

    pub fn not_run(&self) -> &[MissingCheck] {
        &self.not_run
    }

    pub fn judged_rank(&self) -> &[Option<Verdict>] {
        &self.judged_rank
    }

    pub fn ran_anywhere(&self, metrics: &[Metric]) -> Vec<Metric> {
        self.open.ran_anywhere(metrics)
    }

    pub fn layer_judged(&self) -> Vec<bool> {
        self.open.layer_judged()
    }

    /// `earlier` judged the same ground before some photos were taken out. Per cell and metric the
    /// worse of the two stays, and on a tie the earlier one, so no cell grades better than it did
    /// in `earlier`. Where a metric `earlier` judged now calls for a reshoot or did not run, the
    /// reason is `cause` (taking the photos out did it).
    pub fn keep_worse(&mut self, earlier: &ClosedLedger, cause: UnjudgedReason) {
        let carrier = Carrier::new(self.grid(), earlier.grid());
        let there: Vec<bool> = carrier
            .carry(earlier.inside(), false)
            .into_iter()
            .zip(self.inside())
            .map(|(theirs, &mine)| theirs && mine)
            .collect();
        let mut carried: Vec<Layer> = earlier
            .layers()
            .iter()
            .map(|old| Layer {
                metric: old.metric,
                rank: carrier
                    .carry(&old.rank, None)
                    .into_iter()
                    .zip(&there)
                    .map(|(rank, &there)| rank.filter(|_| there))
                    .collect(),
                reason: carrier.carry(&old.reason, CellReason::ALL[0]),
                value: carrier.carry(&old.value, f32::NAN),
                rule: old.rule,
                marks_ran: true,
            })
            .collect();
        let cells = self.inside().len();
        let cause_reason = CellReason::from(cause);
        let mut metrics: Vec<Metric> = self.layers().iter().map(|l| l.metric).collect();
        metrics.extend(carried.iter().map(|l| l.metric));
        metrics.sort_unstable();
        metrics.dedup();
        for metric in metrics {
            let before = worst(carried.iter().filter(|l| l.metric == metric), cells);
            let now = worst(self.layers().iter().filter(|l| l.metric == metric), cells);
            let worse: Vec<bool> = now.iter().zip(&before).map(|(n, b)| n > b).collect();
            for layer in self.open.layers.iter_mut().filter(|l| l.metric == metric) {
                for cell in 0..cells {
                    if !worse[cell] {
                        layer.rank[cell] = None;
                    } else if before[cell].is_some() && layer.rank[cell] == Some(Verdict::Reshoot) {
                        layer.reason[cell] = cause_reason;
                    }
                }
            }
            for layer in carried.iter_mut().filter(|l| l.metric == metric) {
                for (rank, _) in layer.rank.iter_mut().zip(&worse).filter(|(_, w)| **w) {
                    *rank = None;
                }
            }
        }
        self.open.layers.append(&mut carried);
        self.open
            .layers
            .retain(|l| l.rank.iter().any(Option::is_some));
        self.not_run = self.not_run_kept(earlier, &there, &carrier, cause);

        let carried_rank = carrier.carry(earlier.rank(), None);
        for ((rank, theirs), &there) in self.open.rank.iter_mut().zip(carried_rank).zip(&there) {
            if let Some(rank) = rank.as_mut()
                && there
            {
                *rank = (*rank).max(theirs.unwrap_or(Verdict::Pass));
            }
        }
        let earlier_layered = carrier.carry(
            &layer_rank(earlier.judged_rank(), earlier.inside()),
            Verdict::Pass,
        );
        let mine_layered = layer_rank(&self.judged_rank, &self.open.inside);
        for (cell, judged) in self.judged_rank.iter_mut().enumerate() {
            let theirs = if there[cell] {
                earlier_layered[cell]
            } else {
                Verdict::Pass
            };
            let layered = mine_layered[cell].max(theirs);
            *judged =
                (self.open.inside[cell] && layered != Verdict::CannotJudge).then_some(layered);
        }
    }

    /// Cells neither ledger ran a check on keep this ledger's reason, cells only `earlier` ran it on
    /// get `cause`, cells only this ledger ran it on keep `earlier`'s reason.
    fn not_run_kept(
        &self,
        earlier: &ClosedLedger,
        there: &[bool],
        carrier: &Carrier,
        cause: UnjudgedReason,
    ) -> Vec<MissingCheck> {
        let cells = self.inside().len();
        let old: Vec<MissingCheck> = earlier
            .not_run()
            .iter()
            .map(|m| MissingCheck {
                metric: m.metric,
                cells: and(there, &carrier.carry(&m.cells, false)),
                why: m.why,
            })
            .collect();
        let mut metrics: Vec<Metric> = Vec::new();
        for m in self.not_run.iter().chain(&old) {
            if !metrics.contains(&m.metric) {
                metrics.push(m.metric);
            }
        }
        let mut kept = Vec::new();
        for metric in metrics {
            let mut missed_before = vec![false; cells];
            for m in old.iter().filter(|m| m.metric == metric) {
                or_into(&mut missed_before, &m.cells);
            }
            let mut missed_now = vec![false; cells];
            for m in self.not_run.iter().filter(|m| m.metric == metric) {
                or_into(&mut missed_now, &m.cells);
                kept.push(MissingCheck {
                    metric,
                    cells: (0..cells)
                        .map(|c| m.cells[c] && (missed_before[c] || !there[c]))
                        .collect(),
                    why: m.why,
                });
                kept.push(MissingCheck {
                    metric,
                    cells: (0..cells)
                        .map(|c| m.cells[c] && !missed_before[c] && there[c])
                        .collect(),
                    why: NotRun {
                        reason: cause,
                        needs: None,
                    },
                });
            }
            kept.extend(
                old.iter()
                    .filter(|m| m.metric == metric)
                    .map(|m| MissingCheck {
                        metric,
                        cells: (0..cells).map(|c| m.cells[c] && !missed_now[c]).collect(),
                        why: m.why,
                    }),
            );
        }
        kept.retain(|m| m.cells.contains(&true));
        kept
    }

    /// Joins reshoot, cannot-judge and warning cells, in that order, by closing gaps of 10 m. No
    /// opening: it would erase thin real gaps. A reshoot piece under 25 m² becomes a warning.
    pub fn areas(mut self) -> (ZonedLedger, Vec<AreaCells>) {
        let grid = *self.grid();
        let (nx, ny) = (grid.nx, grid.ny);
        let cell_m2 = grid.resolution_m * grid.resolution_m;
        let size = 2 * (JOIN_M / 2.0 / grid.resolution_m).ceil() as usize + 1;
        let kernel = morphology::ellipse(size);
        let mut rank = self.open.rank.clone();
        let mut assigned = vec![false; rank.len()];
        let mut small_patches = vec![false; rank.len()];
        let mut found = Vec::new();
        for verdict in [Verdict::Reshoot, Verdict::CannotJudge, Verdict::Warn] {
            let cells: Vec<bool> = rank
                .iter()
                .zip(&assigned)
                .map(|(&rank, &assigned)| rank == Some(verdict) && !assigned)
                .collect();
            if !cells.contains(&true) {
                continue;
            }
            let joined: Vec<bool> = morphology::close(&cells, nx, ny, &kernel)
                .into_iter()
                .enumerate()
                .map(|(c, joined)| {
                    joined
                        && self.open.inside[c]
                        && rank[c].is_some_and(|rank| rank <= verdict)
                        && !assigned[c]
                })
                .collect();
            for piece in morphology::components(&joined, nx, ny) {
                let global = |k: usize| {
                    let row = piece.window.rows.start + k / piece.window.width();
                    row * nx + piece.window.cols.start + k % piece.window.width()
                };
                let in_piece = || {
                    piece
                        .cells
                        .iter()
                        .enumerate()
                        .filter(|(_, on)| **on)
                        .map(|(k, _)| global(k))
                };
                // A filled gap cut off from its grade's own cells by the extent or a worse grade is
                // not an area.
                if !in_piece().any(|c| cells[c]) {
                    continue;
                }
                let small = in_piece().count() as f64 * cell_m2 < SMALL_PATCH_M2;
                let shown = if verdict == Verdict::Reshoot && small {
                    for c in in_piece() {
                        small_patches[c] = true;
                        if self.judged_rank[c] == Some(Verdict::Reshoot) {
                            self.judged_rank[c] = Some(Verdict::Warn);
                        }
                    }
                    Verdict::Warn
                } else {
                    verdict
                };
                for c in in_piece() {
                    rank[c] = Some(shown);
                    assigned[c] = true;
                }
                found.push(AreaCells {
                    verdict: shown,
                    small_patch: shown != verdict,
                    window: piece.window,
                    cells: piece.cells,
                });
            }
        }
        self.open.rank = rank;
        (
            ZonedLedger {
                closed: self,
                small_patches,
            },
            found,
        )
    }
}

impl ZonedLedger {
    pub fn ledger(&self) -> &ClosedLedger {
        &self.closed
    }

    pub fn small_patches(&self) -> &[bool] {
        &self.small_patches
    }

    /// Pass and warning cells inside the extent. A small reshoot patch counts as the reshoot it was.
    pub fn passed_or_warned(&self) -> Vec<bool> {
        self.closed
            .rank()
            .iter()
            .zip(&self.small_patches)
            .map(|(rank, &small)| rank.is_some_and(|rank| rank <= Verdict::Warn) && !small)
            .collect()
    }

    pub fn area_m2(&self, verdict: Verdict) -> u64 {
        let grid = self.closed.grid();
        let count = self
            .closed
            .rank()
            .iter()
            .filter(|&&rank| rank == Some(verdict))
            .count();
        (count as f64 * grid.resolution_m * grid.resolution_m).round_ties_even() as u64
    }
}

/// Moves cell values of an earlier ledger onto this grid's cell centres. Both grids lie on the
/// same frame.
enum Carrier {
    Same,
    /// Per cell of this grid, the earlier grid's cell under its centre.
    Mapped(Vec<Option<usize>>),
}

impl Carrier {
    fn new(grid: &PrincipalAxisGrid, before: &PrincipalAxisGrid) -> Self {
        if grid == before {
            return Self::Same;
        }
        let mut cells = Vec::with_capacity(grid.cell_total());
        for row in 0..grid.ny {
            for col in 0..grid.nx {
                let [x, y] = grid.centre(row as f64, col as f64);
                cells.push(before.cell_of(x, y).map(|(r, c)| r * before.nx + c));
            }
        }
        Self::Mapped(cells)
    }

    fn carry<T: Copy>(&self, values: &[T], fill: T) -> Vec<T> {
        match self {
            Self::Same => values.to_vec(),
            Self::Mapped(cells) => cells
                .iter()
                .map(|cell| cell.map_or(fill, |c| values[c]))
                .collect(),
        }
    }
}

/// Per cell the worst grade the layers raised; `None` where none of them ran.
fn worst<'a>(layers: impl Iterator<Item = &'a Layer>, cells: usize) -> Vec<Option<Verdict>> {
    let mut worst = vec![None; cells];
    for layer in layers {
        for (worst, &rank) in worst.iter_mut().zip(&layer.rank) {
            *worst = (*worst).max(rank);
        }
    }
    worst
}

/// The layer grade before closing, read back from a judged rank: a cell a cannot-judge layer
/// painted is missing from it. Pass outside the extent.
fn layer_rank(judged_rank: &[Option<Verdict>], inside: &[bool]) -> Vec<Verdict> {
    judged_rank
        .iter()
        .zip(inside)
        .map(|(&judged, &inside)| match (inside, judged) {
            (false, _) => Verdict::Pass,
            (true, None) => Verdict::CannotJudge,
            (true, Some(judged)) => judged,
        })
        .collect()
}

fn and(a: &[bool], b: &[bool]) -> Vec<bool> {
    a.iter().zip(b).map(|(a, b)| *a && *b).collect()
}

fn or_into(into: &mut [bool], cells: &[bool]) {
    for (into, &on) in into.iter_mut().zip(cells) {
        *into |= on;
    }
}
