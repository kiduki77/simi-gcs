//! Shared by the G5-23 tests: servers opened with seams, raw responses with headers and
//! streamed bodies, point holds and blocking-thread holds.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, Response, StatusCode, header};
use fleet_models::seams::{FsEvent, FsSeam, Point, PointSeam};
use fleet_models::{Config, FleetModels, Ports, Seams};
use http_body_util::BodyExt as _;
use serde_json::Value;
use simi_http::{Api, ApiContext};
use simi_store::{Durability, Store, StoreError};
use tempfile::TempDir;
use tower::ServiceExt;

use super::{
    ADMIN, CallLog, FakeAuth, FakeDeployments, FakeFacts, FakeSigners, Fakes, PREFIX, Pause,
    Server, request,
};

/// The upload cap of servers opened here: room for the 64 MiB download test.
pub const G523_MAX_UPLOAD_BYTES: u64 = 80 * 1024 * 1024;

/// A server whose `FleetModels` opens with `seams`.
pub async fn server_with(seams: Seams) -> Server {
    open_with(TempDir::new().unwrap(), None, seams, None).await
}

/// A server whose default store is `artifacts` instead of `<dir>/model-artifacts`.
pub async fn server_at(artifacts: PathBuf, seams: Seams) -> Server {
    open_with(TempDir::new().unwrap(), None, seams, Some(artifacts)).await
}

fn fresh_fakes() -> Fakes {
    let log = Arc::new(CallLog::default());
    Fakes {
        facts: Arc::new(FakeFacts {
            log: Arc::clone(&log),
            ..FakeFacts::default()
        }),
        signers: Arc::new(FakeSigners {
            log: Arc::clone(&log),
            ..FakeSigners::default()
        }),
        deployments: Arc::new(FakeDeployments {
            log: Arc::clone(&log),
            ..FakeDeployments::default()
        }),
        log,
    }
}

async fn open_with(
    dir: TempDir,
    fakes: Option<Fakes>,
    seams: Seams,
    artifacts: Option<PathBuf>,
) -> Server {
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, fleet_models::MIGRATIONS])
        .await
        .unwrap();
    let Fakes {
        facts,
        signers,
        deployments,
        log,
    } = fakes.unwrap_or_else(fresh_fakes);
    let ports = Ports {
        facts: facts.clone(),
        signers: signers.clone(),
        deployments: deployments.clone(),
    };
    let config = Config {
        artifacts: artifacts.unwrap_or_else(|| dir.path().join("model-artifacts")),
        max_upload_bytes: G523_MAX_UPLOAD_BYTES,
    };
    let models = FleetModels::open_with_seams(store.clone(), config, ports, seams)
        .await
        .unwrap();
    let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(FakeAuth)))
        .nest(PREFIX, models.routes())
        .into_parts();
    Server {
        router,
        store,
        models,
        facts,
        signers,
        deployments,
        log,
        dir,
    }
}

impl Server {
    /// `restart` with seams: a new `FleetModels` on the same database and default store, as a
    /// process restart would. The old one gets `shutdown()` first. The fake ports carry over.
    pub async fn restart_with(self, seams: Seams) -> Server {
        self.restart_at(seams, None).await
    }

    /// `restart_with`, with the default store at `artifacts`.
    pub async fn restart_at(self, seams: Seams, artifacts: Option<PathBuf>) -> Server {
        let Server {
            router,
            store,
            models,
            facts,
            signers,
            deployments,
            log,
            dir,
        } = self;
        models.shutdown();
        drop(router);
        drop(models);
        store.close().await.unwrap();
        open_with(
            dir,
            Some(Fakes {
                facts,
                signers,
                deployments,
                log,
            }),
            seams,
            artifacts,
        )
        .await
    }

    /// The raw response, headers and an unread body.
    pub async fn respond(&self, request: Request<Body>) -> Response<Body> {
        self.router.clone().oneshot(request).await.unwrap()
    }

