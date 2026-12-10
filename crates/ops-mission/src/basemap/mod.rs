//! Background map tiles kept for offline use (spec MIS-30, MIS-31, MIS-32), and place search.
//!
//! - Tiles live in `var/basemap.mbtiles`, one file for both layers, [`TileLayer::Base`] and
//!   [`TileLayer::Satellite`]. A tile request is answered from the file first. A tile the file
//!   lacks comes from V-World when it answers within [`ONLINE_TIMEOUT`], so the map key never
//!   reaches the browser. After V-World was unreachable the file alone answers for
//!   [`OFFLINE_RETRY_MS`], so an offline PC never waits on every tile.
//! - A download keeps a named region: a box, its layers, zooms [`MIN_ZOOM`] to a chosen
//!   maximum. One download runs at a time. Its progress is the app stream's `ops`
//!   `basemap_download`. Cancelled or stopped, the region keeps the tiles that arrived and is
//!   `partial`. Cancelling stops at once, also while a tile waits to be asked again.
//! - A tile outside V-World's service area (a 404, or its `200` XML exception report) counts as
//!   `missing`. A 5xx, a 429 or a network error (timeout, reset, a body cut short) is asked
//!   again with backoff, honouring `Retry-After`; a tile still failing then counts as `failed`,
//!   and any failed tile leaves the region `partial`. A body that is not a whole PNG or JPEG
//!   also counts as `failed`. After [`MAX_CONSECUTIVE_FAILED`] failed tiles in a row the
//!   download ends, so a long outage is not crawled through.
//! - A region whose tiles are all `missing` is `empty`, never `complete`.
//! - A tile lives while any region holds it, so deleting one of two overlapping regions keeps
//!   what the other uses.

pub mod http;
pub mod search;
mod store;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::time::Duration;

use futures_util::StreamExt as _;
use futures_util::future::{Either, select};
use serde::{Deserialize, Serialize};
use simi_store::{Store, StoreError};
use tokio::sync::{Mutex, watch};
use utoipa::ToSchema;

use crate::vworld::client::{ApiKey, Failed, FetchError, VworldClient, encode};
use crate::vworld::{Bbox, SpatialHost, now_ms, trimmed_name};
pub use search::{SearchHit, SearchKind, SearchResults};
pub use store::MIGRATIONS;
use store::{NewRegion, RegionRow, TileStore};

/// The file under `var/`.
pub const BASEMAP_FILE: &str = "basemap.mbtiles";
/// V-World's WMTS layers start here.
pub const MIN_ZOOM: u8 = 6;
pub const MAX_ZOOM: u8 = 19;
/// One download asks for at most this many tiles of each layer.
pub const MAX_TILES_PER_LAYER: u64 = 4000;
/// A download does not start once the file is this large.
pub const MAX_FILE_BYTES: u64 = 4 << 30;
pub const ONLINE_TIMEOUT: Duration = Duration::from_secs(3);
pub const OFFLINE_RETRY_MS: i64 = 30_000;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15);
const FETCHES_IN_FLIGHT: usize = 4;
/// Tiles per write transaction.
const BATCH: usize = 32;
const MAX_TILE_BYTES: usize = 4 << 20;
/// A 5xx or 429 tile is asked again this many times, waiting [`FIRST_BACKOFF`] doubled each
/// time, or what `Retry-After` asked up to [`MAX_RETRY_WAIT`].
const RETRIES: u32 = 3;
const FIRST_BACKOFF: Duration = Duration::from_millis(250);
const MAX_RETRY_WAIT: Duration = Duration::from_secs(10);
/// After this many 5xx or 429 answers in a row, online tiles wait [`OFFLINE_RETRY_MS`].
const ONLINE_SERVER_ERRORS: u32 = 3;
/// A download ends after this many failed tiles in a row.
const MAX_CONSECUTIVE_FAILED: u32 = 20;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum TileLayer {
    Base,
    Satellite,
}

