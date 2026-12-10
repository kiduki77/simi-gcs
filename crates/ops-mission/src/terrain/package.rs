//! Terrain from imported world packages (G4-06), read before GLO-30.
//!
//! A layer covers a point when every post that carries weight there is inside its raster, inside
//! its package's extent, and holds a plausible height that is not void; otherwise the next layer
//! is tried, and GLO-30 last. A rectangular raster often fills the corners outside the surveyed
//! area with a constant, so the extent, not the raster, says where the package has heights.
//!
//! A leg's ceiling bounds every height drawn along it and is never lower than what is known to
//! stand there. A DTM is bare earth, so it never undercuts GLO-30's surface model. Every layer
//! that covers any part of the leg is read, newest first, until one DSM covers all of it.
//! - When a package DSM covers every cell along the whole leg, the ceiling is its highest post
//!   and that of every newer layer that covers part of the leg. GLO-30 is not read.
//! - Otherwise the ceiling is the highest of GLO-30's ceiling and the highest covered post of
//!   every layer that covers any part of the leg. Where GLO-30 is unknown, the ceiling is
//!   unknown, even if a package covers the leg.
//! - A leg that stays in place is read the same way, with the height at its point in place of
//!   a layer's highest post. So an older DSM under a newer DTM still raises it.
//!
//! A layer's part of a leg is walked inside the box around the layer's extent, over the cells
//! between its posts, or over the blocks of its [`Pyramid`] when that is too many cells. Each
//! part is walked at the finest scale that visits at most [`WalkBudget::leg`] cells or blocks,
//! and while a path's parts together visit more than [`WalkBudget::path`], the part that visits
//! most moves to blocks twice as wide. A block's highest is never below a post in it, so a coarser
//! walk only raises the ceiling, by at most what stands within one block of the leg. A block that
//! is not wholly covered leaves the leg partly covered, so GLO-30 and the older layers answer
//! there too.
//!
//! Point heights (`/elevations`, home, heights above the ground, the drawn samples) come from the
//! newest layer that covers the point, DSM before DTM in a package. They are not raised to the
//! highest source as the ceiling is. Home is the datum every altitude is flown above, so a home
//! ground set too high lowers every flown altitude by as much. Clearance is the ceiling's job.

use std::ops::RangeInclusive;

use simi_geo::raster::{ChunkCache, GeoRaster, bilinear};
use simi_geo::{LonLat, ValidPolygon};

use super::pyramid::{Block, Pyramid};
use super::sample::{CellWalk, corners, on_map, snap, weighted_at};
use super::{Elevation, TerrainSource, TerrainSurface};

/// Heights below the Dead Sea shore or above Everest are fill, not ground.
pub(super) const PLAUSIBLE_AMSL_M: RangeInclusive<f64> = -500.0..=9000.0;
/// A post this close to an extent edge, in degrees (0.1 mm), is on it.
pub(super) const EXTENT_EDGE_DEG: f64 = 1e-9;

/// One terrain raster of an imported package: a single-band GeoTIFF in EPSG:4326 over EGM2008.
#[derive(Debug)]
pub struct PackageLayer {
    /// The package id, hex.
    pub package: String,
    pub surface: TerrainSurface,
    pub raster: GeoRaster,
    /// The package's extent. Posts outside it are never read.
    pub extent: ValidPolygon,
    pub pyramid: Pyramid,
}

/// How many cells or blocks the walks over package layers may visit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkBudget {
    /// For one layer's part of one leg.
    pub leg: usize,
    /// For every part of a path together.
    pub path: usize,
}

/// Layers in the order they are read.
#[derive(Debug, Default)]
pub struct Layers(pub Vec<PackageLayer>);

/// A known height and where it came from.
pub type Height = (f64, TerrainSource);

/// What the package layers say about a leg's ceiling.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PackageCeiling {
    /// A package DSM covers the whole leg. This is the ceiling and GLO-30 is not read.
    Whole(Height),
    /// The ceiling is the higher of GLO-30's and this, the highest covered post of any layer
    /// that covers part of the leg.
    WithGlo30(Option<Height>),
}

