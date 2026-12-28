//! G8-09 frozen acceptance tests, rows P1 to P15: `POST /retrievals/{id}/pause` (spec REC-17,
//! REC-18, REC-19). A pause stops a running job at its next boundary without waiting for the
//! vehicle, keeps its partial files, and only a start of the sortie resumes it. The companion's
//! chunk gate, a start held after it took the slot, an export held at its hook and SQL triggers
//! order every interleaving. Polls wait however long it takes; no assertion depends on how fast
//! the machine is.

mod support;

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ops_api::{Armed, ArmedGuard, SystemClock};
use ops_records::auto::{AutoParts, AutoRetrieval};
use serde_json::{Value, json};
use simi_store::rusqlite::params;
use simi_store::{Durability, Store, StoreError};
use support::*;
use tempfile::TempDir;
use tokio::sync::{Semaphore, mpsc};
use tower::ServiceExt as _;

const PAUSE_AUDIT: &str = "records.retrieval_pause";
const PATH: &str = "logs/fc.bin";
/// Three chunks of [`CHUNK`].
const LOG3: &[u8] = b"0123456789ab";
/// The same path at a newer generation.
const LOG3_NEWER: &[u8] = b"ABCDEFGHIJKL";

/// Waits, however long it takes, until `probe` finds what it looks for.
async fn eventually<T>(mut probe: impl AsyncFnMut() -> Option<T>) -> T {
    loop {
        if let Some(found) = probe().await {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn first_chunk() -> Vec<u8> {
    LOG3[..CHUNK as usize].to_vec()
}

impl Gcs {
    async fn pause(&self, id: i64) -> (StatusCode, Value) {
        self.call("POST", &format!("/retrievals/{id}/pause"), None)
            .await
    }

    async fn cancel(&self, id: i64) -> (StatusCode, Value) {
        self.call("POST", &format!("/retrievals/{id}/cancel"), None)
            .await
    }

    async fn start_once(&self, sortie: &str) -> (StatusCode, Value) {
        self.call(
            "POST",
            "/vehicles/3/retrievals",
            Some(json!({"sortie_id": sortie})),
        )
        .await
    }

    /// A start, asked again while the sortie's last task frees its slot.
    async fn start_when_free(&self, sortie: &str) -> (StatusCode, Value) {
        eventually(async || {
            let answer = self.start_once(sortie).await;
            (answer.1["code"] != "retrieval_in_progress").then_some(answer)
        })
        .await
    }

    /// The job as `GET /retrievals` lists it, once `done` holds.
    async fn listed_once(&self, id: i64, done: impl Fn(&Value) -> bool) -> Value {
        eventually(async || {
            let job = self.listed_job(id).await;
            done(&job).then_some(job)
        })
        .await
    }

    async fn listed_in(&self, id: i64, state: &str) -> Value {
        self.listed_once(id, |job| job["state"] == state).await
    }

    /// The offsets the companion served for `path`, in order.
    fn offsets(&self, path: &str) -> Vec<u64> {
        self.companion
            .fetched
            .lock()
            .unwrap()
            .iter()
            .filter(|(fetched, _)| fetched == path)
            .map(|(_, offset)| *offset)
            .collect()
    }

    fn partial_dir(&self, id: i64) -> PathBuf {
        self.archive.root().join(".partial").join(id.to_string())
    }

    /// The bytes of every file in the job's partial directory, by name.
    fn partial_files(&self, id: i64) -> Vec<Vec<u8>> {
        let Ok(entries) = std::fs::read_dir(self.partial_dir(id)) else {
            return Vec::new();
        };
        let mut files: Vec<(String, Vec<u8>)> = entries
            .map(|entry| {
                let entry = entry.unwrap();
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    std::fs::read(entry.path()).unwrap(),
                )
            })
            .collect();
        files.sort();
        files.into_iter().map(|(_, bytes)| bytes).collect()
    }

    async fn until_partial_gone(&self, id: i64) {
        let dir = self.partial_dir(id);
        eventually(async || (!dir.exists()).then_some(())).await;
    }

    /// The stored row: state, reason, trigger, received bytes and update time.
    async fn row(&self, id: i64) -> Value {
        self.store
            .read(move |conn| {
                Ok::<_, StoreError>(conn.query_row(
                    "SELECT state, reason, trigger, received_bytes, updated_at_ms
                         FROM retrieval_jobs WHERE id = ?1",
                    [id],
                    |row| {
                        Ok(json!({
                            "state": row.get::<_, String>(0)?,
                            "reason": row.get::<_, Option<String>>(1)?,
                            "trigger": row.get::<_, String>(2)?,
                            "received_bytes": row.get::<_, i64>(3)?,
                            "updated_at_ms": row.get::<_, i64>(4)?,
                        }))
                    },
                )?)
            })
            .await
            .unwrap()
    }

    /// The job as the app stream's book shows it now.
    fn book_job(&self, id: i64) -> Option<Value> {
        self.retrievals
            .subscribe()
            .borrow()
            .get(&id)
            .map(|job| serde_json::to_value(job).unwrap())
    }

    async fn until_book(&self, id: i64, done: impl Fn(&Value) -> bool) -> Value {
        eventually(async || self.book_job(id).filter(|job| done(job))).await
    }

    /// The job's sortie as the archive holds it at `at`: each indexed file must hash to its sha256.
    async fn assert_archived(&self, sortie: &str, at: u64, path: &str, bytes: &[u8]) {
        let held = self
            .held(&key(sortie))
            .await
            .expect("the sortie is indexed");
        assert_eq!(held.row.generation.get(), at);
        let listed = held
            .files
            .iter()
            .find(|file| file.path == path)
            .expect("the index names the file");
        let archived = std::fs::read(self.generation_dir(&key(sortie), at).join(path)).unwrap();
        assert_eq!(archived, bytes, "the archive holds the vehicle's bytes");
        assert_eq!(
            sha_hex(&archived),
            listed.sha256,
            "the archived file hashes to its listed sha256"
        );
    }
}

/// A running job of `sortie`'s three-chunk log whose first chunk landed; the next chunk waits at
/// the gate the test holds.
async fn running_at_one_chunk(gcs: &Gcs, sortie: &str) -> (i64, Arc<Semaphore>) {
    gcs.companion
        .list(vec![Listed::new(sortie, 1, &[(PATH, LOG3)])]);
    let gate = gcs.companion.pace();
    let (status, job) = gcs.start_once(sortie).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    let id = job["id"].as_i64().unwrap();
    gate.add_permits(1);
    gcs.listed_once(id, |job| job["received_bytes"] == CHUNK)
        .await;
    (id, gate)
}

/// A job of `sortie`'s three-chunk log that stopped `interrupted` with one chunk in its partial
/// file. The companion lists `listed`.
async fn interrupted_at_one_chunk(gcs: &Gcs, sortie: &str, listed: Vec<Listed>) -> i64 {
    gcs.companion.list(listed);
    *gcs.companion.fail_at.lock().unwrap() = Some(CHUNK);
    let (status, job) = gcs.start_once(sortie).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    let id = job["id"].as_i64().unwrap();
    let stopped = gcs.listed_in(id, "interrupted").await;
    assert_eq!(stopped["reason"], "companion_unreachable");
    assert_eq!(gcs.partial_files(id), [first_chunk()]);
    id
}

fn pause_params(id: i64, sortie: &str) -> Value {
    json!({"sysid": 3, "device_id": DEVICE, "sortie_id": sortie, "job_id": id})
}

/// P1, P2. A pause of a running job answers without waiting for the vehicle's next chunk, keeps
/// the partial file, and a start right after resumes from the first byte it lacks.
#[tokio::test]
async fn retrieval_pause_then_resume_keeps_partial() {
    let gcs = gcs().await;
    let (id, gate) = running_at_one_chunk(&gcs, S1).await;
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let mut book = gcs.retrievals.subscribe();
    let watcher = tokio::spawn({
        let seen = Arc::clone(&seen);
        async move {
            loop {
                if let Some(job) = book.borrow_and_update().get(&id) {
                    seen.lock()
                        .unwrap()
                        .push(serde_json::to_value(job.state).unwrap());
                }
                if book.changed().await.is_err() {
                    return;
                }
            }
        }
    });

    let (status, paused) = gcs.pause(id).await;
    assert_eq!(status, StatusCode::OK, "{paused}");
    assert_eq!(paused["id"], id);
    assert_eq!(paused["state"], "paused");
    assert_eq!(paused["trigger"], "manual");
    assert_eq!(paused["reason"], Value::Null);
    assert_eq!(paused["received_bytes"], CHUNK);
    assert_eq!(
        gcs.offsets(PATH),
        [0],
        "the pause answered while the next chunk still waits at the gate"
    );
    assert_eq!(
        gcs.partial_files(id),
        [first_chunk()],
        "the partial file holds exactly the landed chunk"
    );
    let row = gcs.row(id).await;
    assert_eq!(
        (&row["state"], &row["trigger"], &row["reason"]),
        (&json!("paused"), &json!("manual"), &Value::Null),
        "{row}"
    );
    assert_eq!(gcs.listed_job(id).await["state"], "paused");
    gcs.until_book(id, |job| job["state"] == "paused").await;
    watcher.abort();
    let states = seen.lock().unwrap().clone();
    assert!(
        !states.contains(&json!("interrupted")),
        "the book never shows the paused job interrupted: {states:?}"
    );
    assert_eq!(gcs.audits(PAUSE_AUDIT).await, [pause_params(id, S1)]);

    let (status, resumed) = gcs.start_once(S1).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "a start right after resumes: {resumed}"
    );
    assert_eq!(resumed["id"], id, "the paused job resumes, not a new one");
    assert_eq!(resumed["state"], "running");
    gate.add_permits(100);
    gcs.listed_in(id, "verified").await;
    assert_eq!(
        gcs.offsets(PATH),
        [0, CHUNK, 2 * CHUNK],
        "the resume fetched from the first byte it lacked, never from 0 again"
    );
    gcs.assert_archived(S1, 1, PATH, LOG3).await;
}

/// P3. A paused job stays paused across a restart, the sweep keeps its partial directory, and a
/// start resumes from the partial's length.
#[tokio::test]
async fn a_paused_job_survives_a_restart() {
    let gcs = gcs().await;
    let id = interrupted_at_one_chunk(&gcs, S1, vec![Listed::new(S1, 1, &[(PATH, LOG3)])]).await;
    let (status, paused) = gcs.pause(id).await;
    assert_eq!(status, StatusCode::OK, "{paused}");
    assert_eq!(paused["state"], "paused");

    let gcs = gcs.restart().await;
    let listed = gcs.listed_job(id).await;
    assert_eq!(
        listed["state"], "paused",
        "a restart never interrupts a paused job: {listed}"
    );
    assert_eq!(gcs.row(id).await["state"], "paused");
    assert_eq!(
        gcs.partial_files(id),
        [first_chunk()],
        "the restart sweep keeps a paused job's partial directory"
    );

    let (status, resumed) = gcs.start_once(S1).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{resumed}");
    assert_eq!(resumed["id"], id);
    gcs.listed_in(id, "verified").await;
    assert_eq!(gcs.offsets(PATH), [0, CHUNK, 2 * CHUNK]);
    gcs.assert_archived(S1, 1, PATH, LOG3).await;
}

/// An open landing job of `sortie` at generation 1, as the auto watcher left it after a restart.
async fn insert_landing_job(gcs: &Gcs, sortie: &str, files: &[(&str, &[u8])]) -> i64 {
    let sortie = sortie.to_owned();
    let files: Vec<_> = files
        .iter()
        .map(|(path, bytes)| sortie_file(path, bytes))
        .collect();
    let now = now_ms();
    gcs.store
        .write(Durability::Normal, move |tx| {
            let total: u64 = files.iter().map(|file| file.bytes).sum();
            tx.execute(
                "INSERT INTO retrieval_jobs (device_id, sortie_id, sysid, generation, origin,
                     end_reason, holding, files_json, total_bytes, state, reason, trigger,
                     created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, 3, 1, 'real', 'disarm', 'all', ?3, ?4, 'interrupted',
                     'gcs_restarted', 'landing', ?5, ?5)",
                params![
                    DEVICE,
                    sortie,
                    serde_json::to_string(&files).unwrap(),
                    i64::try_from(total).unwrap(),
                    now,
                ],
            )?;
            Ok::<_, StoreError>(tx.last_insert_rowid())
        })
        .await
        .unwrap()
}

