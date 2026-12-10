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
//! between its posts, or over the blocks of its [`Pyramid`] when that is too many cells. A block
//! that is not wholly covered is walked again at the next finer scale inside it, down to posts,
//! so a void or the extent's edge near the leg leaves only what the leg really crosses
//! uncovered. A block with no height is not looked inside. A block past the raster holds the
//! nearest block's highest and is never covered.
//! Each part takes the first of its ways to walk that visits at most [`WalkBudget::leg`] cells or
//! blocks, the finer looks included. Layers are read in rounds, one layer for every leg not
//! settled, so a layer behind a DSM that covers the whole leg costs nothing. While a round's
//! parts together visit more than the path budget has left, the part that visits most moves to
//! its next cheaper way: coarser blocks, and last without looking inside them. A block's highest
//! is never below a post in it, so a coarser walk only raises the ceiling, by at most what stands
//! within one block of the leg. A block not looked inside leaves the leg partly covered, so
//! GLO-30 and the older layers answer there too.
//!
//! Both the reading and its planning are bounded. A way that looks inside blocks is counted by
//! walking its blocks, so planning stops counting it once it passes the leg budget or the way
//! before it, and stops trying such ways after one that is no cheaper. Every count planning walks
//! for a path is taken from [`WalkBudget::plan`]. Once that is spent, the parts still to plan
//! take only the walk over posts and the plain block walks, whose counts need no walk. They are
//! the conservative ways.
//!
//! Point heights are not raised to the highest source as the ceiling is. Clearance is the
//! ceiling's job. Which layer a point takes depends on what the height is for.
//! - Home ground takes the lowest layer that covers the point ([`PointRule::Lowest`]), so a DTM
//!   where the package has one. Home is the datum every altitude is flown above, so a home ground
//!   set on a roof or a tree top lowers every flown altitude by as much. One set too low only
//!   raises them.
//! - `/elevations`, the surface grid, the drawn samples and targets above the ground take the
//!   newest layer, DSM before DTM in a package ([`PointRule::Surface`]). A target above the
//!   ground over trees is then above the trees, which is the safe side, and the ceiling still
//!   judges the stretch to it.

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

/// How many cells or blocks the walks over package layers may visit, and their planning count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkBudget {
    /// For one layer's part of one leg.
    pub leg: usize,
    /// For every part of a path together.
    pub path: usize,
    /// Cells and blocks counted while planning every part of a path together.
    pub plan: usize,
}

/// Which layer's height a point takes where several cover it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointRule {
    /// The newest layer, DSM before DTM in a package: the surface flown over.
    Surface,
    /// The lowest layer: the ground a vehicle stands on, the bare earth of a DTM rather than a
    /// DSM's roof or tree top.
    Lowest,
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
#[derive(Debug, Clone, Copy)]
enum Cover {
    None,
    Part(f64),
    Whole(f64),
}

impl Layers {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn point(&self, cache: &ChunkCache, p: LonLat, rule: PointRule) -> Option<Elevation> {
        let mut heights = self
            .0
            .iter()
            .filter_map(|layer| Some((layer.point(cache, p)?, layer.source())));
        let (amsl_m, source) = match rule {
            PointRule::Surface => heights.next(),
            PointRule::Lowest => heights.min_by(|a, b| a.0.total_cmp(&b.0)),
        }?;
        Some(Elevation::Known { amsl_m, source })
    }

    /// Each leg's ceiling, as far as the package layers know it.
    ///
    /// Layers are read in rounds: each round reads, for every leg not settled yet, the next layer
    /// with a part of it. So a layer behind a DSM that covers the whole leg is never planned or
    /// read and costs nothing. Each round's walks share what the path budget has left.
    pub fn ceilings(
        &self,
        cache: &ChunkCache,
        legs: &[(LonLat, LonLat)],
        budget: WalkBudget,
    ) -> Vec<PackageCeiling> {
        self.ceilings_planned(cache, legs, budget).0
    }

    /// [`Self::ceilings`], and how many cells and blocks their planning counted.
    fn ceilings_planned(
        &self,
        cache: &ChunkCache,
        legs: &[(LonLat, LonLat)],
        budget: WalkBudget,
    ) -> (Vec<PackageCeiling>, usize) {
        let mut planning = budget.plan;
        let mut next_layer = vec![0; legs.len()];
        let mut readings: Vec<Reading> = legs
            .iter()
            .map(|&(a, b)| {
                if a == b {
                    Reading::Settled(self.in_place(cache, a))
                } else {
                    Reading::Open(None)
                }
            })
            .collect();
        let mut left = budget.path;
        loop {
            let mut round: Vec<(usize, usize, Walk)> = Vec::new();
            for (leg, reading) in readings.iter_mut().enumerate() {
                let Reading::Open(highest) = *reading else {
                    continue;
                };
                let (a, b) = legs[leg];
                let first = next_layer[leg];
                let next = self.0[first..].iter().enumerate().find_map(|(k, layer)| {
                    Some((first + k, layer.plan(a, b, budget.leg, &mut planning)?))
                });
                match next {
                    Some((layer, walk)) => {
                        next_layer[leg] = layer + 1;
                        round.push((leg, layer, walk));
                    }
                    None => *reading = Reading::Settled(PackageCeiling::WithGlo30(highest)),
                }
            }
            if round.is_empty() {
                break;
            }
            fit(round.iter_mut().map(|(_, _, walk)| walk), left);
            for (leg, layer, walk) in round {
                left = left.saturating_sub(walk.visits());
                let layer = &self.0[layer];
                readings[leg].add(layer, layer.cover(cache, &walk));
            }
        }
        let ceilings = readings.into_iter().map(Reading::ceiling).collect();
        (ceilings, budget.plan - planning)
    }