/// How much of a leg one layer covers, with its highest covered post.
enum Cover {
    None,
    Part(f64),
    Whole(f64),
}

impl Layers {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn point(&self, cache: &ChunkCache, p: LonLat) -> Option<Elevation> {
        self.0.iter().find_map(|layer| {
            layer.point(cache, p).map(|amsl_m| Elevation::Known {
                amsl_m,
                source: layer.source(),
            })
        })
    }

    /// Each leg's ceiling, as far as the package layers know it.
    pub fn ceilings(
        &self,
        cache: &ChunkCache,
        legs: &[(LonLat, LonLat)],
        budget: WalkBudget,
    ) -> Vec<PackageCeiling> {
        let mut walks: Vec<Vec<Option<Walk>>> = legs
            .iter()
            .map(|&(a, b)| {
                self.0
                    .iter()
                    .map(|layer| layer.plan(a, b, budget.leg))
                    .collect()
            })
            .collect();
        fit(walks.iter_mut().flatten().flatten(), budget.path);
        legs.iter()
            .zip(&walks)
            .map(|(&(a, b), walks)| self.ceiling(cache, a, b, walks))
            .collect()
    }

    fn ceiling(
        &self,
        cache: &ChunkCache,
        a: LonLat,
        b: LonLat,
        walks: &[Option<Walk>],
    ) -> PackageCeiling {
        let mut highest = None;
        for (layer, walk) in self.0.iter().zip(walks) {
            let cover = if a == b {
                layer.point(cache, a).map_or(Cover::None, Cover::Whole)
            } else {
                walk.as_ref()
                    .map_or(Cover::None, |walk| layer.cover(cache, walk))
            };
            match cover {
                Cover::None => {}
                Cover::Whole(amsl_m) if layer.surface == TerrainSurface::Dsm => {
                    return PackageCeiling::Whole(higher(highest, (amsl_m, layer.source())));
                }
                Cover::Part(amsl_m) | Cover::Whole(amsl_m) => {
                    highest = Some(higher(highest, (amsl_m, layer.source())));
                }
            }
        }
        PackageCeiling::WithGlo30(highest)
    }
}

/// One layer's part of one leg and the scale it is walked at: 0 for the cells between posts,
/// `k` for the blocks of pyramid level `k - 1`.
#[derive(Debug)]
struct Walk {
    /// The part's ends in [`PackageLayer::local`] units.
    ends: ((f64, f64), (f64, f64)),
    /// The leg runs past the layer's box.
    clipped: bool,
    /// Cells or blocks visited at each scale, finest first.
    visits: Vec<usize>,
    scale: usize,
}

impl Walk {
    fn visits(&self) -> usize {
        self.visits[self.scale]
    }
}

/// Moves the walk that visits most to the next coarser scale until all of them together visit
/// at most `budget`, or none can move.
fn fit<'a>(walks: impl Iterator<Item = &'a mut Walk>, budget: usize) {
    let mut walks: Vec<&mut Walk> = walks.collect();
    let mut total: usize = walks.iter().map(|walk| walk.visits()).sum();
    let mut heap: std::collections::BinaryHeap<(usize, usize)> = walks
        .iter()
        .enumerate()
        .map(|(index, walk)| (walk.visits(), index))
        .collect();
    while total > budget {
        let Some((visits, index)) = heap.pop() else {
            break;
        };
        let walk = &mut walks[index];
        if walk.scale + 1 < walk.visits.len() {
            walk.scale += 1;
            total = total - visits + walk.visits();
            heap.push((walk.visits(), index));
        }
    }
}

/// The higher of `a` and `b`, `b` on a tie.
pub fn higher(a: Option<Height>, b: Height) -> Height {
    match a {
        Some(a) if a.0 > b.0 => a,
        _ => b,
    }
}

