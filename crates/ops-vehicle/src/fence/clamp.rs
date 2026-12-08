//! Spec A-6 with its 2026-12-08 decisions: where a goto or land_here target may go.
//!
//! - No fence applies: the target goes as is.
//! - No fresh position: the target alone is judged, against every fence's 5 m band.
//! - A fence the vehicle is clear of: the straight path from here may enter its band once and
//!   stay in it to the end, and the target is pulled back to where it entered. A path that enters
//!   and leaves again crosses the fence and is refused. A pulled-back move under 1 m is refused.
//! - A fence whose band the vehicle is already in, or beyond: the move must take the vehicle
//!   steadily away from that boundary, or it is refused. No fence is ever skipped.

use ops_api::{FenceBlock, FenceName, Position, Sysid};
use simi_geo::polygon::TOUCH_M;
use simi_geo::{LonLat, Utmk, from_utmk, to_utmk};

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
    let to = plane(target);
    let Some(from) = here.filter(plausible).map(plane) else {
        return match fences
            .applying_to(sysid)
            .find(|fence| fence.in_band(to, Margin::Destination))
        {
            Some(fence) => blocked(fence, FenceBlock::Target),
            None => ClampResult::Unchanged,
        };
    };
    let len = (to.x - from.x).hypot(to.y - from.y);

    let mut entry: Option<Entry> = None;
    for fence in fences.applying_to(sysid) {
        if fence.in_band(from, Margin::Destination) {
            continue;
        }
        let Some((lo, hi)) = fence.band_spans(from, to, Margin::Destination).first() else {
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
    let end = Utmk {
        x: from.x + (to.x - from.x) * end_t,
        y: from.y + (to.y - from.y) * end_t,
    };
    if let Some(fence) = fences
        .applying_to(sysid)
        .find(|fence| fence.in_band(from, Margin::Destination) && !fence.moves_away(from, end))
    {
        return blocked(fence, FenceBlock::TowardBreach);
    }
    match entry {
        None => ClampResult::Unchanged,
        Some(first) if len * first.t < MIN_TRAVEL_M => blocked(first.fence, FenceBlock::ShortMove),
        Some(first) => {
            let LonLat { lon, lat } = from_utmk(end);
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

/// Where the path first enters one fence's band.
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

fn plane(p: Position) -> Utmk {
    to_utmk(LonLat {
        lon: p.lon_deg,
        lat: p.lat_deg,
    })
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
