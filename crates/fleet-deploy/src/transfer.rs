//! The transfer listener: one TLS port (8010) where vehicles download what a
//! job sends them, by job ticket. The three download paths drones already
//! use share one gate: ticket, file integrity, then one of four slots.
//!
//! The paths and the error bodies are the drone's contract and do not
//! change. A vehicle that gets 401 ends its job, so a storage failure
//! answers 503 instead.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, SeekFrom};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use ops_api::Clock;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use simi_store::Store;
use tokio::io::{
    AsyncRead, AsyncReadExt as _, AsyncSeekExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf,
};
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tokio_util::io::ReaderStream;
use utoipa::ToSchema;

use crate::model::{JobState, TransferTarget};
use crate::{store, ticket};

/// Downloads served at once, across every path: the operations network has
/// one bandwidth.
pub const TRANSFER_CONCURRENCY: usize = 4;
pub const RETRY_AFTER_S: u64 = 5;
const MAX_CONNECTIONS: usize = 64;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// A connection that neither reads nor writes this long is closed, which
/// also frees its download slot. A vehicle that lost its link without a
/// reset would otherwise hold one until TCP gives up.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// A request's headers must all arrive within this time of the connection
/// being ready to read them. Bytes that trickle in do not extend it.
const HEADER_TIMEOUT: Duration = Duration::from_secs(15);
/// A download must move [`MIN_PROGRESS`] bytes in every window this long, or
/// it ends and frees its slot. The vehicle resumes with a range request.
const RATE_WINDOW: Duration = Duration::from_secs(30);
const MIN_PROGRESS: usize = 256 * 1024;
const CHUNK: usize = 64 * 1024;
const REBIND_EVERY: Duration = Duration::from_secs(10);
/// Docker Desktop's name for the host, which a sim companion on this PC
/// uses to reach the listener.
const SAME_PC_HOST: &str = "host.docker.internal";

const SOFTWARE_BUNDLE_PREFIX: &str = "/api/v1/software/transfer/bundles/";
const RELEASE_SUFFIX: &str = ".dxrelease";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferRoute {
    /// An AI model blob, named by its sha256.
    AiBlob,
    /// An AI release bundle, named by its release digest.
    AiRelease,
    /// A drone software bundle, named by its sha256.
    SoftwareBundle,
}

impl TransferRoute {
    /// The path a vehicle requests for the file named `name`.
    pub fn path(self, name: &str) -> String {
        match self {
            TransferRoute::AiBlob => simi_wire::ai::blob_path(name),
            TransferRoute::AiRelease => simi_wire::ai::release_path(name),
            TransferRoute::SoftwareBundle => format!("{SOFTWARE_BUNDLE_PREFIX}{name}"),
        }
    }
}

/// A file a job's ticket lets its vehicle download.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    pub route: TransferRoute,
    pub name: String,
    /// Lowercase hex sha256 of the file's bytes. Nothing else is served
    /// under this name.
    pub sha256: String,
    pub size: u64,
    pub path: PathBuf,
}

