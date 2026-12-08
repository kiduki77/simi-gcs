//! Geofences (spec OPS-15, OPS-16, OPS-17, A-6): the registry, the clamp every goto and land_here
//! target goes through, the breach watch each vehicle actor runs, and the fence uploaded to each
//! flight controller.
//!
//! All geometry is on the UTM-K plane (`simi_geo`). A fence's legal side is inside a keep-in zone
//! and outside a keep-out zone. Its legal depth at a point is the distance into the legal side,
//! negative on the wrong side; every judgment here compares that depth with a margin.

pub mod breach;
pub mod clamp;
pub mod http;
pub mod onboard;
pub mod onboard_http;
pub mod registry;
mod store;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use ops_api::{FenceBlock, FenceKind, FenceName, Position, Sysid};
use simi_geo::polygon::TOUCH_M;
use simi_geo::{Spans, Trend, Utmk, ValidPolygon};

use crate::command::types::Clamp;
use crate::command::validate::{FenceCheck, MoveCheck, MoveRefusal};

pub use breach::BreachWatch;
pub use clamp::{ClampResult, clamp};
pub use onboard::{
    BreachAction, OnboardError, OnboardFences, OnboardRecord, Readback, SetHash, Uploaded,
    VehicleNames, Verification,
};
pub use registry::{FenceRegistry, FenceWrite, FenceWriteError};
pub use store::{FenceDraft, MIGRATIONS};

/// How far inside the legal side a judgment wants a point to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Margin {
    /// 5 m: a move's target keeps this far inside, more than ArduPilot's default `FENCE_MARGIN`
    /// of 2 m, so a commanded target never trips the onboard fence.
    Destination,
    /// 3 m: a breach clears once the vehicle is this far back inside.
    BreachClear,
}

impl Margin {
    pub const fn metres(self) -> f64 {
        match self {
            Self::Destination => 5.0,
            Self::BreachClear => 3.0,
        }
    }
}
/// A move the fence cut shorter than this is refused: the operator would think it moved.
pub const MIN_TRAVEL_M: f64 = 1.0;
/// A partial retreat must end at least this much deeper than it started. Below it, a move along
/// the boundary would count as a retreat through rounding alone.
pub const MIN_RETREAT_M: f64 = 0.01;

/// Which vehicles a fence applies to. `Only` is never empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppliesTo {
    All,
    Only(BTreeSet<Sysid>),
}

impl AppliesTo {
    pub fn only(sysids: BTreeSet<Sysid>) -> Option<Self> {
        (!sysids.is_empty()).then_some(Self::Only(sysids))
    }

    pub fn includes(&self, sysid: Sysid) -> bool {
        match self {
            Self::All => true,
            Self::Only(sysids) => sysids.contains(&sysid),
        }
    }
}

/// One registered fence.
#[derive(Debug, Clone, PartialEq)]
pub struct Fence {
    pub name: FenceName,
    pub kind: FenceKind,
    pub polygon: ValidPolygon,
    pub applies_to: AppliesTo,
    /// Counts the writes of this name, from 1.
    pub revision: u64,
    pub updated_by: String,
    /// Unix milliseconds.
    pub updated_at_ms: i64,
    /// A keep-in zone with no point deeper than the destination margin, or the breach-clear one,
    /// is judged at its real boundary for that margin (spec A-6). Indexed by [`Margin`].
    too_small_for: [bool; 2],
}

impl Fence {
    pub fn new(
        name: FenceName,
        kind: FenceKind,
        polygon: ValidPolygon,
        applies_to: AppliesTo,
        revision: u64,
        updated_by: String,
        updated_at_ms: i64,
    ) -> Self {
        // Undecided keeps the margin: that refuses more, never less.
        let too_small = |margin: Margin| {
            kind == FenceKind::KeepIn && polygon.deeper_than(margin.metres()) == Some(false)
        };
        let too_small_for = [
            too_small(Margin::Destination),
            too_small(Margin::BreachClear),
        ];
        Self {
            name,
            kind,
            polygon,
            applies_to,
            revision,
            updated_by,
            updated_at_ms,
            too_small_for,
        }
    }

    /// The same kind over the same polygon. A breach of a fence whose zone stays stays open.
    pub fn same_zone(&self, other: &Fence) -> bool {
        self.kind == other.kind && self.polygon == other.polygon
    }

    /// The margin in metres, or 0 when a keep-in zone has no point that deep.
    pub fn margin(&self, wanted: Margin) -> f64 {
        if self.too_small_for[wanted as usize] {
            0.0
        } else {
            wanted.metres()
        }
    }

    /// Distance into the legal side, negative on the wrong side.
    pub fn legal_depth(&self, p: Utmk) -> f64 {
        match self.kind {
            FenceKind::KeepIn => self.polygon.signed_depth(p),
            FenceKind::KeepOut => -self.polygon.signed_depth(p),
        }
    }

    /// On the wrong side: outside a keep-in zone, or inside a keep-out zone. The boundary of a
    /// keep-in zone is legal and the boundary of a keep-out zone is not, as the old code judged.
    pub fn breached_at(&self, p: Utmk) -> bool {
        match self.kind {
            FenceKind::KeepIn => !self.polygon.covers(p),
            FenceKind::KeepOut => self.polygon.covers(p),
        }
    }

