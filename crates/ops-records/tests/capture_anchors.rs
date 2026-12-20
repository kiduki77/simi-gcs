//! Clock anchors of another FC boot, and anchors the flight-event retention must keep (G6-18
//! verification 1, rows J13 and J14).

mod support;

use std::io::Cursor;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt as _;
use ops_records::capture_join::Anchor;
use ops_records::{FlightIds, prune_flight_events_before};
use record_api::archive::{self, VerifiedArchive};
use serde_json::{Value, json};
use simi_store::StoreError;
use simi_store::rusqlite::params;
use support::captures::*;
use support::*;
use tower::ServiceExt as _;

const T: u64 = ARMED_FC + 100 * S;

fn anchor(fc: u64, utc_ns: i64, sigma_ms: u64) -> Anchor {
    Anchor {
        fc_boot_ns: fc,
        utc_ns,
        sigma_ns: sigma_ms * MS,
    }
}

/// A sortie without a boot epoch, one FC boot shutter at [`T`].
fn unanchored_sortie() -> SortieDir {
    let mut sortie = SortieDir::new(None, ARMED_FC, ARMED_FC + 600 * S);
    sortie.shot(
        T,
        1,
        fc_stamp(T, Some(MS)),
        "photos/0001.jpg",
        &Exif::taken_at(utc_of(T) + 3 * S as i64, 9, true),
    );
    sortie
}

/// J13. A battery swap: the FC booted again 400 s after the boot that logged `earlier`, whose
/// anchor lies nearer the shutter on the FC clock and has the lower sigma. Only this boot's
/// anchor places the shutter; with no anchor of this boot the time falls to EXIF.
#[test]
fn anchor_of_another_boot_is_not_used() {
    let sortie = unanchored_sortie();
    let this_boot = anchor(T - 20 * S, utc_of(T - 20 * S), 30);
    let earlier = anchor(T - S, utc_of(T - S) - 400 * S as i64, 20);

    let set = joined(&sortie, vec![mapping_camera()], vec![earlier, this_boot]);
    let time = &record(&set, "photos/0001.jpg")["time"];
    assert_eq!(time["source"], "system_time_anchor", "{time}");
    assert_eq!(time["utc_ns"], utc_of(T), "this boot's anchor places it");
    close(
        &time["sigma_ms"],
        33.0,
        0.01,
        "this boot's 30 ms + 100 ppm × 20 s + the stamp's 1 ms",
    );

    let set = joined(&sortie, vec![mapping_camera()], vec![earlier]);
    let record = record(&set, "photos/0001.jpg");
    assert_eq!(record["time"]["source"], "exif_clock", "{record}");
    assert!(!has_reason(record, "time_from_anchor"), "{record}");
}

/// J13, the boundary: an anchor whose implied epoch lies within 1 s of the sortie's is this
/// boot's; one just past 1 s is not.
#[test]
fn anchor_epoch_tolerance_is_one_second() {
    let sortie = unanchored_sortie();
    let fc = T - 10 * S;
    let within = anchor(fc, utc_of(fc) + 999 * MS as i64, 10);
    let set = joined(&sortie, vec![mapping_camera()], vec![within]);
    let time = &record(&set, "photos/0001.jpg")["time"];
    assert_eq!(time["source"], "system_time_anchor", "{time}");
    assert_eq!(time["utc_ns"], within.utc_ns + 10 * S as i64);

    let past = anchor(fc, utc_of(fc) - 1_001 * MS as i64, 10);
    let set = joined(&sortie, vec![mapping_camera()], vec![past]);
    let time = &record(&set, "photos/0001.jpg")["time"];
    assert_eq!(time["source"], "exif_clock", "{time}");
}

async fn insert_event(gcs: &Gcs, at_wall: i64, kind: &'static str, params: Value) -> i64 {
    gcs.store
        .write(simi_store::Durability::Normal, move |tx| {
            tx.execute(
                "INSERT INTO gcs_events (at_wall, at_mono, sysid, kind, params_json, origin)
                 VALUES (?1, 0, 3, ?2, ?3, 'real')",
                params![at_wall, kind, params.to_string()],
            )?;
            Ok::<_, StoreError>(tx.last_insert_rowid())
        })
        .await
        .unwrap()
}