impl Artifact {
    pub fn url_path(&self) -> String {
        self.route.path(&self.name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactError {
    Missing,
    /// The file on disk is not the bytes its sha256 names.
    Mismatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferConfig {
    /// Where to listen. Empty turns the listener off.
    pub binds: Vec<SocketAddr>,
    /// The operations network address real vehicles are told to use.
    pub advertised: Option<IpAddr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TransferListenerState {
    /// Listening on the advertised address with no failed address.
    Ok,
    Degraded,
    Off,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct TransferBindFailure {
    pub address: String,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct SimHostStatus {
    pub host: String,
    /// A sim companion on that PC can reach the listener.
    pub reachable: bool,
    pub base_url: Option<String>,
}

/// `GET /api/fleet/v1/transfer/status`. The AI deploy screen and the OTA
/// preflight both read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct TransferStatus {
    pub state: TransferListenerState,
    pub advertised_host: Option<String>,
    /// The port vehicles are told, once listening.
    pub port: Option<u16>,
    /// Addresses listening now, as `ip:port`.
    pub bound: Vec<String>,
    pub failed: Vec<TransferBindFailure>,
    /// Unix milliseconds of the last bind attempt.
    pub checked_at: Option<i64>,
    pub active_downloads: u32,
    pub sim_hosts: Vec<SimHostStatus>,
}

#[derive(Default)]
struct Book {
    /// Configured address to the address actually bound.
    bound: BTreeMap<SocketAddr, SocketAddr>,
    failed: BTreeMap<SocketAddr, String>,
    checked_at: Option<i64>,
    sim_hosts: BTreeSet<IpAddr>,
}

/// A file's length and modification time. While both stay the same, its
/// bytes are taken to be the ones last hashed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
}

impl Stamp {
    fn of(metadata: &std::fs::Metadata) -> Stamp {
        Stamp {
            len: metadata.len(),
            modified: metadata.modified().ok(),
        }
    }
}

/// What an earlier full hash of a file found.
#[derive(Clone, PartialEq, Eq)]
struct Verified {
    stamp: Stamp,
    sha256: String,
}

#[derive(Clone)]
pub struct Transfer {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    clock: Arc<dyn Clock>,
    config: TransferConfig,
    slots: Arc<Semaphore>,
    verified: Mutex<HashMap<PathBuf, Verified>>,
    book: Mutex<Book>,
}

pub(crate) fn unix_ms(at: SystemTime) -> i64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn https(host: &str, port: u16) -> String {
    format!("https://{host}:{port}")
}

fn https_ip(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(v4) => https(&v4.to_string(), port),
        IpAddr::V6(v6) => https(&format!("[{v6}]"), port),
    }
}

impl Transfer {
    /// `store` must have [`crate::MIGRATIONS`] applied.
    pub fn new(store: Store, clock: Arc<dyn Clock>, config: TransferConfig) -> Transfer {
        Transfer {
            inner: Arc::new(Inner {
                store,
                clock,
                config,
                slots: Arc::new(Semaphore::new(TRANSFER_CONCURRENCY)),
                verified: Mutex::new(HashMap::new()),
                book: Mutex::new(Book::default()),
            }),
        }
    }

    fn now_ms(&self) -> i64 {
        unix_ms(self.inner.clock.now().wall)
    }

    /// The port of a listener that `host` reaches.
    fn serving(book: &Book, host: IpAddr) -> Option<u16> {
        book.bound
            .iter()
            .find(|(configured, _)| configured.ip() == host || configured.ip().is_unspecified())
            .map(|(_, actual)| actual.port())
    }

    fn wildcard_port(book: &Book) -> Option<u16> {
        book.bound
            .iter()
            .find(|(configured, _)| configured.ip().is_unspecified())
            .map(|(_, actual)| actual.port())
    }

    fn real_base_url(&self, book: &Book) -> Option<String> {
        let host = self.inner.config.advertised?;
        Self::serving(book, host).map(|port| https_ip(host, port))
    }

    fn base_url_in(&self, book: &Book, target: TransferTarget) -> Option<String> {
        match target {
            TransferTarget::Real => self.real_base_url(book),
            TransferTarget::Sim { host } if host.is_loopback() => {
                Self::wildcard_port(book).map(|port| https(SAME_PC_HOST, port))
            }
            TransferTarget::Sim { .. } => self.real_base_url(book),
        }
    }

    /// The `base_url` a vehicle reached as `target` downloads from, or
    /// `None` when no listener serves it.
    pub fn base_url_for(&self, target: TransferTarget) -> Option<String> {
        let book = self.inner.book.lock().expect("transfer book lock");
        self.base_url_in(&book, target)
    }

    /// A sim PC a sim attachment named, so the status shows whether its
    /// companions reach the listener.
    pub fn note_sim_host(&self, host: IpAddr) {
        let mut book = self.inner.book.lock().expect("transfer book lock");
        book.sim_hosts.insert(host);
    }

    pub fn status(&self) -> TransferStatus {
        let book = self.inner.book.lock().expect("transfer book lock");
        let config = &self.inner.config;
        let real = self.real_base_url(&book);
        let state = if config.binds.is_empty() {
            TransferListenerState::Off
        } else if real.is_some() && book.failed.is_empty() {
            TransferListenerState::Ok
        } else {
            TransferListenerState::Degraded
        };
        let port = config
            .advertised
            .and_then(|host| Self::serving(&book, host))
            .or_else(|| config.binds.first().map(SocketAddr::port));
        let active = TRANSFER_CONCURRENCY - self.inner.slots.available_permits();
        TransferStatus {
            state,
            advertised_host: config.advertised.map(|host| host.to_string()),
            port,
            bound: book.bound.values().map(ToString::to_string).collect(),
            failed: book
                .failed
                .iter()
                .map(|(address, error)| TransferBindFailure {
                    address: address.to_string(),
                    error: error.clone(),
                })
                .collect(),
            checked_at: book.checked_at,
            active_downloads: u32::try_from(active).unwrap_or(u32::MAX),
            sim_hosts: book
                .sim_hosts
                .iter()
                .map(|&host| {
                    let base_url = self.base_url_in(&book, TransferTarget::Sim { host });
                    SimHostStatus {
                        host: host.to_string(),
                        reachable: base_url.is_some(),
                        base_url,
                    }
                })
                .collect(),
        }
    }

    /// Checks that `artifact` is on disk with the bytes its sha256 names.
    /// A file hashes once; later calls compare its length and modification
    /// time with that hash's.
    pub async fn verify(&self, artifact: &Artifact) -> Result<(), ArtifactError> {
        self.verified_stamp(artifact).await.map(|_| ())
    }

    /// Like [`Transfer::verify`], returning the length and modification time
    /// the verified bytes had.
    async fn verified_stamp(&self, artifact: &Artifact) -> Result<Stamp, ArtifactError> {
        let metadata = tokio::fs::metadata(&artifact.path)
            .await
            .map_err(|_| ArtifactError::Missing)?;
        if !metadata.is_file() {
            return Err(ArtifactError::Missing);
        }
        if metadata.len() != artifact.size {
            return Err(ArtifactError::Mismatch);
        }
        let stamp = Stamp::of(&metadata);
        let known = self
            .inner
            .verified
            .lock()
            .expect("verified lock")
            .get(&artifact.path)
            .cloned();
        if let Some(known) = known
            && known.stamp == stamp
        {
            return if known.sha256 == artifact.sha256 {
                Ok(stamp)
            } else {
                Err(ArtifactError::Mismatch)
            };
        }
        let path = artifact.path.clone();
        let sha256 = tokio::task::spawn_blocking(move || sha256_file(&path))
            .await
            .map_err(|_| ArtifactError::Missing)?
            .map_err(|_| ArtifactError::Missing)?;
        let matches = sha256 == artifact.sha256;
        self.inner
            .verified
            .lock()
            .expect("verified lock")
            .insert(artifact.path.clone(), Verified { stamp, sha256 });
        if matches {
            Ok(stamp)
        } else {
            tracing::error!(path = %artifact.path.display(), "a transfer file does not hash to its sha256");
            Err(ArtifactError::Mismatch)
        }
    }

    /// The vehicle-facing app: the three download paths.
    pub fn router(&self) -> Router {
        Router::new()
            .route("/api/v1/ai/transfer/blobs/{name}", get(ai_blob))
            .route("/api/v1/ai/transfer/releases/{file}", get(ai_release))
            .route(
                "/api/v1/software/transfer/bundles/{name}",
                get(software_bundle),
            )
            .with_state(self.clone())
    }

    /// Listens on every configured address with `tls`, retrying addresses
    /// that fail to bind (an address may appear later, when a network comes
    /// up). Aborting the handle closes every listener.
    pub fn serve(&self, tls: Arc<rustls::ServerConfig>) -> JoinHandle<()> {
        let transfer = self.clone();
        tokio::spawn(async move {
            let acceptor = TlsAcceptor::from(tls);
            let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
            let mut listeners = tokio::task::JoinSet::new();
            loop {
                let pending: Vec<SocketAddr> = {
                    let book = transfer.inner.book.lock().expect("transfer book lock");
                    transfer
                        .inner
                        .config
                        .binds
                        .iter()
                        .filter(|addr| !book.bound.contains_key(addr))
                        .copied()
                        .collect()
                };
                if pending.is_empty() {
                    break;
                }
                for addr in pending {
                    let bound = TcpListener::bind(addr).await;
                    let now = transfer.now_ms();
                    let mut book = transfer.inner.book.lock().expect("transfer book lock");
                    book.checked_at = Some(now);
                    match bound.and_then(|tcp| Ok((tcp.local_addr()?, tcp))) {
                        Ok((actual, tcp)) => {
                            book.failed.remove(&addr);
                            book.bound.insert(addr, actual);
                            tracing::info!(%actual, "transfer listener bound");
                            listeners.spawn(serve_one(
                                tcp,
                                acceptor.clone(),
                                Arc::clone(&connections),
                                transfer.router(),
                            ));
                        }
                        Err(error) => {
                            let error = error.to_string();
                            if book.failed.get(&addr) != Some(&error) {
                                tracing::warn!(%addr, %error, "transfer listener could not bind");
                            }
                            book.failed.insert(addr, error);
                        }
                    }
                }
                tokio::time::sleep(REBIND_EVERY).await;
            }
            listeners.join_all().await;
        })
    }

    async fn answer(&self, route: TransferRoute, name: &str, headers: &HeaderMap) -> Response {
        let Some(sha256) = bearer(headers).and_then(ticket::presented) else {
            return refuse(Refusal::TicketRejected);
        };
        let now = self.now_ms();
        let found = self
            .inner
            .store
            .read(move |conn| store::ticket_job(conn, &sha256, now))
            .await;
        let job = match found {
            Ok(Some(job)) => job,
            Ok(None) => return refuse(Refusal::TicketRejected),
            Err(error) => {
                tracing::error!(%error, "transfer ticket lookup failed");
                return refuse(Refusal::TransferBusy);
            }
        };
        if !matches!(job.state, JobState::Dispatching | JobState::Running) {
            return refuse(Refusal::TicketRejected);
        }
        let Some(artifact) = job
            .artifacts
            .iter()
            .find(|artifact| artifact.route == route && artifact.name == name)
        else {
            return refuse(Refusal::TicketRejected);
        };
        let Ok(stamp) = self.verified_stamp(artifact).await else {
            return refuse(Refusal::NotFound);
        };
        let Ok(permit) = Arc::clone(&self.inner.slots).try_acquire_owned() else {
            return refuse(Refusal::TransferBusy);
        };
        match send_file(artifact, stamp, headers, permit).await {
            Ok(response) => response,
            Err(_) => refuse(Refusal::NotFound),
        }
    }
}

fn sha256_file(path: &Path) -> io::Result<String> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(hex::encode(hasher.finalize()));
        }
        hasher.update(&buffer[..read]);
    }
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, rest) = value.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| rest.trim())
        .filter(|ticket| !ticket.is_empty())
}

