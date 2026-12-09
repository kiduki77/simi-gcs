//! Terrain from imported world packages (G4-06), read before GLO-30.
//!
//! A layer covers a point when every post that carries weight there is inside its raster, inside
//! its package's extent, and holds a plausible height that is not void; otherwise the next layer
//! is tried, and GLO-30 last. A rectangular raster often fills the corners outside the surveyed
//! area with a constant, so the extent, not the raster, says where the package has heights. A
//! leg's ceiling comes from a layer only when that layer covers every cell along the whole leg. A
//! leg it covers in part takes its ceiling from GLO-30, even where its samples come from the
//! package.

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

impl Layers {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn point(&self, cache: &ChunkCache, p: LonLat) -> Option<Elevation> {
        self.0.iter().find_map(|layer| layer.point(cache, p))
    }

    pub fn ceiling(&self, cache: &ChunkCache, a: LonLat, b: LonLat) -> Option<Elevation> {
        self.0.iter().find_map(|layer| layer.ceiling(cache, a, b))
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
            Ok(value) if !self.raster.is_void(value) => {
                Some(f64::from(value)).filter(|height| PLAUSIBLE_AMSL_M.contains(height))
            }
            Ok(_) => None,
            Err(error) => {
                tracing::warn!(package = %self.package, %error, "package terrain unreadable");
                None
            }
        }
    }

    fn point(&self, cache: &ChunkCache, p: LonLat) -> Option<Elevation> {
        let (weighted, east, north) = weighted_at(self.local(p));
        let mut values = [0.0; 4];
        for (value, post) in values.iter_mut().zip(weighted) {
            if let Some(post) = post {
                *value = self.post(cache, post)?;
            }
        }
        Some(Elevation::Known {
            amsl_m: bilinear(values, east, north),
            source: self.source(),
        })
    }

    fn ceiling(&self, cache: &ChunkCache, a: LonLat, b: LonLat) -> Option<Elevation> {
        let walk = CellWalk::new(self.local(a), self.local(b));
        if walk.count() > MAX_PATH_CELLS {
            return None;
        }
        let mut highest = f64::NEG_INFINITY;
        for (ix, iy) in walk.cells() {
            for post in corners(ix, iy) {
                highest = highest.max(self.post(cache, post)?);
            }
        }
        Some(Elevation::Known {
            amsl_m: highest,
            source: self.source(),
        })
    }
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
