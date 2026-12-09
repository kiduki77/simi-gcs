//! GLO-30 tiles: names, where their posts are, and getting them onto this PC.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use simi_geo::raster::GeoRaster;
use tokio::sync::watch;

use super::{Download, Glo30Remote, TerrainConfig, UnknownElevation};

/// The public bucket, read without credentials. A constant: a typo in a setting would silently
/// plan on other data.
pub const GLO30_BASE_URL: &str = "https://copernicus-dem-30m.s3.amazonaws.com";

/// The Copernicus DEM licence asks for this wherever the data is used.
pub const GLO30_ATTRIBUTION: &str = "© DLR e.V. 2010-2014 and © Airbus Defence and Space GmbH \
     2014-2018 provided under COPERNICUS by the European Union and ESA; all rights reserved";

/// GLO-30 tiles narrow east-west from 50 degrees on, which this reader does not handle.
const MAX_ABS_LAT: i16 = 50;

/// A tile by its south-west whole degree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TileKey {
    pub lat: i16,
    pub lon: i16,
}

impl TileKey {
    /// The tile holding global post `(ix, iy)`, where the post is at `ix / ppd` degrees east and
    /// `iy / ppd` degrees north. A tile holds its northern edge and not its southern one.
    pub fn of_post(ix: i64, iy: i64, ppd: u32) -> TileKey {
        let ppd = i64::from(ppd);
        // Posts come from finite degrees within +-180, so the quotients fit.
        TileKey {
            lat: (iy - 1).div_euclid(ppd) as i16,
            lon: ix.div_euclid(ppd) as i16,
        }
    }

    /// The row and column of global post `(ix, iy)` in this tile.
    pub fn row_col(self, ix: i64, iy: i64, ppd: u32) -> (u32, u32) {
        let ppd = i64::from(ppd);
        let row = (i64::from(self.lat) + 1) * ppd - iy;
        let col = ix - i64::from(self.lon) * ppd;
        // Both are in 0..ppd for a post of this tile.
        (row as u32, col as u32)
    }

    fn supported(self) -> bool {
        (-MAX_ABS_LAT..MAX_ABS_LAT).contains(&self.lat) && (-180..180).contains(&self.lon)
    }
}

/// The file name GLO-30 gives the tile, without `.tif`.
pub fn glo30_tile_name(lat: i16, lon: i16) -> String {
    let ns = if lat >= 0 { 'N' } else { 'S' };
    let ew = if lon >= 0 { 'E' } else { 'W' };
    format!(
        "Copernicus_DSM_COG_10_{ns}{:02}_00_{ew}{:03}_00_DEM",
        lat.unsigned_abs(),
        lon.unsigned_abs()
    )
}

#[derive(Clone, Copy, Debug)]
enum Fetched {
    Saved,
    NotFound,
    Failed,
}

enum Flight {
    Fetching(watch::Receiver<Option<Fetched>>),
    Failed(Instant),
    NotFound,
}

pub struct Tiles {
    dir: PathBuf,
    ppd: u32,
    online_wait: Duration,
    retry_after: Duration,
    remote: Arc<dyn Glo30Remote>,
    flights: Arc<Mutex<HashMap<TileKey, Flight>>>,
    opened: Mutex<HashMap<TileKey, Arc<GeoRaster>>>,
}

impl Tiles {
    pub fn new(config: TerrainConfig, remote: Arc<dyn Glo30Remote>) -> Tiles {
        Tiles {
            dir: config.dir,
            ppd: config.posts_per_degree,
            online_wait: config.online_wait,
            retry_after: config.retry_after,
            remote,
            flights: Arc::new(Mutex::new(HashMap::new())),
            opened: Mutex::new(HashMap::new()),
        }
    }

    pub fn posts_per_degree(&self) -> u32 {
        self.ppd
    }

    fn path(&self, key: TileKey) -> PathBuf {
        self.dir
            .join(format!("{}.tif", glo30_tile_name(key.lat, key.lon)))
    }

    /// For each tile, `Ok` when its file is on this PC, fetching the missing ones as far as the
    /// online fallback and the wait allow.
    pub async fn prepare(
        self: &Tiles,
        needed: BTreeSet<TileKey>,
    ) -> HashMap<TileKey, Result<(), UnknownElevation>> {
        let mut out = HashMap::new();
        let mut missing = Vec::new();
        for key in needed {
            if !key.supported() {
                out.insert(key, Err(UnknownElevation::NoCoverage));
            } else if self.lock_opened().contains_key(&key)
                || tokio::fs::try_exists(self.path(key)).await.unwrap_or(false)
            {
                out.insert(key, Ok(()));
            } else {
                missing.push(key);
            }
        }
        if missing.is_empty() {
            return out;
        }
        let enabled = self.remote.enabled().await;
        let mut waiting = Vec::new();
        for key in missing {
            match self.flight(key, enabled) {
                Ok(receiver) => waiting.push((key, receiver)),
                Err(reason) => {
                    out.insert(key, Err(reason));
                }
            }
        }
        let deadline = tokio::time::Instant::now() + self.online_wait;
        for (key, mut receiver) in waiting {
            let fetched = tokio::time::timeout_at(deadline, receiver.wait_for(Option::is_some))
                .await
                .ok()
                .and_then(|seen| seen.ok().and_then(|value| *value));
            let result = match fetched {
                Some(Fetched::Saved) => Ok(()),
                Some(Fetched::NotFound) => Err(UnknownElevation::NoCoverage),
                Some(Fetched::Failed) | None => Err(UnknownElevation::Offline),
            };
            out.insert(key, result);
        }
        out
    }

