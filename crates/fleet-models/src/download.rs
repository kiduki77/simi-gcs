//! `GET /models/{sha256}/file`: the model file as uploaded, digest-checked while it streams.

use std::io::{self, Read as _};
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use axum::body::{Body, Bytes};
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use http_body::{Frame, SizeHint};
use sha2::{Digest as _, Sha256};
use simi_http::Actor;
use tokio::sync::{OwnedSemaphorePermit, mpsc, watch};
use tokio::time::Instant;

use crate::error::ModelsError;
use crate::format::ModelFormat;
use crate::seams::{FsEvent, Point};
use crate::settings::fs_event;
use crate::{FleetModels, actor_name, read_model, revoked_at};

/// The producer's read size: per-chunk overhead is noise at LAN speed, and holding one back
/// costs little.
const CHUNK: usize = 256 * 1024;
/// A client that takes no chunk for this long is cut and frees its slot.
const STALL_LIMIT: Duration = Duration::from_secs(60);

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
#[cfg(windows)]
const PLACEHOLDER_ATTRIBUTES: u32 = FILE_ATTRIBUTE_REPARSE_POINT | 0x1000 | 0x4_0000 | 0x40_0000;
#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

/// The path parameter: exactly 64 characters of `[0-9a-f]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelSha256(String);

