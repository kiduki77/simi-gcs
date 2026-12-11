//! Acceptance tests for sortie archive export and import (design G6-11, rows E1-E6, R1-R2,
//! I1-I12, A1). Two GCSes are two harnesses; their keys come from seeds, so one GCS trusts the
//! other's archive only as its own key or when an admin names it. Every interleaving is a test
//! hook or a signal; the two timeout rows run on a paused clock.

mod support;

use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::SystemTime;

use axum::body::{Body, Bytes};
use axum::http::{Request, Response, StatusCode};
use http_body_util::BodyExt as _;
use ops_records::archive_io::{FlownPlanAnswer, STORAGE_FLOOR_BYTES};
use ops_records::index::SortieKey;
use ops_records::index::{self, ArchiveState, Holding, IndexedSortie, SortieFile, SortieIndexRow};
use record_api::archive::{self, ArchivedCamera, Firmware, FlownPlan, MissionItem};
use serde_json::{Value, json};
use simi_http::Role;
use simi_store::StoreError;
use simi_store::rusqlite::params;
use support::*;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tower::ServiceExt as _;

const EXPORT_AUDIT: &str = "records.sortie_export";
const IMPORT_AUDIT: &str = "records.sortie_import";
const S6: &str = "3-20261208T151500Z";

/// One held file: path, role, bytes.
#[derive(Clone)]
struct Held {
    path: &'static str,
    role: &'static str,
    bytes: Vec<u8>,
}

fn held(path: &'static str, role: &'static str, bytes: &[u8]) -> Held {
    Held {
        path,
        role,
        bytes: bytes.to_vec(),
    }
}

const PHOTO_PATH: &str = "photos/0001.jpg";
const VIDEO_PATH: &str = "video/0001.mp4";

/// A sortie as the vehicles here make it: events, a channel, an FC log, a photo and a video.
fn five_files() -> Vec<Held> {
    vec![
        held(
            "channels/vehicle.position.jsonl",
            "channel",
            b"{\"t_ms\":1765000000000,\"lat\":37.5}\n{\"t_ms\":1765000000100,\"lat\":37.6}\n",
        ),
        held(
            "events.jsonl",
            "events",
            b"{\"t_ms\":1765000000000,\"kind\":\"armed\"}\n",
        ),
        held("fc/00000042.BIN", "fc_log", b"\x00\x01\x02\x03flight log"),
        held(PHOTO_PATH, "capture", b"\xff\xd8 photo bytes \xff\xd9"),
        held(VIDEO_PATH, "video", b"\x00\x00\x00\x18ftypmp42 video bytes"),
    ]
}

fn without(files: &[Held], paths: &[&str]) -> Vec<Held> {
    files
        .iter()
        .filter(|file| !paths.contains(&file.path))
        .cloned()
        .collect()
}

fn replaced(files: &[Held], path: &str, bytes: &[u8]) -> Vec<Held> {
    files
        .iter()
        .map(|file| {
            if file.path == path {
                held(file.path, file.role, bytes)
            } else {
                file.clone()
            }
        })
        .collect()
}

fn indexed_file(file: &Held) -> SortieFile {
    SortieFile {
        path: file.path.to_owned(),
        role: file.role.to_owned(),
        sha256: sha_hex(&file.bytes),
        bytes: file.bytes.len() as u64,
    }
}

/// Writes `files` into the sortie's generation directory and indexes them with their roles for
/// sysid 3, the row changed by `edit`.
async fn hold_as(
    gcs: &Gcs,
    sortie: &str,
    at: u64,
    files: &[Held],
    edit: impl FnOnce(SortieIndexRow) -> SortieIndexRow,
) -> SortieKey {
    let key = key(sortie);
    hold_files_as(gcs, &key, at, files, files, edit).await;
    key
}

/// As [`hold_as`], with `on_disk` written and `indexed` indexed.
async fn hold_files_as(
    gcs: &Gcs,
    key: &SortieKey,
    at: u64,
    indexed: &[Held],
    on_disk: &[Held],
    edit: impl FnOnce(SortieIndexRow) -> SortieIndexRow,
) {
    let dir = gcs.generation_dir(key, at);
    for file in on_disk {
        let path = dir.join(file.path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, &file.bytes).unwrap();
    }
    let mut files: Vec<SortieFile> = indexed.iter().map(indexed_file).collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let sortie = IndexedSortie {
        row: edit(SortieIndexRow {
            key: key.clone(),
            generation: generation(at),
            origin: ops_records::RecordOrigin::Real,
            sysid: ops_api::Sysid::new(3),
            armed_at_ms: Some(ARMED_AT),
            disarmed_at_ms: Some(DISARMED_AT),
            end: index::EndReason::Disarm,
            holding: Holding::All,
            archive: ArchiveState::Ok,
        }),
        files,
    };
    gcs.put_row(sortie, now_ms()).await;
}

async fn hold(gcs: &Gcs, sortie: &str, at: u64, files: &[Held]) -> SortieKey {
    hold_as(gcs, sortie, at, files, |row| row).await
}

fn damaged(state: ArchiveState) -> impl FnOnce(SortieIndexRow) -> SortieIndexRow {
    move |row| SortieIndexRow {
        archive: state,
        ..row
    }
}

/// A GCS whose key is `seed`.
async fn gcs_keyed(seed: [u8; 32]) -> Gcs {
    gcs_with(Options {
        seed,
        ..Options::default()
    })
    .await
}

fn prefix(sortie: &str, at: u64) -> String {
    format!("sorties/{DEVICE}/{sortie}/g{at}/")
}

/// What an export answered: the status, the content type, the bytes that arrived, and whether the
/// stream ended cleanly.
struct Exported {
    status: StatusCode,
    content_type: String,
    body: Vec<u8>,
    complete: bool,
}

impl std::fmt::Debug for Exported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {} ({} bytes, complete {}) {}",
            self.status,
            self.content_type,
            self.body.len(),
            self.complete,
            self.json()
        )
    }
}

impl Exported {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

fn export_request(sorties: &[&str], photos: bool, video: bool) -> Request<Body> {
    let keys: Vec<Value> = sorties
        .iter()
        .map(|sortie| json!({"device_id": DEVICE, "sortie_id": sortie}))
        .collect();
    Request::builder()
        .method("POST")
        .uri(format!("{PREFIX}/sorties/export"))
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"keys": keys, "media": {"photos": photos, "video": video}}).to_string(),
        ))
        .unwrap()
}

async fn read_to_end(mut body: Body) -> (Vec<u8>, bool) {
    let mut bytes = Vec::new();
    loop {
        match body.frame().await {
            None => return (bytes, true),
            Some(Err(_)) => return (bytes, false),
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    bytes.extend_from_slice(&data);
                }
            }
        }
    }
}