impl PackageLayer {
    fn source(&self) -> TerrainSource {
        match self.surface {
            TerrainSurface::Dsm => TerrainSource::WorldPackageDsm,
            TerrainSurface::Dtm => TerrainSource::WorldPackageDtm,
        }
    }

    /// `p` in this raster's post units, x east from the west column and y north, so row `r` is
    /// at `y = -r`.
    fn local(&self, p: LonLat) -> (f64, f64) {
        let (col, row) = self.raster.georef().fractional(on_map(p));
        (snap(col), snap(-row))
    }

    fn post(&self, cache: &ChunkCache, (ix, iy): (i64, i64)) -> Option<f64> {
        let col = u32::try_from(ix)
            .ok()
            .filter(|&c| c < self.raster.width())?;
        let row = u32::try_from(-iy)
            .ok()
            .filter(|&r| r < self.raster.height())?;
        if !self
            .pyramid
            .contains(self.raster.georef(), self.extent.ring(), row, col)
        {
            return None;
        }
        match cache.post(&self.raster, row, col) {
            Ok(value) => value
                .map(f64::from)
                .filter(|height| PLAUSIBLE_AMSL_M.contains(height)),
            Err(error) => {
                tracing::warn!(package = %self.package, %error, "package terrain unreadable");
                None
            }
        }
    }

    fn point(&self, cache: &ChunkCache, p: LonLat) -> Option<f64> {
        let (weighted, east, north) = weighted_at(self.local(p));
        let mut values = [0.0; 4];
        for (value, post) in values.iter_mut().zip(weighted) {
            if let Some(post) = post {
                *value = self.post(cache, post)?;
            }
        }
        Some(bilinear(values, east, north))
    }

    /// The walk of this layer's part of the leg from `a` to `b`, at the finest scale that visits
    /// at most `budget`. `None` when the leg stays in place or misses the layer's box.
    fn plan(&self, a: LonLat, b: LonLat, budget: usize) -> Option<Walk> {
        if a == b {
            return None;
        }
        let (ga, gb) = (self.local(a), self.local(b));
        let ends = clip(ga, gb, self.posts_box())?;
        let visits: Vec<usize> = (0..=self.pyramid.levels())
            .map(|scale| self.cells(scale, ends).count())
            .collect();
        let scale = visits
            .iter()
            .position(|&visits| visits <= budget)
            .unwrap_or(visits.len() - 1);
        Some(Walk {
            ends,
            clipped: ends != (ga, gb),
            visits,
            scale,
        })
    }

    /// The cells of `scale` the part from `a` to `b` passes: between posts, in local units, or
    /// blocks by column and row from the north-west one.
    fn cells(&self, scale: usize, (a, b): ((f64, f64), (f64, f64))) -> CellWalk {
        if scale == 0 {
            return CellWalk::new(a, b);
        }
        let size = f64::from(Pyramid::block_posts(scale - 1));
        CellWalk::new((a.0 / size, -a.1 / size), (b.0 / size, -b.1 / size))
    }

    fn cover(&self, cache: &ChunkCache, walk: &Walk) -> Cover {
        let mut highest: Option<f64> = None;
        let mut whole = !walk.clipped;
        let mut raise = |height: f64| highest = Some(highest.map_or(height, |h| h.max(height)));
        let cells = self.cells(walk.scale, walk.ends).cells();
        if walk.scale == 0 {
            for (ix, iy) in cells {
                for post in corners(ix, iy) {
                    match self.post(cache, post) {
                        Some(height) => raise(height),
                        None => whole = false,
                    }
                }
            }
        } else {
            for (col, row) in cells {
                let block = self.pyramid.block(walk.scale - 1, col, row);
                if let Some(height) = block.and_then(Block::highest) {
                    raise(height);
                }
                whole &= block.is_some_and(Block::covered);
            }
        }
        match highest {
            None => Cover::None,
            Some(height) if whole => Cover::Whole(height),
            Some(height) => Cover::Part(height),
        }
    }

