//! Sortie file download and playback (spec REC-11, G6-06 rows F1-F15):
//! `POST /sorties/{device_id}/{sortie_id}/files/{name}/ticket` and `GET /files/{ticket}`.

mod support;

use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::Response;
use http_body_util::BodyExt;
use ops_records::index::{ArchiveState, SortieIndexRow};
use serde_json::{Value, json};
use simi_http::{AssistantClass, Role};
use support::*;
use tower::ServiceExt;

const PHOTO_PATH: &str = "captures/00001.jpg";
const TTL: Duration = Duration::from_secs(3600);
const CSP: &str = "sandbox; default-src 'none'";

/// One answer of the file routes, its body read to the end.
struct Got {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Got {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(|value| value.to_str().unwrap())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|_| {
            panic!(
                "{} answered a body that is not JSON: {}",
                self.status,
                String::from_utf8_lossy(&self.body)
            )
        })
    }

    /// `N` of `Content-Range: bytes a-b/N`.
    fn range_total(&self) -> u64 {
        let range = self.header("content-range").expect("a Content-Range");
        range.rsplit('/').next().unwrap().parse().unwrap()
    }

    fn assert_refused(&self, status: StatusCode, code: &str, what: &str) {
        assert_eq!(
            self.status,
            status,
            "{what}: {:?}",
            String::from_utf8_lossy(&self.body)
        );
        assert_eq!(self.json()["code"], code, "{what}");
    }
}

/// `uri` as given, so a ticket URL is sent exactly as the GCS wrote it.
async fn respond(gcs: &Gcs, method: &str, uri: &str, headers: &[(&str, &str)]) -> Response {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    gcs.router
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn fetch(gcs: &Gcs, method: &str, uri: &str, headers: &[(&str, &str)]) -> Got {
    let response = respond(gcs, method, uri, headers).await;
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), 64 << 20)
        .await
        .unwrap()
        .to_vec();
    Got {
        status,
        headers,
        body,
    }
}

async fn get(gcs: &Gcs, url: &str) -> Got {
    fetch(gcs, "GET", url, &[]).await
}

async fn ranged(gcs: &Gcs, url: &str, range: &str) -> Got {
    fetch(gcs, "GET", url, &[("range", range)]).await
}

/// `name` as one path segment: every byte but the unreserved ones percent-encoded, `/` included.
fn segment(name: &str) -> String {
    name.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn ticket_uri(sortie: &str, name: &str) -> String {
    format!(
        "{PREFIX}/sorties/{DEVICE}/{sortie}/files/{}/ticket",
        segment(name)
    )
}

async fn issue(gcs: &Gcs, sortie: &str, name: &str) -> Got {
    fetch(gcs, "POST", &ticket_uri(sortie, name), &[]).await
}

/// The URL of a ticket for a file the test holds.
async fn ticket(gcs: &Gcs, sortie: &str, name: &str) -> String {
    let issued = issue(gcs, sortie, name).await;
    assert_eq!(
        issued.status,
        StatusCode::OK,
        "ticket for {sortie} {name}: {:?}",
        String::from_utf8_lossy(&issued.body)
    );
    issued.json()["url"].as_str().unwrap().to_owned()
}

fn numbered(len: usize) -> Vec<u8> {
    (0..len).map(|n| u8::try_from(n % 251).unwrap()).collect()
}

const TIMESCALE: u32 = 90_000;

fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let size = u32::try_from(8 + body.len()).unwrap();
    [&size.to_be_bytes()[..], kind, body].concat()
}

fn be32(values: &[u32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_be_bytes())
        .collect()
}

fn ftyp() -> Vec<u8> {
    mp4_box(b"ftyp", b"isom\0\0\0\0")
}

