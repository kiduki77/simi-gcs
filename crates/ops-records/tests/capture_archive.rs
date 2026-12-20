//! Acceptance tests for capture records in sortie archives and the `clock_anchor` event (design
//! G6-18, rows A1, A2, A5-A7, E1, and the export half of J11). Two GCSes are two harnesses keyed
//! from seeds; every archive here is one an export wrote, or one rebuilt and signed again with
//! the exporter's key.

mod support;

use std::collections::BTreeMap;
use std::io::{Cursor, Read, Write};
use std::time::{Duration, Instant, SystemTime};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt as _;
use ops_api::{Stamp, Sysid};
use ops_records::archive_io::ArchiveSigner;
use ops_records::capture_join::{JoinError, JoinInput, join};
use ops_records::index::{Holding, SortieKey};
use ops_records::{EventKind, GcsEvent, RecordOrigin};
use record_api::archive::{
    self, ContextStatus, Exporter, InvalidReason, MediaChoice, SortieInput, VerifiedArchive,
};
use record_api::capture::{CaptureRecord, CaptureSet};
use serde_json::{Value, json};
use simi_store::StoreError;
use simi_store::rusqlite::params;
use support::captures::*;
use support::*;
use tower::ServiceExt as _;
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

const CALIBRATION: &str = "test__mapper@1";

/// Two photos over Seoul, each with its shutter and pose.
fn captured_flight() -> SortieDir {
    let mut sortie = SortieDir::flight();
    for (i, path) in ["photos/0001.jpg", "photos/0002.jpg"]
        .into_iter()
        .enumerate()
    {
        let fc = ARMED_FC + (100 + 10 * i as u64) * S;
        sortie.bracket(fc, &Pose::good());
        sortie.shot(
            fc,
            i as u32 + 1,
            fc_stamp(fc, Some(MS)),
            path,
            &Exif::exposure_only(),
        );
    }
    sortie
}

/// A GCS whose key is `seed`.
async fn gcs_keyed(seed: [u8; 32]) -> Gcs {
    gcs_with(Options {
        seed,
        ..Options::default()
    })
    .await
}

async fn hold_dir(gcs: &Gcs, sortie: &str, at: u64, dir: &SortieDir) -> SortieKey {
    let key = key(sortie);
    dir.write_to(&gcs.generation_dir(&key, at));
    gcs.put_row(dir.indexed(sortie, at), now_ms()).await;
    key
}

fn prefix(sortie: &str, at: u64) -> String {
    format!("sorties/{DEVICE}/{sortie}/g{at}/")
}

async fn body_bytes(body: Body) -> (Vec<u8>, bool) {
    let mut body = body;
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

/// An export that must arrive whole.
async fn exported(gcs: &Gcs, sorties: &[&str], photos: bool) -> Vec<u8> {
    let keys: Vec<Value> = sorties
        .iter()
        .map(|sortie| json!({"device_id": DEVICE, "sortie_id": sortie}))
        .collect();
    let request = Request::builder()
        .method("POST")
        .uri(format!("{PREFIX}/sorties/export"))
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"keys": keys, "media": {"photos": photos, "video": true}}).to_string(),
        ))
        .unwrap();
    let response = gcs.router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let (bytes, complete) = body_bytes(response.into_body()).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert!(complete, "the stream ended cleanly");
    bytes
}

async fn import(gcs: &Gcs, archive: &[u8], query: &str) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(format!("{PREFIX}/sorties/import?{query}"))
        .header("host", "localhost")
        .header("content-type", "application/octet-stream")
        .header("content-length", archive.len().to_string())
        .body(Body::from(archive.to_vec()))
        .unwrap();
    let response = gcs.router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let (bytes, _) = body_bytes(response.into_body()).await;
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes))),
    )
}

async fn imported(gcs: &Gcs, archive: &[u8], signer: &str) -> Value {
    let (status, answer) = import(gcs, archive, &format!("accept_signer={signer}")).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    answer
}

