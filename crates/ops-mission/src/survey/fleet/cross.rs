//! The second grid of a 3D survey: each vehicle sweeps its own block again, square to the first
//! (old `survey_cross_pass.py`). Drawn inside the vehicle's block, so the first grid's
//! allocation, layers and separation still hold; it stays `edge_inset_m` back from the
//! neighbours' blocks to keep the horizontal minimum, and joins inside its own block, since a
//! join across the whole area would cross a neighbour's block.

use std::f64::consts::PI;

use super::cells::{AreaPaths, block_routes};
use super::geom::{Poly, Region, Xy, difference, dist, intersection, union, xy};
use super::lines::{Lines, sweep_lines};

/// GEOS joins a buffer's corners with 16 chords per quarter circle.
const FILLET_ANGLE_QUANTUM: f64 = PI / 2.0 / 16.0;

/// GEOS `OffsetSegmentGenerator::computeOffsetSegment`: the segment moved `distance` to its left.
fn offset(p0: Xy, p1: Xy, distance: f64) -> (Xy, Xy) {
    let (dx, dy) = (p1.x - p0.x, p1.y - p0.y);
    let len = (dx * dx + dy * dy).sqrt();
    let ux = distance * dx / len;
    let uy = distance * dy / len;
    (xy(p0.x - uy, p0.y + ux), xy(p1.x - uy, p1.y + ux))
}

/// GEOS `buffer(distance, cap_style="flat")` of a two-point line: a rectangle.
fn strip(a: Xy, b: Xy, distance: f64) -> Poly {
    let (l0, l1) = offset(a, b, distance);
    let (r0, r1) = offset(a, b, -distance);
    Poly::simple(vec![l0, l1, r1, r0])
}

/// The region the lines `lo..hi` cover: one strip a spacing wide per stretch, inside the area.
pub(crate) fn block_region(
    lines: &Lines,
    lo: usize,
    hi: usize,
    spacing_m: f64,
    survey: &Region,
) -> Region {
    let strips: Vec<Poly> = lines[lo..hi]
        .iter()
        .flatten()
        .map(|s| strip(s.a, s.b, spacing_m / 2.0))
        .collect();
    intersection(&union(&strips), survey)
}

/// The points GEOS adds on a round join around `v`, from `p0` to `p1` the short way.
fn fillet(v: Xy, p0: Xy, p1: Xy, radius: f64) -> Vec<Xy> {
    let start = (p0.y - v.y).atan2(p0.x - v.x);
    let mut end = (p1.y - v.y).atan2(p1.x - v.x);
    // The short way round: the turn at a corner is under half a circle.
    while end - start > PI {
        end -= 2.0 * PI;
    }
    while start - end > PI {
        end += 2.0 * PI;
    }
    let direction = if end >= start { 1.0 } else { -1.0 };
    let total = (start - end).abs();
    let n_segs = (total / FILLET_ANGLE_QUANTUM + 0.5) as i64;
    let mut pts = vec![p0];
    if n_segs >= 1 {
        let inc = total / n_segs as f64;
        for i in 0..n_segs {
            let angle = start + direction * i as f64 * inc;
            pts.push(xy(v.x + radius * angle.cos(), v.y + radius * angle.sin()));
        }
    }
    pts.push(p1);
    pts
}

fn signed_area(ring: &[Xy]) -> f64 {
    let n = ring.len();
    (0..n)
        .map(|i| {
            let (a, b) = (ring[i], ring[(i + 1) % n]);
            a.x * b.y - b.x * a.y
        })
        .sum::<f64>()
        / 2.0
}

/// The region shrunk by `r`, as GEOS `buffer(-r)`: each edge removes a band `r` deep on the
/// region's side, and each reflex corner a round join of GEOS's chords.
pub(crate) fn erode(region: &Region, r: f64) -> Region {
    let mut cutters: Vec<Poly> = Vec::new();
    for poly in &region.polys {
        for (k, ring) in poly.rings().enumerate() {
            let n = ring.len();
            // Inside lies to the left of an outer ring run counter-clockwise, of a hole run clockwise.
            let ccw = signed_area(ring) > 0.0;
            let inside_left = if k == 0 { ccw } else { !ccw };
            let side = if inside_left { r } else { -r };
            for i in 0..n {
                let (a, b) = (ring[i], ring[(i + 1) % n]);
                if a == b {
                    continue;
                }
                cutters.push(strip(a, b, r));
                let c = ring[(i + 2) % n];
                if b == c {
                    continue;
                }
                let turn = (b.x - a.x) * (c.y - b.y) - (b.y - a.y) * (c.x - b.x);
                // A reflex corner turns away from the inside.
                let reflex = if inside_left { turn < 0.0 } else { turn > 0.0 };
                if reflex {
                    let (_, p0) = offset(a, b, side);
                    let (p1, _) = offset(b, c, side);
                    let mut wedge = vec![b];
                    wedge.extend(fillet(b, p0, p1, r));
                    cutters.push(Poly::simple(wedge));
                }
            }
        }
    }
    difference(region, &union(&cutters))
}

/// The second grid for the vehicle that flew `first` over `region`, joined to the first grid, or
/// `None` when the shrunk block leaves nothing to sweep.
pub(crate) fn cross_pass(
    first: &[Xy],
    region: &Region,
    theta_deg: f64,
    spacing_m: f64,
    home: Xy,
    edge_inset_m: f64,
) -> Option<Vec<Xy>> {
    let inner = erode(region, edge_inset_m);
    if inner.is_empty() || inner.area() < 1.0 {
        return None;
    }
    // Shrinking can split the block; the small pieces are covered by the first grid already.
    let inner = inner
        .polys
        .into_iter()
        .max_by(|a, b| a.area().total_cmp(&b.area()))?;
    let lines = sweep_lines(
        &Region::single(inner.clone()),
        (theta_deg + 90.0).rem_euclid(180.0),
        spacing_m,
    );
    if lines.is_empty() {
        return None;
    }
    let end = *first.last()?;
    let paths = AreaPaths::new(inner);
    let found = block_routes(&lines, 0, lines.len(), &paths, None);
    // The return crosses less of the neighbours when the second grid ends towards home.
    let second = found.into_iter().min_by(|a, b| {
        let cost = |r: &super::cells::BlockRoute| {
            dist(end, r.points[0]) + dist(*r.points.last().expect("points"), home)
        };
        cost(a)
            .total_cmp(&cost(b))
            .then(a.points.len().cmp(&b.points.len()))
    })?;
    let home_piece = region
        .polys
        .iter()
        .min_by(|a, b| a.distance_to(end).total_cmp(&b.distance_to(end)))?;
    let bridge = AreaPaths::new(home_piece.clone()).path(end, second.points[0]);
    let mut out = first.to_vec();
    out.extend(&bridge[1..bridge.len() - 1]);
    out.extend(second.points);
    Some(out)
}
