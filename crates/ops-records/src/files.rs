//! Sortie file tickets and playback (spec REC-11): a read ticket for one indexed file of a held
//! sortie, a URL that serves that file with byte ranges, and a segment index spliced into a
//! fragmented MP4 so it plays at once.

mod mp4;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, SeekFrom};
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use simi_store::rusqlite::{Connection, OptionalExtension, params};
use simi_store::{Store, StoreError};
use tokio::io::{AsyncRead, AsyncSeekExt, ReadBuf};
use tokio::sync::OnceCell;
use utoipa::{IntoParams, ToSchema};

use crate::RecordsError;
use crate::check::{self, FileProblemKind};
use crate::index::{Archive, SortieFile, SortieKey};
use mp4::Splice;

/// A ticket lives this long from its issue, on the monotonic clock.
const TICKET_TTL: Duration = Duration::from_secs(3600);
/// Live tickets kept; issuing one more evicts the oldest. A photo grid may ticket hundreds of
/// files, and an eviction must not end a video in play.
const LIVE_TICKETS: usize = 4096;
/// Segment index verdicts kept, by content hash.
const VERDICTS: usize = 32;
const READ_CHUNK: usize = 256 * 1024;
const FILE_CSP: &str = "sandbox; default-src 'none'";

/// The ticket book and the segment index verdicts, over the sortie index and the archive.
#[derive(Clone)]
pub struct Files {
    inner: Arc<Inner>,
}

struct Inner {
    index: Store,
    archive: Archive,
    clock: Arc<dyn ops_api::Clock>,
    book: Mutex<Book>,
    verdicts: Mutex<Verdicts>,
    open_readers: Arc<AtomicUsize>,
    sidx_builds: AtomicUsize,
}

impl Files {
    pub fn new(index: Store, archive: Archive, clock: Arc<dyn ops_api::Clock>) -> Files {
        Files {
            inner: Arc::new(Inner {
                index,
                archive,
                clock,
                book: Mutex::new(Book::default()),
                verdicts: Mutex::new(Verdicts::default()),
                open_readers: Arc::new(AtomicUsize::new(0)),
                sidx_builds: AtomicUsize::new(0),
            }),
        }
    }

    /// File bodies alive now. A test hook.
    #[doc(hidden)]
    pub fn open_readers(&self) -> usize {
        self.inner.open_readers.load(Ordering::SeqCst)
    }

    /// Segment index verdicts built so far, a sidx or "none". A test hook.
    #[doc(hidden)]
    pub fn sidx_builds(&self) -> usize {
        self.inner.sidx_builds.load(Ordering::SeqCst)
    }

    fn book(&self) -> std::sync::MutexGuard<'_, Book> {
        self.inner
            .book
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The splice of the content `sha256`, built once per content and kept for [`VERDICTS`]
    /// contents. A read error is not kept.
    async fn verdict(&self, sha256: &str, path: PathBuf) -> Result<Option<Splice>, io::Error> {
        let cell = self
            .inner
            .verdicts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .cell(sha256);
        let verdict = cell
            .get_or_try_init(|| async {
                let built = tokio::task::spawn_blocking(move || {
                    let mut file = std::fs::File::open(path)?;
                    let size = file.metadata()?.len();
                    mp4::segment_index(&mut file, size)
                })
                .await
                .map_err(io::Error::other)??;
                self.inner.sidx_builds.fetch_add(1, Ordering::SeqCst);
                Ok::<_, io::Error>(built)
            })
            .await?;
        Ok(verdict.clone())
    }
}

/// What a ticket may open: one indexed path of one sortie at one content hash.
struct Grant {
    key: SortieKey,
    path: String,
    sha256: String,
    expires: Instant,
}

/// Live grants by the sha256 of their ticket, so the book never holds a ticket itself.
#[derive(Default)]
struct Book {
    grants: HashMap<[u8; 32], (u64, Grant)>,
    by_issue: BTreeMap<u64, [u8; 32]>,
    issued: u64,
}

