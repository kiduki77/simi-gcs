//! Map tracks precomputed in the sortie cache and read at `/api/ops/v1/sorties/tracks` (spec REC-03;
//! design G6-04 rows T1-T11).

mod sortie_query;

use std::time::Instant;

use axum::http::StatusCode;
use ops_records::cache::Fill;
use ops_records::index::EndReason;
use serde_json::{Value, json};
use simi_store::StoreError;
use sortie_query::{
    DEV_A, DEV_B, Gcs, POSITION, encode, fix, key_text, line_of_fixes, listed, round7, sortie,
};

const NO_FIX: &str = "{\"t\":1,\"fc_boot_ns\":1,\"v\":{\"lat\":null,\"lon\":null,\"alt_amsl_m\":40,\"alt_rel_m\":5}}\n";

async fn tracks(gcs: &Gcs, keys: &[String]) -> Value {
    let body = gcs
        .ok(&format!("/sorties/tracks?keys={}", encode(&keys.join(","))))
        .await;
    assert_eq!(body["storage"], "ok", "{body}");
    body
}

/// The one entry of a single-key tracks answer.
async fn entry(gcs: &Gcs, key: &str) -> Value {
    let body = tracks(gcs, &[key.to_owned()]).await;
    let entries = body["tracks"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{body}");
    assert_eq!(entries[0]["key"], key);
    entries[0].clone()
}

/// The track of a `ready` entry.
async fn ready(gcs: &Gcs, key: &str) -> Value {
    let entry = entry(gcs, key).await;
    assert_eq!(entry["state"], "ready", "{entry}");
    entry["track"].clone()
}

fn point(value: &Value) -> (f64, f64) {
    let pair = value
        .as_array()
        .unwrap_or_else(|| panic!("a [lat, lon] pair, not {value}"));
    assert_eq!(pair.len(), 2, "{value}");
    (pair[0].as_f64().unwrap(), pair[1].as_f64().unwrap())
}

fn points(track: &Value) -> Vec<(f64, f64)> {
    track["points"]
        .as_array()
        .unwrap()
        .iter()
        .map(point)
        .collect()
}

fn near(actual: (f64, f64), expected: (f64, f64)) -> bool {
    (actual.0 - expected.0).abs() < 1e-9 && (actual.1 - expected.1).abs() < 1e-9
}

fn assert_near(actual: f64, expected: f64, what: &str) {
    assert!(
        (actual - expected).abs() < 1e-9,
        "{what}: {actual} is not {expected}"
    );
}

#[tokio::test]
async fn a_track_is_thinned_with_true_endpoints() {
    let gcs = Gcs::new().await;
    let mut located = Vec::new();
    let mut text = NO_FIX.to_owned();
    for i in 0..2500 {
        let step = f64::from(i) * 0.00001;
        let (mut lat, mut lon, mut alt) = (round7(37.0 + step), round7(127.0 + step), 10.0);
        match i {
            1 => lat = 37.5,
            2 => lon = 126.5,
            4 => alt = 120.5,
            _ => {}
        }
        located.push((lat, lon));
        text.push_str(&fix(lat, lon, alt));
        text.push('\n');
        if i % 500 == 499 {
            text.push_str(NO_FIX);
        }
    }
    text.push_str(NO_FIX);
    let file = gcs.position(DEV_A, "long", 1, &text);
    let held = sortie(DEV_A, "long").file(file);
    let key = held.key();
    gcs.put([held]).await;
    assert_eq!(
        gcs.fill().await,
        Fill::Done {
            derived: 1,
            failed: 0
        }
    );

    let track = ready(&gcs, &key).await;
    assert_eq!(track["generation"], 1);
    assert_eq!(track["position"], "held");
    assert_eq!(track["total"], 2500);
    assert_eq!(track["stride"], 3);
    let drawn = points(&track);
    assert!(drawn.len() <= 1000, "{} points", drawn.len());
    let expected: Vec<(f64, f64)> = located.iter().copied().step_by(3).collect();
    assert_eq!(drawn.len(), expected.len(), "every third located fix");
    for (i, (got, want)) in drawn.iter().zip(&expected).enumerate() {
        assert!(near(*got, *want), "point {i}: {got:?} is not {want:?}");
    }
    assert!(
        near(point(&track["arm"]), located[0]),
        "arm is the first fix"
    );
    assert_eq!(track["end"]["kind"], "disarm");
    assert!(
        near(point(&track["end"]["point"]), located[2499]),
        "the end is the last fix"
    );
    assert_near(
        track["max_alt_rel_m"].as_f64().unwrap(),
        120.5,
        "max_alt_rel_m",
    );
    let bounds = &track["bounds"];
    assert_near(bounds["south"].as_f64().unwrap(), 37.0, "south");
    assert_near(
        bounds["north"].as_f64().unwrap(),
        37.5,
        "north counts a fix the thinning dropped",
    );
    assert_near(
        bounds["west"].as_f64().unwrap(),
        126.5,
        "west counts a fix the thinning dropped",
    );
    assert_near(bounds["east"].as_f64().unwrap(), located[2499].1, "east");
}

#[tokio::test]
async fn a_lost_link_end_is_never_a_landing() {
    let gcs = Gcs::new().await;
    let text = line_of_fixes(37.0, 127.0, 3);
    let mut held = Vec::new();
    for (id, end) in [
        ("landed", EndReason::Disarm),
        ("lost", EndReason::DisarmUnseen),
        ("unknown", EndReason::Unknown),
    ] {
        let file = gcs.position(DEV_A, id, 1, &text);
        held.push(sortie(DEV_A, id).end(end).file(file));
    }
    gcs.put(held).await;
    gcs.fill().await;

    let last = (37.00002, 127.00002);
    for (id, kind) in [
        ("landed", "disarm"),
        ("lost", "last_sample"),
        ("unknown", "last_sample"),
    ] {
        let track = ready(&gcs, &key_text(DEV_A, id)).await;
        assert_eq!(track["end"]["kind"], kind, "{id}: {track}");
        assert!(near(point(&track["end"]["point"]), last), "{id}");
    }
}

#[tokio::test]
async fn unusable_coordinates_are_skipped_never_zero() {
    let gcs = Gcs::new().await;
    let line = |v: &str| format!("{{\"t\":1,\"fc_boot_ns\":1,\"v\":{v}}}\n");
    let oversized = format!(
        "{{\"t\":1,\"fc_boot_ns\":1,\"pad\":\"{}\",\"v\":{{\"lat\":10.0,\"lon\":10.0,\"alt_amsl_m\":1,\"alt_rel_m\":1}}}}\n",
        "x".repeat(70 * 1024)
    );
    let text = [
        "not json at all\n".to_owned(),
        line("{\"lat\":null,\"lon\":127.0,\"alt_amsl_m\":80,\"alt_rel_m\":50}"),
        line("{\"lat\":NaN,\"lon\":127.0,\"alt_amsl_m\":1,\"alt_rel_m\":1}"),
        line("{\"lat\":1e400,\"lon\":127.0,\"alt_amsl_m\":1,\"alt_rel_m\":1}"),
        line("{\"lat\":91.0,\"lon\":127.0,\"alt_amsl_m\":7,\"alt_rel_m\":7}"),
        line("{\"lat\":-91.0,\"lon\":127.0,\"alt_amsl_m\":7,\"alt_rel_m\":7}"),
        line("{\"lat\":37.0,\"lon\":181.0,\"alt_amsl_m\":7,\"alt_rel_m\":7}"),
        line("{\"lat\":0.0,\"lon\":0.0,\"alt_amsl_m\":5,\"alt_rel_m\":5}"),
        line("[37.0,127.0]"),
        line("null"),
        fix(37.1, 127.1, 10.0) + "\n",
        oversized,
        line("{\"lon\":127.0,\"alt_amsl_m\":130,\"alt_rel_m\":99.5}"),
        fix(37.2, 127.2, 20.0) + "\n",
        line("{\"lat\":0,\"lon\":0,\"alt_amsl_m\":5,\"alt_rel_m\":5}"),
        "{\"t\":1,\"v\":{\"lat\":".to_owned(),
    ]
    .concat();
    let file = gcs.position(DEV_A, "noisy", 1, &text);
    let held = sortie(DEV_A, "noisy").file(file);
    let key = held.key();
    gcs.put([held]).await;
    gcs.fill().await;

    let track = ready(&gcs, &key).await;
    assert_eq!(track["total"], 2, "only the two usable fixes: {track}");
    let drawn = points(&track);
    assert_eq!(drawn.len(), 2, "{track}");
    assert!(near(drawn[0], (37.1, 127.1)));
    assert!(
        near(drawn[1], (37.2, 127.2)),
        "a line after an oversized one is still read"
    );
    assert!(near(point(&track["arm"]), (37.1, 127.1)));
    assert!(near(point(&track["end"]["point"]), (37.2, 127.2)));
    assert_eq!(
        track["bounds"],
        json!({"south": 37.1, "west": 127.1, "north": 37.2, "east": 127.2})
    );
    assert_near(
        track["max_alt_rel_m"].as_f64().unwrap(),
        99.5,
        "a row without coordinates still counts its altitude",
    );
}

#[tokio::test]
async fn a_sortie_without_its_position_file_says_not_held() {
    let gcs = Gcs::new().await;
    let other = "{\"t\":1}\n";
    let dir = gcs.archived_path(DEV_A, "blind", 1, "channels/vehicle.attitude.jsonl");
    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
    std::fs::write(&dir, other).unwrap();
    let held = sortie(DEV_A, "blind").file(listed("channels/vehicle.attitude.jsonl", other));
    let key = held.key();
    gcs.put([held]).await;
    gcs.fill().await;

    let track = ready(&gcs, &key).await;
    assert_eq!(track["position"], "not_held");
    assert_eq!(track["points"], json!([]));
}

#[tokio::test]
async fn an_underived_track_is_not_ready_not_empty() {
    let gcs = Gcs::new().await;
    let first = line_of_fixes(37.0, 127.0, 4);
    let file = gcs.position(DEV_A, "regen", 1, &first);
    let same_gen = gcs.position(DEV_A, "rehash", 1, &first);
    gcs.put([
        sortie(DEV_A, "regen").file(file),
        sortie(DEV_A, "rehash").file(same_gen),
    ])
    .await;
    gcs.fill().await;
    for id in ["regen", "rehash"] {
        ready(&gcs, &key_text(DEV_A, id)).await;
    }

    let unbuilt = gcs.position(DEV_A, "unbuilt", 1, &first);
    let second = line_of_fixes(38.0, 128.0, 4);
    let regen = gcs.position(DEV_A, "regen", 2, &second);
    let rehash = gcs.position(DEV_A, "rehash", 1, &second);
    gcs.put([
        sortie(DEV_A, "unbuilt").file(unbuilt),
        sortie(DEV_A, "regen").generation(2).file(regen),
        sortie(DEV_A, "rehash").file(rehash),
    ])
    .await;

    for (id, why) in [
        ("unbuilt", "no track row"),
        ("regen", "a row of another generation"),
        ("rehash", "a row from another position file"),
    ] {
        let key = key_text(DEV_A, id);
        assert_eq!(
            entry(&gcs, &key).await,
            json!({"key": key, "state": "not_ready"}),
            "{why} is not ready, never an empty track"
        );
    }
}

#[tokio::test]
async fn missing_and_unreadable_are_never_mixed() {
    let gcs = Gcs::new().await;
    let file = gcs.position(DEV_A, "here", 1, &line_of_fixes(37.0, 127.0, 3));
    gcs.put([sortie(DEV_A, "here").file(file)]).await;
    gcs.fill().await;
    let keys = [key_text(DEV_A, "here"), key_text(DEV_A, "gone")];

    let body = tracks(&gcs, &keys).await;
    assert_eq!(body["tracks"][0]["state"], "ready");
    assert_eq!(
        body["tracks"][1],
        json!({"key": keys[1], "state": "missing"})
    );

    gcs.close_cache().await;
    assert_eq!(
        gcs.ok(&format!("/sorties/tracks?keys={}", encode(&keys.join(","))))
            .await,
        json!({"storage": "unavailable"}),
        "a cache that cannot be read makes the whole answer unavailable, never missing"
    );
}

#[tokio::test]
async fn more_than_50_keys_are_refused_whole() {
    let gcs = Gcs::new().await;
    let device = "dx-00000000000000AB";
    let lower = "dx-00000000000000ab";
    let canonical = |i: usize| key_text(device, &format!("t-{i:02}"));
    let variant = |i: usize| key_text(lower, &format!("t-{i:02}"));
    let file = gcs.position(device, "t-07", 1, &line_of_fixes(37.0, 127.0, 3));
    gcs.put([sortie(device, "t-07").file(file)]).await;
    gcs.fill().await;

    let mut sixty: Vec<String> = (0..50)
        .map(|i| {
            if (5..10).contains(&i) {
                variant(i)
            } else {
                canonical(i)
            }
        })
        .collect();
    sixty.extend((0..5).map(canonical));
    sixty.extend((10..15).map(variant));
    assert_eq!(sixty.len(), 60);
    let body = tracks(&gcs, &sixty).await;
    let entries = body["tracks"].as_array().unwrap();
    let echoed: Vec<&str> = entries
        .iter()
        .map(|entry| entry["key"].as_str().unwrap())
        .collect();
    let expected: Vec<String> = (0..50).map(canonical).collect();
    assert_eq!(
        echoed, expected,
        "60 keys that name 50 sorties: 50 entries, canonical, first-seen order"
    );
    assert_eq!(
        entries[7]["state"], "ready",
        "a case variant names the held sortie"
    );
    assert_eq!(entries[8]["state"], "missing");

    let fifty_one: Vec<String> = (0..51).map(canonical).collect();
    let (status, body) = gcs
        .get(&format!(
            "/sorties/tracks?keys={}",
            encode(&fifty_one.join(","))
        ))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["code"], "sortie_keys_too_many");
    assert_eq!(body["params"], json!({"limit": 50, "count": 51}));
    assert!(body.get("tracks").is_none(), "no partial answer");

    for uri in ["/sorties/tracks?keys=", "/sorties/tracks"] {
        let (status, body) = gcs.get(uri).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{uri}: {body}");
        assert_eq!(body["code"], "sortie_keys_empty", "{uri}");
    }

    for bad in ["no-slash", "bad.device/t-01"] {
        let keys = format!("{},{bad}", canonical(7));
        let (status, body) = gcs
            .get(&format!("/sorties/tracks?keys={}", encode(&keys)))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
        assert_eq!(body["code"], "invalid_sortie_key");
        assert_eq!(body["params"], json!({"value": bad}));
        assert!(body.get("tracks").is_none(), "no partial answer");
    }
}

