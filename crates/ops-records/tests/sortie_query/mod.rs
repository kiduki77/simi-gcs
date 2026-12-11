//! A GCS with the sortie query routes over a real index, archive and cache, shared by
//! `tests/query.rs` and `tests/tracks.rs`.

#![allow(dead_code)]

use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use ops_api::{ArmedGuard, FleetSnapshot, Sysid, SystemClock, VehicleSnapshot, VehicleStates};
use ops_records::RecordOrigin;
use ops_records::cache::{CACHE_FILE, DerivedStep, Fill, Filler, SortieCache};
use ops_records::index::{
    self, Archive, ArchiveState, DeviceId, EndReason, Holding, IndexedSortie, SortieFile, SortieId,
    SortieIndexRow, SortieKey,
};
use ops_records::tracks::MapTrackStep;
use serde_json::Value;
use sha2::{Digest, Sha256};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::{Durability, Store, StoreError};
use tempfile::TempDir;
use tokio::sync::watch;
use tower::ServiceExt;

pub const PREFIX: &str = "/api/ops/v1";
pub const POSITION: &str = "channels/vehicle.position.jsonl";
pub const DEV_A: &str = "dx-000000000000000A";
pub const DEV_B: &str = "dx-000000000000000B";
pub const DEV_C: &str = "dx-000000000000000C";

struct Operator;

impl Authenticator for Operator {
    fn identify<'a>(&'a self, _: &'a HeaderMap) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        Box::pin(async {
            Ok(Some(Actor::User {
                id: 1,
                username: "operator".to_owned(),
                role: Role::Operator,
            }))
        })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

/// No vehicle in the fleet and none registered, so background work may run.
struct Grounded(watch::Sender<FleetSnapshot>);

impl VehicleStates for Grounded {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.0.borrow().get(&sysid).cloned()
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.0.subscribe()
    }
}

/// UTC milliseconds of a civil date and time.
pub fn utc_ms(year: i64, month: i64, day: i64, hour: i64, minute: i64, second: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    ((days * 24 + hour) * 60 + minute) * 60_000 + second * 1000
}

/// UTC milliseconds of a local civil time at `offset_minutes` east of UTC.
pub fn local_ms(offset_minutes: i64, ymd: (i64, i64, i64), hour: i64, minute: i64) -> i64 {
    utc_ms(ymd.0, ymd.1, ymd.2, hour, minute, 0) - offset_minutes * 60_000
}

pub fn key(device: &str, sortie: &str) -> SortieKey {
    SortieKey {
        device: DeviceId::parse(device).unwrap(),
        sortie: SortieId::parse(sortie).unwrap(),
    }
}

/// `device_id/sortie_id`, the key text the routes take and echo.
pub fn key_text(device: &str, sortie: &str) -> String {
    format!("{device}/{sortie}")
}

/// A held sortie at generation 1: real, sysid 1, no times, ended by disarm, every file held.
pub fn sortie(device: &str, id: &str) -> Held {
    Held(IndexedSortie {
        row: SortieIndexRow {
            key: key(device, id),
            generation: NonZeroU64::new(1).unwrap(),
            origin: RecordOrigin::Real,
            sysid: Sysid::new(1),
            armed_at_ms: None,
            disarmed_at_ms: None,
            end: EndReason::Disarm,
            holding: Holding::All,
            archive: ArchiveState::Ok,
        },
        files: Vec::new(),
    })
}

pub struct Held(pub IndexedSortie);

impl Held {
    pub fn armed(mut self, at_ms: i64) -> Self {
        self.0.row.armed_at_ms = Some(at_ms);
        self
    }

    pub fn disarmed(mut self, at_ms: i64) -> Self {
        self.0.row.disarmed_at_ms = Some(at_ms);
        self
    }

    pub fn flown(self, at_ms: i64, for_ms: i64) -> Self {
        self.armed(at_ms).disarmed(at_ms + for_ms)
    }

    pub fn generation(mut self, generation: u64) -> Self {
        self.0.row.generation = NonZeroU64::new(generation).unwrap();
        self
    }

    pub fn origin(mut self, origin: RecordOrigin) -> Self {
        self.0.row.origin = origin;
        self
    }

    pub fn sysid(mut self, sysid: Option<u8>) -> Self {
        self.0.row.sysid = sysid.map(|id| Sysid::new(id).unwrap());
        self
    }

    pub fn end(mut self, end: EndReason) -> Self {
        self.0.row.end = end;
        self
    }

    pub fn file(mut self, file: SortieFile) -> Self {
        self.0.files.push(file);
        self.0.files.sort_by(|a, b| a.path.cmp(&b.path));
        self
    }

    pub fn key(&self) -> String {
        key_text(
            self.0.row.key.device.as_str(),
            self.0.row.key.sortie.as_str(),
        )
    }
}

/// One position channel line as the drone writes it.
pub fn fix(lat: f64, lon: f64, alt_rel_m: f64) -> String {
    format!(
        "{{\"t\":1765000000.5,\"fc_boot_ns\":1000,\"v\":{{\"lat\":{lat},\"lon\":{lon},\"alt_amsl_m\":{},\"alt_rel_m\":{alt_rel_m}}}}}",
        alt_rel_m + 30.0
    )
}