impl Book {
    fn insert(&mut self, digest: [u8; 32], grant: Grant) {
        while self.grants.len() >= LIVE_TICKETS {
            let Some((_, oldest)) = self.by_issue.pop_first() else {
                break;
            };
            self.grants.remove(&oldest);
        }
        self.issued += 1;
        self.by_issue.insert(self.issued, digest);
        self.grants.insert(digest, (self.issued, grant));
    }

    fn remove(&mut self, digest: &[u8; 32]) {
        if let Some((issued, _)) = self.grants.remove(digest) {
            self.by_issue.remove(&issued);
        }
    }

    /// The live grant of `digest`, which an expired grant leaves the book for.
    fn live(&mut self, digest: &[u8; 32], now: Instant) -> Option<(SortieKey, String, String)> {
        let (_, grant) = self.grants.get(digest)?;
        if now >= grant.expires {
            self.remove(digest);
            return None;
        }
        Some((grant.key.clone(), grant.path.clone(), grant.sha256.clone()))
    }
}

/// Segment index verdicts by content hash, least recently used first.
#[derive(Default)]
struct Verdicts {
    cells: HashMap<String, Arc<OnceCell<Option<Splice>>>>,
    order: VecDeque<String>,
}

impl Verdicts {
    fn cell(&mut self, sha256: &str) -> Arc<OnceCell<Option<Splice>>> {
        if let Some(cell) = self.cells.get(sha256) {
            let cell = Arc::clone(cell);
            self.order.retain(|held| held != sha256);
            self.order.push_back(sha256.to_owned());
            return cell;
        }
        if self.cells.len() >= VERDICTS
            && let Some(oldest) = self.order.pop_front()
        {
            self.cells.remove(&oldest);
        }
        let cell = Arc::new(OnceCell::new());
        self.cells.insert(sha256.to_owned(), Arc::clone(&cell));
        self.order.push_back(sha256.to_owned());
        cell
    }
}

/// A URL that opens one file without a session, until `expires_at_ms`.
#[derive(Debug, Serialize, ToSchema)]
pub struct FileTicket {
    pub url: String,
    pub expires_at_ms: i64,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct FileQuery {
    /// The archived bytes as an attachment, never spliced.
    #[serde(default)]
    pub download: bool,
}

/// How the index holds one path of one sortie.
enum Lookup {
    SortieNotHeld,
    FileNotHeld,
    Held {
        generation: NonZeroU64,
        file: SortieFile,
    },
}

/// One row by primary key, never every file of the sortie.
fn lookup(conn: &Connection, key: &SortieKey, path: &str) -> Result<Lookup, StoreError> {
    let found = conn
        .query_row(
            "SELECT s.generation, f.role, f.sha256, f.bytes FROM sorties s
             LEFT JOIN sortie_files f
                 ON f.device_id = s.device_id AND f.sortie_id = s.sortie_id AND f.path = ?3
             WHERE s.device_id = ?1 AND s.sortie_id = ?2",
            params![key.device.as_str(), key.sortie.as_str(), path],
            |row| {
                let generation: i64 = row.get(0)?;
                let generation = u64::try_from(generation)
                    .ok()
                    .and_then(NonZeroU64::new)
                    .ok_or(simi_store::rusqlite::Error::IntegralValueOutOfRange(
                        0, generation,
                    ))?;
                let file = match row.get::<_, Option<String>>(2)? {
                    None => None,
                    Some(sha256) => {
                        let bytes: i64 = row.get(3)?;
                        Some(SortieFile {
                            path: path.to_owned(),
                            role: row.get(1)?,
                            sha256,
                            bytes: u64::try_from(bytes).map_err(|_| {
                                simi_store::rusqlite::Error::IntegralValueOutOfRange(3, bytes)
                            })?,
                        })
                    }
                };
                Ok((generation, file))
            },
        )
        .optional()?;
    Ok(match found {
        None => Lookup::SortieNotHeld,
        Some((_, None)) => Lookup::FileNotHeld,
        Some((generation, Some(file))) => Lookup::Held { generation, file },
    })
}

impl Files {
    async fn lookup(&self, key: SortieKey, path: String) -> Result<Lookup, RecordsError> {
        self.inner
            .index
            .read(move |conn| lookup(conn, &key, &path))
            .await
            .map_err(|error| {
                tracing::warn!(%error, "sortie index unreadable");
                RecordsError::RecordsUnavailable
            })
    }