/// P4. A landing job a person paused is theirs: the auto watcher's pass over the vehicle's
/// listing resumes the other landing job it finds and leaves the paused one alone. The watcher
/// takes listed sorties in listing order, so once the second one is verified the first was
/// passed over.
#[tokio::test]
async fn a_paused_landing_job_is_left_to_the_person() {
    let gcs = gcs().await;
    const ONE: &str = "channels/one.jsonl";
    const TWO: &str = "channels/two.jsonl";
    gcs.companion.list(vec![
        Listed::new(S1, 1, &[(ONE, TRACK)]),
        Listed::new(S2, 1, &[(TWO, TRACK)]),
    ]);
    let paused_id = insert_landing_job(&gcs, S1, &[(ONE, TRACK)]).await;
    let control = insert_landing_job(&gcs, S2, &[(TWO, TRACK)]).await;

    let (status, paused) = gcs.pause(paused_id).await;
    assert_eq!(status, StatusCode::OK, "{paused}");
    assert_eq!(paused["state"], "paused");
    assert_eq!(
        paused["trigger"], "manual",
        "a person's pause makes the landing job theirs"
    );
    assert_eq!(gcs.row(paused_id).await["trigger"], "manual");

    let (_signals, receiver) = mpsc::channel(16);
    let auto = AutoRetrieval::spawn(AutoParts {
        retrievals: gcs.retrievals.clone(),
        vehicles: gcs.fleet.clone(),
        guard: ArmedGuard::new(gcs.fleet.clone(), Arc::new(SystemClock)),
        listings: Arc::new(gcs.companion.clone()),
        signals: receiver,
    });
    let resumed = gcs.listed_in(control, "verified").await;
    assert_eq!(
        resumed["trigger"], "landing",
        "the watcher ran its pass: {resumed}"
    );
    auto.stop().await;

    let row = gcs.row(paused_id).await;
    assert_eq!(
        (&row["state"], &row["trigger"]),
        (&json!("paused"), &json!("manual")),
        "{row}"
    );
    assert_eq!(gcs.listed_job(paused_id).await["state"], "paused");
    assert!(
        gcs.offsets(ONE).is_empty(),
        "nothing of the paused sortie was fetched"
    );
}

