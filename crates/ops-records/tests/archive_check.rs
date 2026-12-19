//! The archive check and orphan removal (spec REC-24): `POST /archive/check`,
//! `GET /archive/check`, `POST /archive/check/cancel` and `POST /archive/orphans/remove` (G6-10a
//! rows K and O).

mod support;

use std::path::Path;
use std::time::Duration;

use axum::http::StatusCode;
use ops_api::Armed;
use ops_records::index::{ArchiveState, RESTORED_MARKER};
use serde_json::{Value, json};
use simi_http::Role;
use support::*;

fn no_filler() -> Options {
    Options {
        filler: false,
        ..Options::default()
    }
}

async fn quiet() -> Gcs {
    gcs_with(no_filler()).await
}

/// Polls `GET /archive/check` until the running check shows `state`.
async fn until_check_state(gcs: &Gcs, state: &str) -> Value {
    let mut last = Value::Null;
    for _ in 0..500 {
        let (_, view) = gcs.call("GET", "/archive/check", None).await;
        last = view["check"].clone();
        if last["state"] == state {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the check never showed {state}: {last}");
}

async fn remove(gcs: &Gcs, paths: &[&str]) -> (StatusCode, Value) {
    gcs.call(
        "POST",
        "/archive/orphans/remove",
        Some(json!({"paths": paths, "reason": "정리"})),
    )
    .await
}

fn outcomes(removal: &Value) -> Vec<(String, String)> {
    removal["results"]
        .as_array()
        .unwrap_or_else(|| panic!("results in {removal}"))
        .iter()
        .map(|result| {
            (
                result["path"].as_str().unwrap().to_owned(),
                result["outcome"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// A directory link at `link` to `target`: a symlink on Unix, a junction on Windows.
fn link_dir(target: &Path, link: &Path) {
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(made.status.success(), "mklink /J: {made:?}");
    }
}

#[tokio::test]
async fn a_full_check_of_a_sound_archive_finds_nothing() {
    let gcs = quiet().await;
    gcs.hold(S1, 1, &three_files()).await;
    gcs.hold(S2, 1, &three_files()).await;

    let (status, started) = gcs
        .call("POST", "/archive/check", Some(json!({"depth": "full"})))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    assert_eq!(started["state"], "running");
    assert_eq!(started["depth"], "full");
    assert_eq!(started["scope"], "archive");
    let check = gcs.until_check_ends().await;
    assert_eq!(check["state"], "done", "{check}");
    assert_eq!(check["found"]["ok"], 2);
    assert_eq!(check["found"]["files_missing"], 0);
    assert_eq!(check["found"]["hash_mismatch"], 0);
    assert_eq!(check["sorties_total"], 2);
    assert_eq!(check["sorties_checked"], 2);
    assert_eq!(check["bytes_total"], 2 * bytes_of(&three_files()));
    assert_eq!(check["bytes_hashed"], 2 * bytes_of(&three_files()));
    assert_eq!(check["problems"], json!([]));
    assert_eq!(check["orphans"], json!([]));
    assert_eq!(check["restored_marker"], false);
    let (_, view) = gcs.call("GET", "/archive/check", None).await;
    assert_eq!(view["check"], check, "GET returns the result");
}

#[tokio::test]
async fn check_finds_a_missing_file() {
    let gcs = quiet().await;
    let key = gcs.hold(S1, 1, &three_files()).await;
    std::fs::remove_file(gcs.generation_dir(&key, 1).join("logs/fc.bin")).unwrap();

    let check = gcs.full_check().await;
    let problem = problem(&check, S1);
    assert_eq!(problem["state"], "files_missing", "{check}");
    assert_eq!(problem["generation"], 1);
    assert_eq!(problem["sysid"], 3);
    assert_eq!(
        problem["files"],
        json!([{"path": "logs/fc.bin", "problem": "missing"}])
    );
    assert_eq!(problem["file_problem_count"], 1);
    assert_eq!(check["problem_sorties"], 1);
    assert_eq!(
        gcs.archive_state(&key).await,
        Some(ArchiveState::FilesMissing)
    );

    let (status, listing) = gcs.call("GET", "/vehicles/3/sorties", None).await;
    assert_eq!(status, StatusCode::OK, "{listing}");
    let listed = listing["sorties"]
        .as_array()
        .unwrap()
        .iter()
        .find(|sortie| sortie["sortie_id"] == S1)
        .cloned()
        .unwrap_or_else(|| panic!("{S1} in {listing}"));
    assert_eq!(listed["archive"], "files_missing");

    let (status, refused) = gcs
        .call(
            "POST",
            &format!("/sorties/{DEVICE}/{S1}/release"),
            Some(json!({"generation": 1})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "sortie_not_verified");
    assert_eq!(refused["params"], json!({"problem": "archive_state"}));
}

#[tokio::test]
async fn check_finds_changed_bytes() {
    let gcs = quiet().await;
    let key = gcs.hold(S1, 1, &three_files()).await;
    let changed = vec![b'X'; LOG.len()];
    std::fs::write(gcs.generation_dir(&key, 1).join("logs/fc.bin"), changed).unwrap();

    let check = gcs.full_check().await;
    let problem = problem(&check, S1);
    assert_eq!(problem["state"], "hash_mismatch", "{check}");
    assert_eq!(
        problem["files"],
        json!([{"path": "logs/fc.bin", "problem": "hash"}])
    );
    assert_eq!(
        gcs.archive_state(&key).await,
        Some(ArchiveState::HashMismatch)
    );
}

#[tokio::test]
async fn check_finds_a_wrong_size_in_either_depth() {
    for depth in ["quick", "full"] {
        let gcs = quiet().await;
        let key = gcs.hold(S1, 1, &three_files()).await;
        std::fs::write(gcs.generation_dir(&key, 1).join("logs/fc.bin"), &LOG[..5]).unwrap();

        let check = gcs.check(json!({"depth": depth})).await;
        let problem = problem(&check, S1);
        assert_eq!(problem["state"], "hash_mismatch", "{depth}: {check}");
        assert_eq!(
            problem["files"],
            json!([{"path": "logs/fc.bin", "problem": "size"}]),
            "{depth}"
        );
        assert_eq!(
            gcs.archive_state(&key).await,
            Some(ArchiveState::HashMismatch),
            "{depth}"
        );
    }
}

#[tokio::test]
async fn an_unreadable_file_fails_the_check() {
    let gcs = quiet().await;
    let key = gcs.hold(S1, 1, &three_files()).await;
    let path = gcs.generation_dir(&key, 1).join("logs/fc.bin");
    #[cfg(windows)]
    let held = {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap()
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    }

    let check = gcs.full_check().await;
    let problem = problem(&check, S1);
    assert_eq!(problem["state"], "hash_mismatch", "never ok: {check}");
    assert_eq!(
        problem["files"],
        json!([{"path": "logs/fc.bin", "problem": "unreadable"}])
    );
    assert_eq!(
        gcs.archive_state(&key).await,
        Some(ArchiveState::HashMismatch)
    );
    #[cfg(windows)]
    drop(held);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

#[tokio::test]
async fn check_finds_orphans() {
    let gcs = quiet().await;
    let files = three_files();
    let s1 = gcs.hold(S1, 1, &files).await;
    let root = gcs.archive.root().to_owned();
    std::fs::write(gcs.generation_dir(&s1, 1).join("stray.bin"), b"stray").unwrap();
    gcs.write_files(&s1, 2, &[("logs/fc.bin", b"other generation")]);
    std::fs::write(root.join("loose.txt"), b"loose").unwrap();
    std::fs::create_dir_all(root.join(DEVICE).join("x y")).unwrap();
    std::fs::write(root.join(DEVICE).join("x y").join("f"), b"f").unwrap();
    let finished = gcs.insert_job(S2, 1, "verified", None, &files).await;
    let stale = root.join(".partial").join(finished.to_string());
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(stale.join("a.part"), b"part").unwrap();
    std::fs::create_dir_all(gcs.sortie_dir(&key(S4))).unwrap();
    // Named, so never listed: an open job's generation directory and its partial directory.
    let open = gcs
        .insert_job(S3, 1, "interrupted", Some("companion_unreachable"), &files)
        .await;
    gcs.write_files(&key(S3), 1, &[("logs/fc.bin", LOG)]);
    let open_partial = root.join(".partial").join(open.to_string());
    std::fs::create_dir_all(&open_partial).unwrap();
    std::fs::write(open_partial.join("b.part"), b"part").unwrap();

    let check = gcs.full_check().await;
    let stray = format!("{DEVICE}/{S1}/g1/stray.bin");
    let unknown = format!("{DEVICE}/x y");
    let stale_path = format!(".partial/{finished}");
    let empty = format!("{DEVICE}/{S4}");
    let mut expected = vec![
        stray.clone(),
        generation_path(S1, 2),
        "loose.txt".to_owned(),
        unknown.clone(),
        stale_path.clone(),
        empty.clone(),
    ];
    expected.sort();
    assert_eq!(orphan_paths(&check), expected, "{check}");

    let entry = orphan(&check, &stray);
    assert_eq!(
        (
            &entry["kind"],
            &entry["why"],
            &entry["bytes"],
            &entry["files"]
        ),
        (&json!("file"), &json!("unnamed_file"), &json!(5), &json!(1))
    );
    let entry = orphan(&check, &generation_path(S1, 2));
    assert_eq!(entry["kind"], "directory");
    assert_eq!(entry["why"], "unnamed_generation");
    assert_eq!(entry["files"], 1);
    assert_eq!(entry["bytes"], 16);
    assert_eq!(orphan(&check, "loose.txt")["why"], "unknown_entry");
    assert_eq!(orphan(&check, &unknown)["why"], "unknown_entry");
    assert_eq!(orphan(&check, &stale_path)["why"], "stale_partial");
    assert_eq!(orphan(&check, &empty)["files"], 0);
    assert_eq!(check["orphan_count"], 6);
    assert_eq!(
        check["problems"],
        json!([]),
        "named files are sound: {check}"
    );
}

#[tokio::test]
async fn check_never_follows_a_link_out_of_the_archive() {
    let gcs = quiet().await;
    gcs.hold(S1, 1, &three_files()).await;
    let outside = gcs.dir.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("big.bin"), vec![7u8; 100_000]).unwrap();
    link_dir(&outside, &gcs.archive.root().join("out"));

    let check = gcs.full_check().await;
    assert_eq!(orphan_paths(&check), ["out"], "{check}");
    let entry = orphan(&check, "out");
    assert_eq!(entry["kind"], "link");
    assert_eq!(entry["bytes"], 0);
    assert_eq!(
        check["bytes_hashed"],
        bytes_of(&three_files()),
        "nothing outside hashed"
    );
}

#[tokio::test]
async fn a_quick_check_only_downgrades() {
    let gcs = quiet().await;
    let files = three_files();
    let a = gcs.hold(S1, 1, &files).await;
    let b = gcs.hold(S2, 1, &files).await;
    let c = gcs.hold(S3, 1, &files).await;
    std::fs::remove_file(gcs.generation_dir(&a, 1).join("photos/0001.jpg")).unwrap();
    gcs.exec(
        "UPDATE sorties SET archive_state = 'hash_mismatch'
             WHERE sortie_id = '3-20261208T111500Z'",
    )
    .await;

    let check = gcs.check(json!({"depth": "quick"})).await;
    assert_eq!(check["state"], "done", "{check}");
    assert_eq!(
        gcs.archive_state(&a).await,
        Some(ArchiveState::FilesMissing)
    );
    assert_eq!(
        gcs.archive_state(&b).await,
        Some(ArchiveState::HashMismatch),
        "a quick check never sets ok"
    );
    assert_eq!(gcs.archive_state(&c).await, Some(ArchiveState::Ok));
}

#[tokio::test]
async fn a_full_check_clears_a_repaired_sortie() {
    let gcs = quiet().await;
    let files = three_files();
    let key = gcs.hold(S1, 1, &files).await;
    let path = gcs.generation_dir(&key, 1).join("logs/fc.bin");
    std::fs::remove_file(&path).unwrap();
    gcs.full_check().await;
    assert_eq!(
        gcs.archive_state(&key).await,
        Some(ArchiveState::FilesMissing)
    );

    std::fs::write(&path, LOG).unwrap();
    let check = gcs.full_check().await;
    assert_eq!(check["found"]["ok"], 1, "{check}");
    assert_eq!(gcs.archive_state(&key).await, Some(ArchiveState::Ok));

    gcs.companion.list(vec![Listed::new(S1, 1, &files)]);
    let _release = gcs.call_detached(
        "POST",
        &format!("/sorties/{DEVICE}/{S1}/release"),
        Some(json!({"generation": 1})),
    );
    for _ in 0..500 {
        let pending = gcs
            .store
            .read(|conn| {
                Ok::<_, simi_store::StoreError>(conn.query_row(
                    "SELECT COUNT(*) FROM sortie_releases WHERE state = 'pending'",
                    [],
                    |row| row.get::<_, i64>(0),
                )?)
            })
            .await
            .unwrap();
        if pending == 1 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the release never passed its archive-state precondition");
}

#[tokio::test]
async fn a_sortie_deleted_during_the_check_is_skipped() {
    let gcs = gcs_with(Options {
        filler: false,
        check_blocks_from: Some(1),
        ..Options::default()
    })
    .await;
    let key = gcs.hold(S1, 1, &three_files()).await;
    let (status, started) = gcs
        .call("POST", "/archive/check", Some(json!({"depth": "full"})))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    until_check_state(&gcs, "deferred").await;

    let (status, deleted) = gcs.delete(S1, json!({"reason": "x"})).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    gcs.check_fleet.clear();
    let check = gcs.until_check_ends().await;
    assert_eq!(check["state"], "done", "{check}");
    assert_eq!(check["found"]["changed"], 1);
    assert_eq!(check["found"]["ok"], 0);
    assert!(gcs.held(&key).await.is_none(), "no row is recreated");
    assert!(
        !orphan_paths(&check)
            .iter()
            .any(|path| path.starts_with(&format!("{DEVICE}/{S1}"))),
        "{check}"
    );
}

#[tokio::test]
async fn one_check_runs_at_a_time() {
    let gcs = gcs_with(Options {
        filler: false,
        check_blocks_from: Some(1),
        ..Options::default()
    })
    .await;
    gcs.hold(S1, 1, &three_files()).await;
    let (status, _) = gcs
        .call("POST", "/archive/check", Some(json!({"depth": "full"})))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    until_check_state(&gcs, "deferred").await;

    let (status, refused) = gcs
        .call("POST", "/archive/check", Some(json!({"depth": "quick"})))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "archive_check_running");
    assert_eq!(refused["params"], json!({"depth": "full"}));
}

#[tokio::test]
async fn a_cancelled_check_keeps_what_it_wrote() {
    let gcs = gcs_with(Options {
        filler: false,
        hash_guard_every: 64 * 1024,
        check_blocks_from: Some(6),
        ..Options::default()
    })
    .await;
    let small = vec![1u8; 1000];
    let big = vec![2u8; 1024 * 1024];
    let a = gcs.hold(S1, 1, &[("a.bin", &small)]).await;
    let b = gcs.hold(S2, 1, &[("b.bin", &small)]).await;
    let c = gcs.hold(S3, 1, &[("c.bin", &big)]).await;
    for (key, name, len) in [
        (&a, "a.bin", 1000),
        (&b, "b.bin", 1000),
        (&c, "c.bin", 1 << 20),
    ] {
        std::fs::write(gcs.generation_dir(key, 1).join(name), vec![9u8; len]).unwrap();
    }
    let (status, _) = gcs
        .call("POST", "/archive/check", Some(json!({"depth": "full"})))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    until_check_state(&gcs, "deferred").await;

    let (status, cancelled) = gcs.call("POST", "/archive/check/cancel", None).await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["state"], "cancelled");
    let check = gcs.until_check_ends().await;
    assert_eq!(check["state"], "cancelled");
    assert_eq!(
        gcs.archive_state(&c).await,
        Some(ArchiveState::Ok),
        "the sortie the check was in when it deferred is untouched"
    );
    let mut written = 0;
    for key in [&a, &b] {
        if gcs.archive_state(key).await == Some(ArchiveState::HashMismatch) {
            written += 1;
        }
    }
    assert_eq!(
        check["found"]["hash_mismatch"], written,
        "what it wrote stays: {check}"
    );

    let (status, refused) = gcs.call("POST", "/archive/check/cancel", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "archive_check_not_running");
}

#[tokio::test]
async fn b_site_background_defer_archive_check() {
    let gcs = gcs_with(Options {
        filler: false,
        registered: vec![3, 4],
        ..Options::default()
    })
    .await;
    gcs.hold(S1, 1, &three_files()).await;
    gcs.fleet.put(&[(3, Armed::Armed)]);

    let (status, _) = gcs
        .call("POST", "/archive/check", Some(json!({"depth": "full"})))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let deferred = until_check_state(&gcs, "deferred").await;
    assert_eq!(
        deferred["deferred_by"],
        json!([3, 4]),
        "armed, and registered but not heard: {deferred}"
    );
    assert_eq!(deferred["sorties_checked"], 0);

    gcs.fleet.put(&[(3, Armed::Disarmed), (4, Armed::Disarmed)]);
    let check = gcs.until_check_ends().await;
    assert_eq!(check["state"], "done", "it resumes once clear: {check}");
    assert_eq!(check["found"]["ok"], 1);

    gcs.fleet.put(&[(3, Armed::Armed), (4, Armed::Disarmed)]);
    let quick = gcs.check(json!({"depth": "quick"})).await;
    assert_eq!(
        quick["state"], "done",
        "a quick check is not deferred: {quick}"
    );
}

#[tokio::test]
async fn startup_runs_a_quick_check() {
    let clean = quiet().await;
    clean.hold(S1, 1, &three_files()).await;
    clean.checks.spawn_startup();
    let check = clean.until_check_ends().await;
    assert_eq!(check["depth"], "quick", "{check}");
    assert_eq!(check["scope"], "archive");
    assert_eq!(check["state"], "done");
    assert!(clean.events("archive_problems_found").await.is_empty());

    let gcs = quiet().await;
    let files = three_files();
    let s1 = gcs.hold(S1, 1, &files).await;
    let s2 = gcs.hold(S2, 1, &files).await;
    std::fs::remove_file(gcs.generation_dir(&s2, 1).join("logs/fc.bin")).unwrap();
    gcs.write_files(&s1, 2, &[("logs/fc.bin", LOG)]);
    gcs.checks.spawn_startup();
    let check = gcs.until_check_ends().await;
    assert_eq!(check["depth"], "quick");
    assert_eq!(
        gcs.archive_state(&s2).await,
        Some(ArchiveState::FilesMissing)
    );
    assert_eq!(orphan_paths(&check), [generation_path(S1, 2)]);
    assert_eq!(
        gcs.events("archive_problems_found").await,
        [json!({"depth": "quick", "files_missing": 1, "hash_mismatch": 0, "orphans": 1})]
    );
}

#[tokio::test]
async fn a_check_of_chosen_sorties_checks_only_those() {
    let gcs = quiet().await;
    let files = three_files();
    let s1 = gcs.hold(S1, 1, &files).await;
    let s2 = gcs.hold(S2, 1, &files).await;
    for key in [&s1, &s2] {
        std::fs::remove_file(gcs.generation_dir(key, 1).join("logs/fc.bin")).unwrap();
    }
    std::fs::write(gcs.archive.root().join("loose.txt"), b"x").unwrap();

    let check = gcs
        .check(json!({
            "depth": "full",
            "keys": [
                {"device_id": DEVICE, "sortie_id": S1},
                {"device_id": DEVICE, "sortie_id": S5},
            ],
        }))
        .await;
    assert_eq!(check["scope"], "chosen", "{check}");
    assert_eq!(check["found"]["files_missing"], 1);
    assert_eq!(check["found"]["not_held"], 1);
    assert_eq!(check["orphans"], json!([]), "no orphan walk");
    assert_eq!(
        gcs.archive_state(&s1).await,
        Some(ArchiveState::FilesMissing)
    );
    assert_eq!(
        gcs.archive_state(&s2).await,
        Some(ArchiveState::Ok),
        "not chosen"
    );

    let many: Vec<Value> = (0..201)
        .map(|i| json!({"device_id": DEVICE, "sortie_id": format!("3-{i:05}")}))
        .collect();
    let (status, refused) = gcs
        .call("POST", "/archive/check", Some(json!({"keys": many})))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(refused["code"], "too_many_sorties");
    assert_eq!(refused["params"], json!({"max": 200}));
}

#[tokio::test]
async fn a_corrupt_index_fails_the_check_without_writing() {
    let gcs = quiet().await;
    let files = three_files();
    gcs.hold(S1, 1, &files).await;
    let s2 = gcs.hold(S2, 1, &files).await;
    std::fs::remove_file(gcs.generation_dir(&s2, 1).join("logs/fc.bin")).unwrap();
    gcs.corrupt_holding(S1).await;

    let check = gcs.full_check().await;
    assert_eq!(check["state"], "failed", "{check}");
    assert_eq!(check["error"], "internal_error");
    assert_eq!(
        gcs.archive_state(&s2).await,
        Some(ArchiveState::Ok),
        "nothing written"
    );
}

#[tokio::test]
async fn check_results_are_capped() {
    let gcs = quiet().await;
    gcs.store
        .write(simi_store::Durability::Normal, |tx| {
            for i in 0..1200 {
                let sortie = format!("3-{i:05}");
                tx.execute(
                    "INSERT INTO sorties (device_id, sortie_id, generation, origin, sysid,
                         end_reason, holding, archive_state, indexed_at_ms)
                     VALUES (?1, ?2, 1, 'real', 3, 'disarm', 'all', 'ok', 0)",
                    simi_store::rusqlite::params![DEVICE, sortie],
                )?;
                for n in 0..50 {
                    tx.execute(
                        "INSERT INTO sortie_files (device_id, sortie_id, path, role, sha256, bytes)
                         VALUES (?1, ?2, ?3, 'channel', ?4, 1)",
                        simi_store::rusqlite::params![
                            DEVICE,
                            sortie,
                            format!("f{n:02}.bin"),
                            "a".repeat(64)
                        ],
                    )?;
                }
            }
            Ok::<_, simi_store::StoreError>(())
        })
        .await
        .unwrap();
    std::fs::create_dir_all(gcs.archive.root()).unwrap();
    for i in 0..1500 {
        std::fs::write(gcs.archive.root().join(format!("loose-{i:04}.txt")), b"xy").unwrap();
    }

    let check = gcs.check(json!({"depth": "quick"})).await;
    assert_eq!(check["state"], "done", "{}", check["state"]);
    let problems = check["problems"].as_array().unwrap();
    assert_eq!(problems.len(), 1000);
    assert_eq!(check["problem_sorties"], 1200);
    for problem in problems {
        assert_eq!(problem["files"].as_array().unwrap().len(), 20);
        assert_eq!(problem["file_problem_count"], 50);
    }
    assert_eq!(check["orphans"].as_array().unwrap().len(), 1000);
    assert_eq!(check["orphan_count"], 1500);
    assert_eq!(check["orphan_bytes"], 3000);
}

#[tokio::test]
async fn a_path_in_other_case_is_the_same_file_on_windows_only() {
    let gcs = quiet().await;
    let key = gcs.hold(S1, 1, &[("photos/A.jpg", PHOTO)]).await;
    let dir = gcs.generation_dir(&key, 1).join("photos");
    std::fs::rename(dir.join("A.jpg"), dir.join("tmp.jpg")).unwrap();
    std::fs::rename(dir.join("tmp.jpg"), dir.join("a.jpg")).unwrap();

    let check = gcs.full_check().await;
    #[cfg(windows)]
    {
        assert_eq!(check["found"]["ok"], 1, "{check}");
        assert_eq!(check["orphans"], json!([]));
    }
    #[cfg(target_os = "linux")]
    {
        assert_eq!(problem(&check, S1)["state"], "files_missing", "{check}");
        assert_eq!(
            orphan(&check, &format!("{DEVICE}/{S1}/g1/photos/a.jpg"))["why"],
            "unnamed_file"
        );
    }
    let _ = check;
}

#[tokio::test]
async fn an_empty_archive_checks_clean() {
    let gcs = quiet().await;
    assert!(!gcs.archive.root().exists());
    let check = gcs.full_check().await;
    assert_eq!(check["state"], "done", "{check}");
    assert_eq!(
        check["found"],
        json!({"ok": 0, "files_missing": 0, "hash_mismatch": 0, "changed": 0, "not_held": 0})
    );
    assert_eq!(check["problems"], json!([]));
    assert_eq!(check["orphans"], json!([]));
}

#[tokio::test]
async fn check_routes_roles() {
    let gcs = quiet().await;
    gcs.act_as(Role::Operator);
    let (status, _) = gcs
        .call("POST", "/archive/check", Some(json!({"depth": "quick"})))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = gcs.call("POST", "/archive/check/cancel", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    gcs.act_as(Role::Admin);
    let check = gcs.check(json!({"depth": "quick"})).await;
    gcs.act_as(Role::Operator);
    let (status, view) = gcs.call("GET", "/archive/check", None).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["check"], check, "operators see results");
}

#[tokio::test]
async fn with_the_restored_marker_a_restart_keeps_every_generation() {
    let gcs = quiet().await;
    gcs.mark_restored();
    let key = gcs.hold(S1, 1, &three_files()).await;
    gcs.write_files(&key, 2, &[("logs/fc.bin", b"after the backup")]);
    let stale = gcs.archive.root().join(".partial").join("999");
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(stale.join("x.part"), b"x").unwrap();

    let gcs = gcs.restart().await;
    assert!(
        !stale.exists(),
        "the sweep removes a stale partial directory"
    );
    assert!(
        gcs.generation_dir(&key, 2).join("logs/fc.bin").is_file(),
        "g2 stays"
    );
    gcs.checks.spawn_startup();
    let check = gcs.until_check_ends().await;
    assert_eq!(check["restored_marker"], true, "{check}");
    assert_eq!(
        orphan(&check, &generation_path(S1, 2))["why"],
        "unnamed_generation"
    );
    assert_eq!(gcs.events("archive_problems_found").await.len(), 1);
}

#[tokio::test]
async fn the_restored_marker_is_never_an_orphan() {
    let gcs = quiet().await;
    gcs.mark_restored();
    gcs.hold(S1, 1, &three_files()).await;
    let check = gcs.full_check().await;
    assert!(
        !orphan_paths(&check).contains(&RESTORED_MARKER.to_owned()),
        "{check}"
    );
    assert_eq!(check["restored_marker"], true);

    let (status, removal) = remove(&gcs, &[RESTORED_MARKER]).await;
    assert_eq!(status, StatusCode::OK, "{removal}");
    assert_eq!(
        outcomes(&removal),
        [(RESTORED_MARKER.to_owned(), "not_orphan".to_owned())]
    );
    assert!(gcs.archive.root().join(RESTORED_MARKER).is_file());
}

#[tokio::test]
async fn a_full_check_pauses_inside_a_large_file() {
    let gcs = gcs_with(Options {
        filler: false,
        hash_guard_every: 64 * 1024,
        check_blocks_from: Some(4),
        ..Options::default()
    })
    .await;
    let big = vec![5u8; 1024 * 1024];
    let key = gcs.hold(S1, 1, &[("video.bin", &big)]).await;

    let (status, _) = gcs
        .call("POST", "/archive/check", Some(json!({"depth": "full"})))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let deferred = until_check_state(&gcs, "deferred").await;
    assert_eq!(
        deferred["sorties_checked"], 0,
        "deferred before the file ends: {deferred}"
    );
    assert!(gcs.check_fleet.asks() >= 4);

    gcs.check_fleet.clear();
    let check = gcs.until_check_ends().await;
    assert_eq!(check["state"], "done", "{check}");
    assert_eq!(check["found"]["ok"], 1);
    assert_eq!(gcs.archive_state(&key).await, Some(ArchiveState::Ok));
}

#[tokio::test]
async fn removing_orphans_removes_only_orphans() {
    let gcs = quiet().await;
    let files = three_files();
    let key = gcs.hold(S1, 1, &files).await;
    gcs.write_files(&key, 2, &[("logs/fc.bin", b"0123456789")]);
    std::fs::write(gcs.archive.root().join("loose.txt"), b"loose").unwrap();
    gcs.full_check().await;

    let g2 = generation_path(S1, 2);
    let (status, removal) = remove(&gcs, &[&g2, "loose.txt"]).await;
    assert_eq!(status, StatusCode::OK, "{removal}");
    assert_eq!(
        outcomes(&removal),
        [
            (g2.clone(), "removed".to_owned()),
            ("loose.txt".to_owned(), "removed".to_owned())
        ]
    );
    assert_eq!(removal["results"][0]["bytes"], 10);
    assert_eq!(removal["results"][1]["bytes"], 5);

    let before = gcs.audits("records.archive_orphans_remove").await;
    assert_eq!(before.len(), 1, "{before:?}");
    assert_eq!(before[0]["reason"], "정리");
    assert_eq!(before[0]["count"], 2);
    let mut paths: Vec<String> = before[0]["paths"]
        .as_array()
        .unwrap()
        .iter()
        .map(|path| path.as_str().unwrap().to_owned())
        .collect();
    paths.sort();
    let mut expected = vec![g2.clone(), "loose.txt".to_owned()];
    expected.sort();
    assert_eq!(paths, expected);
    let after = gcs.audits("records.archive_orphans_removed").await;
    assert_eq!(
        after,
        [json!({
            "removed": 2, "gone": 0, "not_listed": 0, "not_orphan": 0, "failed": 0,
            "bytes": 15, "failed_paths": [],
        })]
    );
    let order = gcs
        .store
        .read(|conn| {
            Ok::<_, simi_store::StoreError>(conn.query_row(
                "SELECT (SELECT id FROM audit_events WHERE kind = 'records.archive_orphans_remove')
                      < (SELECT id FROM audit_events WHERE kind = 'records.archive_orphans_removed')",
                [],
                |row| row.get::<_, bool>(0),
            )?)
        })
        .await
        .unwrap();
    assert!(order, "the paths are audited before the removal");

    let check = gcs.full_check().await;
    assert_eq!(check["orphans"], json!([]), "{check}");
    assert_eq!(check["found"]["ok"], 1, "the held files stay");
}

#[tokio::test]
async fn a_named_path_is_never_removed_as_an_orphan() {
    let gcs = quiet().await;
    let files = three_files();
    let s1 = gcs.hold(S1, 1, &files).await;
    gcs.write_files(&s1, 2, &files);
    gcs.write_files(&key(S2), 1, &files);
    let partial = gcs.archive.root().join(".partial").join("50");
    std::fs::create_dir_all(&partial).unwrap();
    std::fs::write(partial.join("x.part"), b"x").unwrap();
    let check = gcs.full_check().await;
    for path in [
        generation_path(S1, 2),
        generation_path(S2, 1),
        ".partial/50".to_owned(),
    ] {
        assert!(
            orphan_paths(&check).contains(&path),
            "{path} listed: {check}"
        );
    }

    gcs.hold(S1, 2, &files).await;
    gcs.insert_job(S2, 1, "interrupted", Some("companion_unreachable"), &files)
        .await;
    gcs.exec(
        "INSERT INTO retrieval_jobs (id, device_id, sortie_id, sysid, generation, origin,
             end_reason, holding, files_json, total_bytes, state, reason, trigger, created_at_ms,
             updated_at_ms)
         VALUES (50, 'dx-0123456789ABCDEF', '3-20261208T121500Z', 3, 1, 'real', 'disarm', 'all',
             '[]', 0, 'failed', 'archive_write_failed', 'manual', 0, 0)",
    )
    .await;
    let held_file = format!("{DEVICE}/{S1}/g2/logs/fc.bin");
    let s2g1 = generation_path(S2, 1);
    let (status, removal) = remove(
        &gcs,
        &[&generation_path(S1, 2), &s2g1, ".partial/50", &held_file],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{removal}");
    for (path, outcome) in outcomes(&removal) {
        if path == held_file {
            assert_eq!(outcome, "not_listed", "a held file was never listed");
        } else {
            assert_eq!(outcome, "not_orphan", "{path}");
        }
    }
    assert!(gcs.generation_dir(&s1, 2).join("logs/fc.bin").is_file());
    assert!(
        gcs.generation_dir(&key(S2), 1)
            .join("logs/fc.bin")
            .is_file()
    );
    assert!(partial.join("x.part").is_file());
}

#[tokio::test]
async fn orphan_paths_must_be_listed_by_the_latest_check() {
    let gcs = quiet().await;
    std::fs::create_dir_all(gcs.archive.root()).unwrap();
    std::fs::write(gcs.archive.root().join("loose.txt"), b"loose").unwrap();
    let (status, removal) = remove(&gcs, &["loose.txt"]).await;
    assert_eq!(status, StatusCode::OK, "{removal}");
    assert_eq!(
        outcomes(&removal),
        [("loose.txt".to_owned(), "not_listed".to_owned())],
        "no check finished since start"
    );

    gcs.full_check().await;
    let crafted = [
        "..",
        "/loose.txt",
        "C:/loose.txt",
        "a\\loose.txt",
        "",
        "loose.txt:stream",
        "loose.txt.",
        "loose.txt ",
        "CON",
        "other.txt",
    ];
    let (status, removal) = remove(&gcs, &crafted).await;
    assert_eq!(status, StatusCode::OK, "{removal}");
    for (path, outcome) in outcomes(&removal) {
        assert_eq!(outcome, "not_listed", "{path:?}");
    }
    assert!(gcs.archive.root().join("loose.txt").is_file());
}

#[tokio::test]
async fn removing_a_link_orphan_keeps_its_target() {
    let gcs = quiet().await;
    let outside = gcs.dir.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("keep.bin"), b"keep").unwrap();
    let link = gcs.archive.root().join("out");
    link_dir(&outside, &link);
    gcs.full_check().await;

    let (status, removal) = remove(&gcs, &["out"]).await;
    assert_eq!(status, StatusCode::OK, "{removal}");
    assert_eq!(
        outcomes(&removal),
        [("out".to_owned(), "removed".to_owned())]
    );
    assert!(
        std::fs::symlink_metadata(&link).is_err(),
        "the link entry is gone"
    );
    assert_eq!(std::fs::read(outside.join("keep.bin")).unwrap(), b"keep");
}

#[tokio::test]
async fn an_orphan_named_by_a_commit_since_the_check_is_kept() {
    let gcs = quiet().await;
    let files = three_files();
    gcs.write_files(&key(S1), 1, &files);
    let check = gcs.full_check().await;
    assert!(
        orphan_paths(&check).contains(&generation_path(S1, 1)),
        "{check}"
    );

    gcs.companion.list(vec![Listed::new(S1, 1, &files)]);
    let (status, job) = gcs.start(S1).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    gcs.until_job(job["id"].as_i64().unwrap(), "verified").await;

    let (status, removal) = remove(&gcs, &[&generation_path(S1, 1)]).await;
    assert_eq!(status, StatusCode::OK, "{removal}");
    assert_eq!(
        outcomes(&removal),
        [(generation_path(S1, 1), "not_orphan".to_owned())]
    );
    let check = gcs.full_check().await;
    assert_eq!(check["found"]["ok"], 1, "{check}");
}

#[tokio::test]
async fn orphan_removal_limits() {
    let gcs = quiet().await;
    let paths: Vec<String> = (0..1001).map(|i| format!("loose-{i}.txt")).collect();
    let (status, refused) = gcs
        .call(
            "POST",
            "/archive/orphans/remove",
            Some(json!({"paths": paths, "reason": "정리"})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(refused["code"], "too_many_paths");
    assert_eq!(refused["params"], json!({"max": 1000}));
}

#[tokio::test]
async fn orphan_removal_is_admin_only() {
    let gcs = quiet().await;
    gcs.act_as(Role::Operator);
    let (status, _) = remove(&gcs, &["loose.txt"]).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    gcs.act_as(Role::Admin);
    let (status, removal) = remove(&gcs, &["loose.txt"]).await;
    assert_eq!(status, StatusCode::OK, "{removal}");
    assert_eq!(
        outcomes(&removal),
        [("loose.txt".to_owned(), "not_listed".to_owned())]
    );
}

#[tokio::test]
async fn an_orphan_behind_a_new_link_is_not_removed() {
    let gcs = quiet().await;
    let files = three_files();
    gcs.write_files(&key(S2), 1, &files);
    let check = gcs.full_check().await;
    assert!(
        orphan_paths(&check).contains(&generation_path(S2, 1)),
        "{check}"
    );

    let outside = gcs.dir.path().join("outside");
    std::fs::create_dir_all(outside.join("g1")).unwrap();
    std::fs::write(outside.join("g1").join("keep.bin"), b"keep").unwrap();
    let sortie_dir = gcs.sortie_dir(&key(S2));
    std::fs::rename(&sortie_dir, gcs.dir.path().join("moved")).unwrap();
    link_dir(&outside, &sortie_dir);

    let (status, removal) = remove(&gcs, &[&generation_path(S2, 1)]).await;
    assert_eq!(status, StatusCode::OK, "{removal}");
    assert_eq!(
        outcomes(&removal),
        [(generation_path(S2, 1), "not_orphan".to_owned())]
    );
    assert_eq!(
        std::fs::read(outside.join("g1").join("keep.bin")).unwrap(),
        b"keep"
    );
}

#[tokio::test]
async fn an_orphan_that_is_gone_answers_gone() {
    let gcs = quiet().await;
    std::fs::create_dir_all(gcs.archive.root()).unwrap();
    let loose = gcs.archive.root().join("loose.txt");
    std::fs::write(&loose, b"loose").unwrap();
    gcs.full_check().await;
    std::fs::remove_file(&loose).unwrap();

    let (status, removal) = remove(&gcs, &["loose.txt"]).await;
    assert_eq!(status, StatusCode::OK, "{removal}");
    assert_eq!(
        outcomes(&removal),
        [("loose.txt".to_owned(), "gone".to_owned())]
    );
    assert_eq!(removal["results"][0]["bytes"], 0);
}

#[tokio::test]
async fn a_crash_after_orphan_removal_leaves_the_audit_of_its_paths() {
    let gcs = quiet().await;
    std::fs::create_dir_all(gcs.archive.root()).unwrap();
    let loose = gcs.archive.root().join("loose.txt");
    std::fs::write(&loose, b"loose").unwrap();
    gcs.full_check().await;
    gcs.exec(
        "CREATE TRIGGER refuse_outcome BEFORE INSERT ON audit_events
             WHEN NEW.kind = 'records.archive_orphans_removed'
         BEGIN SELECT RAISE(ABORT, 'outcome refused'); END;",
    )
    .await;

    let _ = remove(&gcs, &["loose.txt"]).await;
    let before = gcs.audits("records.archive_orphans_remove").await;
    assert_eq!(before.len(), 1, "{before:?}");
    assert_eq!(before[0]["paths"], json!(["loose.txt"]));
    assert!(!loose.exists(), "the removal stands");
    assert!(
        gcs.audits("records.archive_orphans_removed")
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn orphan_removal_requires_a_reason() {
    let gcs = quiet().await;
    std::fs::create_dir_all(gcs.archive.root()).unwrap();
    let loose = gcs.archive.root().join("loose.txt");
    std::fs::write(&loose, b"loose").unwrap();
    gcs.full_check().await;

    for body in [
        json!({"paths": ["loose.txt"]}),
        json!({"paths": ["loose.txt"], "reason": " "}),
        json!({"paths": ["loose.txt"], "reason": "x".repeat(501)}),
        json!({"paths": ["loose.txt"], "reason": "a\u{202e}b"}),
    ] {
        let (status, refused) = gcs
            .call("POST", "/archive/orphans/remove", Some(body.clone()))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {refused}");
        assert_eq!(refused["code"], "invalid_reason");
    }
    assert!(loose.is_file());
    assert!(
        gcs.audits("records.archive_orphans_remove")
            .await
            .is_empty()
    );

    let (status, removal) = remove(&gcs, &["loose.txt"]).await;
    assert_eq!(status, StatusCode::OK, "{removal}");
    assert!(!loose.exists());
}

#[tokio::test]
async fn a_device_directory_is_never_one_orphan() {
    let gcs = quiet().await;
    gcs.mark_restored();
    let files = three_files();
    gcs.write_files(&key(S1), 1, &files);
    gcs.write_files(&key(S2), 1, &files);
    std::fs::write(gcs.archive.root().join(DEVICE).join("notes.txt"), b"n").unwrap();

    let check = gcs.full_check().await;
    let listed = orphan_paths(&check);
    assert!(!listed.contains(&DEVICE.to_owned()), "{check}");
    let notes = format!("{DEVICE}/notes.txt");
    for path in [
        generation_path(S1, 1),
        generation_path(S2, 1),
        notes.clone(),
    ] {
        assert!(listed.contains(&path), "{path} listed: {check}");
    }
    assert_eq!(orphan(&check, &notes)["why"], "unknown_entry");

    gcs.companion.list(vec![Listed::new(S3, 1, &files)]);
    let (status, job) = gcs.start(S3).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    gcs.until_job(job["id"].as_i64().unwrap(), "verified").await;

    let paths: Vec<&str> = listed.iter().map(String::as_str).collect();
    let (status, removal) = remove(&gcs, &paths).await;
    assert_eq!(status, StatusCode::OK, "{removal}");
    for (path, outcome) in outcomes(&removal) {
        assert_eq!(outcome, "removed", "{path}");
    }
    for (path, bytes) in &files {
        assert_eq!(
            std::fs::read(gcs.generation_dir(&key(S3), 1).join(path))
                .ok()
                .as_deref(),
            Some(*bytes),
            "the sortie committed meanwhile keeps {path}"
        );
    }
    assert!(gcs.archive.root().join(DEVICE).is_dir());
    let check = gcs.full_check().await;
    assert_eq!(check["found"]["ok"], 1, "{check}");
}