    /// The indexed file opened, or why its archived copy cannot be served as indexed.
    async fn open(
        &self,
        key: &SortieKey,
        generation: NonZeroU64,
        file: &SortieFile,
    ) -> Result<(std::fs::File, PathBuf), RecordsError> {
        let dir = self.inner.archive.generation_dir(key, generation);
        let indexed = file.clone();
        let opened = tokio::task::spawn_blocking(move || {
            if let Some(problem) = check::quick_problem(&dir, &indexed) {
                return Err(problem.problem);
            }
            let path = dir.join(&indexed.path);
            match std::fs::File::open(&path) {
                Ok(opened) => Ok((opened, path)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    Err(FileProblemKind::Missing)
                }
                Err(_) => Err(FileProblemKind::Unreadable),
            }
        })
        .await
        .map_err(|_| RecordsError::Storage)?;
        opened.map_err(|problem| RecordsError::SortieFileDamaged {
            path: file.path.clone(),
            problem,
        })
    }
}

fn digest(ticket: &str) -> [u8; 32] {
    Sha256::digest(ticket.as_bytes()).into()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// A read ticket for one file the held sortie indexes. `name` is the indexed path as one segment.
#[utoipa::path(post, path = "/sorties/{device_id}/{sortie_id}/files/{name}/ticket",
    params(("device_id" = String, Path), ("sortie_id" = String, Path), ("name" = String, Path)),
    responses(
        (status = 200, body = FileTicket),
        (status = 404, description = "sortie_not_held, or sortie_file_not_held with path"),
        (status = 409, description = "sortie_file_damaged with path and problem"),
        (status = 503, description = "records_unavailable"),
    ))]
pub(crate) async fn issue_ticket(
    State(files): State<Files>,
    UrlPath((device_id, sortie_id, name)): UrlPath<(String, String, String)>,
) -> Result<Json<FileTicket>, RecordsError> {
    let key = crate::review::key_of(&device_id, &sortie_id)?;
    let (generation, file) = match files.lookup(key.clone(), name.clone()).await? {
        Lookup::SortieNotHeld => return Err(RecordsError::SortieNotHeld),
        Lookup::FileNotHeld => return Err(RecordsError::SortieFileNotHeld { path: name }),
        Lookup::Held { generation, file } => (generation, file),
    };
    drop(files.open(&key, generation, &file).await?);

    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).map_err(|error| {
        tracing::error!(%error, "no file ticket");
        RecordsError::Storage
    })?;
    let ticket = hex(&secret);
    let now = files.inner.clock.now();
    files.book().insert(
        digest(&ticket),
        Grant {
            key,
            path: file.path,
            sha256: file.sha256,
            expires: now.mono + TICKET_TTL,
        },
    );
    let ttl_ms = i64::try_from(TICKET_TTL.as_millis()).unwrap_or(i64::MAX);
    Ok(Json(FileTicket {
        url: format!("/api/ops/v1/files/{ticket}"),
        expires_at_ms: crate::unix_ms(now.wall).saturating_add(ttl_ms),
    }))
}

/// The ticket's file, with byte ranges. Play splices a segment index into a fragmented MP4;
/// `download=true` is the archived file as an attachment.
#[utoipa::path(get, path = "/files/{ticket}",
    params(("ticket" = String, Path), FileQuery),
    responses(
        (status = 200, description = "The file", content_type = "application/octet-stream"),
        (status = 206, description = "One range of the file"),
        (status = 400, description = "bad_request: download is not true or false"),
        (status = 404, description = "unknown_file_ticket"),
        (status = 409, description = "sortie_file_damaged with path and problem"),
        (status = 416, description = "The range is past the end"),
        (status = 503, description = "records_unavailable"),
    ))]