    /// The ceiling of a leg that stays at `p`: every layer read at the point.
    fn in_place(&self, cache: &ChunkCache, p: LonLat) -> PackageCeiling {
        let mut reading = Reading::Open(None);
        for layer in &self.0 {
            if matches!(reading, Reading::Settled(_)) {
                break;
            }
            reading.add(
                layer,
                layer.point(cache, p).map_or(Cover::None, Cover::Whole),
            );
        }
        reading.ceiling()
    }
}

/// A leg's ceiling while its layers are read in order.
#[derive(Debug, Clone, Copy)]
enum Reading {
    /// The highest covered post of the layers read so far.
    Open(Option<Height>),
    Settled(PackageCeiling),
}

impl Reading {
    fn add(&mut self, layer: &PackageLayer, cover: Cover) {
        let Reading::Open(highest) = *self else {
            return;
        };
        *self = match cover {
            Cover::None => return,
            Cover::Whole(amsl_m) if layer.surface == TerrainSurface::Dsm => Reading::Settled(
                PackageCeiling::Whole(higher(highest, (amsl_m, layer.source()))),
            ),
            Cover::Part(amsl_m) | Cover::Whole(amsl_m) => {
                Reading::Open(Some(higher(highest, (amsl_m, layer.source()))))
            }
        };
    }

    fn ceiling(self) -> PackageCeiling {
        match self {
            Reading::Settled(ceiling) => ceiling,
            Reading::Open(highest) => PackageCeiling::WithGlo30(highest),
        }
    }
}

/// A part's ends in [`PackageLayer::local`] units.
type Ends = ((f64, f64), (f64, f64));
/// A stretch of a part, as fractions of the way from its first end to its last.
type Span = (f64, f64);
/// The whole part.
const WHOLE: Span = (0.0, 1.0);

/// One layer's part of one leg, and the ways to walk it, each visiting fewer cells or blocks
/// than the one before.
#[derive(Debug)]
struct Walk {
    ends: Ends,
    /// The leg runs past the layer's box.
    clipped: bool,
    choices: Vec<Choice>,
    chosen: usize,
}

/// A way to walk a part: over the cells between posts (scale 0) or the blocks of pyramid level
/// `scale - 1`. With `refine`, a block that is not wholly covered is walked again at the next
/// finer scale inside it, down to posts, so one void or extent edge does not leave the whole
/// leg partly covered.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Choice {
    scale: usize,
    refine: bool,
    visits: usize,
}

impl Walk {
    fn visits(&self) -> usize {
        self.choices[self.chosen].visits
    }
}

/// Moves the walk that visits most to its next cheaper choice until all of them together visit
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
        if walk.chosen + 1 < walk.choices.len() {
            walk.chosen += 1;
            total = total - visits + walk.visits();
            heap.push((walk.visits(), index));
        }
    }
}

/// The highest covered post a walk reached, and whether every post it reached is covered.
struct Reach {
    highest: Option<f64>,
    whole: bool,
}

