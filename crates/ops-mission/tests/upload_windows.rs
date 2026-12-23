//! The upload windows of one mission key, as the judgment's reinspection flights read them
//! (design G6-09 row S7b, frozen): every `uploaded` record of the key at any revision, with or
//! without a patrol map, newest first, each with the time its vehicle stopped holding it. A flight
//! of an edited reinspection mission flew revision 2 of the key whose revision 1 carries the
//! `reinspects` edge, so it is found by key, not by revision.

use ops_api::Sysid;
use ops_mission::library::MissionKey;
use ops_mission::upload::{UploadWindow, uploads_of};
use serde_json::json;
use simi_store::rusqlite::params;
use simi_store::{Durability, Store, StoreError};
use tempfile::TempDir;

const K: &str = "0123456789abcdef0123456789abcdef";
const L: &str = "fedcba9876543210fedcba9876543210";

async fn insert(
    store: &Store,
    sysid: u8,
    key: &'static str,
    revision: u32,
    started_at_ms: i64,
    outcome: &'static str,
    onboard: Option<&'static str>,
) -> i64 {
    let record = json!({
        "sysid": sysid,
        "library_key": key,
        "revision": revision,
        "firmware": "ardupilot",
    });
    let failure =
        onboard.map(|onboard| json!({"code": "vehicle_rejected", "onboard": onboard}).to_string());
    let finished = (outcome == "uploaded").then_some(started_at_ms + 100);
    store
        .write(Durability::Normal, move |tx| {
            tx.execute(
                "INSERT INTO mission_uploads (sysid, library_key, revision, lane_id, actor,
                     started_at_ms, finished_at_ms, outcome, failure_json, record_json, wire_json)
                 VALUES (?1, ?2, ?3, NULL, 'operator', ?4, ?5, ?6, ?7, ?8, '[]')",
                params![
                    i64::from(sysid),
                    key,
                    i64::from(revision),
                    started_at_ms,
                    finished,
                    outcome,
                    failure,
                    record.to_string()
                ],
            )?;
            Ok::<_, StoreError>(tx.last_insert_rowid())
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn reflight_of_edited_revision_fills_root() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, ops_mission::MIGRATIONS])
        .await
        .unwrap();

    let first = insert(&store, 5, K, 1, 1_000, "uploaded", None).await;
    let edited = insert(&store, 6, K, 2, 2_000, "uploaded", None).await;
    insert(&store, 6, K, 2, 2_500, "failed", Some("untouched")).await;
    insert(&store, 6, L, 1, 3_000, "uploaded", None).await;
    insert(&store, 7, K, 3, 4_000, "failed", Some("cleared")).await;

    let key = MissionKey::parse(K).unwrap();
    let windows = store
        .read(move |conn| uploads_of(conn, &key))
        .await
        .unwrap();
    assert_eq!(
        windows,
        vec![
            UploadWindow {
                id: edited,
                sysid: Sysid::new(6).unwrap(),
                revision: 2,
                finished_at_ms: 2_100,
                until_ms: Some(3_000),
            },
            UploadWindow {
                id: first,
                sysid: Sysid::new(5).unwrap(),
                revision: 1,
                finished_at_ms: 1_100,
                until_ms: None,
            },
        ],
        "every uploaded revision of the key, without a patrol map, newest first; a failure that \
         left the mission untouched does not end a window, the next upload does"
    );

    let other = MissionKey::parse(L).unwrap();
    let windows = store
        .read(move |conn| uploads_of(conn, &other))
        .await
        .unwrap();
    assert_eq!(windows.len(), 1, "{windows:?}");
}