/// A refusal of the agent-facing transfer listener. It leaves in the drone wire body
/// `{"detail": {"error": code}}`, not the GCS envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    TicketRejected,
    NotFound,
    TransferBusy,
}

impl simi_http::DomainError for Refusal {
    fn code(&self) -> &'static str {
        match self {
            Refusal::TicketRejected => "ticket_rejected",
            Refusal::NotFound => "blob_not_found",
            Refusal::TransferBusy => "transfer_busy",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Refusal::TicketRejected => StatusCode::UNAUTHORIZED,
            Refusal::NotFound => StatusCode::NOT_FOUND,
            Refusal::TransferBusy => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn situations() -> &'static [&'static str] {
        &[
            "ai_transfer_transfer_release_blob_not_found",
            "ai_transfer_gate_blob_blob_not_found",
            "ai_transfer_gate_blob_blob_not_found_2",
            "ai_transfer_gate_blob_ticket_rejected",
            "ai_transfer_gate_blob_ticket_rejected_2",
            "ai_transfer_gate_grant_transfer_busy",
            "ai_transfer_gate_job_ticket_rejected",
            "ai_transfer_gate_job_ticket_rejected_2",
            "ai_transfer_gate_job_transfer_busy",
            "ai_transfer_gate_release_bundle_blob_not_found",
            "ai_transfer_gate_release_bundle_blob_not_found_2",
            "ai_transfer_gate_release_bundle_ticket_rejected",
            "ai_transfer_gate_release_bundle_ticket_rejected_2",
            "software_transfer_gate_bundle_blob_not_found",
            "software_transfer_gate_bundle_blob_not_found_2",
            "software_transfer_gate_bundle_ticket_rejected",
            "software_transfer_gate_bundle_ticket_rejected_2",
            "software_transfer_gate_bundle_ticket_rejected_3",
        ]
    }
}