pub(crate) async fn serve_file(
    State(files): State<Files>,
    UrlPath(ticket): UrlPath<String>,
    Query(query): Query<FileQuery>,
    headers: HeaderMap,
) -> Result<Response, RecordsError> {
    let digest = digest(&ticket);
    let now = files.inner.clock.now().mono;
    let Some((key, path, sha256)) = files.book().live(&digest, now) else {
        return Err(RecordsError::UnknownFileTicket);
    };
    let (generation, file) = match files.lookup(key.clone(), path).await? {
        Lookup::Held { generation, file } if file.sha256 == sha256 => (generation, file),
        _ => {
            files.book().remove(&digest);
            return Err(RecordsError::UnknownFileTicket);
        }
    };
    let (opened, disk_path) = files.open(&key, generation, &file).await?;

    let media = Media::of(&file.path);
    let splice = match media {
        Some(Media::Mp4) if !query.download => files
            .verdict(&file.sha256, disk_path)
            .await
            .map_err(|error| {
                tracing::warn!(%error, "sortie video unreadable");
                RecordsError::SortieFileDamaged {
                    path: file.path.clone(),
                    problem: FileProblemKind::Unreadable,
                }
            })?,
        _ => None,
    };
    let (layout, etag) = match splice {
        Some(splice) => (Layout::spliced(splice), format!("\"{}-sidx\"", file.sha256)),
        None => (Layout::original(file.bytes), format!("\"{}\"", file.sha256)),
    };
    let inline = media.is_some() && !query.download;

    let mut response = Response::new(Body::empty());
    let answer = response.headers_mut();
    answer.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    answer.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(match media {
            Some(media) if !query.download => media.content_type(),
            _ => "application/octet-stream",
        }),
    );
    answer.insert(
        header::CONTENT_DISPOSITION,
        visible(&disposition(inline, &file.path)),
    );
    answer.insert(header::ETAG, visible(&etag));
    answer.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    answer.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    answer.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(FILE_CSP),
    );

    let total = layout.total();
    let wanted = match headers.get(header::RANGE) {
        Some(range) if if_range_holds(&headers, &etag) => range
            .to_str()
            .map_or(Wanted::Whole, |range| Wanted::parse(range, total)),
        _ => Wanted::Whole,
    };
    let (status, start, stop) = match wanted {
        Wanted::Whole => (StatusCode::OK, 0, total),
        Wanted::Part { start, last } => {
            answer.insert(
                header::CONTENT_RANGE,
                visible(&format!("bytes {start}-{last}/{total}")),
            );
            (StatusCode::PARTIAL_CONTENT, start, last + 1)
        }
        Wanted::Unsatisfiable => {
            answer.insert(header::CONTENT_RANGE, visible(&format!("bytes */{total}")));
            answer.insert(header::CONTENT_LENGTH, HeaderValue::from(0));
            *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
            return Ok(response);
        }
    };
    answer.insert(header::CONTENT_LENGTH, HeaderValue::from(stop - start));
    *response.status_mut() = status;
    let (seek_to, parts) = layout.cut(start, stop);
    let mut opened = tokio::fs::File::from_std(opened);
    opened
        .seek(SeekFrom::Start(seek_to))
        .await
        .map_err(|_| RecordsError::SortieFileDamaged {
            path: file.path.clone(),
            problem: FileProblemKind::Unreadable,
        })?;
    *response.body_mut() = Body::new(FileBody::new(
        opened,
        parts,
        stop - start,
        Arc::clone(&files.inner.open_readers),
    ));
    Ok(response.into_response())
}

/// Whether `If-Range`, when sent, names the representation served now. Anything else, a date
/// included, asks for the whole of it.
fn if_range_holds(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get(header::IF_RANGE)
        .is_none_or(|sent| sent.as_bytes() == etag.as_bytes())
}

fn visible(text: &str) -> HeaderValue {
    HeaderValue::from_str(text).expect("file headers are visible ASCII")
}

/// The media that may play inline, by extension. Everything else is an attachment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Media {
    Mp4,
    Jpeg,
    Png,
}