impl TileLayer {
    /// The name in the file and in the API.
    pub fn id(self) -> &'static str {
        match self {
            TileLayer::Base => "base",
            TileLayer::Satellite => "satellite",
        }
    }

    pub fn parse(id: &str) -> Option<TileLayer> {
        match id {
            "base" => Some(TileLayer::Base),
            "satellite" => Some(TileLayer::Satellite),
            _ => None,
        }
    }

    /// The V-World WMTS layer name and file extension.
    fn wmts(self) -> (&'static str, &'static str) {
        match self {
            TileLayer::Base => ("Base", "png"),
            TileLayer::Satellite => ("Satellite", "jpeg"),
        }
    }
}

/// An XYZ tile: row 0 is the northern row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TileId {
    pub z: u8,
    pub x: u32,
    pub y: u32,
}

impl TileId {
    /// `None` outside [`MIN_ZOOM`]..=[`MAX_ZOOM`] or outside the zoom's grid.
    pub fn new(z: u8, x: u32, y: u32) -> Option<TileId> {
        let side = 1u32 << z.min(31);
        ((MIN_ZOOM..=MAX_ZOOM).contains(&z) && x < side && y < side).then_some(TileId { z, x, y })
    }

    /// The MBTiles (TMS) row.
    fn tms_row(self) -> u32 {
        (1u32 << self.z) - 1 - self.y
    }
}

/// The inclusive column and row range covering `bbox` at `z`.
fn tile_range(bbox: Bbox, z: u8) -> (u32, u32, u32, u32) {
    let side = f64::from(1u32 << z);
    let max = (1u32 << z) - 1;
    let column = |lon: f64| {
        // Clamped to the grid, so the cast cannot overflow.
        #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let x = ((lon + 180.0) / 360.0 * side)
            .floor()
            .clamp(0.0, f64::from(max)) as u32;
        x
    };
    let row = |lat: f64| {
        let lat = lat.clamp(-85.051_128, 85.051_128).to_radians();
        let y = (1.0 - lat.tan().asinh() / std::f64::consts::PI) / 2.0 * side;
        #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let y = y.floor().clamp(0.0, f64::from(max)) as u32;
        y
    };
    (
        column(bbox.west),
        column(bbox.east),
        row(bbox.north),
        row(bbox.south),
    )
}

/// How many tiles of one layer cover `bbox` from [`MIN_ZOOM`] to `max_zoom`.
pub fn tile_count(bbox: Bbox, max_zoom: u8) -> u64 {
    (MIN_ZOOM..=max_zoom)
        .map(|z| {
            let (x0, x1, y0, y1) = tile_range(bbox, z);
            u64::from(x1 - x0 + 1) * u64::from(y1 - y0 + 1)
        })
        .sum()
}