fn outcome(answer: &Value, sortie: &str) -> String {
    answer["results"]
        .as_array()
        .unwrap_or_else(|| panic!("results in {answer}"))
        .iter()
        .find(|result| result["sortie_id"] == sortie)
        .and_then(|result| result["outcome"].as_str())
        .unwrap_or_default()
        .to_owned()
}

fn open(bytes: &[u8]) -> VerifiedArchive<Cursor<Vec<u8>>> {
    archive::open(Cursor::new(bytes.to_vec()))
        .unwrap_or_else(|error| panic!("the archive opens: {error:?}"))
}

fn entry(archive: &mut VerifiedArchive<Cursor<Vec<u8>>>, name: &str) -> Vec<u8> {
    let mut out = Vec::new();
    archive
        .extract(name, &mut out)
        .unwrap_or_else(|error| panic!("{name} extracts: {error:?}"));
    out
}

fn names(archive: &VerifiedArchive<Cursor<Vec<u8>>>) -> Vec<String> {
    archive
        .manifest
        .entries
        .iter()
        .map(|entry| entry.name.clone())
        .collect()
}

fn lines(bytes: &[u8]) -> Vec<Value> {
    bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect()
}

/// Every entry of a ZIP but `manifest.json` and `signature.json`, by name.
fn unzip(bytes: &[u8]) -> BTreeMap<String, Vec<u8>> {
    let mut zip = ZipArchive::new(Cursor::new(bytes.to_vec())).unwrap();
    let mut entries = BTreeMap::new();
    for at in 0..zip.len() {
        let mut entry = zip.by_index(at).unwrap();
        let name = entry.name().unwrap().into_owned();
        let mut content = Vec::new();
        entry.read_to_end(&mut content).unwrap();
        entries.insert(name, content);
    }
    entries
}

