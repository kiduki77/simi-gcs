//! Terrain elevation (spec MIS-27) and the terrain surface grid (MIS-28). This module is the GCS's
//! only source of ground heights: the altitude graph, survey planning and terrain following all
//! read it.
//!
//! **Source.** Copernicus DEM GLO-30, 1 arc second tiles of 1 by 1 degree. A tile is read from
//! `var/terrain/glo30/` when it is there, and fetched once when it is not and the online fallback
//! is on (`terrain.online_fallback`). A request waits at most [`ONLINE_WAIT`] for a fetch; the
//! fetch carries on in the background and the next request finds the tile on disk. Two requests
//! that need the same tile share one fetch. A failed fetch is not tried again for
//! [`RETRY_AFTER`], so an offline PC answers at once.
//!
//! **World packages.** Terrain layers of imported world packages (G4-06) are read before GLO-30:
//! the newest package first, and in a package its DSM before its DTM, since a clearance over
//! trees and roofs is the safe one. Where no package covers a point, GLO-30 answers. A leg's
//! ceiling, in place too, is never lower than any source that covers part of it, and a package
//! DTM, which is bare earth, never undercuts GLO-30's surface. A point's height is the newest
//! layer's, except home's, which is the lowest layer's: home is the datum every altitude is flown
//! above, and a roof under it would lower them all. A long leg over a fine package is bounded
//! with the layer's max pyramid. Reading the pyramids and planning those reads each stay within
//! their own count for the whole path (`WALK_BUDGET`).
//! See [`package`] and [`pyramid`].
//!
//! **Heights.** GLO-30 is a surface model (DSM): it includes trees and buildings. Its heights are
//! orthometric over the EGM2008 geoid, which is what MAVLink calls AMSL. They are served as they
//! are, never shifted to the WGS84 ellipsoid or to EGM96 (the two geoids differ by up to a few
//! metres in places). A source in another datum must convert to EGM2008 or be refused when it
//! is added. Every sample names its source, and the source names its surface, datum and
//! resolution.
//!
//! **Sampling.** A point's height is bilinear between the four posts around it. A post that
//! carries no weight (the point is on its row or column) is not read. If any post that carries
//! weight is void, or its tile is missing, the sample is [`Elevation::Unknown`] with the reason;
//! it is never 0 m and never a partial average. Posts sit on whole arc seconds; the tile named
//! N37E127 holds the posts from 38N down to just above 37N and from 127E to just short of 128E.
//!
//! **Paths.** A path is sampled every `max_spacing_m` at most, for drawing. A ridge between two
//! samples is still caught by the leg's ceiling: the highest post of every cell the leg passes
//! through, which bounds the interpolated surface along the whole leg. A leg that stays in place
//! has the ground at its point.
//!
//! **Memory.** Tiles are read one 1024 by 1024 post chunk at a time, and decoded chunks are kept
//! up to [`TerrainConfig::memory_budget_bytes`].

mod glo30;
pub mod http;
mod package;
mod pyramid;
mod sample;

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use serde::Serialize;
use simi_geo::LonLat;
use simi_geo::raster::{Bounds, ChunkCache, Grid};
use simi_http::BoxFuture;
use utoipa::ToSchema;

use crate::plan::PlanPoint;

pub use glo30::{GLO30_ATTRIBUTION, GLO30_BASE_URL, glo30_tile_name};
pub use package::PackageLayer;
use package::{PackageCeiling, PointRule, WalkBudget};
pub use pyramid::{PART_EXTENSION as PYRAMID_PART_EXTENSION, Pyramid};

/// Shown for heights from a world package. Each package lists its sources in its licenses.
pub const WORLD_PACKAGE_ATTRIBUTION: &str = "Imported world package; see the package licenses";

/// How long a request waits for a tile fetch before it answers [`UnknownElevation::Offline`].
pub const ONLINE_WAIT: Duration = Duration::from_secs(3);
/// How long a failed fetch is remembered. Old `terrain_sources.LOOKUP_RETRY_AFTER_S`.
pub const RETRY_AFTER: Duration = Duration::from_secs(300);
/// GLO-30 posts a degree, both ways, between 50S and 50N.
pub const GLO30_POSTS_PER_DEGREE: u32 = 3600;
pub const DEFAULT_MEMORY_BUDGET_BYTES: usize = 128 << 20;