impl Reach {
    fn raise(&mut self, height: f64) {
        self.highest = Some(self.highest.map_or(height, |h| h.max(height)));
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

    /// The walk of this layer's part of the leg from `a` to `b`, at its first choice that visits
    /// at most `budget`. `None` when the leg stays in place or misses the layer's box.
    ///
    /// Counting a choice that looks inside blocks walks the blocks, so it is taken from
    /// `planning` and given up once it passes `budget`, the choice before, or what `planning` has
    /// left. Such a choice would never be taken. One that visits no fewer than the choice before
    /// ends the choices that look inside, since a coarser block is covered less often and is
    /// looked inside more. With `planning` spent, only the walk over posts and the plain block
    /// walks are left, whose counts take no walk.
    fn plan(&self, a: LonLat, b: LonLat, budget: usize, planning: &mut usize) -> Option<Walk> {
        if a == b {
            return None;
        }
        let (ga, gb) = (self.local(a), self.local(b));
        let ends = clip(ga, gb, self.posts_box())?;
        let levels = self.pyramid.levels();
        let refined = (0..=levels).map(|scale| (scale, true));
        let plain = (1..=levels).map(|scale| (scale, false));
        let mut choices: Vec<Choice> = Vec::new();
        let mut refining = true;
        for (scale, refine) in refined.chain(plain) {
            let cheaper = choices
                .last()
                .map_or(usize::MAX, |last| last.visits.saturating_sub(1));
            let visits = if scale == 0 || !refine {
                Some(self.cells(scale, ends).count()).filter(|&visits| visits <= cheaper)
            } else if refining {
                let mut left = cheaper.min(budget).min(*planning);
                let start = left;
                let counted = self.count_refined(scale, ends, WHOLE, &mut left);
                *planning -= start - left;
                refining = counted.is_some() || cheaper > budget;
                counted.map(|()| start - left)
            } else {
                None
            };
            if let Some(visits) = visits {
                choices.push(Choice {
                    scale,
                    refine,
                    visits,
                });
            }
        }
        let chosen = choices
            .iter()
            .position(|choice| choice.visits <= budget)
            .unwrap_or(choices.len() - 1);
        Some(Walk {
            ends,
            clipped: ends != (ga, gb),
            choices,
            chosen,
        })
    }

    /// The cells of `scale` the part from `a` to `b` passes: between posts, in local units, or
    /// blocks by column and row from the north-west one.
    fn cells(&self, scale: usize, (a, b): Ends) -> CellWalk {
        if scale == 0 {
            return CellWalk::new(a, b);
        }
        let size = f64::from(Pyramid::block_posts(scale - 1));
        CellWalk::new((a.0 / size, -a.1 / size), (b.0 / size, -b.1 / size))
    }

    /// The blocks of `scale`, from 1, the stretch `span` of the part `ends` passes, each with the
    /// stretch to walk inside it when it is not wholly covered: the part within its posts and the
    /// one post more around them that the block's highest holds. A block with no height is not
    /// looked inside, since no finer walk there finds a height or cover.
    fn blocks(
        &self,
        scale: usize,
        ends: Ends,
        span: Span,
    ) -> impl Iterator<Item = (Block, Option<Span>)> {
        let level = scale - 1;
        let size = f64::from(Pyramid::block_posts(level));
        self.cells(scale, ends)
            .part(span)
            .cells()
            .into_iter()
            .map(move |(col, row)| {
                let block = self.pyramid.block(level, col, row);
                let (col, row) = (col as f64, row as f64);
                let low = (col * size - 1.0, -(row + 1.0) * size - 1.0);
                let high = ((col + 1.0) * size + 1.0, -row * size + 1.0);
                let inside = (!block.covered() && block.highest().is_some())
                    .then(|| clip_span(ends.0, ends.1, (low, high)))
                    .flatten()
                    .map(|(t0, t1)| (t0.max(span.0), t1.min(span.1)))
                    .filter(|(t0, t1)| t0 <= t1);
                (block, inside)
            })
    }

    /// Takes the cells and blocks the walk of `span` at `scale` that looks inside blocks visits
    /// from `left`. `None` once they would pass it. A block list is counted before it is walked,
    /// so the walk stops within `left`.
    fn count_refined(&self, scale: usize, ends: Ends, span: Span, left: &mut usize) -> Option<()> {
        *left = left.checked_sub(self.cells(scale, ends).part(span).count())?;
        if scale == 0 {
            return Some(());
        }
        for (_, inside) in self.blocks(scale, ends, span) {
            if let Some(inside) = inside {
                self.count_refined(scale - 1, ends, inside, left)?;
            }
        }
        Some(())
    }

    fn cover(&self, cache: &ChunkCache, walk: &Walk) -> Cover {
        let choice = walk.choices[walk.chosen];
        let mut reach = Reach {
            highest: None,
            whole: !walk.clipped,
        };
        self.reach(
            cache,
            choice.scale,
            walk.ends,
            WHOLE,
            choice.refine,
            &mut reach,
        );
        match reach.highest {
            None => Cover::None,
            Some(height) if reach.whole => Cover::Whole(height),
            Some(height) => Cover::Part(height),
        }
    }

    fn reach(
        &self,
        cache: &ChunkCache,
        scale: usize,
        ends: Ends,
        span: Span,
        refine: bool,
        reach: &mut Reach,
    ) {
        if scale == 0 {
            for (ix, iy) in self.cells(0, ends).part(span).cells() {
                for post in corners(ix, iy) {
                    match self.post(cache, post) {
                        Some(height) => reach.raise(height),
                        None => reach.whole = false,
                    }
                }
            }
            return;
        }
        for (block, inside) in self.blocks(scale, ends, span) {
            match inside.filter(|_| refine) {
                Some(inside) => self.reach(cache, scale - 1, ends, inside, true, reach),
                None => {
                    if let Some(height) = block.highest() {
                        reach.raise(height);
                    }
                    reach.whole &= block.covered();
                }
            }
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
    bounds: ((f64, f64), (f64, f64)),
) -> Option<((f64, f64), (f64, f64))> {
    let (t0, t1) = clip_span(a, b, bounds)?;
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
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
    Some((ca, cb))
}

/// The stretch of the segment from `a` to `b` inside the box `(low, high)`, as fractions of the
/// way from `a`, or `None` when no part of it is.
fn clip_span(a: (f64, f64), b: (f64, f64), (low, high): ((f64, f64), (f64, f64))) -> Option<Span> {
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
    (t0 <= t1).then_some((t0, t1))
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
