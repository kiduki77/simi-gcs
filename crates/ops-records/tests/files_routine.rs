//! Sortie file playback, the implementer-owned rows of G6-06: the `download` query, `HEAD`,
//! `If-Range`, an empty file, and two first plays of one recording at once.

mod support;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use serde_json::Value;
use support::*;
use tower::ServiceExt;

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
        serde_json::from_slice(&self.body).unwrap()
    }
}

async fn fetch(gcs: &Gcs, method: &str, uri: &str, headers: &[(&str, &str)]) -> Got {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = gcs
        .router
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap()
        .to_vec();
    Got {
        status,
        headers,
        body,
    }
}

/// A ticket URL for `name`, which must not hold `/`.
async fn ticket(gcs: &Gcs, sortie: &str, name: &str) -> String {
    let issued = fetch(
        gcs,
        "POST",
        &format!("{PREFIX}/sorties/{DEVICE}/{sortie}/files/{name}/ticket"),
        &[],
    )
    .await;
    assert_eq!(issued.status, StatusCode::OK, "ticket for {name}");
    issued.json()["url"].as_str().unwrap().to_owned()
}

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

/// One track at 90 000 in two fragments of three 3000-tick samples.
fn recording() -> Vec<u8> {
    let mdhd = mp4_box(b"mdhd", &[be32(&[0, 0, 0, 90_000, 0]), vec![0; 4]].concat());
    let moov = mp4_box(b"moov", &mp4_box(b"trak", &mp4_box(b"mdia", &mdhd)));
    let fragment = |start: u64, payload: u8| {
        let tfhd = mp4_box(b"tfhd", &be32(&[0x02_0000, 1]));
        let tfdt = mp4_box(
            b"tfdt",
            &[&(1u32 << 24).to_be_bytes()[..], &start.to_be_bytes()].concat(),
        );
        let trun = mp4_box(
            b"trun",
            &be32(&[0x305, 3, 0, 0, 3000, 10, 3000, 10, 3000, 10]),
        );
        let traf = mp4_box(b"traf", &[tfhd, tfdt, trun].concat());
        [
            mp4_box(b"moof", &[mp4_box(b"mfhd", &[0; 8]), traf].concat()),
            mp4_box(b"mdat", &[payload; 200]),
        ]
        .concat()
    };
    [
        mp4_box(b"ftyp", b"isom\0\0\0\0"),
        moov,
        fragment(0, b'a'),
        fragment(9000, b'b'),
    ]
    .concat()
}

#[tokio::test]
async fn a_download_flag_that_is_not_a_bool_is_400() {
    let gcs = gcs().await;
    gcs.hold(S1, 1, &[("photo.jpg", b"jpeg bytes")]).await;
    let url = ticket(&gcs, S1, "photo.jpg").await;
    for query in ["download=yes", "download="] {
        let got = fetch(&gcs, "GET", &format!("{url}?{query}"), &[]).await;
        assert_eq!(got.status, StatusCode::BAD_REQUEST, "{query}");
        assert_eq!(got.json()["code"], "bad_request", "{query}");
    }
    let got = fetch(&gcs, "GET", &format!("{url}?download=false"), &[]).await;
    assert_eq!(got.status, StatusCode::OK);
    assert_eq!(got.body, b"jpeg bytes");
}

#[tokio::test]
async fn head_answers_the_get_headers_without_a_body() {
    let gcs = gcs().await;
    gcs.hold(S1, 1, &[("photo.jpg", b"jpeg bytes")]).await;
    let url = ticket(&gcs, S1, "photo.jpg").await;
    let got = fetch(&gcs, "GET", &url, &[]).await;
    let head = fetch(&gcs, "HEAD", &url, &[]).await;
    assert_eq!(head.status, StatusCode::OK);
    assert!(head.body.is_empty(), "HEAD sends no body");
    for name in [
        "content-length",
        "content-type",
        "content-disposition",
        "etag",
        "accept-ranges",
        "x-content-type-options",
        "content-security-policy",
    ] {
        assert_eq!(head.header(name), got.header(name), "{name}");
    }
    assert_eq!(head.header("content-length"), Some("10"));
}

#[tokio::test]
async fn if_range_serves_the_range_only_for_the_etag_served_now() {
    let gcs = gcs().await;
    gcs.hold(S1, 1, &[("photo.jpg", b"jpeg bytes")]).await;
    let url = ticket(&gcs, S1, "photo.jpg").await;
    let etag = fetch(&gcs, "GET", &url, &[])
        .await
        .header("etag")
        .unwrap()
        .to_owned();

    let same = fetch(
        &gcs,
        "GET",
        &url,
        &[("range", "bytes=0-3"), ("if-range", &etag)],
    )
    .await;
    assert_eq!(same.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(same.body, b"jpeg");

    for other in ["\"another\"", "Sun, 20 Dec 2026 00:00:00 GMT"] {
        let got = fetch(
            &gcs,
            "GET",
            &url,
            &[("range", "bytes=0-3"), ("if-range", other)],
        )
        .await;
        assert_eq!(got.status, StatusCode::OK, "{other}");
        assert_eq!(got.body, b"jpeg bytes", "{other}");
        assert_eq!(got.header("content-range"), None, "{other}");
    }
}

#[tokio::test]
async fn an_empty_file_serves_empty_and_refuses_every_range() {
    let gcs = gcs().await;
    gcs.hold(S1, 1, &[("empty.jpg", b"")]).await;
    let url = ticket(&gcs, S1, "empty.jpg").await;
    let whole = fetch(&gcs, "GET", &url, &[]).await;
    assert_eq!(whole.status, StatusCode::OK);
    assert!(whole.body.is_empty());
    assert_eq!(whole.header("content-length"), Some("0"));
    for range in ["bytes=0-", "bytes=0-0", "bytes=-1"] {
        let got = fetch(&gcs, "GET", &url, &[("range", range)]).await;
        assert_eq!(got.status, StatusCode::RANGE_NOT_SATISFIABLE, "{range}");
        assert_eq!(got.header("content-range"), Some("bytes */0"), "{range}");
    }
}

#[tokio::test]
async fn two_first_plays_at_once_build_one_segment_index() {
    let gcs = gcs().await;
    let recording = recording();
    gcs.hold(S1, 1, &[("video.mp4", &recording)]).await;
    let url = ticket(&gcs, S1, "video.mp4").await;
    let (first, second) =
        tokio::join!(fetch(&gcs, "GET", &url, &[]), fetch(&gcs, "GET", &url, &[]),);
    assert_eq!(gcs.files.sidx_builds(), 1, "one build for both plays");
    assert_eq!(first.status, StatusCode::OK);
    assert_eq!(first.body, second.body);
    assert_eq!(first.header("etag"), second.header("etag"));
    assert!(
        first.body.windows(4).any(|kind| kind == b"sidx"),
        "the play body carries a segment index"
    );
    assert_eq!(first.body.len(), recording.len() + 8 + 32 + 2 * 12);
}