pub const MAX_POINTS: usize = 500;
pub const MAX_PATH_POINTS: usize = 500;
pub const MIN_SPACING_M: f64 = 1.0;
pub const MAX_PATH_SAMPLES: usize = 10_000;
/// GLO-30 cells a path's ceilings may walk through: about 200 km of diagonal legs.
pub const MAX_PATH_CELLS: usize = 10_000;
/// Cells or pyramid blocks of world package layers one leg, and a whole path, may visit, and the
/// cells and blocks planning those walks may count for a whole path.
const WALK_BUDGET: WalkBudget = WalkBudget {
    leg: 10_000,
    path: 100_000,
    plan: 1_000_000,
};
/// Old `terrain_grid.MAX_SPAN_DEG`.
pub const MAX_GRID_SPAN_DEG: f64 = 0.25;
pub const MAX_GRID_CELLS: u32 = 192;
pub const DEFAULT_GRID_CELLS: u32 = 96;
/// Tiles one request may need. A tile is about 50 MB to fetch.
pub const MAX_TILES: usize = 9;

/// A ground height, or why there is none.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Elevation {
    Known {
        /// Metres above the source's geoid (AMSL).
        amsl_m: f64,
        source: TerrainSource,
    },
    Unknown {
        reason: UnknownElevation,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnknownElevation {
    /// The data has no value here (a void post).
    Void,
    /// No source covers this place: GLO-30 has no tile here (open sea), or the place is outside
    /// 50S to 50N, where GLO-30 tiles are narrower and not read.
    NoCoverage,
    /// The tile is not on this PC, and fetching it failed, did not finish within 3 s, or failed
    /// in the last 5 minutes. A fetch still running fills the cache for a later request.
    Offline,
    /// The tile is not on this PC and the online fallback is off.
    FallbackOff,
    /// The tile on this PC could not be read.
    Unreadable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TerrainSource {
    /// The DSM of an imported world package.
    WorldPackageDsm,
    /// The DTM of an imported world package, where it has no DSM.
    WorldPackageDtm,
    CopernicusGlo30,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TerrainSurface {
    /// Top of trees and buildings.
    Dsm,
    /// Bare earth.
    Dtm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum HeightDatum {
    /// Orthometric height over the EGM2008 geoid.
    Egm2008,
}

/// What a [`TerrainSource`] is.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct TerrainSourceInfo {
    pub id: TerrainSource,
    pub name: &'static str,
    pub surface: TerrainSurface,
    pub vertical_datum: HeightDatum,
    /// North-south post spacing. East-west spacing is this times cos(latitude). `None` for world
    /// packages, whose spacing is each package's own.
    pub resolution_m: Option<f64>,
    /// Shown wherever the data is shown.
    pub attribution: &'static str,
}

impl TerrainSource {
    pub fn info(self) -> TerrainSourceInfo {
        let package = |name, surface| TerrainSourceInfo {
            id: self,
            name,
            surface,
            vertical_datum: HeightDatum::Egm2008,
            resolution_m: None,
            attribution: WORLD_PACKAGE_ATTRIBUTION,
        };
        match self {
            TerrainSource::WorldPackageDsm => package("World package DSM", TerrainSurface::Dsm),
            TerrainSource::WorldPackageDtm => package("World package DTM", TerrainSurface::Dtm),
            TerrainSource::CopernicusGlo30 => TerrainSourceInfo {
                id: self,
                name: "Copernicus DEM GLO-30",
                surface: TerrainSurface::Dsm,
                vertical_datum: HeightDatum::Egm2008,
                resolution_m: Some(M_PER_DEG_LAT / f64::from(GLO30_POSTS_PER_DEGREE)),
                attribution: GLO30_ATTRIBUTION,
            },
        }
    }
}

/// One sample of a path.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct PathSample {
    pub at: PlanPoint,
    /// Along the path from its first point.
    pub distance_m: f64,
    /// The leg the sample is on, from 0. A leg's end point is the next leg's first sample.
    pub leg: u32,
    pub elevation: Elevation,
}

/// The stretch between two path points.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct PathLeg {
    pub length_m: f64,
    /// The highest post of every cell the leg passes through, in every source that covers part
    /// of it. No height drawn along the leg is above it, so a clearance check against it cannot
    /// miss a ridge between samples. A leg that stays in place has the ground at its point.
    pub ceiling: Elevation,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PathProfile {
    pub samples: Vec<PathSample>,
    pub legs: Vec<PathLeg>,
}

/// Heights at a [`Grid`]'s points, row-major from the southern row.
#[derive(Debug, Clone, PartialEq)]
pub struct GridHeights {
    pub grid: Grid,
    pub elevations: Vec<Elevation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerrainRefusal {
    /// The request needs more than [`MAX_TILES`] tiles.
    TooManyTiles { needed: usize },
    /// The path needs more than [`MAX_PATH_SAMPLES`] samples or [`MAX_PATH_CELLS`] GLO-30 cells.
    PathTooLong { samples: usize, cells: usize },
}

/// The online half of GLO-30: whether to use it, and fetching one tile.
pub trait Glo30Remote: Send + Sync + 'static {
    /// The `terrain.online_fallback` setting, read on every request that needs a fetch.
    fn enabled(&self) -> BoxFuture<'_, bool>;
    /// Writes tile `name` (as [`glo30_tile_name`] spells it) to `dest`.
    fn download<'a>(
        &'a self,
        name: &'a str,
        dest: &'a Path,
    ) -> BoxFuture<'a, Result<Download, String>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Download {
    Saved,
    /// GLO-30 has no tile there: open sea.
    NotFound,
}

#[derive(Debug, Clone)]
pub struct TerrainConfig {
    /// Where GLO-30 tiles are kept, `var/terrain/glo30`.
    pub dir: PathBuf,
    /// [`GLO30_POSTS_PER_DEGREE`] outside tests.
    pub posts_per_degree: u32,
    pub memory_budget_bytes: usize,
    pub online_wait: Duration,
    pub retry_after: Duration,
}

impl TerrainConfig {
    pub fn glo30(dir: PathBuf) -> TerrainConfig {
        TerrainConfig {
            dir,
            posts_per_degree: GLO30_POSTS_PER_DEGREE,
            memory_budget_bytes: DEFAULT_MEMORY_BUDGET_BYTES,
            online_wait: ONLINE_WAIT,
            retry_after: RETRY_AFTER,
        }
    }
}

/// The elevation service. Cheap to clone.
#[derive(Clone)]
pub struct Terrain {
    inner: Arc<Inner>,
}

struct Inner {
    tiles: glo30::Tiles,
    cache: ChunkCache,
    packages: RwLock<Arc<package::Layers>>,
}

const M_PER_DEG_LAT: f64 = 111_320.0;
const EARTH_RADIUS_M: f64 = 6_371_008.8;

impl Terrain {
    pub fn new(config: TerrainConfig, remote: Arc<dyn Glo30Remote>) -> Terrain {
        Terrain {
            inner: Arc::new(Inner {
                cache: ChunkCache::new(config.memory_budget_bytes),
                tiles: glo30::Tiles::new(config, remote),
                packages: RwLock::default(),
            }),
        }
    }

    /// Replaces the world package layers, in the order they are read. Requests already running
    /// finish on the layers they started with.
    pub fn use_packages(&self, layers: Vec<PackageLayer>) {
        *self
            .inner
            .packages
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Arc::new(package::Layers(layers));
    }

    /// North-south post spacing of the data this service reads.
    pub fn resolution_m(&self) -> f64 {
        M_PER_DEG_LAT / f64::from(self.inner.tiles.posts_per_degree())
    }

    /// One elevation per point, in order: the surface flown over, the newest package layer where
    /// packages cover it.
    pub async fn elevations(&self, points: &[LonLat]) -> Result<Vec<Elevation>, TerrainRefusal> {
        self.points(points.to_vec(), PointRule::Surface).await
    }

    /// One elevation per point, in order: the ground a vehicle stands on, the lowest package
    /// layer where packages cover it. For home.
    pub async fn standing_ground(
        &self,
        points: &[LonLat],
    ) -> Result<Vec<Elevation>, TerrainRefusal> {
        self.points(points.to_vec(), PointRule::Lowest).await
    }

    async fn points(
        &self,
        points: Vec<LonLat>,
        rule: PointRule,
    ) -> Result<Vec<Elevation>, TerrainRefusal> {
        let ppd = self.inner.tiles.posts_per_degree();
        let (points, known) = self
            .read_packages(move |layers, cache| {
                let known: Vec<Option<Elevation>> = points
                    .iter()
                    .map(|&p| layers.point(cache, p, rule))
                    .collect();
                (points, known)
            })
            .await;
        let mut needed = BTreeSet::new();
        for (&p, known) in points.iter().zip(&known) {
            if known.is_none() {
                needed.extend(sample::point_tiles(p, ppd));
            }
        }
        self.run(needed, move |posts| {
            points
                .iter()
                .zip(known)
                .map(|(&p, known)| known.unwrap_or_else(|| sample::point(posts, p)))
                .collect()
        })
        .await
    }

    /// Runs `read` over the package layers, off the async threads when there are any, since
    /// reading a post may decode a chunk.
    async fn read_packages<T: Send + 'static>(
        &self,
        read: impl FnOnce(&package::Layers, &ChunkCache) -> T + Send + 'static,
    ) -> T {
        let layers = Arc::clone(
            &self
                .inner
                .packages
                .read()
                .unwrap_or_else(PoisonError::into_inner),
        );
        if layers.is_empty() {
            return read(&layers, &self.inner.cache);
        }
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || read(&layers, &inner.cache))
            .await
            .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
    }

    /// Samples along `points` at most `max_spacing_m` apart, and each leg's ceiling.
    pub async fn path(
        &self,
        points: &[LonLat],
        max_spacing_m: f64,
    ) -> Result<PathProfile, TerrainRefusal> {
        let ppd = self.inner.tiles.posts_per_degree();
        let legs: Vec<sample::Leg> = points
            .windows(2)
            .map(|pair| sample::Leg::new(pair[0], pair[1], max_spacing_m, ppd))
            .collect();
        let samples = legs
            .iter()
            .fold(1usize, |sum, leg| sum.saturating_add(leg.steps));
        let cells = legs
            .iter()
            .fold(0usize, |sum, leg| sum.saturating_add(leg.cell_count()));
        if samples > MAX_PATH_SAMPLES || cells > MAX_PATH_CELLS {
            return Err(TerrainRefusal::PathTooLong { samples, cells });
        }
        let stations = sample::stations(&legs);
        let (legs, ceilings, stations) = self
            .read_packages(move |layers, cache| {
                let ends: Vec<(LonLat, LonLat)> = legs.iter().map(sample::Leg::ends).collect();
                let ceilings = layers.ceilings(cache, &ends, WALK_BUDGET);
                let stations: Vec<Option<Elevation>> = stations
                    .iter()
                    .map(|&p| layers.point(cache, p, PointRule::Surface))
                    .collect();
                (legs, ceilings, stations)
            })
            .await;
        let known = sample::Known { stations, ceilings };
        let mut needed = BTreeSet::new();
        for (leg, ceiling) in legs.iter().zip(&known.ceilings) {
            if matches!(ceiling, PackageCeiling::WithGlo30(_)) {
                needed.extend(leg.tiles(ppd));
            }
        }
        for (p, known) in sample::stations(&legs).into_iter().zip(&known.stations) {
            if known.is_none() {
                needed.extend(sample::point_tiles(p, ppd));
            }
        }
        self.run(needed, move |posts| sample::path(posts, &legs, known))
            .await
    }

    /// The surface grid over `bounds`, at most `max_cells` points a side.
    pub async fn grid(
        &self,
        bounds: Bounds,
        max_cells: u32,
    ) -> Result<GridHeights, TerrainRefusal> {
        let ppd = self.inner.tiles.posts_per_degree();
        // As the old grid: no denser than the east-west post spacing at the grid's latitude.
        let mid_lat = (bounds.south + bounds.north) / 2.0;
        let spacing_m = M_PER_DEG_LAT / f64::from(ppd) * mid_lat.to_radians().cos();
        let grid = Grid::new(bounds, spacing_m, max_cells);
        let elevations = self
            .points(grid.points().collect(), PointRule::Surface)
            .await?;
        Ok(GridHeights { grid, elevations })
    }

    /// Makes the tiles in `needed` available as far as it can, then reads posts off the async
    /// threads, since a chunk takes tens of milliseconds to decode.
    async fn run<T: Send + 'static>(
        &self,
        needed: BTreeSet<glo30::TileKey>,
        read: impl FnOnce(&mut sample::Posts<'_>) -> T + Send + 'static,
    ) -> Result<T, TerrainRefusal> {
        if needed.len() > MAX_TILES {
            return Err(TerrainRefusal::TooManyTiles {
                needed: needed.len(),
            });
        }
        let available: HashMap<glo30::TileKey, Result<(), UnknownElevation>> =
            self.inner.tiles.prepare(needed).await;
        let inner = Arc::clone(&self.inner);
        let result = tokio::task::spawn_blocking(move || {
            let mut posts = sample::Posts::new(&inner.tiles, &inner.cache, &available);
            read(&mut posts)
        })
        .await
        .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()));
        Ok(result)
    }

    #[cfg(test)]
    fn resident_bytes(&self) -> usize {
        self.inner.cache.resident_bytes()
    }
}

/// The sources these samples name, in [`TerrainSource`] order.
pub fn sources_of<'a>(samples: impl IntoIterator<Item = &'a Elevation>) -> Vec<TerrainSourceInfo> {
    let ids: BTreeSet<TerrainSource> = samples
        .into_iter()
        .filter_map(|sample| match sample {
            Elevation::Known { source, .. } => Some(*source),
            Elevation::Unknown { .. } => None,
        })
        .collect();
    ids.into_iter().map(TerrainSource::info).collect()
}

/// Ground distance over a short leg, on a sphere, flat at the leg's mean latitude.
fn leg_length_m(a: LonLat, b: LonLat) -> f64 {
    let mean_lat = ((a.lat + b.lat) / 2.0).to_radians();
    let north = (b.lat - a.lat).to_radians();
    let east = (b.lon - a.lon).to_radians() * mean_lat.cos();
    EARTH_RADIUS_M * north.hypot(east)
}

#[cfg(test)]
pub(crate) mod tests;