    /// Within `wanted` of the boundary on the legal side, or beyond it. The keep-out band is
    /// closed and the keep-in one open, as the old buffered regions were.
    pub fn in_band(&self, p: Utmk, wanted: Margin) -> bool {
        let m = self.margin(wanted);
        match self.kind {
            FenceKind::KeepIn => !self.polygon.covers(p) || self.polygon.boundary_distance(p) < m,
            FenceKind::KeepOut => self.polygon.covers(p) || self.polygon.boundary_distance(p) <= m,
        }
    }

    /// Where the segment `a b` is on the wrong side, boundary included.
    fn wrong_side_spans(&self, a: Utmk, b: Utmk) -> Spans {
        let inside = self.polygon.inside_spans(a, b);
        match self.kind {
            FenceKind::KeepIn => inside.complement(),
            FenceKind::KeepOut => inside,
        }
    }

    /// Where the segment `a b` has a legal depth of `c` or less.
    fn spans_at_most(&self, a: Utmk, b: Utmk, c: f64) -> Spans {
        let wrong_side = self.wrong_side_spans(a, b);
        if c >= 0.0 {
            wrong_side.union(&self.polygon.near_spans(a, b, c))
        } else {
            wrong_side.intersect(&self.polygon.near_spans(a, b, -c).complement())
        }
    }

    /// Where the segment `a b` is in this fence's band of `wanted` or beyond. Stretches
    /// only: touching the band's edge at one point is not entering it.
    pub fn band_spans(&self, a: Utmk, b: Utmk, wanted: Margin) -> Spans {
        let len = (b.x - a.x).hypot(b.y - a.y);
        let spans = self.spans_at_most(a, b, self.margin(wanted));
        if len == 0.0 {
            spans
        } else {
            spans.without_shorter_than(TOUCH_M / len)
        }
    }

    /// Spec A-6 for a vehicle that starts in this fence's band or beyond: whether the segment
    /// `a b` up to `until` retreats. The legal depth never falls on the way: on the wrong side
    /// the vehicle only nears the boundary, and once across it only draws away and never goes
    /// back. When `ends_there`, `until` is where the move ends while still in the band or
    /// beyond, and the end must lie at least [`MIN_RETREAT_M`] deeper than the start: a partial
    /// retreat.
    pub fn retreats(&self, a: Utmk, b: Utmk, until: f64, ends_there: bool) -> bool {
        let len = (b.x - a.x).hypot(b.y - a.y);
        let at = |t: f64| Utmk {
            x: a.x + (b.x - a.x) * t,
            y: a.y + (b.y - a.y) * t,
        };
        if ends_there && self.legal_depth(at(until)) < self.legal_depth(a) + MIN_RETREAT_M {
            return false;
        }
        if len == 0.0 {
            return true;
        }
        let touch = TOUCH_M / len;
        let wrong = self.wrong_side_spans(a, b).without_shorter_than(touch);
        let crossed = match wrong.first() {
            Some((lo, hi)) if lo < touch => hi.min(until),
            _ => 0.0,
        };
        let back_again = wrong
            .intersect(&Spans::interval(crossed, until))
            .without_shorter_than(touch);
        self.polygon
            .distance_monotone(a, b, 0.0, crossed, Trend::Falling)
            && back_again.is_empty()
            && self
                .polygon
                .distance_monotone(a, b, crossed, until, Trend::Rising)
    }
}

/// The read registry: every fence by name.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FenceSet(BTreeMap<FenceName, Arc<Fence>>);

impl FenceSet {
    pub fn new(fences: impl IntoIterator<Item = Fence>) -> Self {
        Self(
            fences
                .into_iter()
                .map(|fence| (fence.name.clone(), Arc::new(fence)))
                .collect(),
        )
    }

    pub fn get(&self, name: &FenceName) -> Option<&Arc<Fence>> {
        self.0.get(name)
    }

    /// By name.
    pub fn iter(&self) -> impl Iterator<Item = &Arc<Fence>> {
        self.0.values()
    }

    /// The fences that apply to `sysid`, by name.
    pub fn applying_to(&self, sysid: Sysid) -> impl Iterator<Item = &Fence> {
        self.0
            .values()
            .map(Arc::as_ref)
            .filter(move |fence| fence.applies_to.includes(sysid))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// The registry as the vehicle actors see it. Not read is not the same as no fences.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Fences {
    #[default]
    NotLoaded,
    Loaded(Arc<FenceSet>),
}

impl FenceCheck for Fences {
    fn moves(&self) -> Option<&dyn MoveCheck> {
        match self {
            Self::NotLoaded => None,
            Self::Loaded(set) => Some(set.as_ref()),
        }
    }
}

/// A fence refused a move.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FenceRefusal {
    pub fence: FenceName,
    pub why: FenceBlock,
}

impl MoveCheck for FenceSet {
    fn applies_to(&self, sysid: Sysid) -> bool {
        self.applying_to(sysid).next().is_some()
    }

    fn check_move(
        &self,
        sysid: Sysid,
        here: Option<Position>,
        target: Position,
    ) -> Result<Option<Clamp>, MoveRefusal> {
        match clamp(sysid, here, target, self) {
            ClampResult::Unchanged => Ok(None),
            ClampResult::Clamped { applied, fence } => Ok(Some(Clamp {
                requested: target,
                applied,
                fence,
            })),
            ClampResult::Blocked(refusal) => Err(MoveRefusal::Fence(refusal)),
            ClampResult::NoFreshPosition => Err(MoveRefusal::NoFreshPosition),
        }
    }
}