async fn map_track_rows(gcs: &Gcs) -> i64 {
    gcs.cache
        .store()
        .read(|conn| {
            Ok::<_, StoreError>(
                conn.query_row("SELECT COUNT(*) FROM map_tracks", [], |row| row.get(0))?,
            )
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn an_unreadable_position_file_writes_no_track() {
    let gcs = Gcs::new().await;
    let text = line_of_fixes(37.0, 127.0, 3);
    let absent = gcs.archived_path(DEV_A, "absent", 1, POSITION);
    let directory = gcs.archived_path(DEV_A, "directory", 1, POSITION);
    std::fs::create_dir_all(&directory).unwrap();
    gcs.put([
        sortie(DEV_A, "absent").file(listed(POSITION, &text)),
        sortie(DEV_A, "directory").file(listed(POSITION, &text)),
    ])
    .await;

    assert_eq!(
        gcs.fill().await,
        Fill::Done {
            derived: 0,
            failed: 2
        }
    );
    assert_eq!(map_track_rows(&gcs).await, 0, "no row written");
    for id in ["absent", "directory"] {
        assert_eq!(
            entry(&gcs, &key_text(DEV_A, id)).await["state"],
            "not_ready"
        );
    }

    std::fs::create_dir_all(absent.parent().unwrap()).unwrap();
    std::fs::write(&absent, &text).unwrap();
    assert_eq!(
        gcs.fill().await,
        Fill::Done {
            derived: 1,
            failed: 1
        },
        "the filler tries again"
    );
    let track = ready(&gcs, &key_text(DEV_A, "absent")).await;
    assert_eq!(track["total"], 3);
    assert_eq!(
        entry(&gcs, &key_text(DEV_A, "directory")).await["state"],
        "not_ready"
    );
}

#[tokio::test]
async fn bench_tracks_50() {
    let gcs = Gcs::new().await;
    let mut held = Vec::new();
    for i in 0..50 {
        let id = format!("bench-{i:02}");
        let text = line_of_fixes(37.0 + f64::from(i) * 0.01, 127.0, 1000);
        let file = gcs.position(DEV_B, &id, 1, &text);
        held.push(sortie(DEV_B, &id).file(file));
    }
    gcs.put(held).await;
    assert_eq!(
        gcs.fill().await,
        Fill::Done {
            derived: 50,
            failed: 0
        }
    );
    let keys: Vec<String> = (0..50)
        .rev()
        .map(|i| key_text(DEV_B, &format!("bench-{i:02}")))
        .collect();

    let started = Instant::now();
    let body = tracks(&gcs, &keys).await;
    let elapsed = started.elapsed();
    println!("bench_tracks_50: 50 tracks of 1000 points through the router in {elapsed:?}");

    let entries = body["tracks"].as_array().unwrap();
    assert_eq!(entries.len(), 50);
    for (entry, key) in entries.iter().zip(&keys) {
        assert_eq!(entry["key"], key.as_str(), "request order");
        assert_eq!(entry["state"], "ready", "{key}");
        assert_eq!(entry["track"]["points"].as_array().unwrap().len(), 1000);
        assert_eq!(entry["track"]["total"], 1000);
        assert_eq!(entry["track"]["stride"], 1);
    }
}

#[tokio::test]
async fn a_corrupt_track_row_is_unavailable() {
    for tamper in [
        "UPDATE map_tracks SET points_json = '[[37.1,127.1],[37.2'",
        "UPDATE map_tracks SET points_json = 'not json'",
        "UPDATE map_tracks SET end_kind = 'landed'",
        "UPDATE map_tracks SET total = NULL",
    ] {
        let gcs = Gcs::new().await;
        let file = gcs.position(DEV_A, "row", 1, &line_of_fixes(37.1, 127.1, 2));
        let held = sortie(DEV_A, "row").file(file);
        let key = held.key();
        gcs.put([held]).await;
        gcs.fill().await;
        assert_eq!(map_track_rows(&gcs).await, 1, "the track row exists");
        ready(&gcs, &key).await;

        if let Err(refused) = gcs.cache_sql(tamper).await {
            println!("{tamper}: the cache schema refuses it ({refused}), so it cannot be read");
            continue;
        }
        let (status, body) = gcs
            .get(&format!("/sorties/tracks?keys={}", encode(&key)))
            .await;
        assert_eq!(status, StatusCode::OK, "{tamper}: {body}");
        assert_eq!(
            body,
            json!({"storage": "unavailable"}),
            "{tamper}: never a broken body"
        );
    }
}

#[tokio::test]
async fn a_position_file_without_fixes_is_an_empty_held_track() {
    let gcs = Gcs::new().await;
    let empty = gcs.position(DEV_A, "empty", 1, "");
    let unlocated = gcs.position(DEV_A, "unlocated", 1, &NO_FIX.repeat(5));
    gcs.put([
        sortie(DEV_A, "empty").file(empty),
        sortie(DEV_A, "unlocated").file(unlocated),
    ])
    .await;
    gcs.fill().await;

    for id in ["empty", "unlocated"] {
        let track = ready(&gcs, &key_text(DEV_A, id)).await;
        assert_eq!(track["position"], "held", "{id}");
        assert_eq!(track["points"], json!([]), "{id}");
        assert_eq!(track["total"], 0, "{id}");
        assert_eq!(track["arm"], Value::Null, "{id}");
        assert_eq!(track["end"], Value::Null, "{id}");
        assert_eq!(track["bounds"], Value::Null, "{id}");
    }
}