/// Percent-encodes a query value.
pub fn encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The `device_id/sortie_id` of each item of a list page.
pub fn item_keys(page: &Value) -> Vec<String> {
    page["items"]
        .as_array()
        .unwrap_or_else(|| panic!("a page with items: {page}"))
        .iter()
        .map(|item| {
            key_text(
                item["device_id"].as_str().unwrap(),
                item["sortie_id"].as_str().unwrap(),
            )
        })
        .collect()
}

pub struct Gcs {
    pub dir: TempDir,
    pub store: Store,
    pub archive: Archive,
    pub cache: SortieCache,
    pub filler: Filler,
    pub router: Router,
}

impl Gcs {
    pub async fn new() -> Gcs {
        let dir = TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[simi_http::MIGRATIONS, ops_records::MIGRATIONS])
            .await
            .unwrap();
        let archive = Archive::new(dir.path().join(index::ARCHIVE_DIR));
        let steps: Vec<Arc<dyn DerivedStep>> = vec![Arc::new(MapTrackStep)];
        let cache = SortieCache::open(&dir.path().join(CACHE_FILE), &steps)
            .await
            .unwrap();
        let fleet = Arc::new(Grounded(watch::channel(FleetSnapshot::default()).0));
        let filler = Filler {
            cache: cache.clone(),
            index: store.clone(),
            archive: archive.clone(),
            guard: ArmedGuard::new(fleet, Arc::new(SystemClock)),
            registered: Arc::new(Vec::new),
            steps,
        };
        let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(Operator)))
            .nest(
                PREFIX,
                ops_records::query_routes(store.clone(), cache.clone()),
            )
            .into_parts();
        Gcs {
            dir,
            store,
            archive,
            cache,
            filler,
            router,
        }
    }

    pub async fn put(&self, sorties: impl IntoIterator<Item = Held>) {
        let sorties: Vec<IndexedSortie> = sorties.into_iter().map(|held| held.0).collect();
        self.store
            .write(Durability::Normal, move |tx| {
                for sortie in &sorties {
                    index::put(tx, sortie, 0)?;
                }
                Ok::<_, index::PutError>(())
            })
            .await
            .unwrap();
    }

    /// Where the archive keeps `path` of a sortie generation.
    pub fn archived_path(
        &self,
        device: &str,
        sortie: &str,
        generation: u64,
        path: &str,
    ) -> PathBuf {
        self.archive
            .generation_dir(&key(device, sortie), NonZeroU64::new(generation).unwrap())
            .join(path)
    }

    /// Writes `text` into the archive as the sortie generation's position channel, and returns
    /// the file entry the index names it by.
    pub fn position(&self, device: &str, sortie: &str, generation: u64, text: &str) -> SortieFile {
        let path = self.archived_path(device, sortie, generation, POSITION);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        listed(POSITION, text)
    }

    /// One pass of the cache filler.
    pub async fn fill(&self) -> Fill {
        self.filler.fill().await.unwrap()
    }

    pub async fn get(&self, uri: &str) -> (StatusCode, Value) {
        let request = Request::get(format!("{PREFIX}{uri}"))
            .header("host", "localhost")
            .body(Body::empty())
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 64 << 20)
            .await
            .unwrap();
        let value = serde_json::from_slice(&body).unwrap_or_else(|error| {
            panic!(
                "{uri} answered {status} with a body that is not JSON ({error}): {}",
                String::from_utf8_lossy(&body)
            )
        });
        (status, value)
    }

    /// `GET` that must answer 200.
    pub async fn ok(&self, uri: &str) -> Value {
        let (status, body) = self.get(uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        body
    }

    /// Runs `sql` against `gcs.db`, around the index's own writers.
    pub async fn index_sql(&self, sql: &'static str) {
        self.store
            .write(Durability::Normal, move |tx| {
                tx.execute_batch(sql)?;
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
    }

    /// Runs `sql` against the cache. `Err` when the cache's schema refuses it.
    pub async fn cache_sql(&self, sql: &'static str) -> Result<(), StoreError> {
        self.cache
            .store()
            .write(Durability::Normal, move |tx| {
                tx.execute_batch(sql)?;
                Ok::<_, StoreError>(())
            })
            .await
    }

    /// Every later index read fails.
    pub async fn close_index(&self) {
        self.store.clone().close().await.unwrap();
    }

    /// Every later cache read fails.
    pub async fn close_cache(&self) {
        self.cache.clone().close().await.unwrap();
    }
}

/// The index's entry for a file holding `text`.
pub fn listed(path: &str, text: &str) -> SortieFile {
    SortieFile {
        path: path.to_owned(),
        role: "channel".to_owned(),
        sha256: Sha256::digest(text.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
        bytes: text.len() as u64,
    }
}

/// `n` located fixes on a short north-east line from (`lat`, `lon`), 0.00001 degrees apart.
pub fn line_of_fixes(lat: f64, lon: f64, n: usize) -> String {
    (0..n)
        .map(|i| {
            let step = i as f64 * 0.00001;
            fix(round7(lat + step), round7(lon + step), 10.0) + "\n"
        })
        .collect()
}

pub fn round7(value: f64) -> f64 {
    (value * 1e7).round() / 1e7
}
