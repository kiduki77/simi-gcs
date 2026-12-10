//! A max pyramid over one package terrain layer, so a long leg over a fine raster is bounded
//! without reading every post it crosses.
//!
//! Level 0 has a block per [`BLOCK_POSTS`] by [`BLOCK_POSTS`] posts, and each level above has
//! blocks twice as wide, up to one block over the whole raster. A block holds, over its posts and
//! one post more on every side:
//! - the highest covered post (NaN when there is none), where covered is in the raster, inside
//!   the extent, not void and plausible, as [`super::package`] reads a post,
//! - whether every one of them is covered.
//!
//! The extra post means a walk over blocks reaches every post of every cell a walk over posts
//! would, even where the two round differently on a block edge. A block the extent's edge crosses
//! is never covered and counts its posts outside the extent in its highest, so it is never lower
//! than the covered posts in it.
//!
//! A pyramid is built at import and kept next to its raster as `<sha256>.pyramid`, ending in a
//! SHA-256 of everything before it. Its key names what it was built from: the raster's sha256 as
//! checked at import, the raster file's length and modification time, its shape and place, and
//! the extent. A file that is missing, damaged, or built from other inputs is built again when
//! terrain loads, never trusted. A raster whose bytes change after import with its length and
//! modification time kept is not caught, since the raster is not hashed again on load. A pyramid is
//! written to `.pyramid-part`, synced, then renamed.
//!
//! With it goes an index of where each level 0 block lies against the extent: inside, outside,
//! or crossed by its edge. A crossed block keeps the extent edges that cross it and, for each of
//! its rows, whether the row's first post is inside by the crossing count. A post there is then
//! tested against those few edges alone, never all of the extent's up to 1000. The index is built
//! again on every load, which reads no post.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use sha2::Digest;
use simi_geo::raster::{GeoRaster, Georef, RasterError};
use simi_geo::{LonLat, ValidPolygon};
use world_api::Sha256;

use super::package::{EXTENT_EDGE_DEG, PLAUSIBLE_AMSL_M, clip, covers, crosses, edge, on_edge};

/// The extension of a pyramid file being written. One a crash left is removed at start.
pub const PART_EXTENSION: &str = "pyramid-part";
/// Posts a side of a level 0 block.
pub const BLOCK_POSTS: u32 = 32;
const MAGIC: &[u8; 8] = b"SIMIPYR2";
const CHECKSUM_LEN: usize = 32;
/// Changes when what a block holds changes, so kept pyramids are built again.
const RULES: u32 = 1;

const COVERED: u8 = 1;

#[derive(Debug, Clone, Copy)]
pub struct Block {
    max: f32,
    flags: u8,
}

impl PartialEq for Block {
    fn eq(&self, other: &Block) -> bool {
        self.max.to_bits() == other.max.to_bits() && self.flags == other.flags
    }
}

impl Block {
    /// What a block over no posts holds.
    const EMPTY: Block = Block {
        max: f32::NAN,
        flags: COVERED,
    };
    const PAST_THE_EDGE: Block = Block {
        max: f32::NAN,
        flags: 0,
    };

    pub fn highest(self) -> Option<f64> {
        (!self.max.is_nan()).then_some(f64::from(self.max))
    }

    pub fn covered(self) -> bool {
        self.flags & COVERED != 0
    }

    fn merge(&mut self, other: Block) {
        self.max = self.max.max(other.max);
        self.flags &= other.flags;
    }
}

#[derive(Debug, PartialEq)]
struct Level {
    cols: u32,
    rows: u32,
    blocks: Vec<Block>,
}

#[derive(Debug, PartialEq)]
pub struct Pyramid {
    levels: Vec<Level>,
    index: ExtentIndex,
}

/// Where a level 0 block's posts are against the extent.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Side {
    Inside,
    Outside,
    Edge,
}

#[derive(Debug, PartialEq)]
struct ExtentIndex {
    /// Level 0 blocks across.
    cols: u32,
    sides: Vec<Side>,
    /// By level 0 block index, for each block the extent's edge crosses.
    crossed: HashMap<usize, Crossed>,
}

#[derive(Debug, PartialEq)]
struct Crossed {
    /// The extent edges that may pass within [`EXTENT_EDGE_DEG`] of a post of the block.
    edges: Box<[usize]>,
    /// Bit `r`: the first post of the block's row `r` has an odd crossing count.
    first_posts: u32,
}

impl Pyramid {
    pub fn levels(&self) -> usize {
        self.levels.len()
    }

    /// Posts a side of a block of `level`.
    pub fn block_posts(level: usize) -> u32 {
        BLOCK_POSTS << level
    }