fn refuse(refusal: Refusal) -> Response {
    use simi_http::DomainError;
    let (status, code) = (refusal.status(), refusal.code());
    let body = axum::Json(serde_json::json!({ "detail": { "error": code } }));
    if refusal == Refusal::TransferBusy {
        (
            status,
            [(header::RETRY_AFTER, RETRY_AFTER_S.to_string())],
            body,
        )
            .into_response()
    } else {
        (status, body).into_response()
    }
}

async fn ai_blob(
    State(transfer): State<Transfer>,
    UrlPath(name): UrlPath<String>,
    headers: HeaderMap,
) -> Response {
    transfer
        .answer(TransferRoute::AiBlob, &name, &headers)
        .await
}

async fn ai_release(
    State(transfer): State<Transfer>,
    UrlPath(file): UrlPath<String>,
    headers: HeaderMap,
) -> Response {
    match file.strip_suffix(RELEASE_SUFFIX) {
        Some(digest) => {
            transfer
                .answer(TransferRoute::AiRelease, digest, &headers)
                .await
        }
        None => refuse(Refusal::NotFound),
    }
}

async fn software_bundle(
    State(transfer): State<Transfer>,
    UrlPath(name): UrlPath<String>,
    headers: HeaderMap,
) -> Response {
    transfer
        .answer(TransferRoute::SoftwareBundle, &name, &headers)
        .await
}

