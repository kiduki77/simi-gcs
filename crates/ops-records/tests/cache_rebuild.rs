//! Rebuilding and reconciling the derived sortie cache (spec REC-24): `POST /archive/cache/rebuild`,
//! `GET /archive/cache`, and what the filler forgets on each pass (G6-10a rows R and D18).

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use ops_api::Armed;
use ops_records::cache::{CACHE_FILE, DerivedStep, FillState, SortieCache};
use serde_json::{Value, json};
use simi_http::Role;
use simi_store::{Durability, Store, StoreError};
use support::*;

/// 30 lines, so a reader could catch a sortie half written.
fn track(tag: u32) -> Vec<u8> {
    (0..30)
        .map(|n| format!("{{\"lat\":{tag}.{n}}}\n"))
        .collect::<String>()
        .into_bytes()
}

/// S1 and S2 held and derived.
async fn derived() -> (Gcs, Vec<(String, i64, String)>) {
    let gcs = gcs().await;
    gcs.hold(S1, 1, &[("channels/position.jsonl", &track(1))])
        .await;
    gcs.hold(S2, 1, &[("channels/position.jsonl", &track(2))])
        .await;
    gcs.filler.as_ref().unwrap().wake();
    let lines = gcs
        .until_cached("both sorties derived", |lines| lines.len() == 60)
        .await;
    (gcs, lines)
}

fn of(lines: &[(String, i64, String)], sortie: &str) -> usize {
    lines.iter().filter(|(id, _, _)| id == sortie).count()
}