/// A `moov` of `tracks` tracks, each at [`TIMESCALE`].
fn moov(tracks: usize) -> Vec<u8> {
    let mdhd = mp4_box(
        b"mdhd",
        &[be32(&[0, 0, 0, TIMESCALE, 0]), vec![0; 4]].concat(),
    );
    let trak = mp4_box(
        b"trak",
        &[mp4_box(b"tkhd", &[0; 84]), mp4_box(b"mdia", &mdhd)].concat(),
    );
    mp4_box(
        b"moov",
        &[mp4_box(b"mvhd", &[0; 100]), trak.repeat(tracks)].concat(),
    )
}

/// One `moof` of track 1 starting at `start`, with one sample per duration, `padding` bytes of
/// `free` inside it, then its `mdat`.
fn padded_fragment(start: u64, durations: &[u32], payload: &[u8], padding: usize) -> Vec<u8> {
    let tfhd = mp4_box(b"tfhd", &be32(&[0x02_0000, 1]));
    let tfdt = mp4_box(
        b"tfdt",
        &[&(1u32 << 24).to_be_bytes()[..], &start.to_be_bytes()].concat(),
    );
    let count = u32::try_from(durations.len()).unwrap();
    let samples: Vec<u8> = durations
        .iter()
        .flat_map(|duration| be32(&[*duration, 10]))
        .collect();
    let trun = mp4_box(b"trun", &[be32(&[0x305, count, 0, 0]), samples].concat());
    let mut moof = [
        mp4_box(b"mfhd", &[0; 8]),
        mp4_box(b"traf", &[tfhd, tfdt, trun].concat()),
    ]
    .concat();
    if padding > 0 {
        moof.extend(mp4_box(b"free", &vec![0; padding]));
    }
    [mp4_box(b"moof", &moof), mp4_box(b"mdat", payload)].concat()
}

fn fragment(start: u64, durations: &[u32], payload: &[u8]) -> Vec<u8> {
    padded_fragment(start, durations, payload, 0)
}

/// The old test's vehicle recording: one track at 90 000, three fragments of 30, 20 and 10
/// samples of 3000 each, and a trailing `mfra`.
struct Recording {
    head: Vec<u8>,
    fragments: Vec<Vec<u8>>,
    tail: Vec<u8>,
}

impl Recording {
    fn new() -> Recording {
        Recording {
            head: [ftyp(), moov(1)].concat(),
            fragments: vec![
                fragment(0, &[3000; 30], &[b'a'; 500]),
                fragment(90_000, &[3000; 20], &[b'b'; 300]),
                fragment(150_000, &[3000; 10], &[b'c'; 700]),
            ],
            tail: mp4_box(b"mfra", &[0; 20]),
        }
    }

    /// The archived file, as the vehicle wrote it.
    fn original(&self) -> Vec<u8> {
        [
            self.head.clone(),
            self.fragments.concat(),
            self.tail.clone(),
        ]
        .concat()
    }

    /// The segment index the old test pins: version 1, track 1, timescale 90 000, earliest 0,
    /// first offset 0, three references of (fragment length, 90 000 / 60 000 / 30 000,
    /// `0x90000000`).
    fn sidx(&self) -> Vec<u8> {
        let mut body = be32(&[1 << 24, 1, TIMESCALE]);
        body.extend(0u64.to_be_bytes());
        body.extend(0u64.to_be_bytes());
        body.extend(0u16.to_be_bytes());
        body.extend(3u16.to_be_bytes());
        for (fragment, duration) in self.fragments.iter().zip([90_000, 60_000, 30_000]) {
            let len = u32::try_from(fragment.len()).unwrap();
            body.extend(be32(&[len, duration, 0x9000_0000]));
        }
        mp4_box(b"sidx", &body)
    }

    /// What play serves: the head, the segment index, the fragments, and no `mfra`.
    fn spliced(&self) -> Vec<u8> {
        [self.head.clone(), self.sidx(), self.fragments.concat()].concat()
    }
}