/// P5. Any open job a person pauses becomes `paused` with no reason and keeps its partial files.
/// A second pause changes nothing and writes no second audit row.
#[tokio::test]
async fn pausing_a_stopped_job_keeps_its_partial() {
    let gcs = gcs().await;
    let mut jobs = Vec::new();
    for (sortie, state, reason) in [
        (S1, "paused_armed", "armed"),
        (S2, "interrupted", "companion_unreachable"),
        (S3, "failed", "hash_mismatch"),
    ] {
        let id = gcs
            .insert_job(sortie, 1, state, Some(reason), &[(PATH, LOG3)])
            .await;
        let partial = gcs.partial_dir(id).join("kept.part");
        std::fs::create_dir_all(partial.parent().unwrap()).unwrap();
        std::fs::write(&partial, first_chunk()).unwrap();

        let (status, paused) = gcs.pause(id).await;
        assert_eq!(status, StatusCode::OK, "{state}: {paused}");
        assert_eq!(paused["state"], "paused", "{state}");
        assert_eq!(paused["reason"], Value::Null, "{state}");
        assert_eq!(paused["trigger"], "manual", "{state}");
        let row = gcs.row(id).await;
        assert_eq!(
            (&row["state"], &row["reason"]),
            (&json!("paused"), &Value::Null),
            "{state}: {row}"
        );
        assert_eq!(
            gcs.partial_files(id),
            [first_chunk()],
            "{state}: the partial files stay"
        );
        jobs.push((id, sortie, paused));
    }

    for (id, _, first) in &jobs {
        let before = gcs.row(*id).await;
        let (status, again) = gcs.pause(*id).await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(&again, first, "a second pause answers the job unchanged");
        assert_eq!(gcs.row(*id).await, before, "a second pause writes nothing");
    }
    let expected: Vec<Value> = jobs
        .iter()
        .map(|(id, sortie, _)| pause_params(*id, sortie))
        .collect();
    assert_eq!(
        gcs.audits(PAUSE_AUDIT).await,
        expected,
        "one audit row per job, none for a second pause"
    );
}

