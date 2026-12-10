//! Elevation rasters: a single-band GeoTIFF in WGS84 degrees, read one chunk at a time.
//!
//! A raster is a grid of posts. Post `(row, col)` sits at
//! `(west_post_lon + col * step_lon, north_post_lat - row * step_lat)`. A file that says
//! `PixelIsArea` has its posts at the cell centres and one that says `PixelIsPoint` at the tie
//! point itself, which is where GDAL puts them too. A post is void when it is NaN or equals the
//! file's `GDAL_NODATA` value in the band's own sample type, as GDAL compares them, so a nodata
//! value a float band cannot hold exactly still matches its fill. Void is never read as 0.
//!
//! Opening a raster reads only its header. [`ChunkCache`] decodes a chunk (a TIFF tile or strip)
//! the first time one of its posts is read, and keeps decoded chunks up to a byte budget.
//!
//! [`Grid`] is the evenly spaced lon/lat grid the plan 3D view and the sortie 3D surface draw.

use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tiff::decoder::{Decoder, DecodingResult};
use tiff::tags::{SampleFormat, Tag};

use crate::tm::LonLat;

const M_PER_DEG_LAT: f64 = 111_320.0;

const GT_MODEL_TYPE: u16 = 1024;
const GT_RASTER_TYPE: u16 = 1025;
const GEOGRAPHIC_TYPE: u16 = 2048;
const PROJECTED_CS_TYPE: u16 = 3072;
const MODEL_TYPE_GEOGRAPHIC: u16 = 2;
const RASTER_PIXEL_IS_AREA: u16 = 1;
const RASTER_PIXEL_IS_POINT: u16 = 2;
const EPSG_WGS84: u16 = 4326;
/// `NewSubfileType` bit for a transparency mask, which GDAL writes for an internal mask band.
const SUBFILE_MASK: u32 = 4;

#[derive(Debug, Clone, PartialEq)]
pub enum RasterError {
    Io(String),
    /// The TIFF itself could not be decoded.
    Tiff(String),
    /// No `ModelPixelScale` and single `ModelTiepoint`, or a `ModelTransformation`, which is not
    /// read.
    NoGeoreference,
    /// Not EPSG:4326. Rasters are reprojected before they reach the GCS.
    NotWgs84,
    /// More than one sample per pixel, or a sample type other than 16 and 32 bit integers and 32
    /// and 64 bit floats.
    UnsupportedSamples,
    /// An internal mask band and no `GDAL_NODATA`: the mask is not read, so voids could not be
    /// told apart.
    MaskWithoutNodata,
    /// `GDAL_NODATA` is not a number.
    BadNodata,
}

impl fmt::Display for RasterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "raster could not be read: {error}"),
            Self::Tiff(error) => write!(f, "raster is not a readable TIFF: {error}"),
            Self::NoGeoreference => f.write_str("raster has no pixel scale and tie point"),
            Self::NotWgs84 => f.write_str("raster is not in EPSG:4326"),
            Self::UnsupportedSamples => f.write_str("raster is not one band of 16/32 bit samples"),
            Self::MaskWithoutNodata => f.write_str("raster has a mask band but no nodata value"),
            Self::BadNodata => f.write_str("raster nodata value is not a number"),
        }
    }
}

impl std::error::Error for RasterError {}

impl From<std::io::Error> for RasterError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

impl From<tiff::TiffError> for RasterError {
    fn from(error: tiff::TiffError) -> Self {
        match error {
            tiff::TiffError::IoError(error) => Self::Io(error.to_string()),
            other => Self::Tiff(other.to_string()),
        }
    }
}

/// Where the posts are. Steps are positive degrees.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Georef {
    pub west_post_lon: f64,
    pub north_post_lat: f64,
    pub step_lon: f64,
    pub step_lat: f64,
}

impl Georef {
    pub fn post(&self, row: u32, col: u32) -> LonLat {
        LonLat {
            lon: self.west_post_lon + f64::from(col) * self.step_lon,
            lat: self.north_post_lat - f64::from(row) * self.step_lat,
        }
    }

    /// `p` in post units: `(col, row)`, fractional, possibly outside the raster.
    pub fn fractional(&self, p: LonLat) -> (f64, f64) {
        (
            (p.lon - self.west_post_lon) / self.step_lon,
            (self.north_post_lat - p.lat) / self.step_lat,
        )
    }
}