#[tokio::test]
async fn range_request_partial_content() {
    let gcs = gcs().await;
    let photo = numbered(1000);
    gcs.hold(S1, 1, &[(PHOTO_PATH, &photo)]).await;
    let url = ticket(&gcs, S1, PHOTO_PATH).await;

    for (range, start, end) in [
        ("bytes=100-199", 100, 199),
        ("bytes=-7", 993, 999),
        ("bytes=995-", 995, 999),
        ("bytes=990-5000", 990, 999),
    ] {
        let got = ranged(&gcs, &url, range).await;
        assert_eq!(got.status, StatusCode::PARTIAL_CONTENT, "{range}");
        assert_eq!(got.body, photo[start..=end], "{range}");
        assert_eq!(
            got.header("content-range"),
            Some(format!("bytes {start}-{end}/1000").as_str()),
            "{range}"
        );
        assert_eq!(
            got.header("content-length"),
            Some((end - start + 1).to_string().as_str()),
            "{range}"
        );
        assert_eq!(got.header("accept-ranges"), Some("bytes"), "{range}");
    }

    let whole = get(&gcs, &url).await;
    assert_eq!(whole.status, StatusCode::OK);
    assert_eq!(whole.body, photo);
    assert_eq!(whole.header("content-length"), Some("1000"));
    assert_eq!(whole.header("accept-ranges"), Some("bytes"));
    assert_eq!(
        whole.header("content-range"),
        None,
        "a whole answer has no range"
    );
}

#[tokio::test]
async fn unsatisfiable_range_is_416() {
    let gcs = gcs().await;
    let photo = numbered(1000);
    gcs.hold(S1, 1, &[(PHOTO_PATH, &photo)]).await;
    let url = ticket(&gcs, S1, PHOTO_PATH).await;

    let past = ranged(&gcs, &url, "bytes=1000-").await;
    assert_eq!(past.status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(past.header("content-range"), Some("bytes */1000"));
    assert_eq!(
        past.json(),
        json!({"code": "request_failed", "status": 416, "params": {}}),
        "a 416 carries the error envelope, no bytes of the file"
    );

    for range in ["bytes=x-", "bytes=0-1,5-6"] {
        let whole = ranged(&gcs, &url, range).await;
        assert_eq!(whole.status, StatusCode::OK, "{range} is served whole");
        assert_eq!(whole.body, photo, "{range}");
    }
}

#[tokio::test]
async fn fragmented_mp4_plays_with_segment_index() {
    let gcs = gcs().await;
    let recording = Recording::new();
    let original = recording.original();
    gcs.hold(S1, 1, &[("video.mp4", &original)]).await;
    gcs.hold(S2, 1, &[("VIDEO.MP4", &original)]).await;
    let spliced = recording.spliced();
    let sidx = recording.sidx();
    assert_eq!(sidx.len(), 76, "a sidx of three references");
    let url = ticket(&gcs, S1, "video.mp4").await;

    let whole = get(&gcs, &url).await;
    assert_eq!(whole.status, StatusCode::OK);
    assert_eq!(
        whole.body, spliced,
        "head, sidx, fragments, and no mfra (#619)"
    );
    assert_eq!(whole.header("content-type"), Some("video/mp4"));
    assert_eq!(whole.header("accept-ranges"), Some("bytes"));
    assert_eq!(
        whole.header("content-length"),
        Some(spliced.len().to_string().as_str())
    );
    assert_eq!(
        whole.header("etag"),
        Some(format!("\"{}-sidx\"", sha_hex(&original)).as_str()),
        "a spliced body never carries the file's own ETag"
    );

    let (low, high) = (
        recording.head.len() - 5,
        recording.head.len() + sidx.len() + 9,
    );
    let across = ranged(&gcs, &url, &format!("bytes={low}-{high}")).await;
    assert_eq!(across.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        across.body,
        spliced[low..=high],
        "a range over head, sidx and the first fragment"
    );
    assert_eq!(
        across.header("content-range"),
        Some(format!("bytes {low}-{high}/{}", spliced.len()).as_str())
    );

    let upper = ticket(&gcs, S2, "VIDEO.MP4").await;
    let upper = get(&gcs, &upper).await;
    assert_eq!(upper.status, StatusCode::OK);
    assert_eq!(
        upper.body, spliced,
        "an upper-case extension still gets the segment index"
    );
    assert_eq!(upper.header("content-type"), Some("video/mp4"));
}

#[tokio::test]
async fn other_mp4_is_served_as_is() {
    let gcs = gcs().await;
    let recording = Recording::new();
    let head = recording.head.clone();
    let fragments = &recording.fragments;
    let last = &fragments[2];
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "plain.mp4",
            [ftyp(), moov(1), mp4_box(b"mdat", &[b'x'; 100])].concat(),
        ),
        (
            "two-tracks.mp4",
            [ftyp(), moov(2), fragment(0, &[3000], b"a")].concat(),
        ),
        ("garbage.mp4", b"0123456789".repeat(100)),
        (
            "indexed.mp4",
            [head.clone(), recording.sidx(), fragments.concat()].concat(),
        ),
        (
            "moov-late.mp4",
            [ftyp(), fragments[0].clone(), moov(1), fragments[1].clone()].concat(),
        ),
        (
            "big-moof.mp4",
            [
                head.clone(),
                padded_fragment(0, &[3000], b"a", (4 << 20) + 1),
            ]
            .concat(),
        ),
        (
            "torn.mp4",
            [
                head.clone(),
                fragments[0].clone(),
                fragments[1].clone(),
                last[..last.len() - 200].to_vec(),
            ]
            .concat(),
        ),
    ];
    let held: Vec<(&str, &[u8])> = cases
        .iter()
        .map(|(name, bytes)| (*name, bytes.as_slice()))
        .collect();
    gcs.hold(S1, 1, &held).await;

    for (name, bytes) in &cases {
        let url = ticket(&gcs, S1, name).await;
        let got = get(&gcs, &url).await;
        assert_eq!(got.status, StatusCode::OK, "{name}");
        assert_eq!(
            sha_hex(&got.body),
            sha_hex(bytes),
            "{name} is served as archived"
        );
        assert_eq!(got.header("content-type"), Some("video/mp4"), "{name}");
    }
}