/// `archive` with its entries changed by `edit`, its manifest listing the new digests and sizes,
/// and signed again by `signer`.
fn resigned(
    archive: &[u8],
    signer: &TestSigner,
    edit: impl FnOnce(&mut BTreeMap<String, Vec<u8>>),
) -> Vec<u8> {
    use base64::Engine as _;
    let b64 = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let mut entries = unzip(archive);
    let mut manifest: Value = serde_json::from_slice(&entries["manifest.json"]).unwrap();
    entries.remove("manifest.json");
    entries.remove("signature.json");
    edit(&mut entries);
    manifest["entries"] = entries
        .iter()
        .map(|(name, bytes)| json!({"name": name, "sha256": sha_hex(bytes), "bytes": bytes.len()}))
        .collect();
    let manifest = serde_json::to_vec(&manifest).unwrap();
    let signature = serde_json::to_vec(&json!({
        "format": "simi-sortie-archive-signature",
        "version": 1,
        "signer": {"certificate": b64(&signer.certificate_der())},
        "signature": b64(&signer.sign_manifest(&manifest)),
    }))
    .unwrap();
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default();
    for (name, bytes) in [
        ("manifest.json".to_owned(), manifest),
        ("signature.json".to_owned(), signature),
    ]
    .into_iter()
    .chain(entries)
    {
        zip.start_file(name.as_str(), options).unwrap();
        zip.write_all(&bytes).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

/// The lines of `captures.jsonl` in `entries`, changed by `edit`.
fn edit_records(
    entries: &mut BTreeMap<String, Vec<u8>>,
    name: &str,
    edit: impl FnOnce(&mut Vec<Value>),
) {
    let mut records = lines(&entries[name]);
    edit(&mut records);
    let mut bytes = Vec::new();
    for record in records {
        bytes.extend(serde_json::to_vec(&record).unwrap());
        bytes.push(b'\n');
    }
    entries.insert(name.to_owned(), bytes);
}

#[tokio::test]
async fn captures_round_trip_in_archive() {
    let a = gcs().await;
    *a.context.cameras.lock().unwrap() = Some(vec![mapping_camera()]);
    let key = hold_dir(&a, S1, 2, &captured_flight()).await;
    let from_a = exported(&a, &[S1], true).await;

    let mut archive_a = open(&from_a);
    assert_eq!(archive_a.manifest.version, 2);
    let captures = &archive_a.sorties[0].context.captures;
    assert_eq!(captures.status, ContextStatus::Included);
    assert_eq!(captures.calibrations, [CALIBRATION]);
    let prefix = prefix(S1, 2);
    let captures_entry = format!("{prefix}captures.jsonl");
    let calibration_entry = format!("{prefix}calibration/{CALIBRATION}.json");
    let listed = names(&archive_a);
    assert!(listed.contains(&captures_entry), "{listed:?}");
    assert!(listed.contains(&calibration_entry), "{listed:?}");
    let records = lines(&entry(&mut archive_a, &captures_entry));
    let photos: Vec<&str> = records
        .iter()
        .map(|record| record["image"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(photos, ["photos/0001.jpg", "photos/0002.jpg"]);
    for record in &records {
        serde_json::from_value::<CaptureRecord>(record.clone())
            .unwrap_or_else(|error| panic!("a record line parses: {error}: {record}"));
    }

    let b = gcs_keyed(SEED_B).await;
    *b.context.cameras.lock().unwrap() = Some(vec![camera(
        "test__other",
        (0.0357, 0.0238),
        0.035,
        (9504, 6336),
        catalog_api::Shutter::Rolling,
    )]);
    let answer = imported(&b, &from_a, &a.signer.fingerprint()).await;
    assert_eq!(outcome(&answer, S1), "indexed", "{answer}");
    assert!(b.held(&key).await.is_some());

    let from_b = exported(&b, &[S1], true).await;
    let mut archive_b = open(&from_b);
    assert_eq!(archive_b.manifest.version, 2);
    for name in [
        format!("{prefix}sortie.json"),
        captures_entry.clone(),
        calibration_entry.clone(),
    ] {
        assert_eq!(
            entry(&mut archive_b, &name),
            entry(&mut archive_a, &name),
            "{name}: B re-exports A's captures verbatim, never re-joined with its own cameras"
        );
    }
}

/// The fingerprint of the key that signed `archive`.
fn signer_of(archive: &[u8]) -> String {
    open(archive).signer_fingerprint.to_string()
}

#[tokio::test]
async fn v1_archive_still_opens() {
    let v1 = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../record-api/tests/fixtures/minimal-v1.simisortie"),
    )
    .expect("the record-api v1 fixture");
    let opened = open(&v1);
    assert_eq!(opened.manifest.version, 1);
    assert_eq!(
        opened.sorties[0].context.captures.status,
        ContextStatus::Unavailable
    );
    let sortie = opened.sorties[0].sortie_id.clone();
    let generation = opened.sorties[0].generation;

    let gcs = gcs().await;
    let answer = imported(&gcs, &v1, &signer_of(&v1)).await;
    assert_eq!(outcome(&answer, &sortie), "indexed", "{answer}");

    let again = exported(&gcs, &[&sortie], true).await;
    let archive = open(&again);
    assert_eq!(archive.manifest.version, 2, "an export always writes v2");
    let captures = &archive.sorties[0].context.captures;
    assert_eq!(
        captures.status,
        ContextStatus::Unavailable,
        "the stored v1 sortie.json reads as captures unavailable"
    );
    assert!(captures.calibrations.is_empty());
    let prefix = prefix(&sortie, generation);
    assert!(
        !names(&archive)
            .iter()
            .any(|name| name.starts_with(&format!("{prefix}calibration/"))
                || *name == format!("{prefix}captures.jsonl")),
        "{:?}",
        names(&archive)
    );
}

#[tokio::test]
async fn import_refuses_bad_captures() {
    let a = gcs().await;
    *a.context.cameras.lock().unwrap() = Some(vec![mapping_camera()]);
    let key = hold_dir(&a, S1, 2, &captured_flight()).await;
    let good = exported(&a, &[S1], true).await;
    let captures = format!("{}captures.jsonl", prefix(S1, 2));
    assert!(
        names(&open(&good)).contains(&captures),
        "the export carries captures.jsonl to tamper with"
    );

    let unparsable = resigned(&good, &a.signer, |entries| {
        entries.insert(captures.clone(), b"{\"image\": not json\n".to_vec());
    });
    let repeated_seq = resigned(&good, &a.signer, |entries| {
        edit_records(entries, &captures, |records| {
            records[1]["seq"] = records[0]["seq"].clone();
        });
    });
    let unknown_photo = resigned(&good, &a.signer, |entries| {
        edit_records(entries, &captures, |records| {
            records[1]["image"]["name"] = json!("photos/ghost.jpg");
        });
    });
    let unlisted_calibration = resigned(&good, &a.signer, |entries| {
        edit_records(entries, &captures, |records| {
            records[0]["camera"]["calibration"] = json!("test__mapper@2");
        });
    });

    let b = gcs_keyed(SEED_B).await;
    let fingerprint = a.signer.fingerprint();
    let control = resigned(&good, &a.signer, |_| {});
    for (label, archive) in [
        ("unparsable captures.jsonl", unparsable),
        ("a seq that does not increase", repeated_seq),
        ("an image in neither files nor omitted", unknown_photo),
        (
            "a calibration the sortie does not list",
            unlisted_calibration,
        ),
    ] {
        let (status, body) = import(&b, &archive, &format!("accept_signer={fingerprint}")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{label}: {body}");
        assert_eq!(body["code"], "archive_invalid", "{label}: {body}");
        assert_eq!(
            body["params"]["reason"], "listing",
            "{label}: a bad context file"
        );
        assert!(b.held(&key).await.is_none(), "{label}: nothing indexed");
        assert!(
            !b.generation_dir(&key, 2).exists(),
            "{label}: nothing published"
        );
    }
    let answer = imported(&b, &control, &fingerprint).await;
    assert_eq!(
        outcome(&answer, S1),
        "indexed",
        "the same archive re-signed unchanged imports: {answer}"
    );
}

#[tokio::test]
async fn export_without_photos_keeps_captures() {
    let a = gcs().await;
    *a.context.cameras.lock().unwrap() = Some(vec![mapping_camera()]);
    let key = hold_dir(&a, S1, 2, &captured_flight()).await;
    let without = exported(&a, &[S1], false).await;

    let mut archive = open(&without);
    let sortie = archive.sorties[0].clone();
    assert_eq!(sortie.context.captures.status, ContextStatus::Included);
    let omitted: Vec<&str> = sortie
        .omitted
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    assert!(
        sortie.files.iter().all(|file| file.role != "capture"),
        "no photo in the archive"
    );
    let captures_entry = format!("{}captures.jsonl", prefix(S1, 2));
    let from_a = entry(&mut archive, &captures_entry);
    for record in lines(&from_a) {
        let name = record["image"]["name"].as_str().unwrap().to_owned();
        assert!(
            omitted.contains(&name.as_str()),
            "{name} names an omitted file"
        );
    }

    let b = gcs_keyed(SEED_B).await;
    let answer = imported(&b, &without, &a.signer.fingerprint()).await;
    assert_eq!(outcome(&answer, S1), "indexed", "{answer}");
    assert_eq!(b.held(&key).await.unwrap().row.holding, Holding::Some);
    let again = exported(&b, &[S1], false).await;
    let mut archive_b = open(&again);
    assert_eq!(
        entry(&mut archive_b, &captures_entry),
        from_a,
        "the import kept them"
    );
}

#[tokio::test]
async fn join_failure_marks_unavailable() {
    // An events.jsonl the join cannot read.
    let sortie = captured_flight();
    let dir = tempfile::TempDir::new().unwrap();
    sortie.write_to(dir.path());
    std::fs::remove_file(dir.path().join("events.jsonl")).unwrap();
    std::fs::create_dir(dir.path().join("events.jsonl")).unwrap();
    let joined = join(&JoinInput {
        sortie: sortie.indexed(S1, 2),
        dir: dir.path().to_owned(),
        cameras: vec![mapping_camera()],
        anchors: Vec::new(),
        flown_upload_id: None,
    });
    assert!(
        matches!(joined, Err(JoinError::Unreadable { .. })),
        "{joined:?}"
    );

    let a = gcs().await;
    *a.context.cameras.lock().unwrap() = Some(vec![mapping_camera()]);

    // Held without its events.jsonl: the shutter log is not there to read. The export goes on.
    let partial = captured_flight();
    let key = key(S2);
    partial.write_to(&a.generation_dir(&key, 1));
    std::fs::remove_file(a.generation_dir(&key, 1).join("events.jsonl")).unwrap();
    let mut row = partial.indexed(S2, 1);
    row.files.retain(|file| file.path != "events.jsonl");
    row.row.holding = Holding::Some;
    a.put_row(row, now_ms()).await;
    // No photo at all.
    let mut bare = SortieDir::flight();
    bare.bracket(ARMED_FC + 100 * S, &Pose::good());
    bare.shutter(1, 1, fc_stamp(ARMED_FC + 100 * S, Some(MS)));
    hold_dir(&a, S3, 1, &bare).await;

    let bytes = exported(&a, &[S2, S3], true).await;
    let archive = open(&bytes);
    let listed = names(&archive);
    for (sortie, status) in [
        (S2, ContextStatus::Unavailable),
        (S3, ContextStatus::Absent),
    ] {
        let json = archive
            .sorties
            .iter()
            .find(|json| json.sortie_id == sortie)
            .unwrap();
        assert_eq!(json.context.captures.status, status, "{sortie}");
        assert!(json.context.captures.calibrations.is_empty(), "{sortie}");
        assert!(
            !listed.contains(&format!("{}captures.jsonl", prefix(sortie, 1))),
            "{sortie}: no captures.jsonl, never a partial one"
        );
    }

    // A record line over 4 KiB is refused before a byte is written, never truncated.
    hold_dir(&a, S4, 1, &captured_flight()).await;
    let mut archive = open(&exported(&a, &[S4], true).await);
    let mut sortie = archive.sorties[0].clone();
    let prefix = prefix(S4, 1);
    let mut set = CaptureSet {
        records: lines(&entry(&mut archive, &format!("{prefix}captures.jsonl")))
            .into_iter()
            .map(|record| serde_json::from_value(record).unwrap())
            .collect(),
        calibrations: vec![
            serde_json::from_slice(&entry(
                &mut archive,
                &format!("{prefix}calibration/{CALIBRATION}.json"),
            ))
            .unwrap(),
        ],
    };
    sortie.context.gcs_events.status = ContextStatus::Absent;
    sortie.context.cameras.status = ContextStatus::Absent;
    sortie.context.flown_plan.status = ContextStatus::Absent;
    let inputs = |set: CaptureSet| archive::ArchiveInputs {
        export_id: "0123456789abcdef0123456789abcdef".to_owned(),
        created_at_ms: ARMED_AT,
        exporter: Exporter {
            gcs_id: a.signer.gcs_id(),
            software_version: "test".to_owned(),
        },
        media: MediaChoice {
            photos: true,
            video: true,
        },
        sorties: vec![SortieInput {
            sortie: sortie.clone(),
            gcs_events: None,
            cameras: None,
            flown_plan: None,
            captures: Some(set),
        }],
    };
    assert_eq!(archive::check(&inputs(set.clone())), Ok(()));
    set.records[0].camera.as_mut().unwrap().serial = Some("x".repeat(5_000));
    assert_eq!(
        archive::check(&inputs(set)),
        Err(InvalidReason::TooLarge),
        "a captures.jsonl line over 4 KiB"
    );
}

#[tokio::test]
async fn clock_anchor_event_is_listed() {
    let a = gcs().await;
    let at_ms = ARMED_AT + 1_000;
    a.recorder.record(GcsEvent {
        at: Stamp {
            wall: SystemTime::UNIX_EPOCH + Duration::from_millis(at_ms as u64),
            mono: Instant::now(),
        },
        sysid: Sysid::new(3),
        origin: RecordOrigin::Real,
        kind: EventKind::ClockAnchor {
            fc_boot_ns: ARMED_FC + S,
            utc_ns: utc_of(ARMED_FC + S),
            sigma_ns: 4 * MS,
        },
    });
    a.recorder.flush().await;
    let params = json!({
        "fc_boot_ns": ARMED_FC + S,
        "utc_ns": utc_of(ARMED_FC + S),
        "sigma_ns": 4 * MS,
    });

    let (status, page) = a.call("GET", "/events?kind=clock_anchor", None).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let events = page["events"].as_array().unwrap();
    assert_eq!(events.len(), 1, "{page}");
    assert_eq!(events[0]["kind"], "clock_anchor");
    assert_eq!(events[0]["sysid"], 3);
    assert_eq!(events[0]["at_wall"], at_ms);
    assert_eq!(events[0]["params"], params);

    *a.context.cameras.lock().unwrap() = Some(vec![mapping_camera()]);
    hold_dir(&a, S1, 2, &captured_flight()).await;
    let mut archive = open(&exported(&a, &[S1], true).await);
    let events = lines(&entry(
        &mut archive,
        &format!("{}gcs_events.jsonl", prefix(S1, 2)),
    ));
    let anchors: Vec<&Value> = events
        .iter()
        .filter(|event| event["kind"] == "clock_anchor")
        .collect();
    assert_eq!(anchors.len(), 1, "{events:?}");
    assert_eq!(anchors[0]["params"], params);
    assert_eq!(anchors[0]["at_wall"], at_ms);
}

/// A `clock_anchor` row of sysid 3, as the recorder writes it.
async fn seed_anchor(gcs: &Gcs, at_wall: i64, fc_boot_ns: u64, utc_ns: i64, sigma_ns: u64) {
    let params = json!({"fc_boot_ns": fc_boot_ns, "utc_ns": utc_ns, "sigma_ns": sigma_ns});
    gcs.store
        .write(simi_store::Durability::Normal, move |tx| {
            tx.execute(
                "INSERT INTO gcs_events (at_wall, at_mono, sysid, kind, params_json, origin)
                 VALUES (?1, 0, 3, 'clock_anchor', ?2, 'real')",
                params![at_wall, params.to_string()],
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
}

/// J11, export half: an export reads anchors logged before arming.
#[tokio::test]
async fn anchor_window_margin() {
    let a = gcs().await;
    *a.context.cameras.lock().unwrap() = Some(vec![mapping_camera()]);
    let mut sortie = SortieDir::new(None, ARMED_FC, ARMED_FC + 45 * S);
    let shutter = ARMED_FC + 20 * S;
    sortie.shot(
        shutter,
        1,
        fc_stamp(shutter, Some(MS)),
        "photos/0001.jpg",
        &Exif::taken_at(utc_of(shutter) + 3 * S as i64, 9, true),
    );
    hold_dir(&a, S1, 2, &sortie).await;
    let anchor_fc = ARMED_FC - 180 * S;
    seed_anchor(&a, ARMED_AT - 180_000, anchor_fc, utc_of(anchor_fc), 5 * MS).await;

    let mut archive = open(&exported(&a, &[S1], true).await);
    let records = lines(&entry(
        &mut archive,
        &format!("{}captures.jsonl", prefix(S1, 2)),
    ));
    let time = &records[0]["time"];
    assert_eq!(
        time["source"], "system_time_anchor",
        "the anchor 3 min before arming is read: {time}"
    );
    assert_eq!(time["utc_ns"], utc_of(shutter));
}