/// The byte range a request asks for, as `start..end` of a file of `len`
/// bytes. `Ok(None)` serves the whole file; `Err` is unsatisfiable.
fn requested_range(headers: &HeaderMap, etag: &str, len: u64) -> Result<Option<(u64, u64)>, ()> {
    if let Some(if_range) = headers.get(header::IF_RANGE)
        && if_range.as_bytes() != etag.as_bytes()
    {
        return Ok(None);
    }
    let Some(spec) = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("bytes="))
    else {
        return Ok(None);
    };
    let Some((start, end)) = spec.split_once('-') else {
        return Ok(None);
    };
    if spec.contains(',') {
        return Ok(None);
    }
    let parse = |text: &str| text.trim().parse::<u64>().ok();
    let range = match (start.trim().is_empty(), end.trim().is_empty()) {
        (true, false) => match parse(end) {
            Some(0) => return Err(()),
            Some(suffix) => (len.saturating_sub(suffix), len),
            None => return Ok(None),
        },
        (false, _) => {
            let Some(start) = parse(start) else {
                return Ok(None);
            };
            let end = if end.trim().is_empty() {
                len
            } else {
                match parse(end) {
                    Some(last) if last >= start => last.saturating_add(1).min(len),
                    _ => return Ok(None),
                }
            };
            (start, end)
        }
        (true, true) => return Ok(None),
    };
    if range.0 >= len {
        return Err(());
    }
    Ok(Some(range))
}