    /// Block `(col, row)` of `level`, counted in blocks from the north-west one. Past the raster
    /// it is the nearest block's highest, never covered: a cell just past the raster still has
    /// corners on its outer posts.
    pub fn block(&self, level: usize, col: i64, row: i64) -> Block {
        let level = &self.levels[level];
        let near = |i: i64, count: u32| i.clamp(0, i64::from(count) - 1);
        let (c, r) = (near(col, level.cols), near(row, level.rows));
        let block = level.blocks[r as usize * level.cols as usize + c as usize];
        if (c, r) == (col, row) {
            block
        } else {
            Block {
                max: block.max,
                flags: 0,
            }
        }
    }

    /// Whether post `(row, col)` is inside the extent `ring` the pyramid was built for, or on
    /// its edge, exactly as [`covers`] says.
    pub fn contains(&self, georef: &Georef, ring: &[LonLat], row: u32, col: u32) -> bool {
        let index = &self.index;
        let block =
            (row / BLOCK_POSTS) as usize * index.cols as usize + (col / BLOCK_POSTS) as usize;
        match index.sides[block] {
            Side::Inside => true,
            Side::Outside => false,
            Side::Edge => {
                let crossed = &index.crossed[&block];
                let p = georef.post(row, col);
                let edges = || crossed.edges.iter().map(|&i| edge(ring, i));
                if edges().any(|(a, b)| on_edge(a, b, p)) {
                    return true;
                }
                // Edges that miss the block cross the ray east of `p` exactly when they cross
                // the one east of the row's first post, which lies on the same parallel.
                let first = georef.post(row, col - col % BLOCK_POSTS);
                let flips = edges()
                    .filter(|&(a, b)| crosses(a, b, p) != crosses(a, b, first))
                    .count();
                (crossed.first_posts >> (row % BLOCK_POSTS) & 1 == 1) != (flips % 2 == 1)
            }
        }
    }

    /// The kept pyramid of the raster at `path`, or a new one, kept for next time.
    /// `raster_sha256` is the sha256 of the raster file's bytes, as the package manifest names it.
    pub fn load_or_build(
        path: &Path,
        raster: &GeoRaster,
        raster_sha256: &Sha256,
        extent: &ValidPolygon,
    ) -> Result<Pyramid, RasterError> {
        let kept = kept_path(path);
        let file = std::fs::metadata(path).map_err(|error| RasterError::Io(error.to_string()))?;
        let key = key(raster, raster_sha256, &file, extent);
        if let Some(levels) = std::fs::read(&kept)
            .ok()
            .and_then(|bytes| decode(&bytes, &key, raster))
        {
            return Ok(Pyramid {
                levels,
                index: ExtentIndex::new(raster, extent.ring()),
            });
        }
        let pyramid = Pyramid::build(raster, extent)?;
        if let Err(error) = write(&kept, &encode(&pyramid.levels, &key)) {
            tracing::warn!(path = %kept.display(), %error, "terrain pyramid not kept; built again next time");
        }
        Ok(pyramid)
    }

    /// Reads every post of `raster` once.
    pub fn build(raster: &GeoRaster, extent: &ValidPolygon) -> Result<Pyramid, RasterError> {
        let (width, height) = (raster.width(), raster.height());
        let (cols, rows) = (width.div_ceil(BLOCK_POSTS), height.div_ceil(BLOCK_POSTS));
        let index = ExtentIndex::new(raster, extent.ring());
        let sides = &index.sides;
        let mut blocks: Vec<Block> = sides
            .iter()
            .map(|side| match side {
                Side::Inside => Block::EMPTY,
                Side::Outside | Side::Edge => Block::PAST_THE_EDGE,
            })
            .collect();
        for row in 0..rows {
            for col in 0..cols {
                let past = |first: u32, size: u32| first == 0 || first + BLOCK_POSTS + 1 >= size;
                if past(col * BLOCK_POSTS, width) || past(row * BLOCK_POSTS, height) {
                    blocks[(row * cols + col) as usize].merge(Block::PAST_THE_EDGE);
                }
            }
        }
        for chunk in 0..raster.chunk_count() {
            let chunk = raster.chunk(chunk)?;
            let last_col = chunk.first_col + chunk.width - 1;
            let block_cols = *holding_blocks(chunk.first_col, cols).start()
                ..=*holding_blocks(last_col, cols).end();
            for (r, line) in chunk.posts.chunks_exact(chunk.width as usize).enumerate() {
                // A chunk holds at most u32::MAX rows.
                let row = chunk.first_row + r as u32;
                for block_row in holding_blocks(row, rows) {
                    for block_col in block_cols.clone() {
                        let block = (block_row * cols + block_col) as usize;
                        let first = (block_col * BLOCK_POSTS)
                            .saturating_sub(1)
                            .max(chunk.first_col);
                        let last = (block_col * BLOCK_POSTS + BLOCK_POSTS + 1).min(last_col);
                        let posts = &line[(first - chunk.first_col) as usize
                            ..=(last - chunk.first_col) as usize];
                        blocks[block].merge(posts_block(posts, sides[block]));
                    }
                }
            }
        }
        let mut levels = vec![Level { cols, rows, blocks }];
        while let Some(below) = levels
            .last()
            .filter(|level| level.cols > 1 || level.rows > 1)
        {
            let (cols, rows) = (below.cols.div_ceil(2), below.rows.div_ceil(2));
            let mut blocks = vec![Block::EMPTY; cols as usize * rows as usize];
            for row in 0..below.rows {
                for col in 0..below.cols {
                    blocks[((row / 2) * cols + col / 2) as usize]
                        .merge(below.blocks[(row * below.cols + col) as usize]);
                }
            }
            levels.push(Level { cols, rows, blocks });
        }
        Ok(Pyramid { levels, index })
    }
}

