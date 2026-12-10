//! Terrain from imported world packages (G4-06), read before GLO-30.
//!
//! A layer covers a point when every post that carries weight there is inside its raster, inside
//! its package's extent, and holds a plausible height that is not void; otherwise the next layer
//! is tried, and GLO-30 last. A rectangular raster often fills the corners outside the surveyed
//! area with a constant, so the extent, not the raster, says where the package has heights.
//!
//! A leg's ceiling bounds every height drawn along it and is never lower than what is known to
//! stand there. A DTM is bare earth, so it never undercuts GLO-30's surface model.
//! - When a package DSM covers every cell along the whole leg, the ceiling is its highest post
//!   (and that of any newer layer that covers part of the leg). GLO-30 is not read.
//! - Otherwise the ceiling is the highest of GLO-30's ceiling and the highest covered post of
//!   every layer that covers any part of the leg. Where GLO-30 is unknown, the ceiling is
//!   unknown, even if a package covers the leg.
//! - A leg that stays in place has the ground at its point: a package DSM's height, or the higher
//!   of a package DTM's and GLO-30's, or GLO-30's.
//!
//! A layer's part of a leg is walked inside the box around the layer's extent. A part that
//! crosses more than [`MAX_PATH_CELLS`] of the layer's cells refuses the path.

use std::ops::RangeInclusive;

use simi_geo::raster::{ChunkCache, GeoRaster, bilinear};
use simi_geo::{LonLat, ValidPolygon};

use super::sample::{CellWalk, corners, on_map, snap, weighted_at};
use super::{Elevation, MAX_PATH_CELLS, TerrainSource, TerrainSurface};

/// Heights below the Dead Sea shore or above Everest are fill, not ground.
const PLAUSIBLE_AMSL_M: RangeInclusive<f64> = -500.0..=9000.0;
/// A post this close to an extent edge, in degrees (0.1 mm), is on it.
const EXTENT_EDGE_DEG: f64 = 1e-9;

/// One terrain raster of an imported package: a single-band GeoTIFF in EPSG:4326 over EGM2008.
#[derive(Debug)]
pub struct PackageLayer {
    /// The package id, hex.
    pub package: String,
    pub surface: TerrainSurface,
    pub raster: GeoRaster,
    /// The package's extent. Posts outside it are never read.
    pub extent: ValidPolygon,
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

    /// `Err` with the cells a layer's part of the leg crosses when that is more than
    /// [`MAX_PATH_CELLS`].
    pub fn ceiling(
        &self,
        cache: &ChunkCache,
        a: LonLat,
        b: LonLat,
    ) -> Result<PackageCeiling, usize> {
        if a == b {
            return Ok(self.ground(cache, a));
        }
        let mut highest = None;
        for layer in &self.0 {
            match layer.cover(cache, a, b)? {
                Cover::None => {}
                Cover::Whole(amsl_m) if layer.surface == TerrainSurface::Dsm => {
                    return Ok(PackageCeiling::Whole(higher(
                        highest,
                        (amsl_m, layer.source()),
                    )));
                }
                Cover::Part(amsl_m) | Cover::Whole(amsl_m) => {
                    highest = Some(higher(highest, (amsl_m, layer.source())));
                }
            }
        }
        Ok(PackageCeiling::WithGlo30(highest))
    }

    fn ground(&self, cache: &ChunkCache, p: LonLat) -> PackageCeiling {
        let first = self
            .0
            .iter()
            .find_map(|layer| layer.point(cache, p).map(|amsl_m| (layer, amsl_m)));
        match first {
            Some((layer, amsl_m)) if layer.surface == TerrainSurface::Dsm => {
                PackageCeiling::Whole((amsl_m, layer.source()))
            }
            Some((layer, amsl_m)) => PackageCeiling::WithGlo30(Some((amsl_m, layer.source()))),
            None => PackageCeiling::WithGlo30(None),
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
        if !covers(self.extent.ring(), self.raster.georef().post(row, col)) {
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

    fn cover(&self, cache: &ChunkCache, a: LonLat, b: LonLat) -> Result<Cover, usize> {
        let (ga, gb) = (self.local(a), self.local(b));
        let Some((ca, cb)) = clip(ga, gb, self.posts_box()) else {
            return Ok(Cover::None);
        };
        let walk = CellWalk::new(ca, cb);
        if walk.count() > MAX_PATH_CELLS {
            return Err(walk.count());
        }
        let mut highest = None;
        let mut whole = (ca, cb) == (ga, gb);
        for (ix, iy) in walk.cells() {
            for post in corners(ix, iy) {
                match self.post(cache, post) {
                    Some(height) => highest = Some(highest.map_or(height, |h: f64| h.max(height))),
                    None => whole = false,
                }
            }
        }
        Ok(match highest {
            None => Cover::None,
            Some(height) if whole => Cover::Whole(height),
            Some(height) => Cover::Part(height),
        })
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
fn clip(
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
fn covers(ring: &[LonLat], p: LonLat) -> bool {
    let mut inside = false;
    for (a, b) in ring.iter().zip(ring.iter().cycle().skip(1)) {
        let (dx, dy) = (b.lon - a.lon, b.lat - a.lat);
        let t =
            (((p.lon - a.lon) * dx + (p.lat - a.lat) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
        if (a.lon + t * dx - p.lon).hypot(a.lat + t * dy - p.lat) <= EXTENT_EDGE_DEG {
            return true;
        }
        if (a.lat > p.lat) != (b.lat > p.lat) && p.lon < a.lon + (p.lat - a.lat) / dy * dx {
            inside = !inside;
        }
    }
    inside
}