impl ModelSha256 {
    pub(crate) fn parse(text: &str) -> Option<ModelSha256> {
        (text.len() == 64
            && text
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
        .then(|| ModelSha256(text.to_owned()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// The `Content-Disposition` value for an uploaded name: an ASCII `filename` fallback built
/// from an allowlist and the UTF-8 name in `filename*` (RFC 8187).
pub(crate) fn content_disposition(filename: &str, format: ModelFormat) -> String {
    let mut fallback: String = filename
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._+()- ".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    if fallback.chars().all(|c| c == '.') {
        fallback = format!("model.{}", format.extension());
    }
    let mut encoded = String::new();
    for byte in filename.bytes() {
        if byte.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

/// Length and modified time, read from an open handle.
pub(crate) type FileStamp = (u64, Option<SystemTime>);

pub(crate) fn stamp_of(meta: &std::fs::Metadata) -> FileStamp {
    (meta.len(), meta.modified().ok())
}

#[cfg(windows)]
fn attributes(meta: &std::fs::Metadata) -> u32 {
    use std::os::windows::fs::MetadataExt as _;
    meta.file_attributes()
}

#[cfg(not(windows))]
fn attributes(_: &std::fs::Metadata) -> u32 {
    0
}

/// A symlink, or on Windows any reparse point such as a junction.
pub(crate) fn is_link(meta: &std::fs::Metadata) -> bool {
    meta.file_type().is_symlink() || attributes(meta) & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// Windows reparse, offline or recall attributes: a cloud placeholder or another stub.
#[cfg(windows)]
fn placeholder(meta: &std::fs::Metadata) -> Option<u32> {
    Some(attributes(meta) & PLACEHOLDER_ATTRIBUTES).filter(|found| *found != 0)
}

#[cfg(not(windows))]
fn placeholder(_: &std::fs::Metadata) -> Option<u32> {
    None
}

/// Why a blob cannot be served or copied as it is.
#[derive(Debug)]
pub(crate) enum BlobRefusal {
    Missing,
    NotRegular,
    Placeholder(u32),
    SizeMismatch(FileStamp),
    Io(io::Error),
}

fn refuse_kind(meta: &std::fs::Metadata) -> Option<BlobRefusal> {
    if meta.file_type().is_symlink() {
        return Some(BlobRefusal::NotRegular);
    }
    if let Some(found) = placeholder(meta) {
        return Some(BlobRefusal::Placeholder(found));
    }
    (!meta.is_file()).then_some(BlobRefusal::NotRegular)
}

/// The length of a regular file at `path`; `None` for a link, folder, placeholder or vanished
/// entry.
pub(crate) fn entry_kind(path: &Path) -> io::Result<Option<u64>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if refuse_kind(&meta).is_none() => Ok(Some(meta.len())),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether the blob at `path` would be refused before a byte is read: missing, not a regular
/// file, a placeholder, or of another length than `size`.
pub(crate) fn blob_is_bad(path: &Path, size: u64) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => refuse_kind(&meta).is_some() || meta.len() != size,
        Err(_) => true,
    }
}

/// Opens a blob without following links and without blocking, and checks the handle is a
/// regular file of `size` bytes. Blocking.
pub(crate) fn open_blob(path: &Path, size: u64) -> Result<(std::fs::File, FileStamp), BlobRefusal> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if let Some(refusal) = refuse_kind(&meta) {
                return Err(refusal);
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(BlobRefusal::Missing),
        Err(error) => return Err(BlobRefusal::Io(error)),
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(BlobRefusal::Missing),
        #[cfg(unix)]
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return Err(BlobRefusal::NotRegular);
        }
        Err(error) => return Err(BlobRefusal::Io(error)),
    };
    let meta = file.metadata().map_err(BlobRefusal::Io)?;
    if let Some(refusal) = refuse_kind(&meta) {
        return Err(refusal);
    }
    let stamp = stamp_of(&meta);
    if meta.len() != size {
        return Err(BlobRefusal::SizeMismatch(stamp));
    }
    Ok((file, stamp))
}

/// Reads up to `want` bytes, fewer only at end of file. Blocking.
fn read_up_to(file: &mut std::fs::File, want: usize) -> io::Result<Vec<u8>> {
    let mut buffer = vec![0u8; want];
    let mut filled = 0;
    while filled < want {
        match file.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    buffer.truncate(filled);
    Ok(buffer)
}

/// How a download ended, for the log.
#[derive(Debug, Clone, Copy)]
enum Ended {
    Completed,
    Cut(Cut),
    Cancelled,
}

/// Every cut ends the body with an error frame, never a clean end.
#[derive(Debug, Clone, Copy)]
enum Cut {
    Digest,
    Length,
    Revoked,
    Stalled,
    Stopped,
    StoreError,
}

impl Ended {
    fn word(self) -> &'static str {
        match self {
            Ended::Completed => "completed",
            Ended::Cancelled => "cancelled",
            Ended::Cut(Cut::Digest) => "cut_digest",
            Ended::Cut(Cut::Length) => "cut_length",
            Ended::Cut(Cut::Revoked) => "cut_revoked",
            Ended::Cut(Cut::Stalled) => "cut_stalled",
            Ended::Cut(Cut::Stopped) => "stopped",
            Ended::Cut(Cut::StoreError) => "cut_store_error",
        }
    }
}

/// The response body: the producer's chunks, then a clean end only when the producer marked
/// the download complete. Anything else (a cut, a stop, a panic) ends with an error frame.
struct DownloadBody {
    chunks: mpsc::Receiver<Bytes>,
    complete: Arc<AtomicBool>,
    /// When the client last took a chunk; the producer's stall limit counts from it.
    taken: Arc<std::sync::Mutex<Instant>>,
    remaining: u64,
    ended: bool,
}

impl http_body::Body for DownloadBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        if self.ended {
            return Poll::Ready(None);
        }
        match self.chunks.poll_recv(cx) {
            Poll::Ready(Some(chunk)) => {
                *self
                    .taken
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Instant::now();
                self.remaining = self.remaining.saturating_sub(chunk.len() as u64);
                Poll::Ready(Some(Ok(Frame::data(chunk))))
            }
            Poll::Ready(None) => {
                self.ended = true;
                if self.complete.load(Ordering::SeqCst) {
                    Poll::Ready(None)
                } else {
                    Poll::Ready(Some(Err(io::Error::other("the model download was cut"))))
                }
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

struct Producer {
    models: FleetModels,
    sha256: String,
    size: u64,
    stamp: FileStamp,
    chunks: mpsc::Sender<Bytes>,
    complete: Arc<AtomicBool>,
    taken: Arc<std::sync::Mutex<Instant>>,
    revocations: watch::Receiver<u64>,
    stop: watch::Receiver<bool>,
    sent: u64,
    _slot: OwnedSemaphorePermit,
}

impl Producer {
    async fn run(mut self, file: std::fs::File, actor: String) {
        let ended = self.stream(file).await;
        tracing::info!(
            actor,
            sha256 = self.sha256,
            bytes_sent = self.sent,
            end = ended.word(),
            "model download"
        );
    }

    async fn read(
        &self,
        mut file: std::fs::File,
        want: usize,
    ) -> Result<(std::fs::File, Vec<u8>), Cut> {
        let seams = self.models.inner.seams.clone();
        let sha256 = self.sha256.clone();
        tokio::task::spawn_blocking(move || {
            fs_event(
                &seams,
                FsEvent::BlobRead {
                    sha256: &sha256,
                    len: want,
                },
            )?;
            let bytes = read_up_to(&mut file, want)?;
            Ok::<_, io::Error>((file, bytes))
        })
        .await
        .map_err(|_| Cut::Length)?
        .map_err(|error| {
            tracing::error!(%error, "reading a model blob failed");
            Cut::Length
        })
    }

    async fn revoked(&self) -> Result<bool, Cut> {
        let sha256 = self.sha256.clone();
        self.models
            .inner
            .store
            .read(move |conn| Ok::<_, ModelsError>(revoked_at(conn, &sha256)?.is_some()))
            .await
            .map_err(|_| Cut::StoreError)
    }

    /// Re-reads the revocation when the signal moved since the last look.
    async fn check_signals(&mut self) -> Result<(), Cut> {
        if *self.stop.borrow() {
            return Err(Cut::Stopped);
        }
        if self.revocations.has_changed().unwrap_or(false) {
            self.revocations.borrow_and_update();
            if self.revoked().await? {
                return Err(Cut::Revoked);
            }
        }
        Ok(())
    }

    /// Sends one chunk. The client counts as stalled when it took no chunk in the 60 s after
    /// the last one it took, judged at that deadline, not when this task next runs.
    async fn send(&mut self, chunk: Bytes) -> Result<(), Ended> {
        let taken = Arc::clone(&self.taken);
        let last_taken = || {
            *taken
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        if self.chunks.capacity() == 0 {
            self.models
                .point(Point::DownloadWaiting {
                    sha256: self.sha256.clone(),
                })
                .await;
        }
        loop {
            let last = last_taken();
            let deadline = last + STALL_LIMIT;
            let revoked_maybe = tokio::select! {
                biased;
                _ = self.stop.wait_for(|stopped| *stopped) => return Err(Ended::Cut(Cut::Stopped)),
                changed = self.revocations.changed() => changed.is_ok(),
                () = tokio::time::sleep_until(deadline) => {
                    let now_taken = last_taken();
                    if now_taken <= last || now_taken > deadline {
                        return Err(Ended::Cut(Cut::Stalled));
                    }
                    false
                }
                permit = self.chunks.reserve() => {
                    let Ok(permit) = permit else {
                        return Err(Ended::Cancelled);
                    };
                    self.sent += chunk.len() as u64;
                    permit.send(chunk);
                    return Ok(());
                }
            };
            if revoked_maybe && self.revoked().await.map_err(Ended::Cut)? {
                return Err(Ended::Cut(Cut::Revoked));
            }
        }
    }

    async fn stream(&mut self, file: std::fs::File) -> Ended {
        let mut file = file;
        let mut hasher = Sha256::new();
        let mut read = 0u64;
        let mut held: Option<Bytes> = None;
        while read < self.size {
            let want = usize::try_from((self.size - read).min(CHUNK as u64)).unwrap_or(CHUNK);
            let bytes = match self.read(file, want).await {
                Ok((back, bytes)) => {
                    file = back;
                    bytes
                }
                Err(cut) => return Ended::Cut(cut),
            };
            if bytes.len() < want {
                return Ended::Cut(Cut::Length);
            }
            hasher.update(&bytes);
            read += bytes.len() as u64;
            if let Err(cut) = self.check_signals().await {
                return Ended::Cut(cut);
            }
            if let Some(previous) = held.replace(Bytes::from(bytes))
                && let Err(ended) = self.send(previous).await
            {
                return ended;
            }
        }
        match self.read(file, 1).await {
            Ok((_, extra)) if extra.is_empty() => {}
            _ => return Ended::Cut(Cut::Length),
        }
        if hex::encode(hasher.finalize()) != self.sha256 {
            tracing::error!(
                sha256 = self.sha256,
                "a model blob no longer matches its sha256"
            );
            self.models.mark_corrupt(&self.sha256, self.stamp);
            return Ended::Cut(Cut::Digest);
        }
        self.models
            .point(Point::DownloadFinalCheck {
                sha256: self.sha256.clone(),
            })
            .await;
        match self.revoked().await {
            Ok(false) => {}
            Ok(true) => return Ended::Cut(Cut::Revoked),
            Err(cut) => return Ended::Cut(cut),
        }
        if let Some(last) = held
            && let Err(ended) = self.send(last).await
        {
            return ended;
        }
        self.complete.store(true, Ordering::SeqCst);
        Ended::Completed
    }
}

fn header_text(text: &str) -> HeaderValue {
    HeaderValue::from_str(text).expect("download headers are visible ASCII")
}

/// The A1 headers of a model file response.
fn file_response(sha256: &str, size: u64, disposition: &str, body: Body) -> Response {
    let digest = hex::decode(sha256).expect("a model sha256 is hex");
    let mut response = (StatusCode::OK, body).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    headers.insert(header::CONTENT_DISPOSITION, header_text(disposition));
    headers.insert(header::ETAG, header_text(&format!("\"{sha256}\"")));
    headers.insert(
        "repr-digest",
        header_text(&format!(
            "sha-256=:{}:",
            base64::engine::general_purpose::STANDARD.encode(digest)
        )),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("none"));
    response
}

/// The model's lifecycle at one read: live with its size, file name and format, or why not.
enum Presence {
    Live {
        size: u64,
        filename: String,
        format: ModelFormat,
    },
    Revoked(i64),
    Unknown,
}

impl FleetModels {
    pub(crate) fn mark_corrupt(&self, sha256: &str, stamp: FileStamp) {
        self.inner
            .corrupt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(sha256.to_owned(), stamp);
    }

    pub(crate) fn unmark_corrupt(&self, sha256: &str) {
        self.inner
            .corrupt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(sha256);
    }

    pub(crate) fn is_marked_corrupt(&self, sha256: &str) -> bool {
        self.inner
            .corrupt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(sha256)
    }

    fn marked_with(&self, sha256: &str, stamp: FileStamp) -> bool {
        self.inner
            .corrupt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(sha256)
            .is_some_and(|marked| *marked == stamp)
    }

    async fn download_presence(&self, sha256: &str) -> Result<Presence, ModelsError> {
        let sha = sha256.to_owned();
        self.inner
            .store
            .read(move |conn| {
                let row = read_model(conn, &sha)?;
                let revoked = revoked_at(conn, &sha)?;
                Ok::<_, ModelsError>(match (row, revoked) {
                    (_, Some(revoked_at_ms)) => Presence::Revoked(revoked_at_ms),
                    (Some((model, _)), None) => Presence::Live {
                        size: model.size,
                        filename: model.filename,
                        format: model.format,
                    },
                    (None, None) => Presence::Unknown,
                })
            })
            .await
    }

    async fn serve_download(
        &self,
        actor: &Actor,
        method: &Method,
        sha256: &str,
    ) -> Result<Response, ModelsError> {
        let sha256 = ModelSha256::parse(sha256).ok_or(ModelsError::UnknownModel)?;
        let sha256 = sha256.as_str().to_owned();
        let mut revocations = self.inner.revocations.subscribe();
        revocations.borrow_and_update();
        let stop = self.inner.stop.subscribe();
        self.point(Point::DownloadSubscribed {
            sha256: sha256.clone(),
        })
        .await;
        let (size, filename, format) = match self.download_presence(&sha256).await? {
            Presence::Live {
                size,
                filename,
                format,
            } => (size, filename, format),
            Presence::Revoked(revoked_at_ms) => {
                return Err(ModelsError::ModelRevoked { revoked_at_ms });
            }
            Presence::Unknown => return Err(ModelsError::UnknownModel),
        };
        let located = self.usable_store().await?;
        self.point(Point::DownloadChecked {
            sha256: sha256.clone(),
        })
        .await;
        let slot = if *method == Method::HEAD || size == 0 {
            None
        } else {
            Some(
                Arc::clone(&self.inner.downloads)
                    .try_acquire_owned()
                    .map_err(|_| ModelsError::ModelDownloadsBusy)?,
            )
        };
        let path = self.blob_path_in(&located.root, &sha256);
        let opened = tokio::task::spawn_blocking(move || open_blob(&path, size))
            .await
            .map_err(|_| ModelsError::Storage)?;
        let (file, stamp) = match opened {
            Ok(opened) => opened,
            Err(BlobRefusal::Missing) => {
                return Err(match self.download_presence(&sha256).await? {
                    Presence::Revoked(revoked_at_ms) => ModelsError::ModelRevoked { revoked_at_ms },
                    Presence::Unknown => ModelsError::UnknownModel,
                    Presence::Live { .. } if !self.still_available(&located).await => {
                        FleetModels::unavailable(&located.root)
                    }
                    Presence::Live { .. } => ModelsError::ModelFileMissing,
                });
            }
            Err(BlobRefusal::NotRegular) => {
                return Err(ModelsError::ModelFileCorrupt {
                    reason: "not_a_regular_file",
                });
            }
            Err(BlobRefusal::Placeholder(found)) => {
                tracing::error!(sha256, attributes = found, "a model blob is a placeholder");
                return Err(ModelsError::ModelFileUnreadable {
                    reason: "placeholder",
                });
            }
            Err(BlobRefusal::SizeMismatch(_)) => {
                return Err(ModelsError::ModelFileCorrupt {
                    reason: "size_mismatch",
                });
            }
            Err(BlobRefusal::Io(error)) => {
                tracing::error!(%error, sha256, "opening a model blob failed");
                return Err(if self.still_available(&located).await {
                    ModelsError::Storage
                } else {
                    FleetModels::unavailable(&located.root)
                });
            }
        };
        if self.marked_with(&sha256, stamp) {
            return Err(ModelsError::ModelFileCorrupt {
                reason: "digest_mismatch",
            });
        }
        let disposition = content_disposition(&filename, format);
        if *method == Method::HEAD {
            return Ok(file_response(&sha256, size, &disposition, Body::empty()));
        }
        let Some(slot) = slot else {
            if hex::encode(Sha256::digest([])) != sha256 {
                return Err(ModelsError::ModelFileCorrupt {
                    reason: "digest_mismatch",
                });
            }
            if let Presence::Revoked(revoked_at_ms) = self.download_presence(&sha256).await? {
                return Err(ModelsError::ModelRevoked { revoked_at_ms });
            }
            return Ok(file_response(&sha256, 0, &disposition, Body::empty()));
        };
        let (chunks, receiver) = mpsc::channel(1);
        let complete = Arc::new(AtomicBool::new(false));
        let taken = Arc::new(std::sync::Mutex::new(Instant::now()));
        let producer = Producer {
            models: self.clone(),
            sha256: sha256.clone(),
            size,
            stamp,
            chunks,
            complete: Arc::clone(&complete),
            taken: Arc::clone(&taken),
            revocations,
            stop,
            sent: 0,
            _slot: slot,
        };
        tokio::spawn(producer.run(file, actor_name(actor)));
        let body = Body::new(DownloadBody {
            chunks: receiver,
            complete,
            taken,
            remaining: size,
            ended: false,
        });
        Ok(file_response(&sha256, size, &disposition, body))
    }
}

/// Downloads the model file. `HEAD` answers the headers only.
#[utoipa::path(get, path = "/models/{sha256}/file", params(("sha256" = String, Path)),
    responses((status = 200, description = "The model file as uploaded",
            content_type = "application/octet-stream", body = inline(Vec<u8>)),
        (status = 401, description = "`unauthenticated`"),
        (status = 404, description = "`unknown_model` or `model_file_missing`"),
        (status = 409, description = "`model_revoked`"),
        (status = 500, description = "`model_file_corrupt` or `model_file_unreadable`"),
        (status = 503, description = "`model_downloads_busy` or `model_store_unavailable`")))]
pub(crate) async fn download(
    actor: Actor,
    method: Method,
    State(models): State<FleetModels>,
    UrlPath(sha256): UrlPath<String>,
) -> Response {
    models
        .serve_download(&actor, &method, &sha256)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}

#[cfg(test)]
mod tests;