fn encode(levels: &[Level], key: &str) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(key.as_bytes());
    for level in levels {
        for block in &level.blocks {
            out.extend_from_slice(&block.max.to_le_bytes());
            out.push(block.flags);
        }
    }
    let checksum = sha2::Sha256::digest(&out);
    out.extend_from_slice(&checksum);
    out
}

/// What `posts`, all in one block of `side`, add to it.
fn posts_block(posts: &[f32], side: Side) -> Block {
    let mut max = f32::NAN;
    let mut all = true;
    if side == Side::Outside {
        return Block::PAST_THE_EDGE;
    }
    for &value in posts {
        if PLAUSIBLE_AMSL_M.contains(&f64::from(value)) {
            max = max.max(value);
        } else {
            all = false;
        }
    }
    let flags = if side == Side::Inside && all {
        COVERED
    } else {
        0
    };
    Block { max, flags }
}

/// Level 0 blocks along one axis whose posts, with the one more on each side, hold post `p`.
fn holding_blocks(p: u32, count: u32) -> std::ops::RangeInclusive<u32> {
    let first = if p > BLOCK_POSTS {
        (p - BLOCK_POSTS - 1).div_ceil(BLOCK_POSTS)
    } else {
        0
    };
    first..=((p + 1) / BLOCK_POSTS).min(count - 1)
}

impl ExtentIndex {
    /// Splits the raster until no extent edge crosses a part, then reads the first post of each
    /// row of every crossed block.
    fn new(raster: &GeoRaster, ring: &[LonLat]) -> ExtentIndex {
        let (cols, rows) = (
            raster.width().div_ceil(BLOCK_POSTS),
            raster.height().div_ceil(BLOCK_POSTS),
        );
        let mut sides = vec![Side::Edge; cols as usize * rows as usize];
        let mut crossed = HashMap::new();
        let edges: Vec<usize> = (0..ring.len()).collect();
        let parts = Parts {
            georef: raster.georef(),
            ring,
            across: cols,
        };
        parts.split((0, cols), (0, rows), &edges, &mut sides, &mut crossed);
        let crossed = crossed
            .into_iter()
            .map(|(block, edges): (usize, Vec<usize>)| {
                let (block_row, block_col) = (block as u32 / cols, block as u32 % cols);
                let mut first_posts = 0;
                for r in 0..BLOCK_POSTS {
                    let row = block_row * BLOCK_POSTS + r;
                    if row >= raster.height() {
                        break;
                    }
                    let first = raster.georef().post(row, block_col * BLOCK_POSTS);
                    let count = (0..ring.len())
                        .filter(|&i| {
                            let (a, b) = edge(ring, i);
                            crosses(a, b, first)
                        })
                        .count();
                    first_posts |= u32::from(count % 2 == 1) << r;
                }
                let edges = edges.into_boxed_slice();
                (block, Crossed { edges, first_posts })
            })
            .collect();
        ExtentIndex {
            cols,
            sides,
            crossed,
        }
    }
}

struct Parts<'a> {
    georef: &'a Georef,
    ring: &'a [LonLat],
    /// Level 0 blocks across.
    across: u32,
}

