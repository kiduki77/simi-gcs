//! V-World spatial layers kept for offline use (spec MIS-36): airspace, buildings and roads.
//!
//! - An admin picks a region, a box of at most [`MAX_REGION_M2`]. Every layer of
//!   [`layers::LAYERS`] is fetched for it, box by box ([`client::split_box`]) and page by page,
//!   and kept in `gcs.db` with the time it was fetched.
//! - One fetch job runs at a time. Its progress is the app stream's `ops` `spatial_fetch`.
//! - A layer's features and its fetch row are replaced together once the layer has arrived. A
//!   failed layer changes nothing, so an offline PC keeps answering from the last fetch with
//!   its date. A cancelled layer keeps what arrived as `partial`.
//! - A layer is `stale` once its fetch is older than the `map.airspace.max_age_days` setting,
//!   and `clock_untrusted` when the PC clock reads before its fetch. A layer never fetched is
//!   `not_fetched`. None of these is ever a clear airspace (G4-21).
//! - A layer is `complete` only when every box sent every feature V-World counted. V-World's
//!   `NOT_FOUND` does not tell an empty box from an unknown layer ID, so a blocking airspace layer
//!   that answers `NOT_FOUND` in every box is not kept unless its ID is confirmed.

pub mod client;
pub mod http;
pub mod layers;
pub mod store;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use simi_http::BoxFuture;
use simi_store::Store;
use tokio::sync::{Mutex, watch};
use utoipa::ToSchema;

use client::{ApiKey, BoxFetch, FetchError, VworldClient, area_m2, split_box};
use layers::{LAYERS, LayerKind, VworldLayer};
use store::{FetchStatus, LayerFetch, RegionRow, SpatialStore};

pub const VWORLD_BASE_URL: &str = "https://api.vworld.kr";
/// The secret name of the V-World map key (G3-05).
pub const VWORLD_KEY: &str = "secret://vworld/key";
pub const MAX_REGION_M2: f64 = 100_000_000.0;
pub const DEFAULT_MAX_AGE_DAYS: u32 = 28;
pub const MAX_REGION_NAME_CHARS: usize = 100;
/// Features one `features` answer carries at most.
pub const MAX_FEATURES: usize = 10_000;
/// How far a fetch time may run ahead of this PC's clock and still count as drift between two
/// clocks. Further ahead, the clock is wrong: a field PC with a dead RTC boots in 1970 or 2000.
pub const CLOCK_SKEW_MS: i64 = 5 * 60_000;
const DAY_MS: i64 = 86_400_000;

/// A lon/lat box in EPSG:4326 degrees.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Bbox {
    pub west: f64,
    pub south: f64,
    pub east: f64,
    pub north: f64,
}

impl Bbox {
    /// Finite, west of east and south of north, inside the lon/lat ranges.
    pub fn is_valid(self) -> bool {
        [self.west, self.south, self.east, self.north]
            .iter()
            .all(|v| v.is_finite())
            && -180.0 <= self.west
            && self.west < self.east
            && self.east <= 180.0
            && -90.0 <= self.south
            && self.south < self.north
            && self.north <= 90.0
    }

    pub fn union(self, other: Bbox) -> Bbox {
        Bbox {
            west: self.west.min(other.west),
            south: self.south.min(other.south),
            east: self.east.max(other.east),
            north: self.north.max(other.north),
        }
    }

    /// `west,south,east,north`.
    pub fn parse(text: &str) -> Option<Bbox> {
        let values: Vec<f64> = text
            .split(',')
            .map(|part| part.trim().parse().ok())
            .collect::<Option<_>>()?;
        let [west, south, east, north] = values.as_slice() else {
            return None;
        };
        let bbox = Bbox {
            west: *west,
            south: *south,
            east: *east,
            north: *north,
        };
        bbox.is_valid().then_some(bbox)
    }
}

/// What the app gives the spatial service.
pub trait SpatialHost: Send + Sync + 'static {
    /// The V-World map key, read again for every box fetched.
    fn key(&self) -> BoxFuture<'_, Option<ApiKey>>;
    /// The `map.airspace.max_age_days` setting.
    fn max_age_days(&self) -> BoxFuture<'_, u32>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Freshness {
    Fresh,
    /// Fetched more than `max_age_days` ago.
    Stale,
    /// The PC clock could not be read, or reads earlier than the fetch time by more than
    /// [`CLOCK_SKEW_MS`]. The data's age is unknown, so it is never fresh.
    ClockUntrusted,
}