/// P6. A finished job cannot be paused, and an unknown id is not found. Nothing changes.
#[tokio::test]
async fn pausing_a_finished_job_is_refused() {
    let gcs = gcs().await;
    for (sortie, state, reason) in [
        (S1, "verified", None),
        (S2, "cancelled", None),
        (S3, "superseded", Some("newer_generation")),
    ] {
        let id = gcs
            .insert_job(sortie, 1, state, reason, &[(PATH, LOG3)])
            .await;
        let before = gcs.row(id).await;
        let (status, refused) = gcs.pause(id).await;
        assert_eq!(status, StatusCode::CONFLICT, "{state}: {refused}");
        assert_eq!(refused["code"], "retrieval_finished", "{state}");
        assert_eq!(gcs.row(id).await, before, "{state}: nothing changes");
    }
    let (status, unknown) = gcs.pause(999).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{unknown}");
    assert_eq!(unknown["code"], "unknown_retrieval");
    assert!(gcs.audits(PAUSE_AUDIT).await.is_empty(), "no audit row");
}

/// P7. A pause asks neither the vehicle nor its guard. A resume is a start, so the guard refuses
/// it before the companion is listed.
#[tokio::test]
async fn a_paused_job_resumes_only_through_the_guard() {
    let gcs = gcs().await;
    let listed = vec![
        Listed::new(S1, 1, &[(PATH, LOG3)]),
        Listed::new(S2, 1, &[(PATH, LOG3)]),
    ];
    gcs.companion.list(listed);
    let armed = gcs
        .insert_job(
            S1,
            1,
            "interrupted",
            Some("companion_unreachable"),
            &[(PATH, LOG3)],
        )
        .await;
    let unknown = gcs
        .insert_job(
            S2,
            1,
            "interrupted",
            Some("companion_unreachable"),
            &[(PATH, LOG3)],
        )
        .await;
    let lists = || gcs.companion.lists.load(Ordering::SeqCst);
    let fetches = || gcs.companion.fetched.lock().unwrap().len();

    for (id, sortie, fleet, reason) in [
        (armed, S1, vec![(3, Armed::Armed)], "armed"),
        (unknown, S2, vec![], "armed_unknown"),
    ] {
        gcs.fleet.put(&fleet);
        let (lists_before, fetches_before) = (lists(), fetches());
        let (status, paused) = gcs.pause(id).await;
        assert_eq!(status, StatusCode::OK, "{reason}: {paused}");
        assert_eq!(paused["state"], "paused", "{reason}");
        assert_eq!(
            (lists(), fetches()),
            (lists_before, fetches_before),
            "{reason}: a pause asks the companion nothing"
        );

        let (status, refused) = gcs.start_once(sortie).await;
        assert_eq!(status, StatusCode::CONFLICT, "{reason}: {refused}");
        assert_eq!(refused["code"], "vehicle_armed", "{reason}");
        assert_eq!(refused["params"]["reason"], reason);
        assert_eq!(
            lists(),
            lists_before,
            "{reason}: the guard refused before the companion was listed"
        );
        assert_eq!(gcs.row(id).await["state"], "paused", "{reason}");
    }
}