/// Serves the file `stamp` says was verified, refusing it if the file opened
/// is not that one.
async fn send_file(
    artifact: &Artifact,
    stamp: Stamp,
    headers: &HeaderMap,
    permit: OwnedSemaphorePermit,
) -> io::Result<Response> {
    let mut file = tokio::fs::File::open(&artifact.path).await?;
    if Stamp::of(&file.metadata().await?) != stamp {
        return Err(io::Error::other("the file changed after it was verified"));
    }
    let len = stamp.len;
    let etag = format!("\"{}\"", artifact.sha256);
    let Ok(range) = requested_range(headers, &etag, len) else {
        return Ok((
            StatusCode::RANGE_NOT_SATISFIABLE,
            [(header::CONTENT_RANGE, format!("bytes */{len}"))],
        )
            .into_response());
    };
    let (status, start, end) = match range {
        Some((start, end)) => (StatusCode::PARTIAL_CONTENT, start, end),
        None => (StatusCode::OK, 0, len),
    };
    file.seek(SeekFrom::Start(start)).await?;
    let mut response = Response::new(paced(file.take(end - start), permit));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    let value = |text: String| HeaderValue::try_from(text).expect("ASCII header value");
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(header::ETAG, value(etag));
    headers.insert(header::CONTENT_LENGTH, value((end - start).to_string()));
    if status == StatusCode::PARTIAL_CONTENT {
        headers.insert(
            header::CONTENT_RANGE,
            value(format!("bytes {start}-{}/{len}", end - 1)),
        );
    }
    Ok(response)
}

/// A body that streams `source` while holding a download slot. A task
/// feeds it, so the slot is freed on time even when nothing polls the body:
/// when the download ends, the connection goes, or the reader falls below
/// [`MIN_PROGRESS`] per [`RATE_WINDOW`]. A body cut short is shorter than its
/// `Content-Length`, so the connection closes.
fn paced(source: impl AsyncRead + Unpin + Send + 'static, permit: OwnedSemaphorePermit) -> Body {
    let (mut sink, body) = tokio::io::duplex(CHUNK);
    tokio::spawn(async move {
        let _permit = permit;
        let mut source = source;
        let mut buffer = vec![0u8; CHUNK];
        loop {
            let window = forward(&mut source, &mut sink, &mut buffer);
            match tokio::time::timeout(RATE_WINDOW, window).await {
                Ok(Ok(Forwarded::Window)) => {}
                Ok(Ok(Forwarded::All) | Err(_)) => return,
                Err(_) => {
                    tracing::info!("a download fell below the minimum rate");
                    return;
                }
            }
        }
    });
    Body::from_stream(ReaderStream::new(body))
}

enum Forwarded {
    /// [`MIN_PROGRESS`] bytes, with more to come.
    Window,
    All,
}

async fn forward(
    source: &mut (impl AsyncRead + Unpin),
    sink: &mut (impl AsyncWrite + Unpin),
    buffer: &mut [u8],
) -> io::Result<Forwarded> {
    let mut moved = 0;
    while moved < MIN_PROGRESS {
        let read = source.read(buffer).await?;
        if read == 0 {
            return Ok(Forwarded::All);
        }
        sink.write_all(&buffer[..read]).await?;
        moved += read;
    }
    Ok(Forwarded::Window)
}

/// One connection, holding its share of the connection cap. Its reads and
/// writes fail once it has been idle for [`IDLE_TIMEOUT`].
struct Connection<S> {
    stream: S,
    idle: Pin<Box<tokio::time::Sleep>>,
    _permit: OwnedSemaphorePermit,
}

impl<S> Connection<S> {
    fn new(stream: S, permit: OwnedSemaphorePermit) -> Connection<S> {
        Connection {
            stream,
            idle: Box::pin(tokio::time::sleep(IDLE_TIMEOUT)),
            _permit: permit,
        }
    }