    /// Lower and upper corners, in [`Self::local`] units, of a box that holds every cell with a
    /// post this layer can read, with two cells to spare.
    fn posts_box(&self) -> ((f64, f64), (f64, f64)) {
        let ring = self.extent.ring();
        let (mut west, mut east) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut south, mut north) = (f64::INFINITY, f64::NEG_INFINITY);
        for p in ring {
            (west, east) = (west.min(p.lon), east.max(p.lon));
            (south, north) = (south.min(p.lat), north.max(p.lat));
        }
        let (x0, y1) = self.local(LonLat {
            lon: west,
            lat: north,
        });
        let (x1, y0) = self.local(LonLat {
            lon: east,
            lat: south,
        });
        let width = f64::from(self.raster.width());
        let height = f64::from(self.raster.height());
        (
            (
                x0.floor().max(0.0) - 2.0,
                y0.floor().max(1.0 - height) - 2.0,
            ),
            (x1.ceil().min(width - 1.0) + 2.0, y1.ceil().min(0.0) + 2.0),
        )
    }
}

/// The part of the segment from `a` to `b` inside the box `(low, high)`, or `None` when no part
/// of it is. An end inside the box is returned unchanged.
pub(super) fn clip(
    a: (f64, f64),
    b: (f64, f64),
    (low, high): ((f64, f64), (f64, f64)),
) -> Option<((f64, f64), (f64, f64))> {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let (mut t0, mut t1) = (0.0_f64, 1.0_f64);
    for (p, q) in [
        (-dx, a.0 - low.0),
        (dx, high.0 - a.0),
        (-dy, a.1 - low.1),
        (dy, high.1 - a.1),
    ] {
        if p == 0.0 {
            if q < 0.0 {
                return None;
            }
        } else if p < 0.0 {
            t0 = t0.max(q / p);
        } else {
            t1 = t1.min(q / p);
        }
    }
    let ca = if t0 > 0.0 {
        (a.0 + t0 * dx, a.1 + t0 * dy)
    } else {
        a
    };
    let cb = if t1 < 1.0 {
        (a.0 + t1 * dx, a.1 + t1 * dy)
    } else {
        b
    };
    (t0 <= t1).then_some((ca, cb))
}

/// Inside `ring` or on its boundary, with edges straight in longitude and latitude as the
/// manifest writes them, so an edge along a parallel holds the posts on that parallel.
pub(super) fn covers(ring: &[LonLat], p: LonLat) -> bool {
    let edges = || (0..ring.len()).map(|i| edge(ring, i));
    edges().any(|(a, b)| on_edge(a, b, p))
        || edges().filter(|&(a, b)| crosses(a, b, p)).count() % 2 == 1
}

/// Edge `i` of `ring`, from vertex `i` to the next.
pub(super) fn edge(ring: &[LonLat], i: usize) -> (LonLat, LonLat) {
    (ring[i], ring[(i + 1) % ring.len()])
}

/// Within [`EXTENT_EDGE_DEG`] of the edge from `a` to `b`.
pub(super) fn on_edge(a: LonLat, b: LonLat, p: LonLat) -> bool {
    let (dx, dy) = (b.lon - a.lon, b.lat - a.lat);
    let t = (((p.lon - a.lon) * dx + (p.lat - a.lat) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
    (a.lon + t * dx - p.lon).hypot(a.lat + t * dy - p.lat) <= EXTENT_EDGE_DEG
}

/// The edge from `a` to `b` crosses the ray east from `p`. An odd count of crossings is inside.
pub(super) fn crosses(a: LonLat, b: LonLat, p: LonLat) -> bool {
    let (dx, dy) = (b.lon - a.lon, b.lat - a.lat);
    (a.lat > p.lat) != (b.lat > p.lat) && p.lon < a.lon + (p.lat - a.lat) / dy * dx
}

#[cfg(test)]
mod tests;