    /// The fetch to wait on for a tile that is not on disk, or why there is none.
    fn flight(
        &self,
        key: TileKey,
        enabled: bool,
    ) -> Result<watch::Receiver<Option<Fetched>>, UnknownElevation> {
        let mut flights = self.flights.lock().unwrap_or_else(PoisonError::into_inner);
        match flights.get(&key) {
            Some(Flight::NotFound) => return Err(UnknownElevation::NoCoverage),
            _ if !enabled => return Err(UnknownElevation::FallbackOff),
            Some(Flight::Fetching(receiver)) => return Ok(receiver.clone()),
            Some(Flight::Failed(at)) if at.elapsed() < self.retry_after => {
                return Err(UnknownElevation::Offline);
            }
            Some(Flight::Failed(_)) | None => {}
        }
        // A fetch that finished since `prepare` looked leaves its file and no flight.
        if self.path(key).is_file() {
            return Ok(watch::channel(Some(Fetched::Saved)).1);
        }
        let (sender, receiver) = watch::channel(None);
        flights.insert(key, Flight::Fetching(receiver.clone()));
        let remote = Arc::clone(&self.remote);
        let flights = Arc::clone(&self.flights);
        let (path, ppd) = (self.path(key), self.ppd);
        tokio::spawn(async move {
            let fetched = fetch(&*remote, &path, key, ppd).await;
            let mut flights = flights.lock().unwrap_or_else(PoisonError::into_inner);
            match fetched {
                Fetched::Saved => flights.remove(&key),
                Fetched::NotFound => flights.insert(key, Flight::NotFound),
                Fetched::Failed => flights.insert(key, Flight::Failed(Instant::now())),
            };
            // Sent under the lock, so a request that sees no flight finds the file.
            let _ = sender.send(Some(fetched));
        });
        Ok(receiver)
    }

    /// The tile's raster, opened once and checked against the GLO-30 layout.
    pub fn open(&self, key: TileKey) -> Result<Arc<GeoRaster>, UnknownElevation> {
        if let Some(raster) = self.lock_opened().get(&key) {
            return Ok(Arc::clone(raster));
        }
        let path = self.path(key);
        match open_checked(&path, key, self.ppd) {
            Ok(raster) => {
                let raster = Arc::new(raster);
                self.lock_opened().insert(key, Arc::clone(&raster));
                Ok(raster)
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "terrain tile unreadable");
                Err(UnknownElevation::Unreadable)
            }
        }
    }

    fn lock_opened(&self) -> std::sync::MutexGuard<'_, HashMap<TileKey, Arc<GeoRaster>>> {
        self.opened.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Fetches a tile to a `.part` file, checks it, and only then gives it the tile's name, so a
/// cut-off download never passes for a tile.
async fn fetch(remote: &dyn Glo30Remote, path: &Path, key: TileKey, ppd: u32) -> Fetched {
    let name = glo30_tile_name(key.lat, key.lon);
    let part = path.with_extension("tif.part");
    if let Some(dir) = path.parent()
        && let Err(error) = tokio::fs::create_dir_all(dir).await
    {
        tracing::warn!(dir = %dir.display(), %error, "terrain cache folder not made");
        return Fetched::Failed;
    }
    match remote.download(&name, &part).await {
        Ok(Download::NotFound) => {
            tracing::info!(tile = %name, "GLO-30 has no tile here");
            Fetched::NotFound
        }
        Ok(Download::Saved) => {
            let (checked, part) = (part.clone(), part);
            let valid = tokio::task::spawn_blocking(move || open_checked(&checked, key, ppd))
                .await
                .map_err(|error| error.to_string())
                .and_then(|opened| opened.map(drop).map_err(|error| error.to_string()));
            let saved = match valid {
                Ok(()) => tokio::fs::rename(&part, path)
                    .await
                    .map_err(|e| e.to_string()),
                Err(error) => Err(error),
            };
            match saved {
                Ok(()) => {
                    tracing::info!(tile = %name, "GLO-30 tile saved");
                    Fetched::Saved
                }
                Err(error) => {
                    tracing::warn!(tile = %name, %error, "GLO-30 tile not usable");
                    let _ = tokio::fs::remove_file(&part).await;
                    Fetched::Failed
                }
            }
        }
        Err(error) => {
            tracing::warn!(tile = %name, %error, "GLO-30 tile not fetched");
            let _ = tokio::fs::remove_file(&part).await;
            Fetched::Failed
        }
    }
}

#[derive(Debug)]
enum TileError {
    Raster(simi_geo::raster::RasterError),
    /// Not the GLO-30 layout for this tile: size, first post, or spacing.
    Layout,
}

impl std::fmt::Display for TileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Raster(error) => error.fmt(f),
            Self::Layout => f.write_str("not the GLO-30 layout for this tile"),
        }
    }
}

fn open_checked(path: &Path, key: TileKey, ppd: u32) -> Result<GeoRaster, TileError> {
    let raster = GeoRaster::open(path).map_err(TileError::Raster)?;
    let georef = raster.georef();
    let step = 1.0 / f64::from(ppd);
    let close = |a: f64, b: f64, tolerance: f64| (a - b).abs() <= tolerance;
    let laid_out = raster.width() == ppd
        && raster.height() == ppd
        && close(georef.west_post_lon, f64::from(key.lon), 1e-9)
        && close(georef.north_post_lat, f64::from(key.lat) + 1.0, 1e-9)
        && close(georef.step_lon, step, step * 1e-9)
        && close(georef.step_lat, step, step * 1e-9);
    if laid_out {
        Ok(raster)
    } else {
        Err(TileError::Layout)
    }
}