async fn collect(response: Response<Body>) -> Exported {
    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let (body, complete) = read_to_end(response.into_body()).await;
    Exported {
        status,
        content_type,
        body,
        complete,
    }
}

async fn export_response(gcs: &Gcs, sorties: &[&str], photos: bool, video: bool) -> Response<Body> {
    gcs.router
        .clone()
        .oneshot(export_request(sorties, photos, video))
        .await
        .unwrap()
}

async fn export(gcs: &Gcs, sorties: &[&str], photos: bool, video: bool) -> Exported {
    collect(export_response(gcs, sorties, photos, video).await).await
}

/// An export whose archive must arrive whole.
async fn exported(gcs: &Gcs, sorties: &[&str], photos: bool, video: bool) -> Vec<u8> {
    let exported = export(gcs, sorties, photos, video).await;
    assert_eq!(exported.status, StatusCode::OK, "{}", exported.json());
    assert!(exported.complete, "the stream ended cleanly");
    exported.body
}

fn spawn_export(gcs: &Gcs, sorties: &[&str], photos: bool, video: bool) -> JoinHandle<Exported> {
    let router = gcs.router.clone();
    let request = export_request(sorties, photos, video);
    tokio::spawn(async move { collect(router.oneshot(request).await.unwrap()).await })
}

fn import_request(archive: &[u8], query: &str) -> Request<Body> {
    let uri = if query.is_empty() {
        format!("{PREFIX}/sorties/import")
    } else {
        format!("{PREFIX}/sorties/import?{query}")
    };
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/octet-stream")
        .header("content-length", archive.len().to_string())
        .body(Body::from(archive.to_vec()))
        .unwrap()
}

async fn answer(response: Response<Body>) -> (StatusCode, Value) {
    let status = response.status();
    let (bytes, _) = read_to_end(response.into_body()).await;
    let value =
        serde_json::from_slice(&bytes).unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)));
    (status, value)
}

async fn import(gcs: &Gcs, archive: &[u8], query: &str) -> (StatusCode, Value) {
    answer(
        gcs.router
            .clone()
            .oneshot(import_request(archive, query))
            .await
            .unwrap(),
    )
    .await
}

/// An import that must answer 200.
async fn imported(gcs: &Gcs, archive: &[u8], query: &str) -> Value {
    let (status, answer) = import(gcs, archive, query).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    answer
}

fn spawn_import(gcs: &Gcs, archive: &[u8], query: &str) -> JoinHandle<(StatusCode, Value)> {
    let router = gcs.router.clone();
    let request = import_request(archive, query);
    tokio::spawn(async move { answer(router.oneshot(request).await.unwrap()).await })
}

/// The result for `sortie` in an import answer.
fn result<'a>(answer: &'a Value, sortie: &str) -> &'a Value {
    answer["results"]
        .as_array()
        .unwrap_or_else(|| panic!("results in {answer}"))
        .iter()
        .find(|result| result["sortie_id"] == sortie)
        .unwrap_or_else(|| panic!("{sortie} answered in {answer}"))
}

