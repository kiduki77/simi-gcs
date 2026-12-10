//! Reading heights off GLO-30 posts once the tiles are prepared. Positions are in global post
//! units: `gx = lon * ppd`, `gy = lat * ppd`, so post `(ix, iy)` is a pair of integers.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use simi_geo::LonLat;
use simi_geo::raster::{ChunkCache, GeoRaster, bilinear};

use super::glo30::{TileKey, Tiles};
use super::package::{PackageCeiling, higher};
use super::{
    Elevation, PathLeg, PathProfile, PathSample, TerrainSource, UnknownElevation, leg_length_m,
};
use crate::plan::PlanPoint;

/// A position this close to a post line, in post spacings (0.03 mm for GLO-30), is on it.
const SNAP: f64 = 1e-6;

pub struct Posts<'a> {
    tiles: &'a Tiles,
    cache: &'a ChunkCache,
    available: &'a HashMap<TileKey, Result<(), UnknownElevation>>,
    rasters: HashMap<TileKey, Result<Arc<GeoRaster>, UnknownElevation>>,
}

impl<'a> Posts<'a> {
    pub fn new(
        tiles: &'a Tiles,
        cache: &'a ChunkCache,
        available: &'a HashMap<TileKey, Result<(), UnknownElevation>>,
    ) -> Posts<'a> {
        Posts {
            tiles,
            cache,
            available,
            rasters: HashMap::new(),
        }
    }

    fn get(&mut self, (ix, iy): (i64, i64)) -> Result<f64, UnknownElevation> {
        let ppd = self.tiles.posts_per_degree();
        let key = TileKey::of_post(ix, iy, ppd);
        let (tiles, available) = (self.tiles, self.available);
        let raster = self
            .rasters
            .entry(key)
            .or_insert_with(|| match available.get(&key) {
                Some(Ok(())) => tiles.open(key),
                Some(Err(reason)) => Err(*reason),
                None => unreachable!("every post read was in the prepared tiles"),
            })
            .clone()?;
        let (row, col) = key.row_col(ix, iy, ppd);
        let value = self.cache.post(&raster, row, col).map_err(|error| {
            tracing::warn!(?key, %error, "terrain chunk unreadable");
            UnknownElevation::Unreadable
        })?;
        value.map(f64::from).ok_or(UnknownElevation::Void)
    }
}

pub(super) fn snap(g: f64) -> f64 {
    let post = g.round();
    if (g - post).abs() < SNAP { post } else { g }
}

/// Where no source has data: a position off the map, or not a number, reads from here, so every
/// post sum and tile key stays in range and the ground there is [`UnknownElevation::NoCoverage`].
const OFF_MAP: LonLat = LonLat {
    lon: 200.0,
    lat: 100.0,
};

/// `p`, or [`OFF_MAP`] when either coordinate is outside +-180 / +-90 or not finite.
pub(super) fn on_map(p: LonLat) -> LonLat {
    if (-180.0..=180.0).contains(&p.lon) && (-90.0..=90.0).contains(&p.lat) {
        p
    } else {
        OFF_MAP
    }
}

fn global(p: LonLat, ppd: u32) -> (f64, f64) {
    let ppd = f64::from(ppd);
    (snap(p.lon * ppd), snap(p.lat * ppd))
}

/// Degrees from [`on_map`] times posts a degree fit an i64.
fn floor(g: f64) -> i64 {
    g.floor() as i64
}

/// The four posts around `p` (south-west, south-east, north-west, north-east), `None` where the
/// post carries no weight.
fn weighted_posts(p: LonLat, ppd: u32) -> ([Option<(i64, i64)>; 4], f64, f64) {
    weighted_at(global(on_map(p), ppd))
}

/// [`weighted_posts`] for a position already in post units, x east and y north, with the
/// fraction of a spacing east and north of the south-west post.
pub(super) fn weighted_at((gx, gy): (f64, f64)) -> ([Option<(i64, i64)>; 4], f64, f64) {
    let (ix, iy) = (floor(gx), floor(gy));
    let (east, north) = (gx - ix as f64, gy - iy as f64);
    let posts = [
        Some((ix, iy)),
        (east > 0.0).then_some((ix + 1, iy)),
        (north > 0.0).then_some((ix, iy + 1)),
        (east > 0.0 && north > 0.0).then_some((ix + 1, iy + 1)),
    ];
    (posts, east, north)
}

pub fn point_tiles(p: LonLat, ppd: u32) -> impl Iterator<Item = TileKey> {
    weighted_posts(p, ppd)
        .0
        .into_iter()
        .flatten()
        .map(move |(ix, iy)| TileKey::of_post(ix, iy, ppd))
}