#[tokio::test]
async fn download_is_the_original() {
    let gcs = gcs().await;
    let original = Recording::new().original();
    let photo = numbered(300);
    let photo_path = "captures/사진 01.jpg";
    gcs.hold(S1, 1, &[("video.mp4", &original), (photo_path, &photo)])
        .await;

    for (name, bytes, disposition) in [
        (
            "video.mp4",
            &original,
            "attachment; filename*=UTF-8''video.mp4",
        ),
        (
            photo_path,
            &photo,
            "attachment; filename*=UTF-8''%EC%82%AC%EC%A7%84%2001.jpg",
        ),
    ] {
        let url = ticket(&gcs, S1, name).await;
        let got = get(&gcs, &format!("{url}?download=true")).await;
        assert_eq!(got.status, StatusCode::OK, "{name}");
        assert_eq!(
            sha_hex(&got.body),
            sha_hex(bytes),
            "{name}: the download is the archived file, never spliced"
        );
        assert_eq!(
            got.header("etag"),
            Some(format!("\"{}\"", sha_hex(bytes)).as_str()),
            "{name}"
        );
        assert_eq!(
            got.header("content-disposition"),
            Some(disposition),
            "{name}"
        );
    }
}

#[tokio::test]
async fn ticket_expires() {
    let gcs = gcs().await;
    gcs.hold(S1, 1, &[(PHOTO_PATH, PHOTO)]).await;
    let issued_at = gcs.clock.wall_ms();
    let issued = issue(&gcs, S1, PHOTO_PATH).await;
    assert_eq!(issued.status, StatusCode::OK);
    let issued = issued.json();
    assert_eq!(issued["expires_at_ms"], issued_at + 3_600_000);
    let url = issued["url"].as_str().unwrap().to_owned();
    let token = url.rsplit('/').next().unwrap().to_owned();
    let upper = token.to_ascii_uppercase();
    assert_ne!(upper, token, "the ticket has a hex letter to raise");

    let mut lookalikes = Vec::new();
    for (what, uri) in [
        (
            "an unknown ticket",
            format!("{PREFIX}/files/{}", "0123456789abcdef".repeat(4)),
        ),
        (
            "63 characters of the ticket",
            format!("{PREFIX}/files/{}", &token[..63]),
        ),
        (
            "the ticket in upper case",
            format!("{PREFIX}/files/{upper}"),
        ),
    ] {
        let got = get(&gcs, &uri).await;
        got.assert_refused(StatusCode::NOT_FOUND, "unknown_file_ticket", what);
        lookalikes.push((what, got));
    }

    gcs.clock.advance(TTL - Duration::from_secs(1));
    let alive = get(&gcs, &url).await;
    assert_eq!(alive.status, StatusCode::OK, "alive at issue + 3599 s");
    assert_eq!(alive.body, PHOTO);

    gcs.clock.advance(Duration::from_secs(1));
    let expired = get(&gcs, &url).await;
    expired.assert_refused(
        StatusCode::NOT_FOUND,
        "unknown_file_ticket",
        "expired at issue + 3600 s",
    );
    for (what, got) in lookalikes {
        assert_eq!(
            got.body, expired.body,
            "{what} answers as an expired ticket does"
        );
    }
}