fn outcome(answer: &Value, sortie: &str) -> String {
    result(answer, sortie)["outcome"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn open(bytes: &[u8]) -> archive::VerifiedArchive<Cursor<Vec<u8>>> {
    archive::open(Cursor::new(bytes.to_vec()))
        .unwrap_or_else(|error| panic!("the archive opens: {error:?}"))
}

fn entry(archive: &mut archive::VerifiedArchive<Cursor<Vec<u8>>>, name: &str) -> Vec<u8> {
    let mut out = Vec::new();
    archive
        .extract(name, &mut out)
        .unwrap_or_else(|error| panic!("{name} extracts: {error:?}"));
    out
}

fn entry_names(archive: &archive::VerifiedArchive<Cursor<Vec<u8>>>) -> Vec<String> {
    archive
        .manifest
        .entries
        .iter()
        .map(|entry| entry.name.clone())
        .collect()
}

/// Every file under `dir`: relative path, bytes and modification time.
fn disk(dir: &Path) -> BTreeMap<String, (Vec<u8>, SystemTime)> {
    tree(dir)
        .into_iter()
        .filter_map(|relative| {
            let path = dir.join(&relative);
            let meta = std::fs::metadata(&path).ok()?;
            meta.is_file().then(|| {
                (
                    relative,
                    (std::fs::read(&path).unwrap(), meta.modified().unwrap()),
                )
            })
        })
        .collect()
}

async fn stamp(gcs: &Gcs, key: &SortieKey) -> i64 {
    let key = key.clone();
    gcs.store
        .read(move |conn| index::get_stamped(conn, &key))
        .await
        .unwrap()
        .expect("held")
        .1
}

/// Waits for a hook to report that the request got there. A request that ends first, as one
/// that failed, fails the test instead of leaving it waiting.
async fn reached<T: std::fmt::Debug>(
    what: &str,
    signal: oneshot::Receiver<()>,
    request: &mut JoinHandle<T>,
) {
    tokio::select! {
        biased;
        got = signal => got.unwrap_or_else(|_| panic!("{what}: the hook was dropped")),
        ended = request => panic!("{what}: the request ended first: {ended:?}"),
    }
}

/// Waits, however long it takes, for `probe` to find what it looks for.
async fn eventually<T>(mut probe: impl AsyncFnMut() -> Option<T>) -> T {
    loop {
        if let Some(found) = probe().await {
            return found;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

async fn full_check(gcs: &Gcs) -> Value {
    let (status, started) = gcs
        .call("POST", "/archive/check", Some(json!({"depth": "full"})))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    eventually(async || {
        let (_, view) = gcs.call("GET", "/archive/check", None).await;
        let check = view["check"].clone();
        (!check.is_null() && check["state"] != "running" && check["state"] != "deferred")
            .then_some(check)
    })
    .await
}

fn reason() -> Value {
    json!({"reason": "archive test"})
}

fn is_hex32(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn phases(audits: &[Value]) -> Vec<String> {
    audits
        .iter()
        .map(|row| row["phase"].as_str().unwrap_or_default().to_owned())
        .collect()
}

#[tokio::test]
async fn export_holds_chosen_media_and_audits() {
    let gcs = gcs().await;
    hold(&gcs, S1, 1, &five_files()).await;
    hold(&gcs, S2, 1, &five_files()).await;

    let (reached, release) = gcs.hooks.pause_export_at("manifest.json");
    let mut task = spawn_export(&gcs, &[S1, S2], true, false);
    self::reached("the export reached its first entry", reached, &mut task).await;
    let audits = gcs.audits(EXPORT_AUDIT).await;
    assert_eq!(phases(&audits), ["started"], "{audits:?}");
    let started = &audits[0];
    assert_eq!(started["sysids"], json!([3]));
    assert_eq!(started["media"], json!({"photos": true, "video": false}));
    let keys: Vec<&str> = started["keys"]
        .as_array()
        .unwrap_or_else(|| panic!("keys in {started}"))
        .iter()
        .map(|key| key["sortie_id"].as_str().unwrap())
        .collect();
    assert_eq!(keys, [S1, S2]);
    let export_id = started["export_id"].as_str().unwrap().to_owned();
    assert!(is_hex32(&export_id), "{export_id}");

    release.send(()).unwrap();
    let exported = task.await.unwrap();
    assert_eq!(exported.status, StatusCode::OK, "{}", exported.json());
    assert_eq!(exported.content_type, "application/zip");
    assert!(exported.complete);
    gcs.hooks.until_exports_ended(1).await;

    let mut archive = open(&exported.body);
    assert_eq!(archive.manifest.export_id, export_id);
    assert_eq!(
        archive.manifest.media,
        archive::MediaChoice {
            photos: true,
            video: false
        }
    );
    let listed: Vec<(String, u64)> = archive
        .manifest
        .sorties
        .iter()
        .map(|sortie| (sortie.sortie_id.clone(), sortie.generation))
        .collect();
    assert_eq!(listed, [(S1.to_owned(), 1), (S2.to_owned(), 1)]);
    let names = entry_names(&archive);
    let video = five_files()
        .into_iter()
        .find(|file| file.path == VIDEO_PATH)
        .unwrap();
    for sortie in [S1, S2] {
        let at = prefix(sortie, 1);
        for kept in five_files().iter().filter(|file| file.path != VIDEO_PATH) {
            let name = format!("{at}files/{}", kept.path);
            assert!(names.contains(&name), "{name} in {names:?}");
            assert_eq!(entry(&mut archive, &name), kept.bytes, "{name}");
        }
        assert!(
            !names.contains(&format!("{at}files/{VIDEO_PATH}")),
            "the video is not stored"
        );
        let sortie_json = archive
            .sorties
            .iter()
            .find(|listed| listed.sortie_id == sortie)
            .unwrap();
        let files: Vec<&str> = sortie_json
            .files
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        assert!(!files.contains(&VIDEO_PATH), "{files:?}");
        assert_eq!(
            sortie_json.omitted,
            [archive::ArchiveFile {
                path: VIDEO_PATH.to_owned(),
                role: "video".to_owned(),
                sha256: sha_hex(&video.bytes),
                bytes: video.bytes.len() as u64,
            }],
            "the video is listed as omitted"
        );
    }

    let audits = gcs.audits(EXPORT_AUDIT).await;
    assert_eq!(phases(&audits), ["started", "completed"], "{audits:?}");
    assert_eq!(audits[1]["export_id"], export_id);
}

#[tokio::test]
async fn export_refuses_unheld_or_damaged_sorties() {
    let gcs = gcs().await;
    hold(&gcs, S1, 1, &five_files()).await;
    hold_as(
        &gcs,
        S2,
        1,
        &five_files(),
        damaged(ArchiveState::HashMismatch),
    )
    .await;

    let refused = export(&gcs, &[S3, S1], true, true).await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND);
    let body = refused.json();
    assert_eq!(body["code"], "sortie_not_held", "{body}");
    assert_eq!(
        body["params"],
        json!({"device_id": DEVICE, "sortie_id": S3})
    );

    for keys in [[S1, S2], [S2, S3]] {
        let refused = export(&gcs, &keys, true, true).await;
        assert_eq!(refused.status, StatusCode::CONFLICT, "{keys:?}");
        let body = refused.json();
        assert_eq!(body["code"], "sortie_not_verified", "{body}");
        assert_eq!(
            body["params"],
            json!({"device_id": DEVICE, "sortie_id": S2, "problem": "archive_state"}),
            "the first refused key in request order"
        );
    }

    assert!(gcs.audits(EXPORT_AUDIT).await.is_empty(), "no audit row");
    assert_eq!(gcs.hooks.exports_ended(), 0, "no stream started");
}

#[tokio::test]
async fn export_holds_the_slots_until_the_stream_ends() {
    let gcs = gcs().await;
    let key = hold(&gcs, S1, 1, &five_files()).await;
    gcs.companion
        .list(vec![Listed::new(S1, 2, &[("events.jsonl", &b"newer"[..])])]);
    let before = disk(&gcs.sortie_dir(&key));
    let row = gcs.held(&key).await;

    let (reached, release) = gcs.hooks.pause_export_at(&format!("files/{PHOTO_PATH}"));
    let mut task = spawn_export(&gcs, &[S1], true, true);
    self::reached("the stream is running", reached, &mut task).await;

    let (status, refused) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "sortie_export_in_progress");
    let (status, refused) = gcs
        .call(
            "POST",
            "/vehicles/3/retrievals",
            Some(json!({"sortie_id": S1})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "sortie_export_in_progress");
    let second = export(&gcs, &[S1], true, false).await;
    assert_eq!(second.status, StatusCode::CONFLICT);
    let body = second.json();
    assert_eq!(body["code"], "sortie_export_in_progress", "{body}");
    assert_eq!(
        body["params"],
        json!({"device_id": DEVICE, "sortie_id": S1})
    );
    assert_eq!(disk(&gcs.sortie_dir(&key)), before, "files unchanged");
    assert_eq!(gcs.held(&key).await, row, "index unchanged");

    release.send(()).unwrap();
    let first = task.await.unwrap();
    assert_eq!(first.status, StatusCode::OK);
    assert!(first.complete, "the first stream completes");
    let other = gcs_keyed(SEED_A).await;
    let answer = imported(&other, &first.body, "").await;
    assert_eq!(outcome(&answer, S1), "indexed", "{answer}");
}

#[tokio::test]
async fn a_file_that_changed_aborts_the_export() {
    let gcs = gcs().await;
    let key = hold(&gcs, S1, 1, &five_files()).await;

    let (reached, release) = gcs.hooks.pause_export_at(&format!("files/{PHOTO_PATH}"));
    let mut task = spawn_export(&gcs, &[S1], true, true);
    self::reached("the stream reached the photo", reached, &mut task).await;
    let photo = gcs.generation_dir(&key, 1).join(PHOTO_PATH);
    let mut bytes = std::fs::read(&photo).unwrap();
    bytes[2] ^= 0x20;
    std::fs::write(&photo, &bytes).unwrap();
    release.send(()).unwrap();

    let aborted = task.await.unwrap();
    assert!(
        archive::open(Cursor::new(aborted.body.clone())).is_err(),
        "what arrived has no central directory a reader accepts"
    );
    gcs.hooks.until_exports_ended(1).await;
    assert_eq!(
        gcs.archive_state(&key).await,
        Some(ArchiveState::HashMismatch)
    );
    let audits = gcs.audits(EXPORT_AUDIT).await;
    assert_eq!(phases(&audits), ["started", "aborted"], "{audits:?}");
    assert_eq!(audits[1]["reason"], "file_changed");
    assert_eq!(audits[1]["export_id"], audits[0]["export_id"]);
}

#[tokio::test(start_paused = true)]
async fn a_dropped_or_stalled_export_frees_its_slots() {
    let gcs = gcs().await;
    // Larger than any buffer the stream may keep, so a client that stops reading stalls it.
    let big = vec![0x5a; 32 << 20];
    let files = replaced(&five_files(), PHOTO_PATH, &big);
    hold(&gcs, S1, 1, &files).await;
    hold(&gcs, S2, 1, &files).await;

    let response = export_response(&gcs, &[S1], true, true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    assert!(body.frame().await.is_some(), "the stream started");
    drop(body);
    gcs.hooks.until_exports_ended(1).await;
    let (status, deleted) = gcs.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::OK, "the slot is free: {deleted}");
    let audits = gcs.audits(EXPORT_AUDIT).await;
    assert_eq!(phases(&audits), ["started", "aborted"], "{audits:?}");
    assert_eq!(audits[1]["reason"], "client_gone");

    let response = export_response(&gcs, &[S2], true, true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut stalled = response.into_body();
    assert!(stalled.frame().await.is_some(), "the stream started");
    // Nothing reads; the paused clock moves on past export_write_idle.
    gcs.hooks.until_exports_ended(2).await;
    let (status, deleted) = gcs.delete(S2, reason()).await;
    assert_eq!(status, StatusCode::OK, "the slot is free: {deleted}");
    let audits = gcs.audits(EXPORT_AUDIT).await;
    assert_eq!(
        phases(&audits),
        ["started", "aborted", "started", "aborted"],
        "{audits:?}"
    );
    assert_eq!(audits[3]["reason"], "write_idle");
    drop(stalled);
}

#[tokio::test]
async fn a_highly_compressible_channel_round_trips() {
    let gcs = gcs().await;
    let line = b"{\"t_ms\":0,\"lat\":37.5,\"lon\":127.0,\"alt_m\":50.0}\n";
    let channel: Vec<u8> = line.repeat(100_000);
    let path = "channels/vehicle.position.jsonl";
    let files = replaced(&five_files(), path, &channel);
    let key = hold(&gcs, S1, 1, &files).await;

    let archive = exported(&gcs, &[S1], true, true).await;
    let mut zip = zip::ZipArchive::new(Cursor::new(archive.clone())).unwrap();
    let stored = zip
        .by_name(&format!("{}files/{path}", prefix(S1, 1)))
        .unwrap();
    assert_eq!(stored.compression(), zip::CompressionMethod::Deflated);
    assert!(
        stored.compressed_size() * 200 < stored.size(),
        "the channel deflates past 200:1 ({} of {})",
        stored.compressed_size(),
        stored.size()
    );
    drop(stored);

    let other = gcs_keyed(SEED_A).await;
    let answer = imported(&other, &archive, "").await;
    assert_eq!(outcome(&answer, S1), "indexed", "{answer}");
    assert_eq!(
        std::fs::read(other.generation_dir(&key, 1).join(path)).unwrap(),
        channel
    );
}

fn camera(station: &str) -> ArchivedCamera {
    ArchivedCamera {
        station: station.to_owned(),
        component: 100,
        part_id: "sony__ilx-lr1".to_owned(),
        revision: 1,
        spec: json!({"kind": "camera", "sensor": {"width_mm": 35.7}}),
    }
}

fn plan() -> FlownPlan {
    let item = |seq: u16, command: u16, x: i32, y: i32| MissionItem {
        seq,
        frame: 3,
        command,
        current: 0,
        autocontinue: 1,
        param1: 0.0,
        param2: 0.0,
        param3: 0.0,
        param4: 0.0,
        x,
        y,
        z: 50.0,
        mission_type: 0,
    };
    FlownPlan {
        firmware: Firmware::Ardupilot,
        uploaded_at_ms: ARMED_AT - 60_000,
        source: None,
        items: vec![item(0, 22, 0, 0), item(1, 16, 375_000_000, 1_270_000_000)],
    }
}

/// A GCS event row of sysid 3 at `at_wall`.
async fn seed_event(gcs: &Gcs, sysid: i64, at_wall: i64, kind: &'static str, params: Value) {
    gcs.store
        .write(simi_store::Durability::Normal, move |tx| {
            tx.execute(
                "INSERT INTO gcs_events (at_wall, at_mono, sysid, kind, params_json, origin)
                 VALUES (?1, 0, ?2, ?3, ?4, 'real')",
                params![at_wall, sysid, kind, params.to_string()],
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn archive_roundtrip_identical() {
    let a = gcs().await;
    *a.context.cameras.lock().unwrap() = Some(vec![camera("gimbal-1")]);
    *a.context.plan.lock().unwrap() = FlownPlanAnswer::Flown(plan());
    let files = five_files();
    let key = hold(&a, S1, 2, &files).await;
    seed_event(
        &a,
        3,
        ARMED_AT + 1_000,
        "mode_changed",
        json!({"custom_mode": 3, "mode": "AUTO"}),
    )
    .await;
    let from_a = exported(&a, &[S1], true, true).await;

    let b = gcs_keyed(SEED_B).await;
    *b.context.cameras.lock().unwrap() = Some(vec![camera("gimbal-9")]);
    *b.context.plan.lock().unwrap() = FlownPlanAnswer::NoPlan;
    let answer = imported(
        &b,
        &from_a,
        &format!("accept_signer={}", a.signer.fingerprint()),
    )
    .await;
    assert_eq!(outcome(&answer, S1), "indexed", "{answer}");
    assert_eq!(answer["signer"]["trust"], "accepted");

    let held_a = a.held(&key).await.unwrap();
    let held_b = b.held(&key).await.expect("B holds the sortie");
    assert_eq!(held_b, held_a, "B's index row equals A's");
    assert_eq!(held_b.row.sysid, ops_api::Sysid::new(3));
    assert_eq!(held_b.row.holding, Holding::All);
    for file in &files {
        assert_eq!(
            std::fs::read(b.generation_dir(&key, 2).join(file.path)).unwrap(),
            file.bytes,
            "{}",
            file.path
        );
    }

    let from_b = exported(&b, &[S1], true, true).await;
    let (mut archive_a, mut archive_b) = (open(&from_a), open(&from_b));
    for name in [
        "sortie.json",
        "gcs_events.jsonl",
        "cameras.json",
        "flown_plan.json",
    ] {
        let name = format!("{}{name}", prefix(S1, 2));
        assert_eq!(
            entry(&mut archive_b, &name),
            entry(&mut archive_a, &name),
            "{name} byte-equal"
        );
    }
    assert_eq!(archive_b.sorties[0].source_sysid, Some(3));
}

#[tokio::test]
async fn a_reexport_lists_only_held_files() {
    let a = gcs().await;
    let files = five_files();
    let key = hold(&a, S1, 2, &files).await;
    let photos_only = exported(&a, &[S1], true, false).await;

    let b = gcs_keyed(SEED_A).await;
    let answer = imported(&b, &photos_only, "").await;
    assert_eq!(outcome(&answer, S1), "indexed", "{answer}");
    assert_eq!(b.held(&key).await.unwrap().row.holding, Holding::Some);

    let again = exported(&b, &[S1], true, true).await;
    let mut archive = open(&again);
    let names = entry_names(&archive);
    for name in names.clone() {
        entry(&mut archive, &name);
    }
    let sortie = &archive.sorties[0];
    let listed: Vec<&str> = sortie.files.iter().map(|file| file.path.as_str()).collect();
    let mut expected: Vec<&str> = files
        .iter()
        .map(|file| file.path)
        .filter(|path| *path != VIDEO_PATH)
        .collect();
    expected.sort_unstable();
    assert_eq!(listed, expected, "only what B holds");
    let omitted: Vec<&str> = sortie
        .omitted
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    assert_eq!(omitted, [VIDEO_PATH]);
    assert!(!names.contains(&format!("{}files/{VIDEO_PATH}", prefix(S1, 2))));
}

#[tokio::test]
async fn import_idempotent() {
    let a = gcs().await;
    let k1 = hold(&a, S1, 1, &five_files()).await;
    let k2 = hold(&a, S2, 1, &five_files()).await;
    let archive = exported(&a, &[S1, S2], true, true).await;

    let b = gcs_keyed(SEED_A).await;
    let first = imported(&b, &archive, "").await;
    assert_eq!(outcome(&first, S1), "indexed", "{first}");
    assert_eq!(outcome(&first, S2), "indexed", "{first}");
    let stamps = (stamp(&b, &k1).await, stamp(&b, &k2).await);
    let files = disk(b.archive.root());
    let audits = b.audits(IMPORT_AUDIT).await.len();

    let second = imported(&b, &archive, "").await;
    for sortie in [S1, S2] {
        assert_eq!(outcome(&second, sortie), "unchanged", "{second}");
        assert_eq!(result(&second, sortie)["files_not_added"], 0);
    }
    assert_eq!(
        (stamp(&b, &k1).await, stamp(&b, &k2).await),
        stamps,
        "no index write"
    );
    assert_eq!(
        disk(b.archive.root()),
        files,
        "no file renamed or rewritten"
    );
    assert_eq!(
        b.audits(IMPORT_AUDIT).await.len(),
        audits,
        "no per-sortie audit row"
    );
}

#[tokio::test]
async fn import_never_widens_a_held_generation() {
    let a = gcs().await;
    let files = five_files();
    let key = hold(&a, S1, 2, &files).await;
    let archive = exported(&a, &[S1], true, true).await;

    let b = gcs_keyed(SEED_A).await;
    hold_as(
        &b,
        S1,
        2,
        &without(&files, &[PHOTO_PATH, VIDEO_PATH]),
        |row| SortieIndexRow {
            holding: Holding::Some,
            ..row
        },
    )
    .await;
    let row = b.held(&key).await;
    let stamped = stamp(&b, &key).await;
    let before = disk(&b.sortie_dir(&key));

    let answer = imported(&b, &archive, "").await;
    assert_eq!(outcome(&answer, S1), "unchanged", "{answer}");
    assert_eq!(result(&answer, S1)["files_not_added"], 2);
    assert_eq!(b.held(&key).await, row);
    assert_eq!(stamp(&b, &key).await, stamped);
    assert_eq!(disk(&b.sortie_dir(&key)), before, "nothing published");
}

#[tokio::test]
async fn import_never_overwrites_held_bytes() {
    let a = gcs().await;
    let files = five_files();
    let key = hold(&a, S1, 2, &files).await;
    let archive = exported(&a, &[S1], true, true).await;

    let b = gcs_keyed(SEED_A).await;
    hold(&b, S1, 2, &replaced(&files, PHOTO_PATH, b"another photo")).await;
    let row = b.held(&key).await;
    let before = disk(&b.sortie_dir(&key));

    let answer = imported(&b, &archive, "").await;
    let refused = result(&answer, S1);
    assert_eq!(refused["outcome"], "refused", "{answer}");
    assert_eq!(refused["refusal"]["code"], "archive_conflicts_held");
    assert_eq!(refused["refusal"]["params"], json!({"path": PHOTO_PATH}));
    assert_eq!(b.held(&key).await, row);
    assert_eq!(disk(&b.sortie_dir(&key)), before);
}

#[tokio::test]
async fn import_respects_generations() {
    let a = gcs().await;
    let files = five_files();
    let k1 = hold(&a, S1, 2, &files).await;
    let k2 = hold(&a, S2, 2, &files).await;
    let archive = exported(&a, &[S1, S2], true, true).await;

    let b = gcs_keyed(SEED_A).await;
    hold(&b, S1, 3, &replaced(&files, PHOTO_PATH, b"newer photo")).await;
    hold(&b, S2, 1, &replaced(&files, PHOTO_PATH, b"older photo")).await;
    let newer = b.held(&k1).await;
    let newer_files = disk(&b.sortie_dir(&k1));

    let answer = imported(&b, &archive, "").await;
    let regressed = result(&answer, S1);
    assert_eq!(regressed["outcome"], "refused", "{answer}");
    assert_eq!(regressed["refusal"]["code"], "sortie_generation_regressed");
    assert_eq!(
        regressed["refusal"]["params"],
        json!({"held_generation": 3, "offered_generation": 2})
    );
    assert_eq!(b.held(&k1).await, newer);
    assert_eq!(disk(&b.sortie_dir(&k1)), newer_files);

    assert_eq!(outcome(&answer, S2), "replaced", "{answer}");
    assert_eq!(b.held(&k2).await, a.held(&k2).await);
    for file in &files {
        assert_eq!(
            std::fs::read(b.generation_dir(&k2, 2).join(file.path)).unwrap(),
            file.bytes
        );
    }
    let old = b.generation_dir(&k2, 1);
    eventually(async || (!old.exists()).then_some(())).await;
}

#[tokio::test]
async fn import_repairs_a_damaged_sortie() {
    let a = gcs().await;
    let files = five_files();
    let k1 = hold(&a, S1, 2, &files).await;
    let k2 = hold(&a, S2, 2, &files).await;
    let full = exported(&a, &[S1], true, true).await;
    let photos_only = exported(&a, &[S2], true, false).await;
    let photo = files.iter().find(|file| file.path == PHOTO_PATH).unwrap();
    let corrupt = replaced(&files, PHOTO_PATH, b"\xff\xd8 photo bytez \xff\xd9");

    // Index-named paths only, with index bytes: the video the index does not name stays out.
    let b = gcs_keyed(SEED_A).await;
    let indexed = without(&files, &[VIDEO_PATH]);
    hold_files_as(
        &b,
        &k1,
        2,
        &indexed,
        &without(&corrupt, &[VIDEO_PATH]),
        damaged(ArchiveState::HashMismatch),
    )
    .await;
    let answer = imported(&b, &full, "").await;
    assert_eq!(outcome(&answer, S1), "repaired", "{answer}");
    let repaired = b.held(&k1).await.unwrap();
    assert_eq!(repaired.row.archive, ArchiveState::Ok);
    let mut names: Vec<SortieFile> = indexed.iter().map(indexed_file).collect();
    names.sort_by(|x, y| x.path.cmp(&y.path));
    assert_eq!(repaired.files, names, "the file list is unchanged");
    assert_eq!(
        std::fs::read(b.generation_dir(&k1, 2).join(PHOTO_PATH)).unwrap(),
        photo.bytes
    );
    assert!(
        !b.generation_dir(&k1, 2).join(VIDEO_PATH).exists(),
        "a path the index does not name is not published"
    );

    // `ok` only when every file verifies: the video the archive omits is still missing.
    hold_files_as(
        &b,
        &k2,
        2,
        &files,
        &without(&corrupt, &[VIDEO_PATH]),
        damaged(ArchiveState::FilesMissing),
    )
    .await;
    let answer = imported(&b, &photos_only, "").await;
    assert_eq!(outcome(&answer, S2), "repaired", "{answer}");
    assert_eq!(
        std::fs::read(b.generation_dir(&k2, 2).join(PHOTO_PATH)).unwrap(),
        photo.bytes
    );
    assert_eq!(
        b.archive_state(&k2).await,
        Some(ArchiveState::FilesMissing),
        "not ok while a held file is missing"
    );

    // A crash after the rename, before the commit.
    let c = gcs_keyed(SEED_A).await;
    hold_files_as(
        &c,
        &k1,
        2,
        &indexed,
        &without(&corrupt, &[VIDEO_PATH]),
        damaged(ArchiveState::HashMismatch),
    )
    .await;
    let row = c.held(&k1).await;
    let died = c.hooks.die_before_commit();
    let mut task = spawn_import(&c, &full, "");
    reached("the import reached its commit", died, &mut task).await;
    task.abort();
    let _ = task.await;
    let c = c.restart().await;
    assert_eq!(c.held(&k1).await, row, "the index is as before");
    let answer = imported(&c, &full, "").await;
    assert_eq!(outcome(&answer, S1), "repaired", "{answer}");
    assert_eq!(c.archive_state(&k1).await, Some(ArchiveState::Ok));
    let check = full_check(&c).await;
    assert_eq!(orphan_paths(&check), Vec::<String>::new(), "{check}");
}

#[tokio::test]
async fn a_deleted_sortie_returns_only_when_asked() {
    let a = gcs().await;
    let key = hold(&a, S1, 2, &five_files()).await;
    let archive = exported(&a, &[S1], true, true).await;

    let b = gcs_keyed(SEED_A).await;
    hold(&b, S1, 2, &five_files()).await;
    let (status, deleted) = b.delete(S1, reason()).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    let mut seen = b.deleted.clone();
    seen.wait_for(|count| *count >= 1).await.unwrap();
    let tombstones = b.tombstones(&key).await;
    assert_eq!(tombstones.len(), 1);
    let deleted_at = tombstones[0]["deleted_at_ms"].clone();

    let answer = imported(&b, &archive, "").await;
    let refused = result(&answer, S1);
    assert_eq!(refused["outcome"], "refused", "{answer}");
    assert_eq!(refused["refusal"]["code"], "sortie_was_deleted");
    assert_eq!(
        refused["refusal"]["params"],
        json!({"deleted_at_ms": deleted_at, "generation": 2})
    );
    assert!(b.held(&key).await.is_none());

    let answer = imported(&b, &archive, "include_deleted=true").await;
    assert_eq!(outcome(&answer, S1), "indexed", "{answer}");
    assert_eq!(b.held(&key).await, a.held(&key).await);
    assert_eq!(b.tombstones(&key).await.len(), 1, "the tombstone is kept");
}

#[tokio::test]
async fn a_foreign_signer_needs_an_admin_who_names_it() {
    let a = gcs().await;
    let key = hold(&a, S1, 2, &five_files()).await;
    let archive = exported(&a, &[S1], true, true).await;
    let fingerprint = a.signer.fingerprint();

    let b = gcs_keyed(SEED_B).await;
    let (status, refused) = import(&b, &archive, "").await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "archive_signer_unknown");
    assert_eq!(
        refused["params"],
        json!({
            "signer_fingerprint": fingerprint,
            "claimed_gcs_id": a.signer.identity.gcs_id(),
        })
    );

    let (status, refused) = import(
        &b,
        &archive,
        &format!("accept_signer={}", b.signer.fingerprint()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "another fingerprint: {refused}"
    );
    assert_eq!(refused["code"], "archive_signer_unknown");

    b.act_as(Role::Operator);
    let (status, refused) = import(&b, &archive, &format!("accept_signer={fingerprint}")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert!(b.held(&key).await.is_none(), "nothing imported yet");

    b.act_as(Role::Admin);
    let answer = imported(&b, &archive, &format!("accept_signer={fingerprint}")).await;
    assert_eq!(
        answer["signer"],
        json!({"fingerprint": fingerprint, "trust": "accepted"})
    );
    assert_eq!(outcome(&answer, S1), "indexed", "{answer}");
}

#[tokio::test]
async fn a_busy_sortie_is_refused_alone() {
    let a = gcs().await;
    let files = five_files();
    for sortie in [S1, S2, S3, S4, S5, S6] {
        hold(&a, sortie, 2, &files).await;
    }
    let archive = exported(&a, &[S1, S2, S3, S4, S5, S6], true, true).await;

    let b = gcs_keyed(SEED_A).await;
    let listed: Vec<(&str, &[u8])> = files
        .iter()
        .map(|file| (file.path, file.bytes.as_slice()))
        .collect();
    b.companion.list(vec![
        Listed::new(S1, 2, &listed),
        Listed::new(S2, 1, &listed),
    ]);
    // S1: a retrieval holds the slot.
    let _gate = b.companion.pace();
    let (status, job) = b
        .call(
            "POST",
            "/vehicles/3/retrievals",
            Some(json!({"sortie_id": S1})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    // S2: a release waits on the vehicle.
    let k2 = hold(&b, S2, 1, &files).await;
    let _release = b.call_detached(
        "POST",
        &format!("/sorties/{DEVICE}/{S2}/release"),
        Some(json!({"generation": 1})),
    );
    eventually(async || {
        let pending: i64 = b
            .store
            .read(|conn| {
                Ok::<_, StoreError>(conn.query_row(
                    "SELECT COUNT(*) FROM sortie_releases WHERE state = 'pending'",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap();
        (pending == 1).then_some(())
    })
    .await;
    // S4: an export streams it.
    hold(&b, S4, 1, &files).await;
    let (exporting, _let_go) = b.hooks.pause_export_at("manifest.json");
    let mut export = spawn_export(&b, &[S4], true, true);
    reached("the export holds S4", exporting, &mut export).await;
    // S5: an open job names it.
    b.insert_job(
        S5,
        2,
        "interrupted",
        Some("companion_unreachable"),
        &[("events.jsonl", &b"x"[..])],
    )
    .await;
    // S6: a deletion is cleaning up.
    hold(&b, S6, 1, &files).await;
    let (deleting, _cleanup) = b.pause_after_commit();
    let _delete = b.call_detached("DELETE", &format!("/sorties/{DEVICE}/{S6}"), Some(reason()));
    deleting.await.expect("the deletion committed");

    let answer = imported(&b, &archive, "").await;
    for (sortie, code) in [
        (S1, "retrieval_in_progress"),
        (S2, "release_in_progress"),
        (S4, "sortie_export_in_progress"),
        (S5, "retrieval_in_progress"),
        (S6, "sortie_deletion_in_progress"),
    ] {
        let refused = result(&answer, sortie);
        assert_eq!(refused["outcome"], "refused", "{sortie}: {answer}");
        assert_eq!(refused["refusal"]["code"], code, "{sortie}: {answer}");
    }
    assert_eq!(outcome(&answer, S3), "indexed", "{answer}");
    assert_eq!(b.held(&k2).await.unwrap().row.generation.get(), 1);
}

#[tokio::test]
async fn a_crash_mid_import_leaves_index_and_disk_agreeing() {
    let a = gcs().await;
    let files = five_files();
    let key = hold(&a, S1, 2, &files).await;
    let archive = exported(&a, &[S1], true, true).await;

    // Files moved, no commit, no restore marker: the restart sweeps the unnamed generation.
    let b = gcs_keyed(SEED_A).await;
    let died = b.hooks.die_before_commit();
    let mut task = spawn_import(&b, &archive, "");
    reached("the import reached its commit", died, &mut task).await;
    task.abort();
    let _ = task.await;
    assert!(
        b.generation_dir(&key, 2).exists(),
        "the files moved before the commit"
    );
    let b = b.restart().await;
    assert!(b.held(&key).await.is_none());
    assert!(
        !b.generation_dir(&key, 2).exists(),
        "the unnamed generation is swept"
    );
    assert_eq!(tree(&b.staging), Vec::<String>::new(), "staging removed");
    let answer = imported(&b, &archive, "").await;
    assert_eq!(outcome(&answer, S1), "indexed", "{answer}");
    assert_eq!(b.held(&key).await, a.held(&key).await);

    // With the restore marker the generation stays for a person, listed as an orphan.
    let c = gcs_keyed(SEED_A).await;
    c.mark_restored();
    let died = c.hooks.die_before_commit();
    let mut task = spawn_import(&c, &archive, "");
    reached("the import reached its commit", died, &mut task).await;
    task.abort();
    let _ = task.await;
    let c = c.restart().await;
    assert!(c.held(&key).await.is_none());
    assert_eq!(tree(&c.staging), Vec::<String>::new(), "staging removed");
    let check = full_check(&c).await;
    assert_eq!(
        orphan(&check, &generation_path(S1, 2))["why"],
        "unnamed_generation"
    );
    let answer = imported(&c, &archive, "").await;
    assert_eq!(outcome(&answer, S1), "indexed", "{answer}");
    assert_eq!(c.held(&key).await, a.held(&key).await);

    // Dead after the upload, before anything was verified.
    let d = gcs_keyed(SEED_A).await;
    let died = d.hooks.die_after_upload();
    let mut task = spawn_import(&d, &archive, "");
    reached("the upload arrived", died, &mut task).await;
    task.abort();
    let _ = task.await;
    assert!(!tree(&d.staging).is_empty(), "the upload sits in staging");
    let d = d.restart().await;
    assert_eq!(tree(&d.staging), Vec::<String>::new(), "staging removed");
    assert!(d.held(&key).await.is_none());
    let answer = imported(&d, &archive, "").await;
    assert_eq!(outcome(&answer, S1), "indexed", "{answer}");
}

#[tokio::test]
async fn a_full_disk_publishes_nothing() {
    let a = gcs().await;
    let line = b"{\"t_ms\":0,\"lat\":37.5,\"lon\":127.0,\"alt_m\":50.0}\n";
    let files = replaced(
        &five_files(),
        "channels/vehicle.position.jsonl",
        &line.repeat(20_000),
    );
    let key = hold(&a, S1, 2, &files).await;
    let archive = exported(&a, &[S1], true, true).await;
    let length = archive.len() as u64;
    let entries: u64 = open(&archive)
        .manifest
        .entries
        .iter()
        .map(|entry| entry.bytes)
        .sum();
    assert!(entries > length + 1, "the entries inflate past the upload");

    let b = gcs_keyed(SEED_A).await;
    let nothing_published = async |b: &Gcs| {
        assert_eq!(tree(&b.staging), Vec::<String>::new(), "staging removed");
        assert!(b.held(&key).await.is_none());
        assert_eq!(
            tree(b.archive.root()),
            Vec::<String>::new(),
            "nothing published"
        );
    };

    *b.free_bytes.lock().unwrap() = length + STORAGE_FLOOR_BYTES - 1;
    let (status, refused) = import(&b, &archive, "").await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "gcs_storage_insufficient");
    assert_eq!(
        refused["params"],
        json!({
            "needed_bytes": length + STORAGE_FLOOR_BYTES,
            "free_bytes": length + STORAGE_FLOOR_BYTES - 1,
        }),
        "before receiving: Content-Length + 2 GiB"
    );
    nothing_published(&b).await;

    *b.free_bytes.lock().unwrap() = entries + STORAGE_FLOOR_BYTES - 1;
    let (status, refused) = import(&b, &archive, "").await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "gcs_storage_insufficient");
    assert_eq!(
        refused["params"],
        json!({
            "needed_bytes": entries + STORAGE_FLOOR_BYTES,
            "free_bytes": entries + STORAGE_FLOOR_BYTES - 1,
        }),
        "after verifying: the entries' signed bytes + 2 GiB"
    );
    nothing_published(&b).await;

    *b.free_bytes.lock().unwrap() = 1 << 50;
    b.hooks
        .fail_staging_writes_of(&format!("files/{PHOTO_PATH}"));
    let (status, refused) = import(&b, &archive, "").await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "gcs_storage_insufficient");
    assert!(
        refused["params"]["needed_bytes"].is_u64() && refused["params"]["free_bytes"].is_u64(),
        "{refused}"
    );
    nothing_published(&b).await;
}

/// A body that sends `first` and then nothing, ever. `polled` resolves when the server asks for
/// more.
struct Stalling {
    first: Option<Bytes>,
    polled: Option<oneshot::Sender<()>>,
}

impl http_body::Body for Stalling {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, Self::Error>>> {
        if let Some(first) = self.first.take() {
            return Poll::Ready(Some(Ok(http_body::Frame::data(first))));
        }
        if let Some(polled) = self.polled.take() {
            let _ = polled.send(());
        }
        Poll::Pending
    }
}

#[tokio::test(start_paused = true)]
async fn one_import_at_a_time_and_a_stalled_upload_lets_go() {
    let a = gcs().await;
    let key = hold(&a, S1, 2, &five_files()).await;
    let archive = exported(&a, &[S1], true, true).await;

    let b = gcs_keyed(SEED_A).await;
    let (polled, waiting) = oneshot::channel();
    let request = Request::builder()
        .method("POST")
        .uri(format!("{PREFIX}/sorties/import"))
        .header("host", "localhost")
        .header("content-type", "application/octet-stream")
        .header("content-length", archive.len().to_string())
        .body(Body::new(Stalling {
            first: Some(Bytes::copy_from_slice(&archive[..archive.len() / 2])),
            polled: Some(polled),
        }))
        .unwrap();
    let router = b.router.clone();
    let mut stalled =
        tokio::spawn(async move { answer(router.oneshot(request).await.unwrap()).await });
    reached(
        "the server took the first half and waits for more",
        waiting,
        &mut stalled,
    )
    .await;

    let (status, busy) = import(&b, &archive, "").await;
    assert_eq!(status, StatusCode::CONFLICT, "{busy}");
    assert_eq!(busy["code"], "archive_import_running");

    // Nothing more arrives; the paused clock moves on past upload_idle.
    let (status, timed_out) = stalled.await.unwrap();
    assert_eq!(status, StatusCode::REQUEST_TIMEOUT, "{timed_out}");
    assert_eq!(timed_out["code"], "upload_timeout");
    assert_eq!(tree(&b.staging), Vec::<String>::new(), "staging removed");

    let answer = imported(&b, &archive, "").await;
    assert_eq!(outcome(&answer, S1), "indexed", "{answer}");
    assert!(b.held(&key).await.is_some());
}

#[tokio::test]
async fn replace_never_drops_a_file_the_source_omitted() {
    let a = gcs().await;
    let files = five_files();
    let key = hold(&a, S1, 2, &files).await;
    let photos_only = exported(&a, &[S1], true, false).await;

    let b = gcs_keyed(SEED_A).await;
    let older = replaced(&files, "events.jsonl", b"{\"older\":true}\n");
    hold(&b, S1, 1, &older).await;
    let row = b.held(&key).await;
    let before = disk(&b.sortie_dir(&key));

    let answer = imported(&b, &photos_only, "").await;
    let refused = result(&answer, S1);
    assert_eq!(refused["outcome"], "refused", "{answer}");
    assert_eq!(refused["refusal"]["code"], "archive_omits_held_files");
    assert_eq!(
        refused["refusal"]["params"],
        json!({"path": VIDEO_PATH, "count": 1})
    );
    assert_eq!(b.held(&key).await, row, "g1 unchanged");
    assert_eq!(disk(&b.sortie_dir(&key)), before);
}

#[tokio::test]
async fn import_audits_each_changed_sortie_with_sysid() {
    let a = gcs().await;
    let files = five_files();
    hold(&a, S1, 2, &files).await;
    let k2 = hold_as(&a, S2, 2, &files, |row| SortieIndexRow {
        sysid: None,
        ..row
    })
    .await;
    hold(&a, S3, 2, &files).await;
    let archive = exported(&a, &[S1, S2, S3], true, true).await;

    let b = gcs_keyed(SEED_A).await;
    hold(&b, S3, 3, &files).await;
    let answer = imported(&b, &archive, "").await;
    assert_eq!(outcome(&answer, S1), "indexed", "{answer}");
    assert_eq!(outcome(&answer, S2), "indexed", "{answer}");
    assert_eq!(outcome(&answer, S3), "refused", "{answer}");
    assert_eq!(answer["archive_sha256"], sha_hex(&archive));
    assert_eq!(
        b.held(&k2).await.unwrap().row.sysid,
        None,
        "source_sysid null"
    );

    let audits = b.audits(IMPORT_AUDIT).await;
    assert_eq!(audits.len(), 2, "one row per changed sortie: {audits:?}");
    let row = |sortie: &str| {
        audits
            .iter()
            .find(|row| row["sortie_id"] == sortie)
            .unwrap_or_else(|| panic!("a row for {sortie} in {audits:?}"))
    };
    for sortie in [S1, S2] {
        let audit = row(sortie);
        assert_eq!(audit["device_id"], DEVICE);
        assert_eq!(audit["generation"], 2);
        assert_eq!(audit["outcome"], "indexed");
        assert_eq!(audit["signer"]["fingerprint"], a.signer.fingerprint());
        assert_eq!(audit["archive_sha256"], sha_hex(&archive));
    }
    assert_eq!(row(S1)["sysid"], 3);
    assert!(
        row(S2).get("sysid").is_none(),
        "no sysid key when none is known: {}",
        row(S2)
    );
}
