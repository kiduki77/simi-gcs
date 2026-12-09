//! Geometry Simi shares across its products.
//!
//! - [`tm`]: WGS84 to and from UTM-K (EPSG:5179), the one metric plane GCS fences and distances use.
//! - [`crs`]: WGS84 and the Korea 2000 grids (EPSG 5179, 5185 to 5188), and naming one from a
//!   shapefile `.prj`.
//! - [`polygon`]: a polygon that is known to be valid, with exact planar queries on it.
//! - [`datum`]: horizontal CRS, vertical datum and altitude reference, carried by every altitude.
//! - [`drone`]: the drone's pixel to ground and gimbal pointing geometry.
//! - [`raster`]: GeoTIFF elevation rasters, chunk cache, bilinear interpolation, and sample grids.

pub mod crs;
pub mod datum;
pub mod drone;
pub mod polygon;
pub mod raster;
mod spans;
pub mod tm;

pub use polygon::{PolygonError, Trend, ValidPolygon};
pub use spans::Spans;
pub use tm::{LonLat, Utmk, from_utmk, in_area, to_utmk};