/// What is kept of one layer in one region.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum LayerState {
    /// Never fetched here: nothing is known.
    NotFetched,
    Fetched {
        /// Unix milliseconds.
        fetched_at: i64,
        /// When V-World last changed the data, if its answer said. Unix milliseconds.
        source_updated_at: Option<i64>,
        feature_count: u64,
        status: FetchStatus,
        freshness: Freshness,
    },
}

impl LayerState {
    fn of(fetch: Option<&LayerFetch>, now: Option<i64>, max_age_days: u32) -> LayerState {
        match fetch {
            None => LayerState::NotFetched,
            Some(fetch) => LayerState::Fetched {
                fetched_at: fetch.fetched_at,
                source_updated_at: fetch.source_updated_at,
                feature_count: fetch.feature_count,
                status: fetch.status,
                freshness: freshness(fetch.fetched_at, now, max_age_days),
            },
        }
    }
}

pub(crate) fn freshness(fetched_at: i64, now: Option<i64>, max_age_days: u32) -> Freshness {
    let Some(now) = now else {
        return Freshness::ClockUntrusted;
    };
    if fetched_at > now.saturating_add(CLOCK_SKEW_MS) {
        Freshness::ClockUntrusted
    } else if now.saturating_sub(fetched_at) > i64::from(max_age_days) * DAY_MS {
        Freshness::Stale
    } else {
        Freshness::Fresh
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct LayerView {
    pub layer: &'static str,
    pub name: &'static str,
    pub kind: LayerKind,
    #[serde(flatten)]
    pub state: LayerState,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RegionView {
    pub id: i64,
    pub name: String,
    pub bbox: Bbox,
    pub created_by: String,
    /// Unix milliseconds.
    pub created_at: i64,
    /// Every layer of the table, in table order.
    pub layers: Vec<LayerView>,
}

impl RegionView {
    fn of(row: &RegionRow, now: Option<i64>, max_age_days: u32) -> RegionView {
        RegionView {
            id: row.id,
            name: row.name.clone(),
            bbox: row.bbox,
            created_by: row.created_by.clone(),
            created_at: row.created_at,
            layers: LAYERS
                .iter()
                .map(|layer| LayerView {
                    layer: layer.id,
                    name: layer.name,
                    kind: layer.kind,
                    state: LayerState::of(row.fetches.get(layer.id), now, max_age_days),
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RegionList {
    pub regions: Vec<RegionView>,
    pub max_age_days: u32,
}

/// One kept feature and the fetch it came from.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct FeatureView {
    pub region_id: i64,
    pub layer: String,
    pub kind: LayerKind,
    pub feature_id: String,
    /// GeoJSON geometry, EPSG:4326.
    #[schema(value_type = Object)]
    pub geometry: Value,
    /// V-World's properties as received.
    #[schema(value_type = Object)]
    pub properties: Value,
    /// Unix milliseconds.
    pub fetched_at: i64,
    pub source_updated_at: Option<i64>,
    pub status: FetchStatus,
    pub freshness: Freshness,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct FeatureList {
    pub features: Vec<FeatureView>,
    /// More than [`MAX_FEATURES`] matched; the rest were left out.
    pub truncated: bool,
    pub max_age_days: u32,
}

/// One layer of a fetch job.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum LayerRun {
    /// Not reached. In an ended job, never fetched by it.
    Waiting,
    Fetching {
        boxes_done: u32,
        boxes_total: u32,
        features: u64,
    },
    Kept {
        status: FetchStatus,
        features: u64,
    },
    /// Nothing changed for this layer.
    Failed {
        #[serde(flatten)]
        error: FetchError,
    },
    /// The features arrived but could not be written. Nothing changed for this layer.
    NotSaved,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct LayerProgress {
    pub layer: &'static str,
    pub kind: LayerKind,
    #[serde(flatten)]
    pub run: LayerRun,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum JobOutcome {
    /// Every layer was tried. Some may have failed.
    Done,
    Cancelled,
    /// A failure every layer would share (no key, key refused, V-World unreachable).
    Failed {
        #[serde(flatten)]
        error: FetchError,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct JobEnd {
    /// Unix milliseconds.
    pub at: i64,
    #[serde(flatten)]
    pub outcome: JobOutcome,
}

/// The newest fetch job, as the app stream's `ops` `spatial_fetch` sends it.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct SpatialFetch {
    pub job: u64,
    pub region_id: i64,
    /// Unix milliseconds.
    pub started_at: i64,
    /// `None` while the job runs.
    pub ended: Option<JobEnd>,
    pub layers: Vec<LayerProgress>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SpatialError {
    /// `field` is `name` or `bbox`; `reason` is `empty`, `too_long`, `control_characters`,
    /// `invalid` or `too_large`.
    InvalidRegion {
        field: &'static str,
        reason: &'static str,
    },
    /// The features query's `bbox` is not `west,south,east,north` of a valid box.
    InvalidQuery,
    UnknownRegion,
    /// A fetch job is running.
    FetchBusy {
        region_id: i64,
    },
    Storage,
}

impl From<simi_store::StoreError> for SpatialError {
    fn from(error: simi_store::StoreError) -> Self {
        tracing::error!(%error, "spatial store");
        SpatialError::Storage
    }
}

struct Running {
    job: u64,
    region_id: i64,
    cancel: Arc<AtomicBool>,
}

struct Inner {
    store: SpatialStore,
    client: VworldClient,
    host: Arc<dyn SpatialHost>,
    running: Mutex<Option<Running>>,
    progress: watch::Sender<Option<SpatialFetch>>,
    next_job: AtomicU64,
}

/// The spatial service. Cheap to clone.
#[derive(Clone)]
pub struct Spatial {
    inner: Arc<Inner>,
}

impl Spatial {
    /// `base` is [`VWORLD_BASE_URL`] outside tests. The store must have [`crate::MIGRATIONS`].
    pub fn new(store: Store, host: Arc<dyn SpatialHost>, base: &str) -> Spatial {
        Spatial {
            inner: Arc::new(Inner {
                store: SpatialStore::new(store),
                client: VworldClient::new(base),
                host,
                running: Mutex::new(None),
                progress: watch::channel(None).0,
                next_job: AtomicU64::new(1),
            }),
        }
    }

    /// The newest fetch job, now and after each change.
    pub fn subscribe(&self) -> watch::Receiver<Option<SpatialFetch>> {
        self.inner.progress.subscribe()
    }

    /// Keeps a new region and starts fetching every layer for it.
    pub async fn create_region(
        &self,
        name: &str,
        bbox: Bbox,
        created_by: String,
    ) -> Result<RegionView, SpatialError> {
        let name = region_name(name)?;
        if !bbox.is_valid() {
            return Err(SpatialError::InvalidRegion {
                field: "bbox",
                reason: "invalid",
            });
        }
        if area_m2(bbox) > MAX_REGION_M2 {
            return Err(SpatialError::InvalidRegion {
                field: "bbox",
                reason: "too_large",
            });
        }
        let mut running = self.inner.running.lock().await;
        if let Some(busy) = running.as_ref() {
            return Err(SpatialError::FetchBusy {
                region_id: busy.region_id,
            });
        }
        let row = self
            .inner
            .store
            .create_region(name, bbox, created_by, now_ms().unwrap_or(0))
            .await?;
        *running = Some(self.start(row.clone()));
        let max_age_days = self.inner.host.max_age_days().await;
        Ok(RegionView::of(&row, now_ms(), max_age_days))
    }

    /// Fetches every layer of a kept region again.
    pub async fn refresh(&self, region_id: i64) -> Result<(), SpatialError> {
        let mut running = self.inner.running.lock().await;
        if let Some(busy) = running.as_ref() {
            return Err(SpatialError::FetchBusy {
                region_id: busy.region_id,
            });
        }
        let row = self
            .inner
            .store
            .region(region_id)
            .await?
            .ok_or(SpatialError::UnknownRegion)?;
        *running = Some(self.start(row));
        Ok(())
    }

    /// Stops the running job after its current page. Nothing to stop is not an error.
    pub async fn cancel(&self) {
        if let Some(running) = self.inner.running.lock().await.as_ref() {
            running.cancel.store(true, Ordering::Relaxed);
        }
    }

    pub async fn delete_region(&self, region_id: i64) -> Result<(), SpatialError> {
        let running = self.inner.running.lock().await;
        if let Some(busy) = running.as_ref().filter(|r| r.region_id == region_id) {
            return Err(SpatialError::FetchBusy {
                region_id: busy.region_id,
            });
        }
        if self.inner.store.delete_region(region_id).await? {
            Ok(())
        } else {
            Err(SpatialError::UnknownRegion)
        }
    }

    pub async fn regions(&self) -> Result<RegionList, SpatialError> {
        self.regions_at(now_ms()).await
    }

    /// The kept regions with each layer's state at `now` (Unix milliseconds), `None` when the
    /// clock could not be read.
    pub async fn regions_at(&self, now: Option<i64>) -> Result<RegionList, SpatialError> {
        let max_age_days = self.inner.host.max_age_days().await;
        let regions = self
            .inner
            .store
            .regions()
            .await?
            .iter()
            .map(|row| RegionView::of(row, now, max_age_days))
            .collect();
        Ok(RegionList {
            regions,
            max_age_days,
        })
    }

    pub async fn features(&self, kind: LayerKind, bbox: Bbox) -> Result<FeatureList, SpatialError> {
        self.features_at(kind, bbox, now_ms()).await
    }

    /// Kept features of `kind` that meet `bbox`, with their fetch's freshness at `now`, `None`
    /// when the clock could not be read.
    pub async fn features_at(
        &self,
        kind: LayerKind,
        bbox: Bbox,
        now: Option<i64>,
    ) -> Result<FeatureList, SpatialError> {
        let max_age_days = self.inner.host.max_age_days().await;
        let (rows, truncated) = self.inner.store.features(kind, bbox, MAX_FEATURES).await?;
        let features = rows
            .into_iter()
            .map(|row| {
                let (Ok(geometry), Ok(properties)) = (
                    serde_json::from_str(&row.geometry),
                    serde_json::from_str(&row.properties),
                ) else {
                    tracing::error!(
                        layer = row.layer,
                        feature_id = row.feature_id,
                        "kept feature unreadable"
                    );
                    return Err(SpatialError::Storage);
                };
                Ok(FeatureView {
                    region_id: row.region_id,
                    kind,
                    geometry,
                    properties,
                    fetched_at: row.fetch.fetched_at,
                    source_updated_at: row.fetch.source_updated_at,
                    status: row.fetch.status,
                    freshness: freshness(row.fetch.fetched_at, now, max_age_days),
                    layer: row.layer,
                    feature_id: row.feature_id,
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(FeatureList {
            features,
            truncated,
            max_age_days,
        })
    }

    fn start(&self, region: RegionRow) -> Running {
        let job = self.inner.next_job.fetch_add(1, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        let running = Running {
            job,
            region_id: region.id,
            cancel: Arc::clone(&cancel),
        };
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            run_job(&inner, job, &region, &cancel).await;
            let mut running = inner.running.lock().await;
            if running.as_ref().is_some_and(|r| r.job == job) {
                *running = None;
            }
        });
        running
    }
}

async fn run_job(inner: &Inner, job: u64, region: &RegionRow, cancel: &AtomicBool) {
    let boxes = split_box(region.bbox);
    let mut progress = SpatialFetch {
        job,
        region_id: region.id,
        started_at: now_ms().unwrap_or(0),
        ended: None,
        layers: LAYERS
            .iter()
            .map(|layer| LayerProgress {
                layer: layer.id,
                kind: layer.kind,
                run: LayerRun::Waiting,
            })
            .collect(),
    };
    let mut outcome = JobOutcome::Done;
    for (index, layer) in LAYERS.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            outcome = JobOutcome::Cancelled;
            break;
        }
        let run = match fetch_layer(inner, layer, &boxes, cancel, &mut progress, index).await {
            Err(error) => {
                if error.ends_job() {
                    outcome = JobOutcome::Failed {
                        error: error.clone(),
                    };
                }
                LayerRun::Failed { error }
            }
            Ok((status, features)) => keep_layer(inner, region.id, layer, status, features).await,
        };
        progress.layers[index].run = run;
        inner.progress.send_replace(Some(progress.clone()));
        if outcome != JobOutcome::Done {
            break;
        }
    }
    if outcome == JobOutcome::Done && cancel.load(Ordering::Relaxed) {
        outcome = JobOutcome::Cancelled;
    }
    tracing::info!(job, region_id = region.id, ?outcome, "spatial fetch ended");
    progress.ended = Some(JobEnd {
        at: now_ms().unwrap_or(0),
        outcome,
    });
    inner.progress.send_replace(Some(progress));
}

async fn keep_layer(
    inner: &Inner,
    region_id: i64,
    layer: &VworldLayer,
    status: FetchStatus,
    features: Vec<client::Feature>,
) -> LayerRun {
    let Some(fetched_at) = now_ms() else {
        tracing::error!(layer = layer.id, "clock unreadable; layer not kept");
        return LayerRun::NotSaved;
    };
    let count = features.len() as u64;
    let fetch = LayerFetch {
        fetched_at,
        source_updated_at: None,
        feature_count: count,
        status,
    };
    match inner
        .store
        .replace_layer(region_id, layer.id, fetch, features)
        .await
    {
        Ok(true) => LayerRun::Kept {
            status,
            features: count,
        },
        Ok(false) | Err(_) => LayerRun::NotSaved,
    }
}

/// Every box of one layer, deduplicated by feature ID. `Partial` when cancelled part way or when
/// a box sent fewer features than V-World counted.
async fn fetch_layer(
    inner: &Inner,
    layer: &VworldLayer,
    boxes: &[Bbox],
    cancel: &AtomicBool,
    progress: &mut SpatialFetch,
    index: usize,
) -> Result<(FetchStatus, Vec<client::Feature>), FetchError> {
    let boxes_total = u32::try_from(boxes.len()).unwrap_or(u32::MAX);
    let mut features = BTreeMap::new();
    let mut status = FetchStatus::Complete;
    let mut layer_known = layer.id_confirmed;
    for (done, &bbox) in boxes.iter().enumerate() {
        progress.layers[index].run = LayerRun::Fetching {
            boxes_done: u32::try_from(done).unwrap_or(u32::MAX),
            boxes_total,
            features: features.len() as u64,
        };
        inner.progress.send_replace(Some(progress.clone()));
        let key = inner.host.key().await.ok_or(FetchError::NoKey)?;
        let fetched = inner
            .client
            .fetch_box(&key, layer.id, bbox, cancel, &mut features)
            .await?;
        match fetched {
            BoxFetch::Cancelled => {
                return Ok((FetchStatus::Partial, features.into_values().collect()));
            }
            BoxFetch::Complete => layer_known = true,
            BoxFetch::Short => {
                layer_known = true;
                status = FetchStatus::Partial;
            }
            BoxFetch::NotFound => {}
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Ok((FetchStatus::Partial, features.into_values().collect()));
    }
    if !layer_known && layer.kind == LayerKind::AirspaceBlocking {
        return Err(FetchError::UnconfirmedNotFound);
    }
    Ok((status, features.into_values().collect()))
}

fn region_name(name: &str) -> Result<String, SpatialError> {
    trimmed_name(name).map_err(|reason| SpatialError::InvalidRegion {
        field: "name",
        reason,
    })
}

/// `name` trimmed, or why it cannot name a region: `empty`, `too_long` or `control_characters`.
pub(crate) fn trimmed_name(name: &str) -> Result<String, &'static str> {
    let name = name.trim();
    if name.is_empty() {
        Err("empty")
    } else if name.chars().count() > MAX_REGION_NAME_CHARS {
        Err("too_long")
    } else if name.chars().any(char::is_control) {
        Err("control_characters")
    } else {
        Ok(name.to_owned())
    }
}

/// `None` when the clock reads before 1970.
pub(crate) fn now_ms() -> Option<i64> {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(since.as_millis()).ok()
}

#[cfg(test)]
mod tests;