/// P8. A cancel of a paused job removes its partial files, so the next start is a new job from
/// byte 0.
#[tokio::test]
async fn cancelling_a_paused_job_removes_its_partial() {
    let gcs = gcs().await;
    let id = interrupted_at_one_chunk(&gcs, S1, vec![Listed::new(S1, 1, &[(PATH, LOG3)])]).await;
    let (status, paused) = gcs.pause(id).await;
    assert_eq!(status, StatusCode::OK, "{paused}");

    let (status, cancelled) = gcs.cancel(id).await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["state"], "cancelled");
    gcs.until_partial_gone(id).await;
    assert_eq!(gcs.row(id).await["state"], "cancelled");

    let before = gcs.offsets(PATH).len();
    let (status, next) = gcs.start_when_free(S1).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{next}");
    assert_ne!(
        next["id"], id,
        "a cancelled job is finished; a new one starts"
    );
    gcs.listed_in(next["id"].as_i64().unwrap(), "verified")
        .await;
    assert_eq!(
        gcs.offsets(PATH)[before..],
        [0, CHUNK, 2 * CHUNK],
        "the new job fetched from the first byte"
    );
}

/// P9. A start that finds a newer generation supersedes the paused job and removes its partial
/// files; the new job fetches from byte 0.
#[tokio::test]
async fn a_newer_generation_supersedes_a_paused_job() {
    let gcs = gcs().await;
    let id = interrupted_at_one_chunk(&gcs, S1, vec![Listed::new(S1, 1, &[(PATH, LOG3)])]).await;
    let (status, paused) = gcs.pause(id).await;
    assert_eq!(status, StatusCode::OK, "{paused}");

    gcs.companion
        .list(vec![Listed::new(S1, 2, &[(PATH, LOG3_NEWER)])]);
    let before = gcs.offsets(PATH).len();
    let (status, next) = gcs.start_once(S1).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{next}");
    assert_ne!(next["id"], id);
    assert_eq!(next["generation"], 2);
    let row = gcs.row(id).await;
    assert_eq!(
        (&row["state"], &row["reason"]),
        (&json!("superseded"), &json!("newer_generation")),
        "{row}"
    );
    gcs.until_partial_gone(id).await;
    gcs.listed_in(next["id"].as_i64().unwrap(), "verified")
        .await;
    assert_eq!(gcs.offsets(PATH)[before..], [0, CHUNK, 2 * CHUNK]);
    gcs.assert_archived(S1, 2, PATH, LOG3_NEWER).await;
}