/// A height from GLO-30 posts.
pub fn point(posts: &mut Posts<'_>, p: LonLat) -> Elevation {
    let (weighted, east, north) = weighted_posts(p, posts.tiles.posts_per_degree());
    let mut values = [0.0; 4];
    for (value, post) in values.iter_mut().zip(weighted) {
        if let Some(post) = post {
            match posts.get(post) {
                Ok(height) => *value = height,
                Err(reason) => return Elevation::Unknown { reason },
            }
        }
    }
    Elevation::Known {
        amsl_m: bilinear(values, east, north),
        source: TerrainSource::CopernicusGlo30,
    }
}

/// One stretch of a path, with its sampling decided.
pub struct Leg {
    a: LonLat,
    b: LonLat,
    pub length_m: f64,
    /// Samples after `a`, the last one at `b`.
    pub steps: usize,
    cells: CellWalk,
}

impl Leg {
    pub fn new(a: LonLat, b: LonLat, max_spacing_m: f64, ppd: u32) -> Leg {
        let (a, b) = (on_map(a), on_map(b));
        let length_m = leg_length_m(a, b);
        // Bounded by the caller's sample cap before anything is allocated for it.
        let steps = ((length_m / max_spacing_m).ceil() as usize).max(1);
        Leg {
            a,
            b,
            length_m,
            steps,
            cells: CellWalk::new(global(a, ppd), global(b, ppd)),
        }
    }

    pub fn ends(&self) -> (LonLat, LonLat) {
        (self.a, self.b)
    }

    pub fn cell_count(&self) -> usize {
        self.cells.count()
    }

    pub fn tiles(&self, ppd: u32) -> BTreeSet<TileKey> {
        let mut tiles: BTreeSet<TileKey> = self
            .cells
            .cells()
            .into_iter()
            .flat_map(|(ix, iy)| corners(ix, iy))
            .map(|(ix, iy)| TileKey::of_post(ix, iy, ppd))
            .collect();
        tiles.extend(point_tiles(self.a, ppd).chain(point_tiles(self.b, ppd)));
        tiles
    }

    fn at(&self, step: usize) -> LonLat {
        if step == self.steps {
            return self.b;
        }
        let t = step as f64 / self.steps as f64;
        LonLat {
            lon: self.a.lon + (self.b.lon - self.a.lon) * t,
            lat: self.a.lat + (self.b.lat - self.a.lat) * t,
        }
    }

    /// GLO-30's ceiling. A leg that stays in place has the ground at its point.
    fn ceiling(&self, posts: &mut Posts<'_>) -> Elevation {
        if self.a == self.b {
            return point(posts, self.a);
        }
        let mut highest = f64::NEG_INFINITY;
        for (ix, iy) in self.cells.cells() {
            for post in corners(ix, iy) {
                match posts.get(post) {
                    Ok(height) => highest = highest.max(height),
                    Err(reason) => return Elevation::Unknown { reason },
                }
            }
        }
        Elevation::Known {
            amsl_m: highest,
            source: TerrainSource::CopernicusGlo30,
        }
    }
}

/// The cells a straight line between two positions in post units passes through.
pub(super) struct CellWalk {
    ga: (f64, f64),
    gb: (f64, f64),
    first: (i64, i64),
    last: (i64, i64),
}

impl CellWalk {
    pub fn new(ga: (f64, f64), gb: (f64, f64)) -> CellWalk {
        let (dx, dy) = (gb.0 - ga.0, gb.1 - ga.1);
        CellWalk {
            ga,
            gb,
            first: (first_cell(ga.0, dx), first_cell(ga.1, dy)),
            last: (last_cell(gb.0, dx), last_cell(gb.1, dy)),
        }
    }

    /// The cells of the stretch from `t0` to `t1`, fractions of the way from the first end to
    /// the last. Each step is decided from the whole line, as [`CellWalk::cells`] decides it, so
    /// the stretch passes the cells the whole walk passes there, through corners too.
    pub fn part(self, (t0, t1): (f64, f64)) -> CellWalk {
        let (ga, gb) = (self.ga, self.gb);
        let (dx, dy) = (gb.0 - ga.0, gb.1 - ga.1);
        let at = |t: f64| match t {
            t if t <= 0.0 => ga,
            t if t >= 1.0 => gb,
            t => (ga.0 + t * dx, ga.1 + t * dy),
        };
        let (from, to) = (at(t0), at(t1));
        let last = (last_cell(to.0, dx), last_cell(to.1, dy));
        // Never past the last cell, so the walk reaches it.
        let before = |cell: i64, last: i64, d: f64| {
            if d >= 0.0 {
                cell.min(last)
            } else {
                cell.max(last)
            }
        };
        CellWalk {
            ga,
            gb,
            first: (
                before(first_cell(from.0, dx), last.0, dx),
                before(first_cell(from.1, dy), last.1, dy),
            ),
            last,
        }
    }