async fn rebuild(gcs: &Gcs, body: Value) -> Value {
    let (status, fill) = gcs.call("POST", "/archive/cache/rebuild", Some(body)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{fill}");
    fill
}

#[tokio::test]
async fn rebuild_equals_original_cache() {
    let (gcs, original) = derived().await;
    let fill = rebuild(&gcs, json!({})).await;
    assert!(
        ["idle", "filling", "deferred"].contains(&fill["state"].as_str().unwrap()),
        "{fill}"
    );
    let (status, after) = gcs.call("GET", "/archive/cache", None).await;
    assert_eq!(status, StatusCode::OK, "{after}");
    assert!(
        after["cleared_at_ms"].is_i64(),
        "the cache was emptied: {after}"
    );
    let rebuilt = gcs
        .until_cached("the cache refills", |lines| lines == original.as_slice())
        .await;
    assert_eq!(rebuilt, original);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn readers_during_a_rebuild_see_whole_sorties_or_none() {
    let (gcs, original) = derived().await;
    let stop = Arc::new(AtomicBool::new(false));
    let cache = gcs.cache.clone();
    let reading = Arc::clone(&stop);
    let reader = tokio::spawn(async move {
        let mut reads = 0;
        while !reading.load(Ordering::SeqCst) {
            let counts = cache
                .store()
                .read(|conn| {
                    let mut rows =
                        conn.prepare("SELECT sortie_id, COUNT(*) FROM lines GROUP BY sortie_id")?;
                    let read = rows
                        .query_map([], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                        })?
                        .collect::<Result<Vec<_>, _>>()?;
                    Ok::<_, StoreError>(read)
                })
                .await
                .expect("no read errors during a rebuild");
            for (sortie, count) in counts {
                assert_eq!(count, 30, "{sortie}: a whole derive or none");
            }
            reads += 1;
        }
        reads
    });

    rebuild(&gcs, json!({})).await;
    gcs.until_cached("the cache refills", |lines| lines == original.as_slice())
        .await;
    stop.store(true, Ordering::SeqCst);
    assert!(reader.await.unwrap() > 0);
}

#[tokio::test]
async fn a_sortie_indexed_during_a_rebuild_is_derived() {
    let (gcs, _) = derived().await;
    let new_track = track(3);
    gcs.companion.list(vec![Listed::new(
        S3,
        1,
        &[("channels/position.jsonl", &new_track)],
    )]);
    rebuild(&gcs, json!({})).await;
    let (status, job) = gcs.start(S3).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    gcs.until_job(job["id"].as_i64().unwrap(), "verified").await;

    let lines = gcs
        .until_cached("every sortie derived after the rebuild", |lines| {
            lines.len() == 90
        })
        .await;
    assert_eq!(of(&lines, S3), 30, "derived once");
    assert!(
        lines
            .iter()
            .filter(|(id, _, _)| id == S3)
            .all(|(_, at, _)| *at == 1),
        "at its generation"
    );
}

#[tokio::test]
async fn rebuilding_chosen_sorties_leaves_the_rest() {
    let (gcs, original) = derived().await;
    let s2_derives = |gcs: &Gcs| {
        gcs.derives
            .lock()
            .unwrap()
            .iter()
            .filter(|(sortie, _)| sortie == S2)
            .count()
    };
    let before = s2_derives(&gcs);
    gcs.derives
        .lock()
        .unwrap()
        .retain(|(sortie, _)| sortie != S1);

    rebuild(
        &gcs,
        json!({"keys": [{"device_id": DEVICE, "sortie_id": S1}]}),
    )
    .await;
    for _ in 0..500 {
        if gcs
            .derives
            .lock()
            .unwrap()
            .iter()
            .any(|(sortie, _)| sortie == S1)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        gcs.derives
            .lock()
            .unwrap()
            .iter()
            .any(|(sortie, _)| sortie == S1),
        "A is derived again"
    );
    let lines = gcs
        .until_cached("A refills", |lines| lines == original.as_slice())
        .await;
    assert_eq!(of(&lines, S2), 30);
    assert_eq!(s2_derives(&gcs), before, "B is not derived again");
}

#[tokio::test]
async fn a_rebuild_while_vehicles_fly_clears_and_defers() {
    let (gcs, _) = derived().await;
    gcs.fleet.put(&[(3, Armed::Armed)]);
    rebuild(&gcs, json!({})).await;
    gcs.until_cached("the clear happens", <[(String, i64, String)]>::is_empty)
        .await;
    let mut last = Value::Null;
    for _ in 0..500 {
        let (status, fill) = gcs.call("GET", "/archive/cache", None).await;
        assert_eq!(status, StatusCode::OK, "{fill}");
        last = fill;
        if last["state"] == "deferred" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(last["state"], "deferred", "{last}");
    assert_eq!(last["deferred_by"], json!([3]));
    assert!(last["pending"].as_u64().unwrap() >= 2, "{last}");
}

#[tokio::test]
async fn rebuilding_twice_converges() {
    let (gcs, original) = derived().await;
    rebuild(&gcs, json!({})).await;
    rebuild(&gcs, json!({})).await;
    let lines = gcs
        .until_cached("the cache refills", |lines| lines == original.as_slice())
        .await;
    assert_eq!(lines, original);
}

#[tokio::test]
async fn the_filler_skips_a_sortie_the_check_found_damaged() {
    let (gcs, original) = derived().await;
    let filler = gcs.filler.as_ref().unwrap();
    for state in ["files_missing", "hash_mismatch"] {
        let sql = match state {
            "files_missing" => {
                "UPDATE sorties SET archive_state = 'files_missing' WHERE sortie_id = '3-20261208T101500Z'"
            }
            _ => {
                "UPDATE sorties SET archive_state = 'hash_mismatch' WHERE sortie_id = '3-20261208T101500Z'"
            }
        };
        gcs.exec(sql).await;
        filler.wake();
        let lines = gcs
            .until_cached(&format!("{state}: A's rows are forgotten"), |lines| {
                of(lines, S1) == 0
            })
            .await;
        assert_eq!(of(&lines, S2), 30, "{state}: the rest stay");
        let (_, fill) = gcs.call("GET", "/archive/cache", None).await;
        assert_eq!(fill["failed"], 0, "{state}: no failure counted: {fill}");

        gcs.exec("UPDATE sorties SET archive_state = 'ok'").await;
        filler.wake();
        gcs.until_cached(&format!("{state}: A derives once ok"), |lines| {
            lines == original.as_slice()
        })
        .await;
    }
}

#[tokio::test]
async fn a_restart_mid_rebuild_finishes_the_fill() {
    let (gcs, original) = derived().await;
    gcs.fleet.put(&[(3, Armed::Armed)]);
    rebuild(&gcs, json!({})).await;
    gcs.until_cached("the clear happens", <[(String, i64, String)]>::is_empty)
        .await;

    let gcs = gcs.restart().await;
    let lines = gcs
        .until_cached("the filler at start fills the rest", |lines| {
            lines == original.as_slice()
        })
        .await;
    assert_eq!(lines, original);
}

#[tokio::test]
async fn cache_fill_progress_is_readable_and_streamed() {
    let (gcs, original) = derived().await;
    let (status, fill) = gcs.call("GET", "/archive/cache", None).await;
    assert_eq!(status, StatusCode::OK, "{fill}");
    for field in [
        "state",
        "pending",
        "derived",
        "failed",
        "deferred_by",
        "cleared_at_ms",
    ] {
        assert!(fill.get(field).is_some(), "{field} in {fill}");
    }

    let mut progress = gcs.filler.as_ref().unwrap().handle().progress();
    progress.borrow_and_update();
    rebuild(&gcs, json!({})).await;
    tokio::time::timeout(Duration::from_secs(5), progress.changed())
        .await
        .expect("the progress changes as the fill moves")
        .unwrap();
    let done = tokio::time::timeout(
        Duration::from_secs(10),
        progress.wait_for(|fill| {
            fill.state == FillState::Idle && fill.pending == 0 && fill.derived >= 2
        }),
    )
    .await
    .expect("the fill ends idle")
    .unwrap()
    .clone();
    assert_eq!(done.failed, 0);
    gcs.until_cached("refilled", |lines| lines == original.as_slice())
        .await;
}

#[tokio::test]
async fn cache_routes_roles() {
    let (gcs, _) = derived().await;
    gcs.act_as(Role::Operator);
    let (status, _) = gcs
        .call("POST", "/archive/cache/rebuild", Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, fill) = gcs.call("GET", "/archive/cache", None).await;
    assert_eq!(status, StatusCode::OK, "{fill}");
    gcs.act_as(Role::Admin);
    rebuild(&gcs, json!({})).await;
}

#[tokio::test]
async fn a_sortie_indexed_again_at_the_same_generation_is_derived_again() {
    let (gcs, _) = derived().await;
    let again = track(9);
    gcs.hold(S1, 1, &[("channels/position.jsonl", &again)])
        .await;
    gcs.filler.as_ref().unwrap().wake();

    let lines = gcs
        .until_cached("the new indexing is derived", |lines| {
            lines
                .iter()
                .any(|(id, _, line)| id == S1 && line.starts_with("{\"lat\":9."))
        })
        .await;
    assert_eq!(of(&lines, S1), 30, "rows equal a fresh derive");
    assert!(
        lines
            .iter()
            .filter(|(id, _, _)| id == S1)
            .all(|(_, _, line)| line.starts_with("{\"lat\":9.")),
        "no row of the old derive is left"
    );
}

#[tokio::test]
async fn a_cache_of_the_previous_format_is_rebuilt() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join(CACHE_FILE);
    let old = Store::open(&path).unwrap();
    old.write(Durability::Normal, |tx| {
        tx.execute_batch(
            "CREATE TABLE cache_format (format TEXT NOT NULL);
             INSERT INTO cache_format (format) VALUES ('1;lines@1');
             CREATE TABLE derived (
                 step TEXT NOT NULL,
                 device_id TEXT NOT NULL,
                 sortie_id TEXT NOT NULL,
                 generation INTEGER NOT NULL,
                 PRIMARY KEY (step, device_id, sortie_id)
             ) WITHOUT ROWID;
             CREATE TABLE lines (device_id TEXT, sortie_id TEXT, generation INTEGER, n INTEGER, line TEXT);
             INSERT INTO derived VALUES ('lines', 'dx-0123456789ABCDEF', '3-20261208T101500Z', 1);
             INSERT INTO lines VALUES ('dx-0123456789ABCDEF', '3-20261208T101500Z', 1, 0, 'old');",
        )?;
        Ok::<_, StoreError>(())
    })
    .await
    .unwrap();
    old.close().await.unwrap();

    let steps: Vec<Arc<dyn DerivedStep>> = vec![Arc::new(Lines {
        derives: Arc::default(),
    })];
    let cache = SortieCache::open(&path, &steps).await.unwrap();
    let (lines, marks) = cache
        .store()
        .read(|conn| {
            let lines: i64 = conn.query_row("SELECT COUNT(*) FROM lines", [], |row| row.get(0))?;
            let marks: i64 =
                conn.query_row("SELECT COUNT(*) FROM derived", [], |row| row.get(0))?;
            Ok::<_, StoreError>((lines, marks))
        })
        .await
        .unwrap();
    assert_eq!(
        (lines, marks),
        (0, 0),
        "a cache of the previous format is emptied"
    );
    cache.close().await.unwrap();
}

#[tokio::test]
async fn deleted_sorties_leave_the_cache_even_while_vehicles_fly() {
    let (gcs, _) = derived().await;
    gcs.fleet.put(&[(3, Armed::Armed)]);
    let (status, deleted) = gcs.delete(S1, json!({"reason": "x"})).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");

    let lines = gcs
        .until_cached("the deleted sortie's rows are forgotten", |lines| {
            of(lines, S1) == 0
        })
        .await;
    assert_eq!(of(&lines, S2), 30, "other sorties' rows stay");
}