#[tokio::test]
async fn ticket_opens_one_indexed_file() {
    let gcs = gcs().await;
    let photo_a = b"photo of sortie A".to_vec();
    let video_b = b"video of sortie B".to_vec();
    gcs.hold(S1, 1, &[(PHOTO_PATH, &photo_a)]).await;
    gcs.hold(S2, 1, &[("video.mp4", &video_b)]).await;

    let a = ticket(&gcs, S1, PHOTO_PATH).await;
    let b = ticket(&gcs, S2, "video.mp4").await;
    assert_ne!(a, b);
    assert_eq!(get(&gcs, &a).await.body, photo_a, "A's URL serves A's file");
    assert_eq!(get(&gcs, &b).await.body, video_b, "B's URL serves B's file");

    assert!(
        gcs.dir.path().join("gcs.db").exists(),
        "the traversal below names a real file"
    );
    for (sortie, name, what) in [
        (S1, "../../gcs.db", "a parent path"),
        (S1, "../../../../gcs.db", "the store, four levels up"),
        (S2, "VIDEO.MP4", "another case of an indexed path"),
        (S1, "video.mp4", "a path another sortie indexes"),
        (S1, "captures/00002.jpg", "a path no sortie indexes"),
    ] {
        let refused = issue(&gcs, sortie, name).await;
        refused.assert_refused(StatusCode::NOT_FOUND, "sortie_file_not_held", what);
        assert_eq!(refused.json()["params"], json!({"path": name}), "{what}");
    }
    issue(&gcs, S3, PHOTO_PATH).await.assert_refused(
        StatusCode::NOT_FOUND,
        "sortie_not_held",
        "a sortie the archive does not hold",
    );
}