impl Parts<'_> {
    /// Blocks `cols` by `rows` (half open), with the extent edges that may cross them.
    fn split(
        &self,
        cols: (u32, u32),
        rows: (u32, u32),
        edges: &[usize],
        sides: &mut [Side],
        crossed: &mut HashMap<usize, Vec<usize>>,
    ) {
        let (georef, ring) = (self.georef, self.ring);
        let s = f64::from(BLOCK_POSTS);
        let lon = |col: f64| georef.west_post_lon + col * georef.step_lon;
        let lat = |row: f64| georef.north_post_lat - row * georef.step_lat;
        let margin = 2.0 * EXTENT_EDGE_DEG;
        let low = (
            lon(f64::from(cols.0) * s - 1.0) - margin,
            lat(f64::from(rows.1) * s + 1.0) - margin,
        );
        let high = (
            lon(f64::from(cols.1) * s + 1.0) + margin,
            lat(f64::from(rows.0) * s - 1.0) + margin,
        );
        let crossing: Vec<usize> = edges
            .iter()
            .copied()
            .filter(|&i| {
                let (a, b) = edge(ring, i);
                clip((a.lon, a.lat), (b.lon, b.lat), (low, high)).is_some()
            })
            .collect();
        let index = |row: u32, col: u32| (row * self.across + col) as usize;
        if crossing.is_empty() {
            let middle = LonLat {
                lon: (low.0 + high.0) / 2.0,
                lat: (low.1 + high.1) / 2.0,
            };
            let side = if covers(ring, middle) {
                Side::Inside
            } else {
                Side::Outside
            };
            for row in rows.0..rows.1 {
                for col in cols.0..cols.1 {
                    sides[index(row, col)] = side;
                }
            }
        } else if cols.1 - cols.0 == 1 && rows.1 - rows.0 == 1 {
            sides[index(rows.0, cols.0)] = Side::Edge;
            crossed.insert(index(rows.0, cols.0), crossing);
        } else if cols.1 - cols.0 >= rows.1 - rows.0 {
            let middle = (cols.0 + cols.1) / 2;
            self.split((cols.0, middle), rows, &crossing, sides, crossed);
            self.split((middle, cols.1), rows, &crossing, sides, crossed);
        } else {
            let middle = (rows.0 + rows.1) / 2;
            self.split(cols, (rows.0, middle), &crossing, sides, crossed);
            self.split(cols, (middle, rows.1), &crossing, sides, crossed);
        }
    }
}

fn kept_path(raster: &Path) -> PathBuf {
    raster.with_extension("pyramid")
}

/// What a pyramid is built from: the rules, the raster's bytes, shape and place, and the extent.
/// The raster's bytes are named by the sha256 checked at import and by the file's length and
/// modification time now, so a raster replaced after import is caught without hashing it again.
fn key(
    raster: &GeoRaster,
    raster_sha256: &Sha256,
    file: &std::fs::Metadata,
    extent: &ValidPolygon,
) -> String {
    let inputs = format!(
        "{RULES} {BLOCK_POSTS} {raster_sha256} {} {:?} {} {} {:?} {:?}",
        file.len(),
        file.modified().ok(),
        raster.width(),
        raster.height(),
        raster.georef(),
        extent.ring()
    );
    Sha256::of(inputs.as_bytes()).to_string()
}

fn decode(bytes: &[u8], key: &str, raster: &GeoRaster) -> Option<Vec<Level>> {
    let (body, checksum) = bytes.split_at_checked(bytes.len().checked_sub(CHECKSUM_LEN)?)?;
    if sha2::Sha256::digest(body).as_slice() != checksum {
        return None;
    }
    let rest = body.strip_prefix(MAGIC)?.strip_prefix(key.as_bytes())?;
    let mut shape = Vec::new();
    let (mut cols, mut rows) = (
        raster.width().div_ceil(BLOCK_POSTS),
        raster.height().div_ceil(BLOCK_POSTS),
    );
    loop {
        shape.push((cols, rows));
        if cols == 1 && rows == 1 {
            break;
        }
        (cols, rows) = (cols.div_ceil(2), rows.div_ceil(2));
    }
    let total: usize = shape
        .iter()
        .map(|&(cols, rows)| cols as usize * rows as usize)
        .sum();
    if rest.len() != total * 5 {
        return None;
    }
    let mut blocks = rest
        .as_chunks::<5>()
        .0
        .iter()
        .map(|&[a, b, c, d, flags]| Block {
            max: f32::from_le_bytes([a, b, c, d]),
            flags,
        });
    let levels = shape
        .into_iter()
        .map(|(cols, rows)| Level {
            cols,
            rows,
            blocks: blocks
                .by_ref()
                .take(cols as usize * rows as usize)
                .collect(),
        })
        .collect();
    Some(levels)
}

/// Writes `bytes` to `path` whole or not at all.
fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let part = path.with_extension(PART_EXTENSION);
    let mut file = std::fs::File::create(&part)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&part, path)
}
