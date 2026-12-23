//! Cells back to shapes: the polygons a set of grid cells makes, a point inside a polygon, the
//! centroid of a region, and the shared area of two regions.

use super::Xy;
use super::grid::{PrincipalAxisGrid, Window};
use super::region::{Polygon, Region, ring_area};

impl PrincipalAxisGrid {
    /// The cells of a window as polygons along the cell edges, holes included (rasterio
    /// `features.shapes`). Only corners are vertices.
    pub fn polygons_of(&self, window: &Window, cells: &[bool]) -> Vec<Polygon> {
        let width = window.width();
        let mut runs = Vec::new();
        for (r, row) in cells.chunks(width.max(1)).enumerate() {
            let mut c = 0;
            while c < row.len() {
                if !row[c] {
                    c += 1;
                    continue;
                }
                let start = c;
                while c < row.len() && row[c] {
                    c += 1;
                }
                let (r0, r1) = (r as f64, (r + 1) as f64);
                let (c0, c1) = (start as f64, c as f64);
                runs.push(Polygon::new(vec![[c0, r0], [c1, r0], [c1, r1], [c0, r1]]));
            }
        }
        let gt = self.geotransform(window.rows.start, window.cols.start);
        let place = |ring: &[Xy]| -> Vec<Xy> {
            corners(ring)
                .into_iter()
                .map(|[col, row]| {
                    [
                        gt[0] + col * gt[1] + row * gt[2],
                        gt[3] + col * gt[4] + row * gt[5],
                    ]
                })
                .collect()
        };
        Region::union_all(runs)
            .parts
            .into_iter()
            .map(|p| Polygon {
                exterior: place(&p.exterior),
                holes: p.holes.iter().map(|h| place(h)).collect(),
            })
            .collect()
    }
}

/// The ring's corners on whole cell coordinates: no repeated point and no point on a straight run.
fn corners(ring: &[Xy]) -> Vec<Xy> {
    let mut pts: Vec<Xy> = Vec::with_capacity(ring.len());
    for p in ring {
        let p = [p[0].round(), p[1].round()];
        if pts.last() != Some(&p) {
            pts.push(p);
        }
    }
    while pts.len() > 1 && pts.first() == pts.last() {
        pts.pop();
    }
    loop {
        let n = pts.len();
        if n < 4 {
            return pts;
        }
        let straight = (0..n).find(|&i| {
            let (a, b, c) = (pts[(i + n - 1) % n], pts[i], pts[(i + 1) % n]);
            (b[0] - a[0]) * (c[1] - b[1]) == (b[1] - a[1]) * (c[0] - b[0])
        });
        match straight {
            Some(i) => {
                pts.remove(i);
            }
            None => return pts,
        }
    }
}

impl Polygon {
    /// A point inside the polygon, as GEOS `InteriorPointArea` picks it: the middle of the widest
    /// crossing of a horizontal line near the middle of the polygon's height.
    pub fn interior_point(&self) -> Option<Xy> {
        let ys = self.exterior.iter().map(|p| p[1]);
        let (lo, hi) = ys.fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), y| {
            (lo.min(y), hi.max(y))
        });
        if !lo.is_finite() {
            return None;
        }
        let centre = (lo + hi) / 2.0;
        let (mut below, mut above) = (lo, hi);
        for ring in self.rings() {
            for p in ring {
                let y = p[1];
                if y <= centre {
                    if y > below {
                        below = y;
                    }
                } else if y < above {
                    above = y;
                }
            }
        }
        let scan = (below + above) / 2.0;
        let mut crossings = Vec::new();
        for ring in self.rings() {
            let n = ring.len();
            for i in 0..n {
                let (p0, p1) = (ring[i], ring[(i + 1) % n]);
                if (p0[1] > scan && p1[1] > scan) || (p0[1] < scan && p1[1] < scan) {
                    continue;
                }
                if p0[1] == p1[1]
                    || (p0[1] == scan && p1[1] < scan)
                    || (p1[1] == scan && p0[1] < scan)
                {
                    continue;
                }
                let x = if p0[0] == p1[0] {
                    p0[0]
                } else {
                    let slope = (p1[1] - p0[1]) / (p1[0] - p0[0]);
                    p0[0] + (scan - p0[1]) / slope
                };
                crossings.push(x);
            }
        }
        crossings.sort_by(f64::total_cmp);
        let mut best: Option<(f64, Xy)> = None;
        for pair in crossings.as_chunks::<2>().0 {
            let width = pair[1] - pair[0];
            if best.is_none_or(|(w, _)| width > w) {
                best = Some((width, [(pair[0] + pair[1]) / 2.0, scan]));
            }
        }
        best.map(|(_, p)| p)
            .or_else(|| self.exterior.first().copied())
    }
}

impl Region {
    /// The area-weighted centroid (shapely `centroid`); `None` when empty.
    pub fn centroid(&self) -> Option<Xy> {
        let (mut sx, mut sy, mut total) = (0.0, 0.0, 0.0);
        for part in &self.parts {
            for (k, ring) in part.rings().enumerate() {
                let n = ring.len();
                let signed = ring_area(ring);
                let sign = if (signed >= 0.0) == (k == 0) {
                    1.0
                } else {
                    -1.0
                };
                let (mut cx, mut cy) = (0.0, 0.0);
                for i in 0..n {
                    let (a, b) = (ring[i], ring[(i + 1) % n]);
                    let cross = a[0] * b[1] - b[0] * a[1];
                    cx += (a[0] + b[0]) * cross;
                    cy += (a[1] + b[1]) * cross;
                }
                let a = signed * sign;
                sx += cx / 6.0 * sign;
                sy += cy / 6.0 * sign;
                total += a;
            }
        }
        (total != 0.0).then(|| [sx / total, sy / total])
    }

    pub fn intersection(&self, other: &Region) -> Region {
        if self.is_empty() || other.is_empty() {
            return Region::default();
        }
        self.overlay(other, i_overlay::core::overlay_rule::OverlayRule::Intersect)
    }
}