/// `ops_records` through `0011`, so the migration test sees `0012` apply on its own.
const THROUGH_0011: simi_store::MigrationSet = simi_store::migrations!(
    "ops_records",
    [
        "0001_gcs_events",
        "0002_message_log",
        "0003_event_origin",
        "0004_sortie_index",
        "0005_retrieval_jobs",
        "0006_auto_release",
        "0007_retrieval_job_ids",
        "0008_sortie_deletions",
        "0009_sortie_context",
        "0010_sortie_context_captures",
        "0011_field_analyses"
    ]
);

type Row = std::collections::BTreeMap<String, simi_store::rusqlite::types::Value>;

async fn every_job(store: &Store) -> Vec<Row> {
    store
        .read(|conn| {
            let mut statement = conn.prepare("SELECT * FROM retrieval_jobs ORDER BY id")?;
            let names: Vec<String> = statement.column_names().map(str::to_owned).collect();
            let rows = statement
                .query_map([], |row| {
                    names
                        .iter()
                        .enumerate()
                        .map(|(i, name)| Ok((name.clone(), row.get(i)?)))
                        .collect::<Result<Row, _>>()
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok::<_, StoreError>(rows)
        })
        .await
        .unwrap()
}

async fn insert_open(
    store: &Store,
    sortie: &'static str,
    state: &'static str,
) -> Result<i64, StoreError> {
    store
        .write(Durability::Normal, move |tx| {
            tx.execute(
                "INSERT INTO retrieval_jobs (device_id, sortie_id, sysid, generation, origin,
                     end_reason, holding, files_json, total_bytes, state, created_at_ms,
                     updated_at_ms)
                 VALUES ('dx-0123456789ABCDEF', ?1, 3, 1, 'real', 'disarm', 'all', '[]', 0, ?2,
                     1, 1)",
                params![sortie, state],
            )?;
            Ok::<_, StoreError>(tx.last_insert_rowid())
        })
        .await
}

/// P10. `0012` keeps every job under its id with every column, never gives a pruned id again,
/// stores `paused`, and keeps one open job per sortie with `paused` counted as open.
#[tokio::test]
async fn migration_0012_keeps_jobs_and_ids() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, THROUGH_0011])
        .await
        .unwrap();
    store
        .write(Durability::Normal, |tx| {
            tx.execute_batch(
                "INSERT INTO retrieval_jobs (id, device_id, sortie_id, sysid, generation, origin,
                     armed_at_ms, disarmed_at_ms, end_reason, holding, files_json, total_bytes,
                     received_bytes, state, reason, created_at_ms, updated_at_ms, trigger)
                 VALUES
                     (1, 'dx-0123456789ABCDEF', '3-20261101T000000Z', 3, 1, 'real', 101, 102,
                         'disarm', 'some', '[{\"path\":\"a\"}]', 30, 30, 'verified', NULL,
                         103, 104, 'landing'),
                     (2, 'dx-0123456789ABCDEF', '3-20261102T000000Z', 7, 2, 'sim', NULL, 202,
                         'disarm_unseen', 'all', '[]', 70, 12, 'failed', 'companion_failed',
                         203, 204, 'manual'),
                     (3, 'dx-0123456789ABCDEF', '3-20261103T000000Z', 3, 1, 'real', NULL, NULL,
                         'unknown', 'all', '[]', 0, 0, 'cancelled', NULL, 303, 304, 'manual'),
                     (4, 'dx-0123456789ABCDEF', '3-20261104T000000Z', 3, 1, 'real', NULL, NULL,
                         'disarm', 'all', '[]', 0, 0, 'superseded', 'newer_generation', 403,
                         404, 'landing'),
                     (5, 'dx-FEDCBA9876543210', '9-20261105T000000Z', 9, 3, 'real', 501, NULL,
                         'unknown', 'all', '[{\"path\":\"c\"}]', 90, 4, 'paused_armed', 'armed',
                         503, 504, 'field_analysis'),
                     (6, 'dx-0123456789ABCDEF', '3-20261106T000000Z', 3, 1, 'real', NULL, NULL,
                         'disarm', 'all', '[]', 0, 0, 'interrupted', 'gcs_restarted', 603, 604,
                         'manual');
                 DELETE FROM retrieval_jobs WHERE id IN (3, 4, 6);",
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    let before = every_job(&store).await;
    assert_eq!(before.len(), 3, "jobs 1, 2 and 5 after the prune");

    let applied = store
        .migrate(&[simi_http::MIGRATIONS, ops_records::MIGRATIONS])
        .await
        .unwrap();
    assert_eq!(
        applied,
        [simi_store::Applied {
            domain: "ops_records",
            name: "0012_retrieval_paused",
        }]
    );
    assert_eq!(
        every_job(&store).await,
        before,
        "every row and every column stays under its id"
    );

    let paused = insert_open(&store, "3-20261107T000000Z", "paused")
        .await
        .expect("a paused row is accepted");
    assert!(
        paused > 6,
        "id {paused} is above every id given before, the pruned top id 6 included"
    );
    assert!(
        insert_open(&store, "3-20261107T000000Z", "running")
            .await
            .is_err(),
        "a paused job is the sortie's one open job"
    );
    assert!(
        insert_open(&store, "3-20261108T000000Z", "running")
            .await
            .is_ok(),
        "another sortie may open a job"
    );
}

/// P11. A pause while a start of the same sortie holds the slot refuses and writes nothing, so
/// the start resumes the job it planned.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pause_never_stops_a_resume_planned_after_it() {
    let gcs = gcs().await;
    let id = interrupted_at_one_chunk(&gcs, S1, vec![Listed::new(S1, 1, &[(PATH, LOG3)])]).await;
    let before = gcs.row(id).await;

    let (held, release) = gcs.vehicles.hold();
    let starting = gcs.call_detached(
        "POST",
        "/vehicles/3/retrievals",
        Some(json!({"sortie_id": S1})),
    );
    tokio::task::spawn_blocking(move || held.recv().unwrap())
        .await
        .unwrap();
    let (status, refused) = gcs.pause(id).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "retrieval_in_progress");
    assert_eq!(gcs.row(id).await, before, "the refused pause wrote nothing");
    assert!(gcs.audits(PAUSE_AUDIT).await.is_empty(), "no audit row");

    release.send(()).unwrap();
    let (status, resumed) = starting.await.unwrap();
    assert_eq!(status, StatusCode::ACCEPTED, "{resumed}");
    assert_eq!(resumed["id"], id);
    gcs.listed_in(id, "verified").await;
    assert_eq!(gcs.offsets(PATH), [0, CHUNK, 2 * CHUNK]);
}