impl Media {
    fn of(path: &str) -> Option<Media> {
        let name = path.rsplit('/').next().unwrap_or(path);
        let (_, extension) = name.rsplit_once('.')?;
        [
            ("mp4", Media::Mp4),
            ("jpg", Media::Jpeg),
            ("jpeg", Media::Jpeg),
            ("png", Media::Png),
        ]
        .into_iter()
        .find_map(|(known, media)| extension.eq_ignore_ascii_case(known).then_some(media))
    }

    fn content_type(self) -> &'static str {
        match self {
            Media::Mp4 => "video/mp4",
            Media::Jpeg => "image/jpeg",
            Media::Png => "image/png",
        }
    }
}

/// `inline` or `attachment`, with the last path part as an RFC 5987 `filename*`.
fn disposition(inline: bool, path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    let encoded: String = name
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    let kind = if inline { "inline" } else { "attachment" };
    format!("{kind}; filename*=UTF-8''{encoded}")
}

/// What a `Range` header asks of a representation of `total` bytes. A header this does not
/// read, several ranges included, asks for the whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wanted {
    Whole,
    Part { start: u64, last: u64 },
    Unsatisfiable,
}

impl Wanted {
    fn parse(header: &str, total: u64) -> Wanted {
        let Some(spec) = header
            .trim()
            .get(..6)
            .filter(|unit| unit.eq_ignore_ascii_case("bytes="))
            .and_then(|_| header.trim().get(6..))
        else {
            return Wanted::Whole;
        };
        let Some((first, last)) = spec.trim().split_once('-') else {
            return Wanted::Whole;
        };
        let (first, last) = (first.trim(), last.trim());
        match (number(first), number(last)) {
            (None, Some(suffix)) if first.is_empty() => {
                if suffix == 0 || total == 0 {
                    Wanted::Unsatisfiable
                } else {
                    Wanted::Part {
                        start: total.saturating_sub(suffix),
                        last: total - 1,
                    }
                }
            }
            (Some(start), last_given) if last.is_empty() || last_given.is_some() => {
                let last = last_given.unwrap_or(u64::MAX);
                if last < start {
                    Wanted::Whole
                } else if start >= total {
                    Wanted::Unsatisfiable
                } else {
                    Wanted::Part {
                        start,
                        last: last.min(total - 1),
                    }
                }
            }
            _ => Wanted::Whole,
        }
    }
}

/// Decimal digits, a value past `u64` read as `u64::MAX`. `None` for anything else.
fn number(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(text.parse().unwrap_or(u64::MAX))
}

/// A representation: the file's `[0, insert_at)`, then `inserted`, then the file's
/// `[insert_at, end)`. The original inserts nothing.
struct Layout {
    insert_at: u64,
    inserted: Bytes,
    end: u64,
}

impl Layout {
    fn original(len: u64) -> Layout {
        Layout {
            insert_at: len,
            inserted: Bytes::new(),
            end: len,
        }
    }

    fn spliced(splice: Splice) -> Layout {
        Layout {
            insert_at: splice.insert_at,
            inserted: splice.sidx,
            end: splice.end,
        }
    }

    fn total(&self) -> u64 {
        self.end + self.inserted.len() as u64
    }

    /// The file offset to read from and the parts of `[start, stop)`. File parts read on from
    /// where the one before stopped, so the file needs one seek.
    fn cut(&self, start: u64, stop: u64) -> (u64, Vec<Part>) {
        let inserted = self.inserted.len() as u64;
        let seam = self.insert_at + inserted;
        let mut parts = Vec::with_capacity(3);
        if start < self.insert_at {
            parts.push(Part::File(stop.min(self.insert_at) - start));
        }
        let (low, high) = (start.max(self.insert_at), stop.min(seam));
        if low < high {
            let at = |offset: u64| usize::try_from(offset - self.insert_at).unwrap_or(usize::MAX);
            parts.push(Part::Bytes(self.inserted.slice(at(low)..at(high))));
        }
        if stop > seam {
            parts.push(Part::File(stop - start.max(seam)));
        }
        let seek_to = if start < self.insert_at {
            start
        } else {
            start.max(seam) - inserted
        };
        (seek_to, parts)
    }
}

