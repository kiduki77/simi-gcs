//! Terrain from imported world packages (G4-06), read before GLO-30.
//!
//! A layer covers a point when every post that carries weight there is inside its raster and not
//! void; otherwise the next layer is tried, and GLO-30 last. A leg's ceiling comes from a layer
//! only when that layer covers every cell along the whole leg. A leg it covers in part takes its
//! ceiling from GLO-30, even where its samples come from the package.

use simi_geo::LonLat;
use simi_geo::raster::{ChunkCache, GeoRaster, bilinear};

use super::sample::{CellWalk, corners, snap, weighted_at};
use super::{Elevation, MAX_PATH_CELLS, TerrainSource, TerrainSurface};

/// One terrain raster of an imported package: a single-band GeoTIFF in EPSG:4326 over EGM2008.
#[derive(Debug)]
pub struct PackageLayer {
    /// The package id, hex.
    pub package: String,
    pub surface: TerrainSurface,
    pub raster: GeoRaster,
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
        let (col, row) = self.raster.georef().fractional(p);
        (snap(col), snap(-row))
    }

    fn post(&self, cache: &ChunkCache, (ix, iy): (i64, i64)) -> Option<f64> {
        let col = u32::try_from(ix)
            .ok()
            .filter(|&c| c < self.raster.width())?;
        let row = u32::try_from(-iy)
            .ok()
            .filter(|&r| r < self.raster.height())?;
        match cache.post(&self.raster, row, col) {
            Ok(value) if !self.raster.is_void(value) => Some(f64::from(value)),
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