fn sortie_export(sortie: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(format!("{PREFIX}/sorties/export"))
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "keys": [{"device_id": DEVICE, "sortie_id": sortie}],
                "media": {"photos": true, "video": true},
            })
            .to_string(),
        ))
        .unwrap()
}

/// P12. A pause while an export stream holds the sortie's slot answers the holder's code and
/// writes nothing. Once the stream ended, the pause goes through.
#[tokio::test]
async fn a_pause_never_writes_under_another_holder() {
    let gcs = gcs().await;
    const HELD: &str = "channels/position.jsonl";
    gcs.hold(S1, 1, &[(HELD, TRACK)]).await;
    let id = gcs
        .insert_job(
            S1,
            2,
            "interrupted",
            Some("companion_unreachable"),
            &[(PATH, LOG3)],
        )
        .await;
    let before = gcs.row(id).await;

    let (reached, release) = gcs.hooks.pause_export_at(&format!("files/{HELD}"));
    let mut export = tokio::spawn({
        let router = gcs.router.clone();
        async move {
            let response = router.oneshot(sortie_export(S1)).await.unwrap();
            let status = response.status();
            let _ = axum::body::to_bytes(response.into_body(), 64 << 20).await;
            status
        }
    });
    tokio::select! {
        biased;
        got = reached => got.expect("the export hook holds the stream"),
        ended = &mut export => panic!("the export ended before its hook: {ended:?}"),
    }

    let (status, refused) = gcs.pause(id).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "sortie_export_in_progress");
    assert_eq!(gcs.row(id).await, before, "the refused pause wrote nothing");
    assert!(gcs.audits(PAUSE_AUDIT).await.is_empty(), "no audit row");

    release.send(()).unwrap();
    assert_eq!(export.await.unwrap(), StatusCode::OK);
    gcs.hooks.until_exports_ended(1).await;
    let (status, paused) = eventually(async || {
        let answer = gcs.pause(id).await;
        (answer.1["code"] != "sortie_export_in_progress").then_some(answer)
    })
    .await;
    assert_eq!(status, StatusCode::OK, "{paused}");
    assert_eq!(paused["state"], "paused");
    assert_eq!(gcs.audits(PAUSE_AUDIT).await, [pause_params(id, S1)]);
}