    /// `GET /models/{sha256}/file` as `actor`, unread.
    pub async fn download(&self, sha256: &str, actor: &str) -> Response<Body> {
        self.respond(
            request(Method::GET, &format!("/models/{sha256}/file"), actor)
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    /// A `PUT` with a JSON body.
    pub async fn put_json(&self, path: &str, actor: &str, body: &Value) -> (StatusCode, Value) {
        self.send(
            request(Method::PUT, path, actor)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
    }

    /// `GET /ai-settings` as an admin.
    pub async fn ai_settings(&self) -> Value {
        let (status, body) = self.get("/ai-settings", ADMIN).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// From now on every insert into `audit_events` aborts.
    pub async fn refuse_audit_writes(&self) {
        self.store
            .write(Durability::Normal, |tx| {
                tx.execute_batch(
                    "CREATE TRIGGER refuse_audit BEFORE INSERT ON audit_events \
                     BEGIN SELECT RAISE(ABORT, 'audit refused by the test'); END;",
                )?;
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
    }

    /// The default store folder (`Config.artifacts`).
    pub fn default_store(&self) -> PathBuf {
        self.artifacts()
    }
}

/// A body read to its end: the bytes that arrived, and how it ended. `Err` holds the error
/// frame's text; a clean end is `Ok`.
pub struct Received {
    pub bytes: Vec<u8>,
    pub end: Result<(), String>,
}

/// Reads `body` frame by frame until it ends or errors.
pub async fn receive(body: Body) -> Received {
    let mut body = body;
    let mut bytes = Vec::new();
    loop {
        match body.frame().await {
            None => {
                return Received { bytes, end: Ok(()) };
            }
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    bytes.extend_from_slice(&data);
                }
            }
            Some(Err(error)) => {
                return Received {
                    bytes,
                    end: Err(error.to_string()),
                };
            }
        }
    }
}

/// The next data frame of `body`, `None` at a clean end. Panics on an error frame.
pub async fn next_chunk(body: &mut Body) -> Option<Bytes> {
    loop {
        let frame = body.frame().await?.expect("a data frame, not an error");
        if let Ok(data) = frame.into_data() {
            return Some(data);
        }
    }
}

/// A header's text, `None` when absent.
pub fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .map(|value| value.to_str().unwrap().to_owned())
}

/// The JSON error envelope of an unread response.
pub async fn error_body(response: Response<Body>) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Holds named points. Each `hold` catches the first later point it matches; the point's
/// future waits until the test releases the returned `Pause`.
#[derive(Clone, Default)]
pub struct Points {
    holds: Arc<Mutex<Vec<Hold>>>,
    seen: Arc<Mutex<Vec<Point>>>,
}

type Matcher = Box<dyn Fn(&Point) -> bool + Send + Sync>;

struct Hold {
    matches: Matcher,
    pause: Pause,
}

impl Points {
    pub fn hold(&self, matches: impl Fn(&Point) -> bool + Send + Sync + 'static) -> Pause {
        let pause = Pause::default();
        self.holds.lock().unwrap().push(Hold {
            matches: Box::new(matches),
            pause: pause.clone(),
        });
        pause
    }

    /// Every point reached so far, in order.
    pub fn seen(&self) -> Vec<Point> {
        self.seen.lock().unwrap().clone()
    }

    pub fn seam(&self) -> PointSeam {
        let points = self.clone();
        Arc::new(move |point: Point| {
            points.seen.lock().unwrap().push(point.clone());
            let pause = {
                let mut holds = points.holds.lock().unwrap();
                holds
                    .iter()
                    .position(|hold| (hold.matches)(&point))
                    .map(|at| holds.remove(at).pause)
            };
            Box::pin(async move {
                if let Some(pause) = pause {
                    pause.hold().await;
                }
            })
        })
    }

    pub fn seams(&self) -> Seams {
        Seams {
            point: Some(self.seam()),
            fs: None,
        }
    }
}

/// Holds blocking threads: `block` waits until `release`. Counts the threads that entered.
#[derive(Default)]
pub struct Blocker {
    entered: AtomicUsize,
    released: Mutex<bool>,
    wake: Condvar,
}

impl Blocker {
    pub fn new() -> Arc<Blocker> {
        Arc::new(Blocker::default())
    }

    /// Called on a blocking thread from an `FsSeam`.
    pub fn block(&self) {
        self.entered.fetch_add(1, Ordering::SeqCst);
        let mut released = self.released.lock().unwrap();
        while !*released {
            released = self.wake.wait(released).unwrap();
        }
    }

    pub fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.wake.notify_all();
    }

    pub fn entered(&self) -> usize {
        self.entered.load(Ordering::SeqCst)
    }
}

/// An `FsSeam` from a closure over a mutable event.
pub fn fs_seam(
    seam: impl Fn(&mut FsEvent<'_>) -> io::Result<()> + Send + Sync + 'static,
) -> FsSeam {
    Arc::new(move |mut event: FsEvent<'_>| seam(&mut event))
}

/// `Seams` with both parts.
pub fn seams(points: &Points, fs: FsSeam) -> Seams {
    Seams {
        point: Some(points.seam()),
        fs: Some(fs),
    }
}

/// Writes `bytes` over the file at `path` at `offset`, keeping its length.
pub fn overwrite(path: &Path, offset: u64, bytes: &[u8]) {
    use std::io::{Seek, SeekFrom, Write};
    let mut file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(offset)).unwrap();
    file.write_all(bytes).unwrap();
    file.sync_all().unwrap();
}

/// A model body of `len` bytes that the `.pt` sniff accepts, distinct per `n`.
pub fn large_model(n: u32, len: usize) -> Vec<u8> {
    let mut data = super::pytorch_model(n);
    let mut fill = n.wrapping_mul(2_654_435_761);
    while data.len() < len {
        fill = fill.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        data.push((fill >> 16) as u8);
    }
    data.truncate(len.max(4));
    data
}
