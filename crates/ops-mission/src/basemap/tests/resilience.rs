//! A download that survives a bad network, a bad server and an operator who cancels.

use std::collections::HashSet;
use std::time::Instant;

use super::*;
use crate::vworld::client::parse_retry_after;

const SERVICE_UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

/// V-World's report for a request it refuses for another reason than a missing file.
const OTHER_EXCEPTION_XML: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<ExceptionReport xmlns="http://www.opengis.net/ows/1.1" version="1.1.0">
  <Exception exceptionCode="InvalidParameterValue"><ExceptionText>bad</ExceptionText></Exception>
</ExceptionReport>
"#;

async fn start(basemap: &Basemap, layer: TileLayer, max_zoom: u8) -> BasemapDownload {
    basemap
        .start_download(request("시험", SMALL, &[layer], max_zoom), "a".into())
        .await
        .unwrap()
}

/// Waits until V-World was asked for `id` `count` times.
async fn asked(fake: &FakeVworld, id: TileId, count: usize) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while fake.state.lock().unwrap().asks(id).len() < count {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("V-World is asked");
}

async fn cancel_during_retry_wait(retry_after: &'static str) {
    let dir = TempDir::new().unwrap();
    let fake = FakeVworld::new();
    let waiting = tiles_for(SMALL, 14)[0];
    fake.state.lock().unwrap().script(
        waiting,
        Scripted::RetryAfter(SERVICE_UNAVAILABLE, retry_after),
        u32::MAX,
    );
    let basemap = open(&dir, &fake.serve().await).await;
    let started = start(&basemap, TileLayer::Base, 14).await;
    asked(&fake, waiting, 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    let cancelled_at = Instant::now();
    basemap.cancel_download(started.id).await.unwrap();
    let download = ended(&basemap, started.id).await;
    assert!(
        cancelled_at.elapsed() < Duration::from_secs(2),
        "Retry-After: {retry_after} held the cancel for {:?}",
        cancelled_at.elapsed()
    );
    assert_eq!(download.ended.unwrap().outcome, DownloadOutcome::Cancelled);
    assert_eq!(download.failed, 0, "a cancelled tile did not fail");
    assert_eq!(
        fake.state.lock().unwrap().asks(waiting).len(),
        1,
        "no request goes out after the cancel"
    );
    assert_eq!(
        region(&basemap, started.id).await.status,
        BasemapRegionStatus::Partial
    );
}

#[tokio::test]
async fn cancel_during_a_retry_wait_is_prompt() {
    cancel_during_retry_wait("10").await;
    cancel_during_retry_wait(u64::MAX.to_string().leak()).await;
    cancel_during_retry_wait("99999999999999999999").await;
}

#[tokio::test]
async fn cancel_during_a_slow_answer_is_prompt() {
    let dir = TempDir::new().unwrap();
    let fake = FakeVworld::new();
    fake.state.lock().unwrap().slow = true;
    let basemap = open(&dir, &fake.serve().await).await;
    let started = start(&basemap, TileLayer::Base, 14).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while fake.tile_requests().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("V-World is asked");

    let cancelled_at = Instant::now();
    basemap.cancel_download(started.id).await.unwrap();
    let download = ended(&basemap, started.id).await;
    assert!(
        cancelled_at.elapsed() < Duration::from_secs(2),
        "a tile in flight held the cancel for {:?}",
        cancelled_at.elapsed()
    );
    assert_eq!(download.ended.unwrap().outcome, DownloadOutcome::Cancelled);
    assert_eq!(download.failed, 0);
}

#[tokio::test]
async fn a_network_error_on_one_tile_is_a_failed_tile() {
    let dir = TempDir::new().unwrap();
    let fake = FakeVworld::new();
    let tiles = tiles_for(SMALL, 14);
    let (recovers, stays_broken) = (tiles[0], tiles[1]);
    {
        let mut state = fake.state.lock().unwrap();
        state.script(recovers, Scripted::BrokenBody, 1);
        state.script(stays_broken, Scripted::BrokenBody, u32::MAX);
    }
    let basemap = open(&dir, &fake.serve().await).await;
    let started = start(&basemap, TileLayer::Base, 14).await;
    let download = ended(&basemap, started.id).await;
    assert_eq!(download.ended.unwrap().outcome, DownloadOutcome::Done);
    assert_eq!((download.missing, download.failed), (0, 1));
    {
        let state = fake.state.lock().unwrap();
        assert_eq!(state.asks(recovers).len(), 2, "one reset, then the tile");
        assert_eq!(state.asks(stays_broken).len(), 1 + RETRIES as usize);
    }
    let kept = region(&basemap, started.id).await;
    assert_eq!(kept.status, BasemapRegionStatus::Partial);
    assert_eq!((kept.tiles, kept.failed), (download.total - 1, 1));
}

#[tokio::test]
async fn a_run_of_failed_tiles_ends_the_job() {
    let dir = TempDir::new().unwrap();
    let fake = FakeVworld::new();
    let tiles = tiles_for(SMALL, 18);
    let total = tiles.len() as u64;
    assert!(total > 3 * u64::from(MAX_CONSECUTIVE_FAILED));
    for &id in &tiles {
        fake.state.lock().unwrap().script(
            id,
            Scripted::RetryAfter(SERVICE_UNAVAILABLE, "0"),
            u32::MAX,
        );
    }
    let basemap = open(&dir, &fake.serve().await).await;
    let started = start(&basemap, TileLayer::Base, 18).await;
    let download = ended(&basemap, started.id).await;
    assert_eq!(
        download.ended.unwrap().outcome,
        DownloadOutcome::Failed {
            error: FetchError::HttpStatus { status: 503 }
        }
    );
    assert!(download.failed >= u64::from(MAX_CONSECUTIVE_FAILED));
    let asked: HashSet<String> = fake.tile_requests().into_iter().collect();
    assert!(
        (asked.len() as u64) < total,
        "{} of {total} tiles were asked for after the outage began",
        asked.len()
    );
    let kept = region(&basemap, started.id).await;
    assert_eq!(kept.status, BasemapRegionStatus::Partial);
    assert_eq!(kept.tiles, 0);
}

#[tokio::test]
async fn scattered_failures_never_end_the_job() {
    let dir = TempDir::new().unwrap();
    let fake = FakeVworld::new();
    let tiles = tiles_for(SMALL, 18);
    let failing: Vec<TileId> = tiles.iter().copied().step_by(2).collect();
    assert!(failing.len() as u64 > u64::from(MAX_CONSECUTIVE_FAILED));
    for &id in &failing {
        fake.state.lock().unwrap().script(
            id,
            Scripted::RetryAfter(SERVICE_UNAVAILABLE, "0"),
            u32::MAX,
        );
    }
    let basemap = open(&dir, &fake.serve().await).await;
    let started = start(&basemap, TileLayer::Base, 18).await;
    let download = ended(&basemap, started.id).await;
    assert_eq!(download.ended.unwrap().outcome, DownloadOutcome::Done);
    assert_eq!(download.failed, failing.len() as u64);
    assert_eq!(download.fetched, tiles.len() as u64 - failing.len() as u64);
    assert_eq!(
        region(&basemap, started.id).await.status,
        BasemapRegionStatus::Partial
    );
}

#[tokio::test]
async fn a_region_with_no_tile_at_all_is_not_complete() {
    let dir = TempDir::new().unwrap();
    let wrong_base = Router::new().fallback(|| async { StatusCode::NOT_FOUND });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, wrong_base).await.unwrap() });
    let basemap = open(&dir, &format!("http://{addr}")).await;
    let started = start(&basemap, TileLayer::Satellite, 14).await;
    let download = ended(&basemap, started.id).await;
    assert_eq!(download.ended.unwrap().outcome, DownloadOutcome::Done);
    assert_eq!((download.missing, download.fetched), (download.total, 0));
    let kept = region(&basemap, started.id).await;
    assert_eq!(kept.status, BasemapRegionStatus::Empty);
    assert_eq!((kept.tiles, kept.missing), (0, download.total));

    basemap.close().await.unwrap();
    let reopened = open(&dir, &unreachable_base().await).await;
    assert_eq!(
        region(&reopened, started.id).await.status,
        BasemapRegionStatus::Empty,
        "the state survives a restart"
    );
}