/// A GeoTIFF whose header has been read and checked. Its posts are read through a [`ChunkCache`].
#[derive(Debug)]
pub struct GeoRaster {
    path: PathBuf,
    /// Distinguishes this raster's chunks in a shared cache.
    id: u64,
    width: u32,
    height: u32,
    chunk_width: u32,
    chunk_height: u32,
    chunks_across: u32,
    georef: Georef,
    nodata: Option<f64>,
}

static NEXT_RASTER_ID: AtomicU64 = AtomicU64::new(0);

impl GeoRaster {
    pub fn open(path: &Path) -> Result<GeoRaster, RasterError> {
        let mut decoder = Decoder::new(BufReader::new(File::open(path)?))?;
        let (width, height) = decoder.dimensions()?;
        let samples = decoder.find_tag_unsigned::<u16>(Tag::SamplesPerPixel)?;
        let bits = decoder.find_tag_unsigned_vec::<u16>(Tag::BitsPerSample)?;
        let format = decoder
            .find_tag_unsigned_vec::<u16>(Tag::SampleFormat)?
            .map_or(SampleFormat::Uint, |formats| {
                SampleFormat::from_u16_exhaustive(formats[0])
            });
        let supported = matches!(
            (format, bits.as_deref()),
            (SampleFormat::IEEEFP, Some([32 | 64]))
                | (SampleFormat::Int, Some([16 | 32]))
                | (SampleFormat::Uint, Some([16]))
        );
        if samples.unwrap_or(1) != 1 || !supported {
            return Err(RasterError::UnsupportedSamples);
        }
        let georef = read_georef(&mut decoder)?;
        let nodata = match decoder.find_tag(Tag::GdalNodata)? {
            Some(value) => Some(parse_nodata(&value.into_string()?)?),
            None => None,
        };
        let (chunk_width, chunk_height) = decoder.chunk_dimensions();
        let chunks_across = width.div_ceil(chunk_width);
        if nodata.is_none() && has_mask(&mut decoder)? {
            return Err(RasterError::MaskWithoutNodata);
        }
        Ok(GeoRaster {
            path: path.to_owned(),
            id: NEXT_RASTER_ID.fetch_add(1, Ordering::Relaxed),
            width,
            height,
            chunk_width,
            chunk_height,
            chunks_across,
            georef,
            nodata,
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn georef(&self) -> &Georef {
        &self.georef
    }

    pub fn nodata(&self) -> Option<f64> {
        self.nodata
    }

    /// The post nearest to `p`, which is the post whose cell holds it, as GDAL's sampling picks.
    /// `None` outside the raster's cells.
    pub fn nearest_post(&self, p: LonLat) -> Option<(u32, u32)> {
        let (col, row) = self.georef.fractional(p);
        let (col, row) = ((col + 0.5).floor(), (row + 0.5).floor());
        let inside = (0.0..f64::from(self.width)).contains(&col)
            && (0.0..f64::from(self.height)).contains(&row);
        // In range of u32 by the check above.
        inside.then_some((row as u32, col as u32))
    }

    /// Chunks in the file, for [`GeoRaster::chunk`].
    pub fn chunk_count(&self) -> u32 {
        self.chunks_across * self.height.div_ceil(self.chunk_height)
    }

    /// Chunk `index` decoded, for a pass over every post without a [`ChunkCache`].
    pub fn chunk(&self, index: u32) -> Result<RasterChunk, RasterError> {
        let first_col = index % self.chunks_across * self.chunk_width;
        let first_row = index / self.chunks_across * self.chunk_height;
        let width = self.chunk_width.min(self.width - first_col);
        let rows = self.chunk_height.min(self.height - first_row);
        let mut posts = self.read_chunk(index)?.into_vec();
        let len = width as usize * rows as usize;
        if posts.len() < len {
            return Err(RasterError::Tiff(format!("chunk {index} is short")));
        }
        posts.truncate(len);
        Ok(RasterChunk {
            first_row,
            first_col,
            width,
            posts: posts.into_boxed_slice(),
        })
    }

    /// The chunk holding post `(row, col)` and the post's index in it. Edge chunks are only as
    /// wide as the data in them.
    fn chunk_of(&self, row: u32, col: u32) -> (u32, usize) {
        let across = col / self.chunk_width;
        let down = row / self.chunk_height;
        let data_width = self.chunk_width.min(self.width - across * self.chunk_width);
        let offset = (row % self.chunk_height) as usize * data_width as usize
            + (col % self.chunk_width) as usize;
        (down * self.chunks_across + across, offset)
    }

    /// The chunk's posts, void ones NaN. Voids are found before narrowing to f32, in the band's
    /// own type.
    fn read_chunk(&self, index: u32) -> Result<Box<[f32]>, RasterError> {
        let mut decoder = Decoder::new(BufReader::new(File::open(&self.path)?))?;
        let nodata = self.nodata;
        // Every 16 and 32 bit integer is exact in f64, so comparing there is comparing in the
        // band's type, and a nodata value the band cannot hold matches nothing.
        let int_void = |v: f64| nodata == Some(v);
        // Narrowing to f32 keeps well under a millimetre at any terrain height.
        let values = match decoder.read_chunk(index)? {
            DecodingResult::F32(values) => {
                let nodata = nodata.map(|n| n as f32);
                void_as_nan(values, |v| nodata == Some(v), |v| v)
            }
            DecodingResult::F64(values) => void_as_nan(values, |v| nodata == Some(v), |v| v as f32),
            DecodingResult::I16(values) => {
                void_as_nan(values, |v| int_void(f64::from(v)), f32::from)
            }
            DecodingResult::U16(values) => {
                void_as_nan(values, |v| int_void(f64::from(v)), f32::from)
            }
            DecodingResult::I32(values) => {
                void_as_nan(values, |v| int_void(f64::from(v)), |v| v as f32)
            }
            _ => return Err(RasterError::UnsupportedSamples),
        };
        Ok(values)
    }
}

/// One TIFF tile or strip, cut at the raster's edges.
#[derive(Debug)]
pub struct RasterChunk {
    pub first_row: u32,
    pub first_col: u32,
    /// Posts a row.
    pub width: u32,
    /// Row by row, void ones NaN.
    pub posts: Box<[f32]>,
}

fn void_as_nan<T: Copy>(
    values: Vec<T>,
    is_void: impl Fn(T) -> bool,
    to_f32: impl Fn(T) -> f32,
) -> Box<[f32]> {
    values
        .into_iter()
        .map(|v| if is_void(v) { f32::NAN } else { to_f32(v) })
        .collect()
}

fn read_georef<R: std::io::Read + std::io::Seek>(
    decoder: &mut Decoder<R>,
) -> Result<Georef, RasterError> {
    let keys = decoder
        .find_tag_unsigned_vec::<u16>(Tag::GeoKeyDirectoryTag)?
        .ok_or(RasterError::NoGeoreference)?;
    let key = |id: u16| -> Option<u16> {
        keys.get(4..)?
            .as_chunks::<4>()
            .0
            .iter()
            .find(|entry| entry[0] == id && entry[1] == 0)
            .map(|entry| entry[3])
    };
    if key(GT_MODEL_TYPE) != Some(MODEL_TYPE_GEOGRAPHIC)
        || key(PROJECTED_CS_TYPE).is_some()
        || key(GEOGRAPHIC_TYPE) != Some(EPSG_WGS84)
    {
        return Err(RasterError::NotWgs84);
    }
    if decoder.find_tag(Tag::ModelTransformationTag)?.is_some() {
        return Err(RasterError::NoGeoreference);
    }
    let floats = |value: Option<tiff::decoder::ifd::Value>| -> Result<Vec<f64>, RasterError> {
        Ok(value
            .map(tiff::decoder::ifd::Value::into_f64_vec)
            .transpose()?
            .unwrap_or_default())
    };
    let scale = floats(decoder.find_tag(Tag::ModelPixelScaleTag)?)?;
    let tie = floats(decoder.find_tag(Tag::ModelTiepointTag)?)?;
    let ([step_lon, step_lat, ..], [i, j, _, x, y, _]) = (scale.as_slice(), tie.as_slice()) else {
        return Err(RasterError::NoGeoreference);
    };
    let positive = |v: f64| v.is_finite() && v > 0.0;
    if !positive(*step_lon) || !positive(*step_lat) || ![i, j, x, y].iter().all(|v| v.is_finite()) {
        return Err(RasterError::NoGeoreference);
    }
    let half = match key(GT_RASTER_TYPE).unwrap_or(RASTER_PIXEL_IS_AREA) {
        RASTER_PIXEL_IS_AREA => 0.5,
        RASTER_PIXEL_IS_POINT => 0.0,
        _ => return Err(RasterError::NoGeoreference),
    };
    Ok(Georef {
        west_post_lon: x - (i - half) * step_lon,
        north_post_lat: y + (j - half) * step_lat,
        step_lon: *step_lon,
        step_lat: *step_lat,
    })
}

fn parse_nodata(text: &str) -> Result<f64, RasterError> {
    let text = text.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    if text.eq_ignore_ascii_case("nan") {
        // NaN is void anyway.
        return Ok(f64::NAN);
    }
    text.parse().map_err(|_| RasterError::BadNodata)
}

fn has_mask<R: std::io::Read + std::io::Seek>(
    decoder: &mut Decoder<R>,
) -> Result<bool, RasterError> {
    while decoder.more_images() {
        decoder.next_image()?;
        let kind = decoder
            .find_tag_unsigned::<u32>(Tag::NewSubfileType)?
            .unwrap_or(0);
        if kind & SUBFILE_MASK != 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Decoded chunks of any number of rasters, least recently used first out. The chunks it holds
/// never add up to more than its budget; a chunk larger than the whole budget is decoded for the
/// read that asked and not kept.
pub struct ChunkCache {
    budget_bytes: usize,
    inner: Mutex<Chunks>,
}

/// A raster's id and a chunk index.
type ChunkKey = (u64, u32);

#[derive(Default)]
struct Chunks {
    /// Each chunk with the clock tick it was last read at.
    map: HashMap<ChunkKey, (Arc<[f32]>, u64)>,
    bytes: usize,
    clock: u64,
}

impl ChunkCache {
    pub fn new(budget_bytes: usize) -> ChunkCache {
        ChunkCache {
            budget_bytes,
            inner: Mutex::new(Chunks::default()),
        }
    }

    /// The value of post `(row, col)`, `None` where it is void. Panics outside the raster.
    pub fn post(&self, raster: &GeoRaster, row: u32, col: u32) -> Result<Option<f32>, RasterError> {
        assert!(
            row < raster.height && col < raster.width,
            "post outside the raster"
        );
        let (index, offset) = raster.chunk_of(row, col);
        let key = (raster.id, index);
        let cached = self.lock().get(key);
        let value = match cached {
            Some(chunk) => chunk[offset],
            None => {
                let chunk: Arc<[f32]> = raster.read_chunk(index)?.into();
                let value = chunk[offset];
                self.lock().insert(key, chunk, self.budget_bytes);
                value
            }
        };
        Ok(Some(value).filter(|v| !v.is_nan()))
    }

    pub fn resident_bytes(&self) -> usize {
        self.lock().bytes
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Chunks> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Chunks {
    fn get(&mut self, key: ChunkKey) -> Option<Arc<[f32]>> {
        self.clock += 1;
        let clock = self.clock;
        self.map.get_mut(&key).map(|(chunk, used)| {
            *used = clock;
            Arc::clone(chunk)
        })
    }

    fn insert(&mut self, key: ChunkKey, chunk: Arc<[f32]>, budget: usize) {
        let size = std::mem::size_of_val(&*chunk);
        if size > budget || self.map.contains_key(&key) {
            return;
        }
        while self.bytes + size > budget {
            let Some(oldest) = self
                .map
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(k, _)| *k)
            else {
                break;
            };
            if let Some((evicted, _)) = self.map.remove(&oldest) {
                self.bytes -= std::mem::size_of_val(&*evicted);
            }
        }
        self.clock += 1;
        self.bytes += size;
        self.map.insert(key, (chunk, self.clock));
    }
}

/// Bilinear interpolation inside one cell. `south_west` and the others are the four posts;
/// `east` and `north` run from 0 at the south-west post to 1 at the far side. At a post it
/// returns that post exactly, and along a cell edge it uses only the edge's two posts.
pub fn bilinear(
    [south_west, south_east, north_west, north_east]: [f64; 4],
    east: f64,
    north: f64,
) -> f64 {
    let south = south_west + (south_east - south_west) * east;
    let north_edge = north_west + (north_east - north_west) * east;
    south + (north_edge - south) * north
}

/// A lon/lat box, south-west to north-east, in degrees.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bounds {
    pub south: f64,
    pub west: f64,
    pub north: f64,
    pub east: f64,
}

/// `cols` by `rows` evenly spaced points from the south-west corner to the north-east corner,
/// both included. Row-major, and the first row is the southern edge.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Grid {
    pub bounds: Bounds,
    pub cols: u32,
    pub rows: u32,
}

impl Grid {
    /// At most `max_cells` points a side and no denser than the data's `resolution_m`, but at
    /// least 2 (old `flown_track_terrain._grid_shape`).
    pub fn new(bounds: Bounds, resolution_m: f64, max_cells: u32) -> Grid {
        let mid_lat = (bounds.south + bounds.north) / 2.0;
        let lat_step_deg = resolution_m / M_PER_DEG_LAT;
        let lon_step_deg = resolution_m / (M_PER_DEG_LAT * mid_lat.to_radians().cos().max(1e-6));
        let fit = |span: f64, step: f64| {
            // Truncation is the old `int()`; a span over u32::MAX steps saturates to the cap.
            let steps = (span / step) as u32;
            max_cells.min(steps.saturating_add(1)).max(2)
        };
        Grid {
            bounds,
            cols: fit(bounds.east - bounds.west, lon_step_deg),
            rows: fit(bounds.north - bounds.south, lat_step_deg),
        }
    }

    pub fn points(&self) -> impl Iterator<Item = LonLat> + '_ {
        let b = self.bounds;
        let lat_step = (b.north - b.south) / f64::from(self.rows - 1);
        let lon_step = (b.east - b.west) / f64::from(self.cols - 1);
        (0..self.rows).flat_map(move |row| {
            (0..self.cols).map(move |col| LonLat {
                lon: b.west + f64::from(col) * lon_step,
                lat: b.south + f64::from(row) * lat_step,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bilinear_reproduces_posts_planes_and_the_saddle_centre() {
        let posts = [10.0, 20.0, 30.0, 70.0];
        assert_eq!(bilinear(posts, 0.0, 0.0), 10.0);
        assert_eq!(bilinear(posts, 1.0, 0.0), 20.0);
        assert_eq!(bilinear(posts, 0.0, 1.0), 30.0);
        assert_eq!(bilinear(posts, 1.0, 1.0), 70.0);
        assert_eq!(bilinear(posts, 0.5, 0.5), 32.5);
        assert_eq!(bilinear(posts, 0.5, 0.0), 15.0);
        // A plane z = 3 + 4e + 5n is reproduced everywhere.
        let plane = [3.0, 7.0, 8.0, 12.0];
        for (e, n) in [(0.25, 0.75), (0.1, 0.9), (0.6, 0.3)] {
            assert!((bilinear(plane, e, n) - (3.0 + 4.0 * e + 5.0 * n)).abs() < 1e-12);
        }
    }

    #[test]
    fn grid_is_south_first_row_major_and_capped_by_resolution_and_cells() {
        let bounds = Bounds {
            south: 37.0,
            west: 127.0,
            north: 37.01,
            east: 127.02,
        };
        let grid = Grid::new(bounds, 30.0, 192);
        // 0.01 deg of latitude is 1113 m, 37 steps of 30 m; 0.02 deg of longitude is 1778 m.
        assert_eq!((grid.cols, grid.rows), (60, 38));
        let points: Vec<LonLat> = grid.points().collect();
        assert_eq!(points.len(), 60 * 38);
        assert_eq!(
            points[0],
            LonLat {
                lon: 127.0,
                lat: 37.0
            }
        );
        assert_eq!(points[1].lat, 37.0);
        assert!((points[60].lat - (37.0 + 0.01 / 37.0)).abs() < 1e-12);
        let last = points[points.len() - 1];
        assert!((last.lon - 127.02).abs() < 1e-12 && (last.lat - 37.01).abs() < 1e-12);
        assert_eq!(Grid::new(bounds, 30.0, 16).cols, 16);
        assert_eq!(Grid::new(bounds, 10_000.0, 192).rows, 2);
    }
}