enum Part {
    /// This many bytes of the file, from where the last file part stopped.
    File(u64),
    Bytes(Bytes),
}

/// One file open for a body. Dropping it closes the file and counts it out of `open_readers`.
struct OpenFile {
    file: tokio::fs::File,
    open_readers: Arc<AtomicUsize>,
}

impl Drop for OpenFile {
    fn drop(&mut self) {
        self.open_readers.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The response body. It owns the file and reads it only when polled, so a client that goes
/// away drops the body and the file with it (#577); no task reads on.
struct FileBody {
    open: Option<OpenFile>,
    parts: VecDeque<Part>,
    remaining: u64,
    buffer: Vec<u8>,
}

impl FileBody {
    fn new(
        file: tokio::fs::File,
        parts: Vec<Part>,
        len: u64,
        open_readers: Arc<AtomicUsize>,
    ) -> FileBody {
        open_readers.fetch_add(1, Ordering::SeqCst);
        FileBody {
            open: Some(OpenFile { file, open_readers }),
            parts: parts.into(),
            remaining: len,
            buffer: Vec::new(),
        }
    }
}

impl http_body::Body for FileBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, io::Error>>> {
        let this = self.get_mut();
        loop {
            match this.parts.front_mut() {
                None => {
                    this.open = None;
                    return Poll::Ready(None);
                }
                Some(Part::Bytes(bytes)) => {
                    let bytes = std::mem::take(bytes);
                    this.parts.pop_front();
                    if bytes.is_empty() {
                        continue;
                    }
                    this.remaining -= bytes.len() as u64;
                    return Poll::Ready(Some(Ok(http_body::Frame::data(bytes))));
                }
                Some(Part::File(0)) => {
                    this.parts.pop_front();
                }
                Some(Part::File(left)) => {
                    let Some(open) = this.open.as_mut() else {
                        return Poll::Ready(Some(Err(io::Error::other("the file is closed"))));
                    };
                    let want =
                        usize::try_from(*left).map_or(READ_CHUNK, |left| left.min(READ_CHUNK));
                    this.buffer.resize(want, 0);
                    let mut read = ReadBuf::new(&mut this.buffer[..want]);
                    match Pin::new(&mut open.file).poll_read(cx, &mut read) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Err(error)) => {
                            this.open = None;
                            return Poll::Ready(Some(Err(error)));
                        }
                        Poll::Ready(Ok(())) => {}
                    }
                    let filled = read.filled().len();
                    if filled == 0 {
                        this.open = None;
                        return Poll::Ready(Some(Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "the file ended before its indexed size",
                        ))));
                    }
                    let chunk = Bytes::copy_from_slice(read.filled());
                    *left -= filled as u64;
                    this.remaining -= filled as u64;
                    return Poll::Ready(Some(Ok(http_body::Frame::data(chunk))));
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> http_body::SizeHint {
        http_body::SizeHint::with_exact(self.remaining)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_read_as_rfc_9110_says() {
        let cases = [
            ("bytes=0-0", Wanted::Part { start: 0, last: 0 }),
            ("bytes=5-", Wanted::Part { start: 5, last: 9 }),
            ("bytes=-3", Wanted::Part { start: 7, last: 9 }),
            ("bytes=-30", Wanted::Part { start: 0, last: 9 }),
            ("BYTES=2-4", Wanted::Part { start: 2, last: 4 }),
            (" bytes= 2 - 4 ", Wanted::Part { start: 2, last: 4 }),
            (
                "bytes=3-99999999999999999999999",
                Wanted::Part { start: 3, last: 9 },
            ),
            ("bytes=10-", Wanted::Unsatisfiable),
            ("bytes=-0", Wanted::Unsatisfiable),
            ("bytes=4-2", Wanted::Whole),
            ("bytes=-", Wanted::Whole),
            ("bytes=a-2", Wanted::Whole),
            ("bytes=0-1,4-5", Wanted::Whole),
            ("items=0-1", Wanted::Whole),
            ("bytes=+1-2", Wanted::Whole),
            ("", Wanted::Whole),
        ];
        for (header, wanted) in cases {
            assert_eq!(Wanted::parse(header, 10), wanted, "{header:?}");
        }
        assert_eq!(Wanted::parse("bytes=0-", 0), Wanted::Unsatisfiable);
        assert_eq!(Wanted::parse("bytes=-1", 0), Wanted::Unsatisfiable);
    }

    fn file_lengths(parts: &[Part]) -> Vec<String> {
        parts
            .iter()
            .map(|part| match part {
                Part::File(len) => format!("file {len}"),
                Part::Bytes(bytes) => format!("bytes {:?}", bytes.as_ref()),
            })
            .collect()
    }

    #[test]
    fn a_cut_maps_onto_the_file_and_the_inserted_bytes() {
        let spliced = Layout {
            insert_at: 4,
            inserted: Bytes::from_static(b"XYZ"),
            end: 10,
        };
        assert_eq!(spliced.total(), 13);
        let (seek, parts) = spliced.cut(0, 13);
        assert_eq!(seek, 0);
        assert_eq!(
            file_lengths(&parts),
            ["file 4", "bytes [88, 89, 90]", "file 6"]
        );
        let (seek, parts) = spliced.cut(5, 6);
        assert_eq!(
            seek, 4,
            "inside the inserted bytes, the file waits at the seam"
        );
        assert_eq!(file_lengths(&parts), ["bytes [89]"]);
        let (seek, parts) = spliced.cut(8, 13);
        assert_eq!(seek, 5);
        assert_eq!(file_lengths(&parts), ["file 5"]);
        let (seek, parts) = spliced.cut(2, 9);
        assert_eq!(seek, 2);
        assert_eq!(
            file_lengths(&parts),
            ["file 2", "bytes [88, 89, 90]", "file 2"]
        );
        let original = Layout::original(10);
        let (seek, parts) = original.cut(3, 7);
        assert_eq!(seek, 3);
        assert_eq!(file_lengths(&parts), ["file 4"]);
    }

    #[test]
    fn only_listed_extensions_play_inline() {
        assert_eq!(Media::of("captures/a.JpEg"), Some(Media::Jpeg));
        assert_eq!(Media::of("video.mp4/notes"), None);
        assert_eq!(Media::of("archive.mp4.zip"), None);
        assert_eq!(Media::of(".png"), Some(Media::Png));
        assert_eq!(Media::of("mp4"), None);
    }

    #[test]
    fn the_file_name_is_rfc_5987_encoded() {
        assert_eq!(
            disposition(false, "a/b c\"d;e.jpg"),
            "attachment; filename*=UTF-8''b%20c%22d%3Be.jpg"
        );
        assert_eq!(disposition(true, "v.mp4"), "inline; filename*=UTF-8''v.mp4");
    }

    #[test]
    fn the_book_evicts_the_oldest_and_forgets_expired_grants() {
        let key = SortieKey {
            device: crate::index::DeviceId::parse("dx-0123456789ABCDEF").unwrap(),
            sortie: crate::index::SortieId::parse("3-20261208T101500Z").unwrap(),
        };
        let now = Instant::now();
        let grant = |expires| Grant {
            key: key.clone(),
            path: "a.jpg".to_owned(),
            sha256: "0".repeat(64),
            expires,
        };
        let mut book = Book::default();
        let id = |n: usize| {
            let mut id = [0u8; 32];
            id[..8].copy_from_slice(&(n as u64).to_be_bytes());
            id
        };
        for n in 0..=LIVE_TICKETS {
            book.insert(id(n), grant(now + TICKET_TTL));
        }
        assert_eq!(book.grants.len(), LIVE_TICKETS);
        assert!(book.live(&id(0), now).is_none(), "the oldest was evicted");
        assert!(book.live(&id(1), now).is_some());
        assert!(book.live(&id(LIVE_TICKETS), now).is_some());
        assert!(book.live(&id(1), now + TICKET_TTL).is_none(), "expired");
        assert!(
            !book.grants.contains_key(&id(1)),
            "an expired grant leaves the book"
        );
        assert_eq!(book.by_issue.len(), book.grants.len());
    }
}