#[tokio::test]
async fn ticket_needs_a_session_but_the_url_does_not() {
    let gcs = gcs().await;
    gcs.hold(S1, 1, &[(PHOTO_PATH, PHOTO)]).await;
    for (method, path) in [
        (
            "POST",
            "/sorties/{device_id}/{sortie_id}/files/{name}/ticket",
        ),
        ("GET", "/files/{ticket}"),
    ] {
        assert_eq!(
            gcs.assistant_class(method, path),
            AssistantClass::Forbidden,
            "{method} {path}"
        );
    }

    gcs.sign_out();
    let refused = issue(&gcs, S1, PHOTO_PATH).await;
    assert_eq!(
        refused.status,
        StatusCode::UNAUTHORIZED,
        "no session, no ticket"
    );

    gcs.sign_in();
    gcs.act_as(Role::Operator);
    let secret = "session-secret-7f3a";
    let cookie = format!("simi_session={secret}");
    let issued = fetch(
        &gcs,
        "POST",
        &ticket_uri(S1, PHOTO_PATH),
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert_eq!(issued.status, StatusCode::OK, "operators may");
    let issued = issued.json();
    let fields: Vec<&String> = issued.as_object().unwrap().keys().collect();
    assert_eq!(fields, ["expires_at_ms", "url"]);
    let url = issued["url"].as_str().unwrap();
    let token = url
        .strip_prefix("/api/ops/v1/files/")
        .unwrap_or_else(|| panic!("{url}"));
    assert_eq!(token.len(), 64, "{url}");
    assert!(
        token
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "{url}"
    );
    assert!(!url.contains(secret), "{url} holds no session value");

    gcs.sign_out();
    let got = get(&gcs, url).await;
    assert_eq!(got.status, StatusCode::OK, "the URL alone opens the file");
    assert_eq!(got.body, PHOTO);
}

#[tokio::test]
async fn ticket_follows_the_indexed_file() {
    let gcs = gcs().await;
    let first = b"first bytes of the photo".to_vec();
    let other = b"other bytes with another sha".to_vec();

    let s2 = gcs.hold(S2, 1, &[(PHOTO_PATH, &first)]).await;
    let replaced = ticket(&gcs, S2, PHOTO_PATH).await;
    assert_eq!(get(&gcs, &replaced).await.body, first);
    gcs.hold(S2, 2, &[(PHOTO_PATH, &other)]).await;
    assert!(gcs.generation_dir(&s2, 1).join(PHOTO_PATH).exists());
    get(&gcs, &replaced).await.assert_refused(
        StatusCode::NOT_FOUND,
        "unknown_file_ticket",
        "(b) a new generation holds another sha256 at the path",
    );

    let s3 = gcs.hold(S3, 1, &[(PHOTO_PATH, &first)]).await;
    let same = ticket(&gcs, S3, PHOTO_PATH).await;
    gcs.hold(S3, 2, &[(PHOTO_PATH, &first)]).await;
    std::fs::remove_dir_all(gcs.generation_dir(&s3, 1)).unwrap();
    let moved = get(&gcs, &same).await;
    assert_eq!(
        moved.status,
        StatusCode::OK,
        "(c) the same sha256 in a new generation"
    );
    assert_eq!(moved.body, first, "(c) read from the new generation");

    let s1 = gcs.hold(S1, 1, &[(PHOTO_PATH, &first)]).await;
    let deleted = ticket(&gcs, S1, PHOTO_PATH).await;
    assert_eq!(get(&gcs, &deleted).await.body, first);
    gcs.write_files(&s1, 2, &[(PHOTO_PATH, &first)]);
    let (status, answer) = gcs.delete(S1, json!({"reason": "시험 비행"})).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    get(&gcs, &deleted).await.assert_refused(
        StatusCode::NOT_FOUND,
        "unknown_file_ticket",
        "(a) the sortie was deleted",
    );
    gcs.hold(S1, 2, &[(PHOTO_PATH, &first)]).await;
    let fresh = ticket(&gcs, S1, PHOTO_PATH).await;
    assert_eq!(
        get(&gcs, &fresh).await.body,
        first,
        "the sortie is held again"
    );
    get(&gcs, &deleted).await.assert_refused(
        StatusCode::NOT_FOUND,
        "unknown_file_ticket",
        "(d) a re-import of the same bytes does not revive the ticket",
    );
}

#[tokio::test]
async fn damaged_file_is_refused() {
    let gcs = gcs().await;
    let missing = "captures/missing.jpg";
    let resized = "captures/resized.jpg";
    let s1 = gcs.hold(S1, 1, &[(missing, PHOTO), (resized, PHOTO)]).await;
    let missing_url = ticket(&gcs, S1, missing).await;
    let resized_url = ticket(&gcs, S1, resized).await;
    let dir = gcs.generation_dir(&s1, 1);
    std::fs::remove_file(dir.join(missing)).unwrap();
    std::fs::write(dir.join(resized), [PHOTO, b"+1"].concat()).unwrap();

    for (name, url, problem) in [
        (missing, &missing_url, "missing"),
        (resized, &resized_url, "size"),
    ] {
        let params = json!({"path": name, "problem": problem});
        let refused = issue(&gcs, S1, name).await;
        refused.assert_refused(StatusCode::CONFLICT, "sortie_file_damaged", name);
        assert_eq!(refused.json()["params"], params, "issue {name}");
        let refused = get(&gcs, url).await;
        refused.assert_refused(StatusCode::CONFLICT, "sortie_file_damaged", name);
        assert_eq!(refused.json()["params"], params, "GET {name}");
    }

    #[cfg(unix)]
    {
        let nested = "nested/photo.jpg";
        let s2 = gcs.hold(S2, 1, &[(nested, PHOTO)]).await;
        let url = ticket(&gcs, S2, nested).await;
        let dir = gcs.generation_dir(&s2, 1);
        std::fs::remove_dir_all(dir.join("nested")).unwrap();
        std::fs::write(dir.join("nested"), b"a file where a directory was").unwrap();
        let params = json!({"path": nested, "problem": "unreadable"});
        let refused = issue(&gcs, S2, nested).await;
        refused.assert_refused(StatusCode::CONFLICT, "sortie_file_damaged", "unreadable");
        assert_eq!(refused.json()["params"], params);
        let refused = get(&gcs, &url).await;
        refused.assert_refused(StatusCode::CONFLICT, "sortie_file_damaged", "unreadable");
        assert_eq!(refused.json()["params"], params);
    }

    gcs.hold_row(key(S3), 1, &[(PHOTO_PATH, PHOTO)], |row| SortieIndexRow {
        archive: ArchiveState::HashMismatch,
        ..row
    })
    .await;
    let url = ticket(&gcs, S3, PHOTO_PATH).await;
    let served = get(&gcs, &url).await;
    assert_eq!(
        served.status,
        StatusCode::OK,
        "archive_state does not gate serving"
    );
    assert_eq!(served.body, PHOTO);
}

#[tokio::test]
async fn dropped_body_closes_the_file() {
    let gcs = gcs().await;
    let log = numbered(4 << 20);
    gcs.hold(S1, 1, &[("logs/fc.tlog", &log)]).await;
    let url = ticket(&gcs, S1, "logs/fc.tlog").await;

    let response = respond(&gcs, "GET", &url, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let frame = body.frame().await.unwrap().unwrap();
    let first = frame.data_ref().expect("a data frame");
    assert!(
        !first.is_empty() && first.len() < log.len(),
        "the body streams the file in parts"
    );
    assert_eq!(gcs.files.open_readers(), 1, "the body holds the file");
    drop(body);
    assert_eq!(
        gcs.files.open_readers(),
        0,
        "a dropped body closed the file (#577)"
    );

    let whole = get(&gcs, &url).await;
    assert_eq!(whole.status, StatusCode::OK);
    assert_eq!(whole.body, log);
    assert_eq!(
        gcs.files.open_readers(),
        0,
        "a body read to the end closed the file"
    );
}

#[tokio::test]
async fn delete_during_playback_succeeds() {
    let gcs = gcs().await;
    let log = numbered(4 << 20);
    let s1 = gcs.hold(S1, 1, &[("logs/fc.tlog", &log)]).await;
    let url = ticket(&gcs, S1, "logs/fc.tlog").await;
    let response = respond(&gcs, "GET", &url, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    body.frame().await.unwrap().unwrap();

    let (status, answer) = gcs.delete(S1, json!({"reason": "시험 비행"})).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a file in play does not fail the delete: {answer}"
    );
    assert!(gcs.held(&s1).await.is_none(), "the index row is gone");
    get(&gcs, &url).await.assert_refused(
        StatusCode::NOT_FOUND,
        "unknown_file_ticket",
        "the deleted sortie's ticket",
    );
    drop(body);
}

#[tokio::test]
async fn only_passive_media_play_inline() {
    let gcs = gcs().await;
    let active = b"<html><script>alert(1)</script></html>";
    let cases = [
        ("page.html", "application/octet-stream", "attachment"),
        ("drawing.svg", "application/octet-stream", "attachment"),
        ("data.json", "application/octet-stream", "attachment"),
        ("flight.tlog", "application/octet-stream", "attachment"),
        ("notes", "application/octet-stream", "attachment"),
        ("a.mp4", "video/mp4", "inline"),
        ("b.jpg", "image/jpeg", "inline"),
        ("c.jpeg", "image/jpeg", "inline"),
        ("d.png", "image/png", "inline"),
        ("e.MP4", "video/mp4", "inline"),
        ("DJI_0001.JPG", "image/jpeg", "inline"),
        ("f.Jpeg", "image/jpeg", "inline"),
        ("g.PNG", "image/png", "inline"),
    ];
    let held: Vec<(&str, &[u8])> = cases
        .iter()
        .map(|(name, _, _)| (*name, active.as_slice()))
        .collect();
    gcs.hold(S1, 1, &held).await;

    for (name, content_type, disposition) in cases {
        let url = ticket(&gcs, S1, name).await;
        for (form, uri) in [
            ("play", url.clone()),
            ("download", format!("{url}?download=true")),
        ] {
            let got = get(&gcs, &uri).await;
            assert_eq!(got.status, StatusCode::OK, "{form} {name}");
            assert_eq!(
                got.header("x-content-type-options"),
                Some("nosniff"),
                "{form} {name}"
            );
            assert_eq!(
                got.header("content-security-policy"),
                Some(CSP),
                "{form} {name}"
            );
        }
        let play = get(&gcs, &url).await;
        assert_eq!(play.header("content-type"), Some(content_type), "{name}");
        let shown = play.header("content-disposition").unwrap_or_default();
        assert!(
            shown.starts_with(disposition),
            "{name}: {shown} is {disposition}"
        );
    }
}

#[tokio::test]
async fn unreadable_index_is_503() {
    let gcs = gcs_with(Options {
        filler: false,
        ..Options::default()
    })
    .await;
    gcs.hold(S1, 1, &[(PHOTO_PATH, PHOTO)]).await;
    let url = ticket(&gcs, S1, PHOTO_PATH).await;

    gcs.store.clone().close().await.unwrap();
    issue(&gcs, S1, PHOTO_PATH).await.assert_refused(
        StatusCode::SERVICE_UNAVAILABLE,
        "records_unavailable",
        "issue with the store closed",
    );
    get(&gcs, &url).await.assert_refused(
        StatusCode::SERVICE_UNAVAILABLE,
        "records_unavailable",
        "a live ticket with the store closed",
    );
}

#[tokio::test]
async fn segment_index_verdict_is_cached() {
    let gcs = gcs().await;
    let two_tracks = [ftyp(), moov(2), fragment(0, &[3000], b"a")].concat();
    let recording = Recording::new();
    let original = recording.original();
    gcs.hold(
        S1,
        1,
        &[("two-tracks.mp4", &two_tracks), ("video.mp4", &original)],
    )
    .await;
    let two_url = ticket(&gcs, S1, "two-tracks.mp4").await;
    let video_url = ticket(&gcs, S1, "video.mp4").await;

    for (url, total, builds, what) in [
        (&two_url, two_tracks.len(), 1, "a \"none\" verdict"),
        (&video_url, recording.spliced().len(), 2, "a built sidx"),
    ] {
        let first = ranged(&gcs, url, "bytes=0-9").await;
        let second = ranged(&gcs, url, "bytes=10-19").await;
        assert_eq!(first.status, StatusCode::PARTIAL_CONTENT, "{what}");
        assert_eq!(second.status, StatusCode::PARTIAL_CONTENT, "{what}");
        assert_eq!(gcs.files.sidx_builds(), builds, "{what} is built once");
        assert_eq!(first.range_total(), u64::try_from(total).unwrap(), "{what}");
        assert_eq!(second.range_total(), first.range_total(), "{what}");
        assert!(first.header("etag").is_some(), "{what}");
        assert_eq!(second.header("etag"), first.header("etag"), "{what}");
    }
}
