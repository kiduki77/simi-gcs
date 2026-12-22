//! The patrol uploads of one route as the patrol runs read them (G6-16): `uploaded` records of the
//! key with a patrol map, newest first, each with the time its vehicle stopped holding it. Rows are
//! written as the upload and the clear write them, with the record fields this read needs.

use ops_api::Sysid;
use ops_mission::library::MissionKey;
use ops_mission::patrol::PatrolMap;
use ops_mission::upload::{PatrolUpload, patrol_uploads};
use serde_json::{Value, json};
use simi_store::rusqlite::params;
use simi_store::{Durability, Store, StoreError};
use tempfile::TempDir;

const K: &str = "0123456789abcdef0123456789abcdef";
const L: &str = "fedcba9876543210fedcba9876543210";

struct Row {
    sysid: u8,
    key: &'static str,
    revision: u32,
    started_at_ms: i64,
    finished_at_ms: Option<i64>,
    outcome: &'static str,
    /// What a failure left on board.
    onboard: Option<&'static str>,
    /// `None`: a record from before patrol maps, without the field.
    map: Option<Value>,
}

fn uploaded(sysid: u8, key: &'static str, revision: u32, started_at_ms: i64, map: Value) -> Row {
    Row {
        sysid,
        key,
        revision,
        started_at_ms,
        finished_at_ms: Some(started_at_ms + 100),
        outcome: "uploaded",
        onboard: None,
        map: Some(map),
    }
}

fn map(point: &str) -> Value {
    json!({"entries": [
        {"seq": 2, "point_id": point, "lap": {"kind": "lap", "n": 1}},
        {"seq": 3, "point_id": "gate", "lap": {"kind": "lap", "n": 1}},
    ]})
}

async fn insert(store: &Store, row: Row) -> i64 {
    let mut record = json!({
        "sysid": row.sysid,
        "library_key": row.key,
        "revision": row.revision,
        "firmware": "ardupilot",
    });
    if let Some(map) = row.map {
        record["patrol_map"] = map;
    }
    let failure = row
        .onboard
        .map(|onboard| json!({"code": "vehicle_rejected", "onboard": onboard}).to_string());
    store
        .write(Durability::Normal, move |tx| {
            tx.execute(
                "INSERT INTO mission_uploads (sysid, library_key, revision, lane_id, actor,
                     started_at_ms, finished_at_ms, outcome, failure_json, record_json, wire_json)
                 VALUES (?1, ?2, ?3, NULL, 'operator', ?4, ?5, ?6, ?7, ?8, '[]')",
                params![
                    i64::from(row.sysid),
                    row.key,
                    i64::from(row.revision),
                    row.started_at_ms,
                    row.finished_at_ms,
                    row.outcome,
                    failure,
                    record.to_string()
                ],
            )?;
            Ok::<_, StoreError>(tx.last_insert_rowid())
        })
        .await
        .unwrap()
}

/// An ACCEPTED mission clear of `sysid` at `at_ms`, marking every unmarked row as the clear does.
async fn clear(store: &Store, sysid: u8, at_ms: i64) {
    store
        .write(Durability::Normal, move |tx| {
            tx.execute(
                "UPDATE mission_uploads SET cleared_at_ms = ?2
                 WHERE sysid = ?1 AND cleared_at_ms IS NULL",
                params![i64::from(sysid), at_ms],
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn patrol_uploads_lists_mapped_uploads_of_the_key() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, ops_mission::MIGRATIONS])
        .await
        .unwrap();

    // Vehicle 3: K mapped, then a failure that left the mission untouched, then an upload of
    // another key at 3000, then a clear at 5000.
    let replaced = insert(&store, uploaded(3, K, 1, 1_000, map("roof"))).await;
    insert(
        &store,
        Row {
            started_at_ms: 2_000,
            outcome: "failed",
            onboard: Some("untouched"),
            ..uploaded(3, K, 1, 2_000, map("roof"))
        },
    )
    .await;
    insert(&store, uploaded(3, L, 1, 3_000, map("yard"))).await;
    clear(&store, 3, 5_000).await;
    // Vehicle 4: K mapped, then a clear at 6000.
    let cleared = insert(&store, uploaded(4, K, 2, 4_000, map("roof"))).await;
    clear(&store, 4, 6_000).await;
    // Vehicle 5: K mapped and still on board.
    let held = insert(&store, uploaded(5, K, 2, 4_500, map("tower"))).await;
    // Not patrol uploads of K that a vehicle held.
    insert(
        &store,
        Row {
            outcome: "failed",
            onboard: Some("unknown"),
            ..uploaded(6, K, 2, 4_600, map("roof"))
        },
    )
    .await;
    insert(&store, uploaded(7, K, 2, 4_700, json!({"entries": []}))).await;
    insert(
        &store,
        Row {
            map: None,
            ..uploaded(8, K, 1, 4_800, Value::Null)
        },
    )
    .await;

    let upload = |id: i64, sysid: u8, revision: u32, finished: i64, until: Option<i64>, point| {
        PatrolUpload {
            id,
            sysid: Sysid::new(sysid).unwrap(),
            revision,
            finished_at_ms: finished,
            until_ms: until,
            map: serde_json::from_value::<PatrolMap>(map(point)).unwrap(),
        }
    };
    assert_eq!(
        patrol_uploads(&store, &MissionKey::parse(K).unwrap())
            .await
            .unwrap(),
        [
            upload(held, 5, 2, 4_600, None, "tower"),
            upload(cleared, 4, 2, 4_100, Some(6_000), "roof"),
            upload(replaced, 3, 1, 1_100, Some(3_000), "roof"),
        ],
        "newest first; each held until its vehicle's next row that may have changed the \
         mission, or its clear, whichever came first"
    );
    assert_eq!(
        patrol_uploads(&store, &MissionKey::parse(L).unwrap())
            .await
            .unwrap(),
        [upload(3, 3, 1, 3_100, Some(5_000), "yard")],
        "the other key's upload, held until the clear"
    );
}