/// P13. A pause whose write fails after it stopped the task answers 500 with no audit row, and
/// leaves the job resumable from its partial file.
#[tokio::test]
async fn a_failed_pause_write_leaves_the_job_resumable() {
    let gcs = gcs().await;
    let (id, gate) = running_at_one_chunk(&gcs, S1).await;
    gcs.exec(
        "CREATE TRIGGER no_pause BEFORE UPDATE OF state ON retrieval_jobs
         WHEN NEW.state = 'paused'
         BEGIN SELECT RAISE(ABORT, 'pause refused'); END;",
    )
    .await;

    let (status, failed) = gcs.pause(id).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{failed}");
    assert_eq!(failed["code"], "internal_error");
    assert!(gcs.audits(PAUSE_AUDIT).await.is_empty(), "no audit row");
    assert_eq!(
        gcs.row(id).await["state"],
        "running",
        "the stored row stays"
    );
    let listed = gcs.listed_job(id).await;
    assert_eq!(
        (&listed["state"], &listed["reason"]),
        (&json!("interrupted"), &json!("task_failed")),
        "{listed}"
    );
    let shown = gcs.until_book(id, |job| job["state"] != "running").await;
    assert_eq!(
        (&shown["state"], &shown["reason"]),
        (&json!("interrupted"), &json!("task_failed")),
        "{shown}"
    );
    assert_eq!(gcs.partial_files(id), [first_chunk()]);

    gcs.exec("DROP TRIGGER no_pause;").await;
    let (status, resumed) = gcs.start_when_free(S1).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{resumed}");
    assert_eq!(resumed["id"], id);
    gate.add_permits(100);
    gcs.listed_in(id, "verified").await;
    assert_eq!(gcs.offsets(PATH), [0, CHUNK, 2 * CHUNK]);
}

/// P14. A pause that meets `Retrievals::stop()` returns, and the next open shows what it
/// answered: `paused` after 200, `interrupted` (`gcs_restarted`) after 500.
#[tokio::test]
async fn a_pause_during_stop_returns() {
    let gcs = gcs().await;
    let (id, _gate) = running_at_one_chunk(&gcs, S1).await;

    let ((status, answer), ()) = tokio::join!(gcs.pause(id), gcs.retrievals.stop());
    let gcs = gcs.restart().await;
    let listed = gcs.listed_job(id).await;
    match status {
        StatusCode::OK => {
            assert_eq!(answer["state"], "paused", "{answer}");
            assert_eq!(listed["state"], "paused", "{listed}");
            assert_eq!(gcs.audits(PAUSE_AUDIT).await, [pause_params(id, S1)]);
        }
        StatusCode::INTERNAL_SERVER_ERROR => {
            assert_eq!(answer["code"], "internal_error", "{answer}");
            assert_eq!(
                (&listed["state"], &listed["reason"]),
                (&json!("interrupted"), &json!("gcs_restarted")),
                "{listed}"
            );
            assert!(gcs.audits(PAUSE_AUDIT).await.is_empty(), "no audit row");
        }
        other => panic!("a pause during stop answered {other}: {answer}"),
    }
    assert_eq!(
        gcs.partial_files(id),
        [first_chunk()],
        "the partial file holds the landed chunk either way"
    );
}

/// P15. A pause and a cancel together end `cancelled` with the partial files gone, in either
/// order. A pause after a cancel is refused.
#[tokio::test]
async fn pause_and_cancel_together_end_cancelled() {
    let gcs = gcs().await;
    let (id, gate) = running_at_one_chunk(&gcs, S1).await;
    let ((paused_status, paused), (cancel_status, cancelled)) =
        tokio::join!(gcs.pause(id), gcs.cancel(id));
    assert_eq!(cancel_status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["state"], "cancelled");
    match paused_status {
        StatusCode::OK => assert_eq!(paused["state"], "paused", "{paused}"),
        StatusCode::CONFLICT => assert_eq!(paused["code"], "retrieval_finished", "{paused}"),
        other => panic!("the pause answered {other}: {paused}"),
    }
    gate.add_permits(100);
    gcs.until_partial_gone(id).await;
    assert_eq!(gcs.listed_in(id, "cancelled").await["reason"], Value::Null);
    assert_eq!(gcs.row(id).await["state"], "cancelled");

    let (second, gate) = running_at_one_chunk(&gcs, S2).await;
    let (status, cancelled) = gcs.cancel(second).await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    let (status, refused) = gcs.pause(second).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "retrieval_finished");
    gate.add_permits(100);
    gcs.until_partial_gone(second).await;
    assert_eq!(gcs.row(second).await["state"], "cancelled");
}