/// The tiles of one layer covering `bbox`, coarsest zoom first.
pub fn tiles_for(bbox: Bbox, max_zoom: u8) -> Vec<TileId> {
    let mut tiles = Vec::new();
    for z in MIN_ZOOM..=max_zoom {
        let (x0, x1, y0, y1) = tile_range(bbox, z);
        for x in x0..=x1 {
            tiles.extend((y0..=y1).map(|y| TileId { z, x, y }));
        }
    }
    tiles
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BasemapRegionStatus {
    /// Its download is running.
    Downloading,
    /// Every tile is kept or lies outside V-World's service area, and at least one is kept.
    Complete,
    /// Cancelled, failed, a tile still failing after retries, or stopped with the process. The
    /// tiles that arrived are kept.
    Partial,
    /// V-World had no tile for any of the region, so nothing is kept. A wrong V-World address
    /// or a box off the service area, which the operator must see rather than read as done.
    Empty,
}

impl BasemapRegionStatus {
    fn as_str(self) -> &'static str {
        match self {
            BasemapRegionStatus::Downloading => "downloading",
            BasemapRegionStatus::Complete => "complete",
            BasemapRegionStatus::Partial => "partial",
            BasemapRegionStatus::Empty => "empty",
        }
    }

    fn parse(text: &str) -> Option<BasemapRegionStatus> {
        match text {
            "downloading" => Some(BasemapRegionStatus::Downloading),
            "complete" => Some(BasemapRegionStatus::Complete),
            "partial" => Some(BasemapRegionStatus::Partial),
            "empty" => Some(BasemapRegionStatus::Empty),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct BasemapRegion {
    pub id: i64,
    pub name: String,
    pub bbox: Bbox,
    pub layers: Vec<TileLayer>,
    pub min_zoom: u8,
    pub max_zoom: u8,
    pub status: BasemapRegionStatus,
    /// Tiles this region holds, some shared with other regions.
    pub tiles: u64,
    /// Their size in bytes.
    pub bytes: u64,
    /// Tiles outside V-World's service area, such as open sea.
    pub missing: u64,
    /// Tiles still failing after retries. Downloading the region again asks for them.
    pub failed: u64,
    pub created_by: String,
    /// Unix milliseconds.
    pub created_at: i64,
    /// Unix milliseconds. `None` while downloading.
    pub ended_at: Option<i64>,
}

impl From<RegionRow> for BasemapRegion {
    fn from(row: RegionRow) -> Self {
        BasemapRegion {
            id: row.id,
            name: row.name,
            bbox: row.bbox,
            layers: row.layers,
            min_zoom: row.min_zoom,
            max_zoom: row.max_zoom,
            status: row.status,
            tiles: row.tiles,
            bytes: row.bytes,
            missing: row.missing,
            failed: row.failed,
            created_by: row.created_by,
            created_at: row.created_at,
            ended_at: row.ended_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct BasemapRegions {
    /// The file, relative to the GCS root: `var/basemap.mbtiles`. The absolute path would carry
    /// the Windows account name to a screen or to the assistant's provider.
    pub path: String,
    /// The file's size, with its write-ahead log.
    pub file_bytes: u64,
    /// No download starts at or above this size.
    pub max_bytes: u64,
    /// Oldest first.
    pub regions: Vec<BasemapRegion>,
}

/// What a download asks for.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NewDownload {
    /// Trimmed, 1 to 100 characters.
    pub name: String,
    pub bbox: Bbox,
    /// One or both, no repeats.
    pub layers: Vec<TileLayer>,
    /// 6 to 19. Tiles from zoom 6 up to this one.
    pub max_zoom: u8,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum DownloadOutcome {
    /// Every tile was asked for. `failed` says whether some still failed.
    Done,
    Cancelled,
    /// A failure every later tile would share, or a long run of tiles failing in a row, which
    /// names the last one's failure. What arrived is kept.
    Failed {
        #[serde(flatten)]
        error: FetchError,
    },
    /// Tiles could not be written. What was written is kept.
    NotSaved,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct DownloadEnd {
    /// Unix milliseconds.
    pub at: i64,
    #[serde(flatten)]
    pub outcome: DownloadOutcome,
}

/// The newest download, as the app stream's `ops` `basemap_download` sends it.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct BasemapDownload {
    /// The region it keeps; `DELETE /basemap/downloads/{id}` cancels it.
    pub id: i64,
    pub name: String,
    pub layers: Vec<TileLayer>,
    /// Unix milliseconds.
    pub started_at: i64,
    /// Tiles wanted over every layer.
    pub total: u64,
    /// Kept already when the download started.
    pub already_kept: u64,
    /// Fetched and kept by this download.
    pub fetched: u64,
    /// Asked for, and outside V-World's service area.
    pub missing: u64,
    /// Asked for, and still failing after retries.
    pub failed: u64,
    /// `None` while it runs.
    pub ended: Option<DownloadEnd>,
}

/// Where a tile answer came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TileSource {
    Kept,
    Online,
}

impl TileSource {
    pub fn as_str(self) -> &'static str {
        match self {
            TileSource::Kept => "kept",
            TileSource::Online => "online",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tile {
    pub content_type: &'static str,
    pub bytes: Vec<u8>,
    pub source: TileSource,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BasemapError {
    /// `field` is `name`, `bbox`, `layers` or `max_zoom`.
    InvalidDownload {
        field: &'static str,
        reason: &'static str,
    },
    /// The search query is empty or longer than [`search::MAX_QUERY_CHARS`].
    InvalidQuery,
    TileNotFound,
    UnknownRegion,
    DownloadBusy {
        id: i64,
    },
    /// The file reached [`MAX_FILE_BYTES`].
    Full {
        file_bytes: u64,
    },
    /// V-World search failed.
    Search(FetchError),
    Storage,
}

impl From<StoreError> for BasemapError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "basemap store");
        BasemapError::Storage
    }
}

struct Running {
    id: i64,
    /// Set to `true` to stop the download. Never set back.
    cancel: watch::Sender<bool>,
}

struct Inner {
    tiles: TileStore,
    path: PathBuf,
    /// `path` relative to the GCS root, with `/` between parts.
    shown: String,
    client: VworldClient,
    host: Arc<dyn SpatialHost>,
    running: Mutex<Option<Running>>,
    progress: watch::Sender<Option<BasemapDownload>>,
    /// Unix milliseconds before which a missing tile is not asked of V-World.
    online_after: AtomicI64,
    /// 5xx and 429 answers to online tiles in a row.
    online_server_errors: AtomicU32,
}

/// The basemap service. Cheap to clone.
#[derive(Clone)]
pub struct Basemap {
    inner: Arc<Inner>,
}

impl Basemap {
    /// Opens or creates the tile file at `path`, under the GCS `root`. Regions name the file
    /// relative to `root`, so no account name in the absolute path leaves the PC. `base` is
    /// [`crate::vworld::VWORLD_BASE_URL`] outside tests.
    pub async fn open(
        path: &Path,
        root: &Path,
        host: Arc<dyn SpatialHost>,
        base: &str,
    ) -> Result<Basemap, StoreError> {
        let tiles = TileStore::open(Store::open(path)?).await?;
        let relative = path.strip_prefix(root).unwrap_or(Path::new(BASEMAP_FILE));
        let shown = relative
            .components()
            .map(|part| part.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        Ok(Basemap {
            inner: Arc::new(Inner {
                tiles,
                path: path.to_path_buf(),
                shown,
                client: VworldClient::new(base),
                host,
                running: Mutex::new(None),
                progress: watch::channel(None).0,
                online_after: AtomicI64::new(0),
                online_server_errors: AtomicU32::new(0),
            }),
        })
    }

    /// Stops the running download where it is and closes the file.
    pub async fn close(&self) -> Result<(), StoreError> {
        if let Some(running) = self.inner.running.lock().await.as_ref() {
            running.cancel.send_replace(true);
        }
        self.inner.tiles.store().clone().close().await
    }

    /// The newest download, now and after each change.
    pub fn subscribe(&self) -> watch::Receiver<Option<BasemapDownload>> {
        self.inner.progress.subscribe()
    }

    /// The kept tile, else V-World's when it answers in time.
    pub async fn tile(&self, layer: TileLayer, id: TileId) -> Result<Tile, BasemapError> {
        if let Some(bytes) = self.inner.tiles.tile(layer, id).await? {
            let content_type = image_type(&bytes).ok_or(BasemapError::TileNotFound)?;
            return Ok(Tile {
                content_type,
                bytes,
                source: TileSource::Kept,
            });
        }
        let now = now_ms().unwrap_or(0);
        if now < self.inner.online_after.load(Ordering::Relaxed) {
            return Err(BasemapError::TileNotFound);
        }
        let key = self
            .inner
            .host
            .key()
            .await
            .ok_or(BasemapError::TileNotFound)?;
        let fetched = fetch_tile(&self.inner.client, &key, layer, id, ONLINE_TIMEOUT).await;
        let wait_ms = match &fetched {
            Err(TileError::Retry {
                error: FetchError::Unreachable,
                ..
            }) => Some(OFFLINE_RETRY_MS),
            Err(TileError::Retry { retry_after, .. }) => {
                let errors = self
                    .inner
                    .online_server_errors
                    .fetch_add(1, Ordering::Relaxed)
                    + 1;
                let asked = retry_after.map(|wait| {
                    i64::try_from(wait.min(MAX_RETRY_WAIT).as_millis()).unwrap_or(i64::MAX)
                });
                (errors >= ONLINE_SERVER_ERRORS)
                    .then_some(OFFLINE_RETRY_MS)
                    .or(asked)
            }
            _ => {
                self.inner.online_server_errors.store(0, Ordering::Relaxed);
                None
            }
        };
        if let Some(wait_ms) = wait_ms {
            self.inner
                .online_after
                .store(now + wait_ms, Ordering::Relaxed);
        }
        let (content_type, bytes) = fetched.map_err(|_| BasemapError::TileNotFound)?;
        Ok(Tile {
            content_type,
            bytes,
            source: TileSource::Online,
        })
    }

    /// Keeps a new region and starts downloading its tiles.
    pub async fn start_download(
        &self,
        request: NewDownload,
        created_by: String,
    ) -> Result<BasemapDownload, BasemapError> {
        let (name, layers) = check_download(&request)?;
        let mut running = self.inner.running.lock().await;
        if let Some(busy) = running.as_ref() {
            return Err(BasemapError::DownloadBusy { id: busy.id });
        }
        let file_bytes = self.file_bytes();
        if file_bytes >= MAX_FILE_BYTES {
            return Err(BasemapError::Full { file_bytes });
        }
        let tiles = tiles_for(request.bbox, request.max_zoom);
        let wanted: Vec<(TileLayer, TileId)> = layers
            .iter()
            .flat_map(|&layer| tiles.iter().map(move |&tile| (layer, tile)))
            .collect();
        let total = wanted.len() as u64;
        let started_at = now_ms().unwrap_or(0);
        let (id, todo) = self
            .inner
            .tiles
            .create_region(
                NewRegion {
                    name: name.clone(),
                    bbox: request.bbox,
                    layers: layers.clone(),
                    min_zoom: MIN_ZOOM,
                    max_zoom: request.max_zoom,
                    created_by,
                    created_at: started_at,
                },
                wanted,
            )
            .await?;
        let download = BasemapDownload {
            id,
            name,
            layers,
            started_at,
            total,
            already_kept: total - todo.len() as u64,
            fetched: 0,
            missing: 0,
            failed: 0,
            ended: None,
        };
        self.inner.progress.send_replace(Some(download.clone()));
        let (cancel, cancelled) = watch::channel(false);
        *running = Some(Running { id, cancel });
        let inner = Arc::clone(&self.inner);
        let job = download.clone();
        tokio::spawn(async move {
            run_download(&inner, job, todo, cancelled).await;
            let mut running = inner.running.lock().await;
            if running.as_ref().is_some_and(|r| r.id == id) {
                *running = None;
            }
        });
        Ok(download)
    }

    /// Stops download `id` after the tiles in flight. A region whose download already ended
    /// has nothing to stop.
    pub async fn cancel_download(&self, id: i64) -> Result<(), BasemapError> {
        if let Some(running) = self.inner.running.lock().await.as_ref()
            && running.id == id
        {
            running.cancel.send_replace(true);
            return Ok(());
        }
        if self.inner.tiles.region_exists(id).await? {
            Ok(())
        } else {
            Err(BasemapError::UnknownRegion)
        }
    }

    pub async fn regions(&self) -> Result<BasemapRegions, BasemapError> {
        let regions = self
            .inner
            .tiles
            .regions()
            .await?
            .into_iter()
            .map(BasemapRegion::from)
            .collect();
        Ok(BasemapRegions {
            path: self.inner.shown.clone(),
            file_bytes: self.file_bytes(),
            max_bytes: MAX_FILE_BYTES,
            regions,
        })
    }

    /// Forgets a region and every tile no other region holds.
    pub async fn delete_region(&self, id: i64) -> Result<(), BasemapError> {
        let running = self.inner.running.lock().await;
        if let Some(busy) = running.as_ref().filter(|r| r.id == id) {
            return Err(BasemapError::DownloadBusy { id: busy.id });
        }
        if self.inner.tiles.delete_region(id).await? {
            Ok(())
        } else {
            Err(BasemapError::UnknownRegion)
        }
    }

    /// Places and road addresses matching `query`, from V-World.
    pub async fn search(&self, query: &str) -> Result<SearchResults, BasemapError> {
        let query = search::check_query(query).ok_or(BasemapError::InvalidQuery)?;
        let key = self
            .inner
            .host
            .key()
            .await
            .ok_or(BasemapError::Search(FetchError::NoKey))?;
        search::search(&self.inner.client, &key, query)
            .await
            .map_err(BasemapError::Search)
    }

    fn file_bytes(&self) -> u64 {
        let size = |path: &Path| std::fs::metadata(path).map_or(0, |meta| meta.len());
        let mut wal = self.inner.path.clone().into_os_string();
        wal.push("-wal");
        size(&self.inner.path) + size(Path::new(&wal))
    }
}

/// The trimmed name and the layers, or why the download is refused.
fn check_download(request: &NewDownload) -> Result<(String, Vec<TileLayer>), BasemapError> {
    let invalid = |field, reason| BasemapError::InvalidDownload { field, reason };
    let name = trimmed_name(&request.name).map_err(|reason| invalid("name", reason))?;
    if !request.bbox.is_valid() {
        return Err(invalid("bbox", "invalid"));
    }
    let layers: BTreeSet<TileLayer> = request.layers.iter().copied().collect();
    if layers.is_empty() {
        return Err(invalid("layers", "empty"));
    }
    if layers.len() != request.layers.len() {
        return Err(invalid("layers", "repeated"));
    }
    if !(MIN_ZOOM..=MAX_ZOOM).contains(&request.max_zoom) {
        return Err(invalid("max_zoom", "out_of_range"));
    }
    if tile_count(request.bbox, request.max_zoom) > MAX_TILES_PER_LAYER {
        return Err(invalid("bbox", "too_many_tiles"));
    }
    Ok((name, layers.into_iter().collect()))
}

async fn run_download(
    inner: &Inner,
    mut download: BasemapDownload,
    todo: Vec<(TileLayer, TileId)>,
    cancel: watch::Receiver<bool>,
) {
    let mut fetches = futures_util::stream::iter(todo)
        .map(|(layer, id)| {
            let cancel = cancel.clone();
            async move {
                if is_cancelled(&cancel) {
                    return (layer, id, None);
                }
                let fetched = match inner.host.key().await {
                    None => Some(Err(TileError::EndsJob(FetchError::NoKey))),
                    Some(key) => fetch_with_retries(&inner.client, &key, layer, id, cancel).await,
                };
                (layer, id, fetched)
            }
        })
        .buffered(FETCHES_IN_FLIGHT);
    let mut batch = Vec::with_capacity(BATCH);
    let mut outcome = DownloadOutcome::Done;
    let mut failed_in_a_row = 0;
    while let Some((layer, id, fetched)) = fetches.next().await {
        match fetched {
            None => outcome = DownloadOutcome::Cancelled,
            Some(Ok((_, bytes))) => {
                batch.push((layer, id, bytes));
                failed_in_a_row = 0;
            }
            Some(Err(TileError::EndsJob(error))) => outcome = DownloadOutcome::Failed { error },
            Some(Err(TileError::OutsideArea)) => {
                download.missing += 1;
                failed_in_a_row = 0;
            }
            Some(Err(TileError::Retry { error, .. } | TileError::Failed(error))) => {
                tracing::warn!(?error, layer = layer.id(), z = id.z, "basemap tile failed");
                download.failed += 1;
                failed_in_a_row += 1;
                if failed_in_a_row == MAX_CONSECUTIVE_FAILED {
                    outcome = DownloadOutcome::Failed { error };
                }
            }
        }
        if outcome != DownloadOutcome::Done || is_cancelled(&cancel) {
            break;
        }
        if batch.len() == BATCH {
            if !save(inner, &mut download, &mut batch).await {
                outcome = DownloadOutcome::NotSaved;
                break;
            }
            inner.progress.send_replace(Some(download.clone()));
        }
    }
    drop(fetches);
    if outcome == DownloadOutcome::Done && is_cancelled(&cancel) {
        outcome = DownloadOutcome::Cancelled;
    }
    if !save(inner, &mut download, &mut batch).await {
        outcome = DownloadOutcome::NotSaved;
    }
    let status = match outcome {
        DownloadOutcome::Done if download.failed > 0 => BasemapRegionStatus::Partial,
        DownloadOutcome::Done if download.missing == download.total => BasemapRegionStatus::Empty,
        DownloadOutcome::Done => BasemapRegionStatus::Complete,
        _ => BasemapRegionStatus::Partial,
    };
    let at = now_ms().unwrap_or(0);
    if let Err(error) = inner
        .tiles
        .end_region(download.id, status, download.missing, download.failed, at)
        .await
    {
        // The region stays `downloading` and opens as `partial` next time.
        tracing::error!(%error, id = download.id, "basemap region end not written");
        outcome = DownloadOutcome::NotSaved;
    }
    tracing::info!(id = download.id, ?outcome, "basemap download ended");
    download.ended = Some(DownloadEnd { at, outcome });
    inner.progress.send_replace(Some(download));
}

/// Writes `batch` and counts it as fetched. `false` when it could not be written.
async fn save(
    inner: &Inner,
    download: &mut BasemapDownload,
    batch: &mut Vec<(TileLayer, TileId, Vec<u8>)>,
) -> bool {
    if batch.is_empty() {
        return true;
    }
    let tiles = std::mem::take(batch);
    let count = tiles.len() as u64;
    match inner.tiles.put_tiles(download.id, tiles).await {
        Ok(()) => {
            download.fetched += count;
            true
        }
        Err(error) => {
            tracing::error!(%error, id = download.id, "basemap tiles not written");
            false
        }
    }
}

fn is_cancelled(cancel: &watch::Receiver<bool>) -> bool {
    *cancel.borrow()
}

/// Why one tile did not arrive.
#[derive(Debug, PartialEq)]
enum TileError {
    /// Outside V-World's service area: a 404, or its `200` XML exception report.
    OutsideArea,
    /// A 5xx, a 429 or a network error, which may pass when asked again.
    Retry {
        error: FetchError,
        retry_after: Option<Duration>,
    },
    /// This tile failed and asking again would not help.
    Failed(FetchError),
    /// No key, or V-World refused it: every later tile would fail the same way.
    EndsJob(FetchError),
}

impl From<Failed> for TileError {
    fn from(Failed { error, retry_after }: Failed) -> Self {
        match error {
            FetchError::HttpStatus { status: 404 } => TileError::OutsideArea,
            FetchError::HttpStatus {
                status: 429 | 500..=599,
            }
            | FetchError::Unreachable => TileError::Retry { error, retry_after },
            error if error.ends_job() => TileError::EndsJob(error),
            error => TileError::Failed(error),
        }
    }
}

/// [`fetch_tile`], asking again after a 5xx, a 429 or a network error until [`RETRIES`] run
/// out. A tile still failing then is [`TileError::Failed`]. `None` once `cancel` is set, even
/// while a request or the wait before the next one is running.
async fn fetch_with_retries(
    client: &VworldClient,
    key: &ApiKey,
    layer: TileLayer,
    id: TileId,
    cancel: watch::Receiver<bool>,
) -> Option<Result<(&'static str, Vec<u8>), TileError>> {
    let mut backoff = FIRST_BACKOFF;
    let mut retries = 0;
    loop {
        if is_cancelled(&cancel) {
            return None;
        }
        let fetched = unless_cancelled(
            &cancel,
            fetch_tile(client, key, layer, id, DOWNLOAD_TIMEOUT),
        )
        .await?;
        let Err(TileError::Retry { error, retry_after }) = fetched else {
            return Some(fetched);
        };
        if retries == RETRIES {
            return Some(Err(TileError::Failed(error)));
        }
        unless_cancelled(
            &cancel,
            tokio::time::sleep(retry_wait(retry_after, backoff)),
        )
        .await?;
        backoff *= 2;
        retries += 1;
    }
}

/// `work`'s output, or `None` as soon as `cancel` is set.
async fn unless_cancelled<T>(
    cancel: &watch::Receiver<bool>,
    work: impl Future<Output = T>,
) -> Option<T> {
    let mut stop = cancel.clone();
    let stopped = pin!(async {
        let _ = stop.wait_for(|set| *set).await;
    });
    match select(pin!(work), stopped).await {
        Either::Left((done, _)) => Some(done),
        Either::Right(_) => None,
    }
}

/// What a refusal asked for, else `backoff`, never more than [`MAX_RETRY_WAIT`].
fn retry_wait(retry_after: Option<Duration>, backoff: Duration) -> Duration {
    retry_after.unwrap_or(backoff).min(MAX_RETRY_WAIT)
}

/// One WMTS tile. Only a whole PNG or JPEG body is a tile.
async fn fetch_tile(
    client: &VworldClient,
    key: &ApiKey,
    layer: TileLayer,
    id: TileId,
    timeout: Duration,
) -> Result<(&'static str, Vec<u8>), TileError> {
    let (name, extension) = layer.wmts();
    let path = format!(
        "/req/wmts/1.0.0/{}/{name}/{}/{}/{}.{extension}",
        encode(key.expose()),
        id.z,
        id.y,
        id.x
    );
    let answer = client
        .get_or_wait(&path, timeout, MAX_TILE_BYTES, layer.id())
        .await?;
    if let Some(content_type) = image_type(&answer.body) {
        Ok((content_type, answer.body.to_vec()))
    } else if is_outside_area_report(&answer.body) {
        Err(TileError::OutsideArea)
    } else {
        Err(TileError::Failed(FetchError::Malformed))
    }
}

/// V-World's answer to a tile outside its service area: `200` with an OWS `ExceptionReport`
/// whose code is `FileNotFound`.
fn is_outside_area_report(body: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(body) else {
        return false;
    };
    let text = text.trim_start_matches('\u{feff}').trim_start();
    text.starts_with('<')
        && text.contains("ExceptionReport")
        && (text.contains("exceptionCode=\"FileNotFound\"")
            || text.contains("exceptionCode='FileNotFound'"))
}

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
/// The empty `IEND` chunk with its CRC, which ends every PNG file.
const PNG_END: &[u8] = b"\0\0\0\0IEND\xaeB`\x82";
const JPEG_START: &[u8] = &[0xff, 0xd8, 0xff];
const JPEG_END: &[u8] = &[0xff, 0xd9];

/// The type of a whole PNG or JPEG file. A body cut short, or one that only starts like an
/// image, is `None`. Zero padding after a JPEG's end marker is allowed.
fn image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(PNG_SIGNATURE)
        && bytes.len() > PNG_SIGNATURE.len() + PNG_END.len()
        && bytes.ends_with(PNG_END)
    {
        return Some("image/png");
    }
    let unpadded = bytes
        .iter()
        .rposition(|&byte| byte != 0)
        .map_or(0, |last| last + 1);
    (bytes.starts_with(JPEG_START) && bytes[..unpadded].ends_with(JPEG_END)).then_some("image/jpeg")
}

#[cfg(test)]
mod tests;