async fn seed_anchor(gcs: &Gcs, at_wall: i64, fc_boot_ns: u64) -> i64 {
    let params =
        json!({"fc_boot_ns": fc_boot_ns, "utc_ns": utc_of(fc_boot_ns), "sigma_ns": 5 * MS});
    insert_event(gcs, at_wall, "clock_anchor", params).await
}

async fn exported(gcs: &Gcs) -> Vec<u8> {
    let request = Request::builder()
        .method("POST")
        .uri(format!("{PREFIX}/sorties/export"))
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "keys": [{"device_id": DEVICE, "sortie_id": S1}],
                "media": {"photos": true, "video": true}
            })
            .to_string(),
        ))
        .unwrap();
    let response = gcs.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec()
}

fn captures(bytes: &[u8]) -> Vec<Value> {
    let mut archive: VerifiedArchive<_> = archive::open(Cursor::new(bytes.to_vec()))
        .unwrap_or_else(|error| panic!("the archive opens: {error:?}"));
    let mut out = Vec::new();
    archive
        .extract(
            &format!("sorties/{DEVICE}/{S1}/g2/captures.jsonl"),
            &mut out,
        )
        .unwrap();
    out.split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect()
}

async fn gcs_event_ids(gcs: &Gcs) -> Vec<i64> {
    gcs.store
        .read(|conn| {
            let mut statement = conn.prepare("SELECT id FROM gcs_events ORDER BY id")?;
            let ids = statement
                .query_map([], |row| row.get(0))?
                .collect::<Result<Vec<i64>, _>>()?;
            Ok::<_, StoreError>(ids)
        })
        .await
        .unwrap()
}

/// J14. The flight-event retention keeps the clock anchors an export reads around a held
/// sortie's armed window, and still deletes other rows there and anchors further out. After it
/// ran, the export still places the photo with the anchor logged 3 min before arming.
#[tokio::test]
async fn retention_keeps_anchors_around_a_held_sortie() {
    let gcs = gcs().await;
    *gcs.context.cameras.lock().unwrap() = Some(vec![mapping_camera()]);
    let mut sortie = SortieDir::new(None, ARMED_FC, ARMED_FC + 45 * S);
    let shutter = ARMED_FC + 20 * S;
    sortie.shot(
        shutter,
        1,
        fc_stamp(shutter, Some(MS)),
        "photos/0001.jpg",
        &Exif::taken_at(utc_of(shutter) + 3 * S as i64, 9, true),
    );
    sortie.write_to(&gcs.generation_dir(&key(S1), 2));
    let mut row = sortie.indexed(S1, 2);
    row.row.disarmed_at_ms = Some(ARMED_AT + 45_000);
    gcs.put_row(row, now_ms()).await;

    let before = seed_anchor(&gcs, ARMED_AT - 180_000, ARMED_FC - 180 * S).await;
    let after = seed_anchor(&gcs, ARMED_AT + 45_000 + 540_000, ARMED_FC + 585 * S).await;
    seed_anchor(&gcs, ARMED_AT - 660_000, ARMED_FC - 660 * S).await;
    insert_event(
        &gcs,
        ARMED_AT - 180_000,
        "events_dropped",
        json!({"count": 1}),
    )
    .await;
    let newest = insert_event(&gcs, now_ms(), "events_dropped", json!({"count": 1})).await;

    let pruned = gcs
        .store
        .write(simi_store::Durability::Normal, move |tx| {
            prune_flight_events_before(
                tx,
                now_ms(),
                FlightIds {
                    gcs_events: i64::MAX,
                    message_log: i64::MAX,
                },
                FlightIds::default(),
                1_000,
            )
        })
        .await
        .unwrap();
    assert_eq!(pruned.deleted, 2, "{pruned:?}");
    assert_eq!(gcs_event_ids(&gcs).await, [before, after, newest]);

    let records = captures(&exported(&gcs).await);
    let time = &records[0]["time"];
    assert_eq!(time["source"], "system_time_anchor", "{time}");
    assert_eq!(time["utc_ns"], utc_of(shutter));
}