#[tokio::test]
async fn bodies_that_are_not_whole_images_are_failed_tiles() {
    let bad_png: [&'static [u8]; 4] = [
        b"\x89PNG\r\n\x1a\n",
        b"\x89PNG\r\n\x1a\nIHDR and some data",
        b"\x89PNG\r\n\x1a\ndata\0\0\0\0IEND\xaeB`\x82trailing",
        b"\x89PNG\r\n\x1a\ndata\0\0\0\0IEND\xaeB`\x00",
    ];
    let bad_jpeg: [&'static [u8]; 2] = [&[0xff, 0xd8, 0xff, 0xe0], b"\xff\xd8\xff\xe0data"];
    for (layer, bodies) in [
        (TileLayer::Base, bad_png.as_slice()),
        (TileLayer::Satellite, bad_jpeg.as_slice()),
    ] {
        let dir = TempDir::new().unwrap();
        let fake = FakeVworld::new();
        let tiles = tiles_for(SMALL, 16);
        let mut cases: Vec<Scripted> = bodies.iter().copied().map(Scripted::Raw).collect();
        cases.extend([
            Scripted::Raw(b""),
            Scripted::Html,
            Scripted::Raw(OTHER_EXCEPTION_XML),
        ]);
        for (&id, case) in tiles.iter().zip(&cases) {
            fake.state.lock().unwrap().script(id, *case, u32::MAX);
        }
        let basemap = open(&dir, &fake.serve().await).await;
        let started = start(&basemap, layer, 16).await;
        let download = ended(&basemap, started.id).await;
        let count = cases.len() as u64;
        assert_eq!(download.ended.unwrap().outcome, DownloadOutcome::Done);
        assert_eq!(
            (download.missing, download.failed),
            (0, count),
            "{layer:?}: a body that is not a whole image is never outside the area"
        );
        for &id in &tiles[..cases.len()] {
            assert_eq!(fake.state.lock().unwrap().asks(id).len(), 1, "no retry");
            assert_eq!(
                basemap.tile(layer, id).await,
                Err(BasemapError::TileNotFound),
                "{layer:?}: nothing was kept for {id:?}"
            );
        }
        let kept = region(&basemap, started.id).await;
        assert_eq!(kept.status, BasemapRegionStatus::Partial);
        assert_eq!(kept.tiles, download.total - count);
    }
}

#[tokio::test]
async fn redirects_are_failed_tiles_and_never_followed() {
    let dir = TempDir::new().unwrap();
    let fake = FakeVworld::new();
    let tiles = tiles_for(SMALL, 16);
    let statuses = [
        StatusCode::MOVED_PERMANENTLY,
        StatusCode::FOUND,
        StatusCode::SEE_OTHER,
        StatusCode::NOT_MODIFIED,
        StatusCode::TEMPORARY_REDIRECT,
        StatusCode::PERMANENT_REDIRECT,
    ];
    for (&id, &status) in tiles.iter().zip(&statuses) {
        fake.state
            .lock()
            .unwrap()
            .script(id, Scripted::Redirect(status), u32::MAX);
    }
    let basemap = open(&dir, &fake.serve().await).await;
    let started = start(&basemap, TileLayer::Base, 16).await;
    let download = ended(&basemap, started.id).await;
    assert_eq!(download.ended.unwrap().outcome, DownloadOutcome::Done);
    assert_eq!(
        (download.missing, download.failed),
        (0, statuses.len() as u64)
    );
    {
        let state = fake.state.lock().unwrap();
        assert_eq!(state.redirected, 0, "the key never follows a redirect");
        for &id in &tiles[..statuses.len()] {
            assert_eq!(state.asks(id).len(), 1, "a 3xx is not asked again");
        }
    }
    let kept = region(&basemap, started.id).await;
    assert_eq!(kept.status, BasemapRegionStatus::Partial);
    assert_eq!(kept.tiles, download.total - statuses.len() as u64);
}

#[test]
fn retry_after_reads_only_whole_seconds() {
    let secs = |s| Some(Duration::from_secs(s));
    let cases: [(&str, Option<Duration>); 14] = [
        ("10", secs(10)),
        ("0", secs(0)),
        (" 7 ", secs(7)),
        ("007", secs(7)),
        ("18446744073709551615", secs(u64::MAX)),
        ("99999999999999999999", secs(u64::MAX)),
        ("+1", None),
        ("-5", None),
        ("1.5", None),
        ("", None),
        ("   ", None),
        ("soon", None),
        ("Wed, 21 Oct 2026 07:28:00 GMT", None),
        ("１２", None),
    ];
    for (text, expected) in cases {
        assert_eq!(parse_retry_after(text), expected, "Retry-After: {text:?}");
    }
}

#[test]
fn a_retry_waits_what_was_asked_up_to_the_cap() {
    let backoff = FIRST_BACKOFF * 2;
    assert_eq!(retry_wait(None, backoff), backoff);
    assert_eq!(retry_wait(Some(Duration::ZERO), backoff), Duration::ZERO);
    assert_eq!(
        retry_wait(Some(Duration::from_secs(3)), backoff),
        Duration::from_secs(3)
    );
    for asked in [10, 11, 3600, u64::MAX] {
        assert_eq!(
            retry_wait(Some(Duration::from_secs(asked)), backoff),
            MAX_RETRY_WAIT
        );
    }
    assert_eq!(retry_wait(None, Duration::from_secs(40)), MAX_RETRY_WAIT);
}

#[tokio::test]
async fn unreadable_retry_after_values_fall_back_to_the_backoff() {
    let dir = TempDir::new().unwrap();
    let fake = FakeVworld::new();
    let values = [
        "",
        "soon",
        "-1",
        "1.5",
        "+1",
        "Wed, 21 Oct 2026 07:28:00 GMT",
        "0",
    ];
    let tiles = tiles_for(SMALL, 16);
    for (&id, &value) in tiles.iter().zip(&values) {
        fake.state.lock().unwrap().script(
            id,
            Scripted::RetryAfter(StatusCode::TOO_MANY_REQUESTS, value),
            1,
        );
    }
    let basemap = open(&dir, &fake.serve().await).await;
    let started = start(&basemap, TileLayer::Base, 16).await;
    let download = ended(&basemap, started.id).await;
    assert_eq!(download.ended.unwrap().outcome, DownloadOutcome::Done);
    assert_eq!((download.missing, download.failed), (0, 0));
    let state = fake.state.lock().unwrap();
    for (&id, value) in tiles.iter().zip(values) {
        let asks = state.asks(id);
        assert_eq!(asks.len(), 2, "Retry-After: {value:?}");
        let gap = asks[1] - asks[0];
        assert!(
            gap < Duration::from_secs(5),
            "Retry-After: {value:?} {gap:?}"
        );
        if value != "0" {
            assert!(
                gap >= FIRST_BACKOFF - Duration::from_millis(50),
                "Retry-After: {value:?} waited {gap:?}"
            );
        }
    }
}

#[test]
fn only_whole_png_and_jpeg_files_are_images() {
    let png = [PNG, b"data", PNG_END].concat();
    let jpeg = [JPEG, b"data", JPEG_END].concat();
    assert_eq!(image_type(&png), Some("image/png"));
    assert_eq!(image_type(&jpeg), Some("image/jpeg"));
    assert_eq!(
        image_type(&[jpeg.as_slice(), &[0, 0]].concat()),
        Some("image/jpeg"),
        "zero padding after the end marker is allowed"
    );
    assert_eq!(image_type(PNG), None);
    assert_eq!(image_type(&png[..png.len() - 1]), None);
    assert_eq!(image_type(&[png.as_slice(), b"x"].concat()), None);
    assert_eq!(image_type(JPEG), None);
    assert_eq!(image_type(&jpeg[..jpeg.len() - 1]), None);
    assert_eq!(image_type(&[0xff, 0xd8, 0xff]), None);
    assert_eq!(image_type(&[0xff, 0xd9]), None);
    assert_eq!(image_type(b""), None);
    assert_eq!(image_type(b"<html></html>"), None);
}