    fn settle<T>(
        &mut self,
        cx: &mut Context<'_>,
        poll: Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        match poll {
            Poll::Ready(result) => {
                let next = tokio::time::Instant::now() + IDLE_TIMEOUT;
                self.idle.as_mut().reset(next);
                Poll::Ready(result)
            }
            Poll::Pending => match self.idle.as_mut().poll(cx) {
                Poll::Ready(()) => Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "transfer connection idle",
                ))),
                Poll::Pending => Poll::Pending,
            },
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Connection<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.stream).poll_read(cx, buf);
        this.settle(cx, poll)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Connection<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.stream).poll_write(cx, buf);
        this.settle(cx, poll)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}

/// Serves one HTTP/1 request on one connection. Without keep-alive, a
/// client that sends a cheap request every few seconds cannot hold a
/// connection past the header timeout.
async fn serve_connection<S>(connection: Connection<S>, router: Router)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let served = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT)
        .keep_alive(false)
        .serve_connection(TokioIo::new(connection), TowerToHyperService::new(router))
        .await;
    if let Err(error) = served {
        tracing::debug!(%error, "transfer connection ended");
    }
}

/// Accepts on `tcp`. Each connection does its handshake and requests on its
/// own task, so a silent client holds up nobody.
async fn serve_one(
    tcp: TcpListener,
    acceptor: TlsAcceptor,
    connections: Arc<Semaphore>,
    router: Router,
) {
    loop {
        let Ok(permit) = Arc::clone(&connections).acquire_owned().await else {
            return;
        };
        let (stream, peer) = match tcp.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                tracing::warn!(%error, "transfer accept failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let acceptor = acceptor.clone();
        let router = router.clone();
        tokio::spawn(async move {
            match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                Ok(Ok(stream)) => serve_connection(Connection::new(stream, permit), router).await,
                Ok(Err(error)) => tracing::info!(%peer, %error, "transfer handshake refused"),
                Err(_) => tracing::info!(%peer, "transfer handshake timed out"),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(header::HeaderName, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(name.clone(), HeaderValue::from_str(value).unwrap());
        }
        map
    }

    #[test]
    fn ranges_resume_from_an_offset_and_respect_if_range() {
        let etag = "\"abc\"";
        let from = headers(&[(header::RANGE, "bytes=10-")]);
        assert_eq!(requested_range(&from, etag, 100), Ok(Some((10, 100))));
        let bounded = headers(&[(header::RANGE, "bytes=10-19")]);
        assert_eq!(requested_range(&bounded, etag, 100), Ok(Some((10, 20))));
        let suffix = headers(&[(header::RANGE, "bytes=-5")]);
        assert_eq!(requested_range(&suffix, etag, 100), Ok(Some((95, 100))));
        let past = headers(&[(header::RANGE, "bytes=100-")]);
        assert_eq!(requested_range(&past, etag, 100), Err(()));
        let changed = headers(&[
            (header::RANGE, "bytes=10-"),
            (header::IF_RANGE, "\"other\""),
        ]);
        assert_eq!(requested_range(&changed, etag, 100), Ok(None));
        let same = headers(&[(header::RANGE, "bytes=10-"), (header::IF_RANGE, etag)]);
        assert_eq!(requested_range(&same, etag, 100), Ok(Some((10, 100))));
        assert_eq!(requested_range(&HeaderMap::new(), etag, 100), Ok(None));
    }

    /// A connection served over an in-memory pipe, and the cap it holds a
    /// share of.
    fn served(router: Router) -> (tokio::io::DuplexStream, Arc<Semaphore>) {
        let cap = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&cap).try_acquire_owned().unwrap();
        let (client, server) = tokio::io::duplex(64 * 1024);
        tokio::spawn(serve_connection(Connection::new(server, permit), router));
        (client, cap)
    }

    fn released(cap: &Semaphore) -> bool {
        cap.available_permits() == 1
    }

    #[tokio::test(start_paused = true)]
    async fn header_drip_is_closed() {
        use tokio::io::AsyncWriteExt as _;
        let (mut client, cap) = served(Router::new().route("/", get(|| async { "ok" })));
        let started = tokio::time::Instant::now();
        let head = b"GET / HTTP/1.1
Host: gcs
X-Pad: "
            .iter()
            .chain([b'a'; 64].iter());
        for byte in head {
            if released(&cap) {
                break;
            }
            let _ = client.write_all(&[*byte]).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        assert!(released(&cap), "a dripped header holds its connection");
        assert!(
            started.elapsed() <= Duration::from_secs(20),
            "closed only after {:?}",
            started.elapsed()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn idle_connection_released_after_60s() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let (_writer, never) = tokio::io::duplex(1);
        let never = Arc::new(Mutex::new(Some(never)));
        let stalls = get(move || {
            let never = never.lock().unwrap().take().unwrap();
            async move { Body::from_stream(ReaderStream::new(never)) }
        });
        let (mut client, cap) = served(Router::new().route("/", stalls));
        client
            .write_all(
                b"GET / HTTP/1.1
Host: gcs

",
            )
            .await
            .unwrap();
        let mut head = [0u8; 12];
        client.read_exact(&mut head).await.unwrap();
        assert_eq!(&head, b"HTTP/1.1 200");
        tokio::time::sleep(Duration::from_secs(59)).await;
        assert!(!released(&cap), "an idle connection lives up to 60 s");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(released(&cap), "an idle connection is released after 60 s");
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_closes_after_one_response() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let (mut client, cap) = served(Router::new().route("/", get(|| async { "ok" })));
        let started = tokio::time::Instant::now();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: gcs\r\n\r\n")
            .await
            .unwrap();
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).await.unwrap();
        assert!(answer.starts_with(b"HTTP/1.1 200"));
        tokio::task::yield_now().await;
        assert!(
            released(&cap),
            "a connection stays open for another request"
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    fn artifact_on_disk(dir: &Path, bytes: &[u8]) -> Artifact {
        let path = dir.join("artifact");
        std::fs::write(&path, bytes).unwrap();
        Artifact {
            route: TransferRoute::AiBlob,
            name: "aa".into(),
            sha256: hex::encode(Sha256::digest(bytes)),
            size: bytes.len() as u64,
            path,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn slow_reader_releases_slot() {
        let dir = tempfile::tempdir().unwrap();
        let artifact = artifact_on_disk(dir.path(), &vec![7u8; 4 * 1024 * 1024]);
        let slots = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&slots).try_acquire_owned().unwrap();
        let stamp = Stamp::of(&std::fs::metadata(&artifact.path).unwrap());
        let response = send_file(&artifact, stamp, &HeaderMap::new(), permit)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(5 * 60)).await;
        assert!(released(&slots), "a download nobody reads keeps its slot");
        drop(response);
    }

    #[tokio::test]
    async fn a_file_replaced_after_verification_is_not_sent() {
        let dir = tempfile::tempdir().unwrap();
        let artifact = artifact_on_disk(dir.path(), b"blob");
        let verified = Stamp::of(&std::fs::metadata(&artifact.path).unwrap());
        let replaced = Stamp {
            modified: verified.modified.map(|at| at - Duration::from_secs(1)),
            ..verified
        };
        let slots = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&slots).try_acquire_owned().unwrap();
        let sent = send_file(&artifact, replaced, &HeaderMap::new(), permit).await;
        assert!(sent.is_err());
        assert!(released(&slots));
    }

    #[test]
    fn bearer_tickets_are_read_case_insensitively() {
        let map = headers(&[(header::AUTHORIZATION, "bearer abc")]);
        assert_eq!(bearer(&map), Some("abc"));
        let basic = headers(&[(header::AUTHORIZATION, "Basic abc")]);
        assert_eq!(bearer(&basic), None);
    }
}