    pub fn count(&self) -> usize {
        let span = |a: i64, b: i64| usize::try_from(a.abs_diff(b)).unwrap_or(usize::MAX);
        span(self.first.0, self.last.0)
            .saturating_add(span(self.first.1, self.last.1))
            .saturating_add(1)
    }

    /// The cells, by their south-west post, in order. Where the line runs exactly through a
    /// post, both cells beside it count.
    pub fn cells(&self) -> Vec<(i64, i64)> {
        let (dx, dy) = (self.gb.0 - self.ga.0, self.gb.1 - self.ga.1);
        let (mut cx, mut cy) = self.first;
        let step = |d: f64| if d > 0.0 { 1 } else { -1 };
        // Where the line leaves `cell`, as a fraction of the way along it, from the cell alone.
        let leaves = |cell: i64, g: f64, d: f64| match d {
            d if d > 0.0 => (cell as f64 + 1.0 - g) / d,
            d if d < 0.0 => (cell as f64 - g) / d,
            _ => f64::INFINITY,
        };
        let mut out = Vec::with_capacity(self.count());
        out.push((cx, cy));
        while (cx, cy) != self.last {
            let x_first = leaves(cx, self.ga.0, dx) < leaves(cy, self.ga.1, dy);
            if cy == self.last.1 || (cx != self.last.0 && x_first) {
                cx += step(dx);
            } else {
                cy += step(dy);
            }
            out.push((cx, cy));
        }
        out
    }
}

pub(super) fn corners(ix: i64, iy: i64) -> [(i64, i64); 4] {
    [(ix, iy), (ix + 1, iy), (ix, iy + 1), (ix + 1, iy + 1)]
}

/// The cell a leg starts in. Starting on a post line and heading back across it starts in the
/// cell behind the line.
fn first_cell(g: f64, d: f64) -> i64 {
    if d < 0.0 && g == g.floor() {
        floor(g) - 1
    } else {
        floor(g)
    }
}

/// The cell a leg ends in. Ending on a post line it has just reached ends in the cell before it.
fn last_cell(g: f64, d: f64) -> i64 {
    if d > 0.0 && g == g.floor() {
        floor(g) - 1
    } else {
        floor(g)
    }
}

/// Where a path is sampled, in [`path`]'s order.
pub fn stations(legs: &[Leg]) -> Vec<LonLat> {
    let mut out = Vec::new();
    for (index, leg) in legs.iter().enumerate() {
        let first = usize::from(index > 0);
        out.extend((first..=leg.steps).map(|step| leg.at(step)));
    }
    out
}

/// Heights a world package already gave, by station, and what the packages say about each leg's
/// ceiling. GLO-30 fills the rest.
pub struct Known {
    pub stations: Vec<Option<Elevation>>,
    pub ceilings: Vec<PackageCeiling>,
}

pub fn path(posts: &mut Posts<'_>, legs: &[Leg], known: Known) -> PathProfile {
    let mut samples = Vec::new();
    let mut out = Vec::with_capacity(legs.len());
    let mut distance_m = 0.0;
    let mut stations = known.stations.into_iter();
    for ((index, leg), ceiling) in legs.iter().enumerate().zip(known.ceilings) {
        let first = usize::from(index > 0);
        for step in first..=leg.steps {
            let p = leg.at(step);
            let along = leg.length_m * step as f64 / leg.steps as f64;
            let elevation = stations.next().flatten().unwrap_or_else(|| point(posts, p));
            samples.push(PathSample {
                at: PlanPoint {
                    lat_deg: p.lat,
                    lon_deg: p.lon,
                },
                distance_m: distance_m + along,
                leg: u32::try_from(index).unwrap_or(u32::MAX),
                elevation,
            });
        }
        distance_m += leg.length_m;
        out.push(PathLeg {
            length_m: leg.length_m,
            ceiling: match ceiling {
                PackageCeiling::Whole((amsl_m, source)) => Elevation::Known { amsl_m, source },
                PackageCeiling::WithGlo30(package) => match leg.ceiling(posts) {
                    Elevation::Known { amsl_m, source } => {
                        let (amsl_m, source) = higher(package, (amsl_m, source));
                        Elevation::Known { amsl_m, source }
                    }
                    unknown => unknown,
                },
            },
        });
    }
    PathProfile { samples, legs: out }
}
