//! Spec A-6 with its 2026-12-08 decisions: where a goto or land_here target may go.
//!
//! - No fence applies: the target goes as is.
//! - The target, or a fresh position, lies outside the area UTM-K judges (`simi_geo::in_area`):
//!   refused, never clamped.
//! - No fresh position: the target alone is judged, against every fence's 5 m band.
//! - A fence the vehicle is clear of: the straight path from here may enter its band once and
//!   stay in it to the end, and the target is pulled back to where it entered. A path that enters
//!   and leaves again crosses the fence and is refused. A pulled-back move under 1 m is refused.
//! - A fence whose band the vehicle is already in, or beyond: the path must retreat
//!   ([`Fence::retreats`]) until it leaves the band for the clear interior. A retreat may end
//!   short, still in the band or beyond. Past the point where it leaves the band, the rules for a
//!   clear fence apply to the rest of the path. No fence is ever skipped.

use ops_api::{FenceBlock, FenceName, Position, Sysid};
use simi_geo::polygon::TOUCH_M;
use simi_geo::{LonLat, Utmk, from_utmk, in_area, to_utmk};

use super::{Fence, FenceRefusal, FenceSet, MIN_TRAVEL_M, Margin};

#[derive(Debug, Clone, PartialEq)]
pub enum ClampResult {
    Unchanged,
    /// The target was pulled back to `applied`, at the band of `fence`.
    Clamped {
        applied: Position,
        fence: FenceName,
    },
    Blocked(FenceRefusal),
}

/// A move of vehicle `sysid` from `here`, its fresh position or `None`, to `target`.
pub fn clamp(
    sysid: Sysid,
    here: Option<Position>,
    target: Position,
    fences: &FenceSet,
) -> ClampResult {
    let Some(any) = fences.applying_to(sysid).next() else {
        return ClampResult::Unchanged;
    };
    let Some(to) = plane(target) else {
        return blocked(any, FenceBlock::OutsideArea);
    };
    let from = match here.filter(plausible).map(plane) {
        None => None,
        Some(Some(from)) => Some(from),
        Some(None) => return blocked(any, FenceBlock::OutsideArea),
    };
    let Some(from) = from else {
        return match fences
            .applying_to(sysid)
            .find(|fence| fence.in_band(to, Margin::Destination))
        {
            Some(fence) => blocked(fence, FenceBlock::Target),
            None => ClampResult::Unchanged,
        };
    };
    let len = (to.x - from.x).hypot(to.y - from.y);

    let mut retreats: Vec<Retreat> = Vec::new();
    let mut entry: Option<Entry> = None;
    for fence in fences.applying_to(sysid) {
        let spans = fence.band_spans(from, to, Margin::Destination);
        let mut clear_part = spans.intervals();
        if fence.in_band(from, Margin::Destination) {
            let until = match clear_part.split_first() {
                Some((&(lo, hi), rest)) if lo * len <= TOUCH_M => {
                    clear_part = rest;
                    hi
                }
                _ => 0.0,
            };
            retreats.push(Retreat { fence, until });
        }
        let Some(&(lo, hi)) = clear_part.first() else {
            continue;
        };
        let this = Entry {
            t: lo,
            fence,
            terminal: (1.0 - hi) * len <= TOUCH_M,
        };
        entry = Some(match entry {
            None => this,
            Some(first) if (this.t - first.t) * len < -TOUCH_M => this,
            Some(first) if (this.t - first.t) * len <= TOUCH_M && !this.terminal => this,
            Some(first) => first,
        });
    }

    let end_t = match &entry {
        Some(first) if !first.terminal => return blocked(first.fence, FenceBlock::PathCrosses),
        Some(first) => first.t,
        None => 1.0,
    };
    if let Some(r) = retreats.iter().find(|r| {
        let ends_there = (end_t - r.until) * len <= TOUCH_M;
        !r.fence.retreats(from, to, r.until.min(end_t), ends_there)
    }) {
        return blocked(r.fence, FenceBlock::TowardBreach);
    }
    match entry {
        None => ClampResult::Unchanged,
        Some(first) if len * first.t < MIN_TRAVEL_M => blocked(first.fence, FenceBlock::ShortMove),
        Some(first) => {
            let LonLat { lon, lat } = from_utmk(Utmk {
                x: from.x + (to.x - from.x) * first.t,
                y: from.y + (to.y - from.y) * first.t,
            });
            ClampResult::Clamped {
                applied: Position {
                    lat_deg: lat,
                    lon_deg: lon,
                },
                fence: first.fence.name.clone(),
            }
        }
    }
}

/// A fence whose band the vehicle starts in, or beyond.
struct Retreat<'a> {
    fence: &'a Fence,
    /// Where the path leaves the band for the clear interior; 1 when it never does.
    until: f64,
}

/// Where the path first enters one fence's band from the clear interior.
struct Entry<'a> {
    t: f64,
    fence: &'a Fence,
    /// The band holds the path from `t` to the target.
    terminal: bool,
}

fn blocked(fence: &Fence, why: FenceBlock) -> ClampResult {
    ClampResult::Blocked(FenceRefusal {
        fence: fence.name.clone(),
        why,
    })
}

/// `None` outside the area UTM-K judges.
fn plane(p: Position) -> Option<Utmk> {
    let p = LonLat {
        lon: p.lon_deg,
        lat: p.lat_deg,
    };
    in_area(p).then(|| to_utmk(p))
}

/// A position that cannot be a real fix (out of range, or 0, 0 from a receiver with no fix) is
/// no position: the path is not drawn from it.
pub(crate) fn plausible(p: &Position) -> bool {
    p.lat_deg.is_finite()
        && p.lon_deg.is_finite()
        && p.lat_deg.abs() <= 90.0
        && p.lon_deg.abs() <= 180.0
        && !(p.lat_deg == 0.0 && p.lon_deg == 0.0)
}
