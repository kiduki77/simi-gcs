//! G8-02 frozen acceptance tests, rows R1 to R5: restoring model files on the store side. The
//! plaintext tar of a `.dxsmodels` archive goes straight into `stage`; the seal belongs to the
//! assembly. Interleavings go through `Point::RestoreBeforeCommit`, `Point::RestorePlaced`,
//! `FsEvent::FreeSpace` and readers the test drives. No assertion depends on how fast the machine
//! is.

mod support;

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use axum::http::StatusCode;
use fleet_models::seams::{FsEvent, Point};
use fleet_models::{ModelFilesRestore, ModelFilesRestored, Seams, StageError};
use serde_json::{Value, json};
use simi_http::DomainError;
use simi_store::StoreError;
use support::g523::{Points, fs_seam, large_model, server_with};
use support::{ADMIN, Server, onnx_model, sha256_hex};
use tempfile::TempDir;

const GIB: u64 = 1 << 30;
const MIB: usize = 1 << 20;
const FOREIGN_STORE_ID: &str = "0123456789abcdef0123456789abcdef";

/// Builds the plaintext tar of a model archive: members in the order the test adds them, each
/// regular `models/<name>` file listed in the manifest with what it really holds.
struct Archive {
    builder: tar::Builder<Vec<u8>>,
    listed: Vec<Value>,
}

impl Archive {
    fn new() -> Archive {
        Archive {
            builder: tar::Builder::new(Vec::new()),
            listed: Vec::new(),
        }
    }

    fn header(kind: tar::EntryType, path: &str, size: usize) -> tar::Header {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(kind);
        header.set_path(path).unwrap();
        header.set_size(size as u64);
        header.set_mode(0o600);
        header.set_mtime(1_797_649_445);
        header.set_uid(0);
        header.set_gid(0);
        header
    }

    /// A regular file `models/<name>` holding `bytes`, listed in the manifest.
    fn blob(mut self, name: &str, bytes: &[u8]) -> Archive {
        let path = format!("models/{name}");
        let mut header = Archive::header(tar::EntryType::Regular, &path, bytes.len());
        header.set_cksum();
        self.builder.append(&header, bytes).unwrap();
        self.listed.push(json!({
            "path": path,
            "bytes": bytes.len(),
            "sha256": sha256_hex(bytes),
        }));
        self
    }

    /// An entry that is not a listed regular file.
    fn entry(mut self, kind: tar::EntryType, path: &str, link: Option<&str>) -> Archive {
        let mut header = Archive::header(kind, path, 0);
        if let Some(link) = link {
            header.set_link_name(link).unwrap();
        }
        header.set_cksum();
        self.builder.append(&header, io::empty()).unwrap();
        self
    }

    /// The manifest as the writer makes it, for `files`.
    fn manifest_of(store_id: &str, files: &[Value]) -> Vec<u8> {
        serde_json::to_vec_pretty(&json!({
            "format": "simi-models",
            "version": 1,
            "store_id": store_id,
            "created_at_ms": 1_797_649_445_000_i64,
            "files": files,
        }))
        .unwrap()
    }

    fn put_manifest(&mut self, manifest: &[u8]) {
        let mut header = Archive::header(
            tar::EntryType::Regular,
            fleet_models::MODELS_MANIFEST,
            manifest.len(),
        );
        header.set_cksum();
        self.builder.append(&header, manifest).unwrap();
    }

    /// The manifest listing every blob added, then the end of the tar.
    fn finish(self, store_id: &str) -> Vec<u8> {
        let files = self.listed.clone();
        self.finish_listing(store_id, &files)
    }

    /// A manifest listing `files`, whatever was added, then the end of the tar.
    fn finish_listing(mut self, store_id: &str, files: &[Value]) -> Vec<u8> {
        self.put_manifest(&Archive::manifest_of(store_id, files));
        self.builder.into_inner().unwrap()
    }

    /// The manifest, then a regular `models/<name>` member after it.
    fn finish_then_blob(mut self, store_id: &str, name: &str, bytes: &[u8]) -> Vec<u8> {
        let files = self.listed.clone();
        self.put_manifest(&Archive::manifest_of(store_id, &files));
        let path = format!("models/{name}");
        let mut header = Archive::header(tar::EntryType::Regular, &path, bytes.len());
        header.set_cksum();
        self.builder.append(&header, bytes).unwrap();
        self.builder.into_inner().unwrap()
    }
}

/// How a restore ended. The codes show in failure messages.
#[derive(Debug)]
#[expect(dead_code, reason = "read through Debug in failure messages")]
enum Ended {
    Restored(ModelFilesRestored),
    /// `model_files_restore` refused, with its code and params.
    Refused(&'static str, Value),
    Staging(StageError),
    /// `commit` failed, with its code.
    Commit(&'static str),
}

fn refused(error: &fleet_models::ModelsError) -> Ended {
    Ended::Refused(error.code(), Value::Object(error.params()))
}

/// `stage` on a blocking thread, as the assembly runs it. Answers the restore back.
async fn stage(
    mut restore: ModelFilesRestore,
    mut archive: Box<dyn Read + Send>,
    stop: Arc<AtomicBool>,
) -> (ModelFilesRestore, Result<(), StageError>) {
    tokio::task::spawn_blocking(move || {
        let staged = restore.stage(&mut archive, &stop);
        (restore, staged)
    })
    .await
    .unwrap()
}

/// A whole restore of `tar`: start, stage, commit. A failed stage drops the restore.
async fn restore_from(server: &Server, archive: Box<dyn Read + Send>, bytes: u64) -> Ended {
    let restore = match server.models.model_files_restore(bytes).await {
        Ok(restore) => restore,
        Err(error) => return refused(&error),
    };
    let (restore, staged) = stage(restore, archive, Arc::new(AtomicBool::new(false))).await;
    if let Err(error) = staged {
        drop(restore);
        return Ended::Staging(error);
    }
    match restore.commit().await {
        Ok(counts) => Ended::Restored(counts),
        Err(error) => Ended::Commit(error.code()),
    }
}

async fn restore_tar(server: &Server, tar: Vec<u8>) -> Ended {
    let bytes = tar.len() as u64;
    restore_from(server, Box::new(io::Cursor::new(tar)), bytes).await
}

fn counts(
    restored: u32,
    already_present: u32,
    unknown_to_database: u32,
    revoked: u32,
    corrupt: u32,
) -> ModelFilesRestored {
    ModelFilesRestored {
        restored,
        already_present,
        unknown_to_database,
        revoked,
        corrupt,
    }
}

#[track_caller]
fn assert_restored(ended: &Ended, expected: ModelFilesRestored) {
    match ended {
        Ended::Restored(counts) => assert_eq!(*counts, expected),
        other => panic!("expected {expected:?}, the restore ended {other:?}"),
    }
}

/// Every file in `<store>/<sub>` with its bytes. None when the folder does not exist.
fn files_in(server: &Server, sub: &str) -> BTreeMap<String, Vec<u8>> {
    match std::fs::read_dir(server.artifacts().join(sub)) {
        Ok(entries) => entries
            .map(|entry| {
                let entry = entry.unwrap();
                let bytes = std::fs::read(entry.path()).unwrap_or_default();
                (entry.file_name().to_string_lossy().into_owned(), bytes)
            })
            .collect(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
        Err(error) => panic!("{sub} unreadable: {error}"),
    }
}

fn blobs(server: &Server) -> BTreeMap<String, Vec<u8>> {
    files_in(server, "blobs")
}

#[track_caller]
fn assert_tmp_empty(server: &Server, at: &str) {
    let tmp = files_in(server, "tmp");
    assert!(tmp.is_empty(), "{at}: tmp/ holds {:?}", tmp.keys());
}

async fn store_id(server: &Server) -> String {
    server
        .store
        .read(|conn| {
            Ok::<_, StoreError>(conn.query_row(
                "SELECT store_id FROM model_settings WHERE id = 1",
                [],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap()
}

/// An uploaded model whose blob was then deleted by hand.
async fn missing(server: &Server, name: &str, bytes: &[u8]) -> String {
    let (sha256, _) = server.upload(name, bytes).await;
    std::fs::remove_file(server.blob(&sha256)).unwrap();
    sha256
}

/// R1. Each file of the archive lands in exactly one count. Only the missing and the damaged
/// blob of a live model are placed; the good blob is not rewritten and no row appears.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_classifies_each_file() {
    let server = server_with(Seams::default()).await;
    let good = onnx_model(1);
    let (good_sha, _) = server.upload("good.onnx", &good).await;
    let unknown = onnx_model(2);
    let unknown_sha = sha256_hex(&unknown);
    let (revoked_sha, _) = server.approved(3).await;
    let (status, body) = server.revoke(&revoked_sha, "pulled by the test").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let revoked = onnx_model(3);
    let named = onnx_model(4);
    let named_sha = missing(&server, "named.onnx", &named).await;
    let other_bytes = onnx_model(40);
    let gone = onnx_model(5);
    let gone_sha = missing(&server, "gone.onnx", &gone).await;
    let short = onnx_model(6);
    let (short_sha, _) = server.upload("short.onnx", &short).await;
    std::fs::write(server.blob(&short_sha), &short[..short.len() - 1]).unwrap();

    let good_modified = std::fs::metadata(server.blob(&good_sha))
        .unwrap()
        .modified()
        .unwrap();
    let rows = server.count("SELECT COUNT(*) FROM models").await;
    let before = blobs(&server);

    let tar = Archive::new()
        .blob(&good_sha, &good)
        .blob(&unknown_sha, &unknown)
        .blob(&revoked_sha, &revoked)
        .blob(&named_sha, &other_bytes)
        .blob(&gone_sha, &gone)
        .blob(&short_sha, &short)
        .finish(&store_id(&server).await);
    let ended = restore_tar(&server, tar).await;
    assert_restored(&ended, counts(2, 1, 1, 1, 1));

    let after = blobs(&server);
    assert_eq!(after[&good_sha], good, "the good blob keeps its bytes");
    assert_eq!(
        std::fs::metadata(server.blob(&good_sha))
            .unwrap()
            .modified()
            .unwrap(),
        good_modified,
        "the good blob is not rewritten"
    );
    assert_eq!(after[&gone_sha], gone, "the missing blob comes back");
    assert_eq!(after[&short_sha], short, "the damaged blob is replaced");
    assert_eq!(
        after.get(&revoked_sha),
        before.get(&revoked_sha),
        "a revoked model's blob is left as it was"
    );
    assert!(
        !after.contains_key(&named_sha),
        "a file that does not hash to its name is not placed"
    );
    assert!(
        !after.contains_key(&unknown_sha),
        "a file no row names is not placed"
    );
    let expected: Vec<&String> = before
        .keys()
        .chain([&gone_sha, &short_sha])
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    assert_eq!(
        after.keys().collect::<Vec<_>>(),
        expected,
        "only the restored blobs are new"
    );
    assert_eq!(
        server.count("SELECT COUNT(*) FROM models").await,
        rows,
        "a restore adds no row"
    );
    assert_eq!(
        server
            .count(&format!(
                "SELECT COUNT(*) FROM models WHERE sha256 = '{unknown_sha}'"
            ))
            .await,
        0
    );
    assert_tmp_empty(&server, "after the commit");
}

/// R2. The commit re-reads each row: a model revoked after staging is not placed, and a blob
/// uploaded after staging counts as already present. One blob each, no error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_rechecks_rows_at_commit() {
    let points = Points::default();
    let server = server_with(points.seams()).await;
    let (revoked_sha, _) = server.approved(1).await;
    std::fs::remove_file(server.blob(&revoked_sha)).unwrap();
    let revoked = onnx_model(1);
    let late = onnx_model(2);
    let late_sha = sha256_hex(&late);
    let before = blobs(&server);

    let tar = Archive::new()
        .blob(&revoked_sha, &revoked)
        .blob(&late_sha, &late)
        .finish(&store_id(&server).await);
    let restore = server
        .models
        .model_files_restore(tar.len() as u64)
        .await
        .expect("the restore starts");
    let (restore, staged) = stage(
        restore,
        Box::new(io::Cursor::new(tar)),
        Arc::new(AtomicBool::new(false)),
    )
    .await;
    staged.expect("the archive stages");

    let pause = points.hold(|point| matches!(point, Point::RestoreBeforeCommit));
    let commit = tokio::spawn(restore.commit());
    pause.entered.notified().await;
    let (status, body) = server
        .revoke(&revoked_sha, "pulled during the restore")
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (uploaded, _) = server.upload("late.onnx", &late).await;
    assert_eq!(uploaded, late_sha);
    pause.release.notify_one();

    let counts_seen = commit
        .await
        .unwrap()
        .expect("the commit ends without error");
    assert_eq!(counts_seen, counts(0, 1, 0, 1, 0));
    let after = blobs(&server);
    assert!(
        !after.contains_key(&revoked_sha),
        "a model revoked before the commit is not placed"
    );
    assert_eq!(after[&late_sha], late, "the uploaded blob is the one kept");
    let mut expected: Vec<&String> = before.keys().collect();
    expected.push(&late_sha);
    expected.sort();
    assert_eq!(after.keys().collect::<Vec<_>>(), expected);
    assert_tmp_empty(&server, "after the commit");
}

/// The first `good` bytes of an archive, then an error the test can recognise.
struct BreaksMidway {
    bytes: io::Cursor<Vec<u8>>,
    good: u64,
}

#[derive(Debug)]
struct ReaderBroke;

impl std::fmt::Display for ReaderBroke {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the test reader broke")
    }
}

impl std::error::Error for ReaderBroke {}

impl Read for BreaksMidway {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.good.saturating_sub(self.bytes.position());
        if left == 0 {
            return Err(io::Error::other(ReaderBroke));
        }
        let take = buf.len().min(usize::try_from(left).unwrap());
        self.bytes.read(&mut buf[..take])
    }
}

/// Whether `error` or anything it wraps is the test reader's error.
fn is_reader_broke(error: &io::Error) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> =
        error.get_ref().map(|inner| inner as _);
    while let Some(inner) = current {
        if inner.is::<ReaderBroke>() {
            return true;
        }
        if let Some(io) = inner.downcast_ref::<io::Error>()
            && is_reader_broke(io)
        {
            return true;
        }
        current = inner.source();
    }
    false
}

/// R3. Anything but listed models refuses the whole archive. A reader error comes back as it
/// was, and another database's archive is refused. In every case `blobs/` is unchanged and
/// `tmp/` is empty.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn staging_refuses_anything_but_listed_models() {
    let server = server_with(Seams::default()).await;
    let wanted = onnx_model(1);
    let wanted_sha = missing(&server, "wanted.onnx", &wanted).await;
    let (kept_sha, _) = server.upload("kept.onnx", &onnx_model(2)).await;
    let other = onnx_model(3);
    let other_sha = sha256_hex(&other);
    let store_id = store_id(&server).await;
    let before = blobs(&server);
    let wanted_path = format!("models/{wanted_sha}");

    let listed_extra = vec![
        json!({ "path": wanted_path, "bytes": wanted.len(), "sha256": wanted_sha }),
        json!({ "path": format!("models/{other_sha}"), "bytes": other.len(), "sha256": other_sha }),
    ];
    let invalid: Vec<(&str, Vec<u8>)> = vec![
        (
            "a duplicate member",
            Archive::new()
                .blob(&wanted_sha, &wanted)
                .blob(&wanted_sha, &wanted)
                .finish(&store_id),
        ),
        (
            "a hardlink",
            Archive::new()
                .blob(&wanted_sha, &wanted)
                .entry(
                    tar::EntryType::Link,
                    &format!("models/{kept_sha}"),
                    Some(&wanted_path),
                )
                .finish(&store_id),
        ),
        (
            "a symlink",
            Archive::new()
                .blob(&wanted_sha, &wanted)
                .entry(
                    tar::EntryType::Symlink,
                    &format!("models/{kept_sha}"),
                    Some(&wanted_path),
                )
                .finish(&store_id),
        ),
        (
            "a directory entry",
            Archive::new()
                .entry(tar::EntryType::Directory, "models/", None)
                .blob(&wanted_sha, &wanted)
                .finish(&store_id),
        ),
        (
            "a member after the manifest",
            Archive::new()
                .blob(&wanted_sha, &wanted)
                .finish_then_blob(&store_id, &other_sha, &other),
        ),
        (
            "a manifest that lists a file the archive lacks",
            Archive::new()
                .blob(&wanted_sha, &wanted)
                .finish_listing(&store_id, &listed_extra),
        ),
        (
            "a manifest that leaves out a member",
            Archive::new()
                .blob(&wanted_sha, &wanted)
                .blob(&other_sha, &other)
                .finish_listing(&store_id, &listed_extra[..1]),
        ),
        ("no manifest", {
            let mut builder = tar::Builder::new(Vec::new());
            let mut header = Archive::header(tar::EntryType::Regular, &wanted_path, wanted.len());
            header.set_cksum();
            builder.append(&header, wanted.as_slice()).unwrap();
            builder.into_inner().unwrap()
        }),
    ];
    for (case, tar) in invalid {
        let ended = restore_tar(&server, tar).await;
        assert!(
            matches!(ended, Ended::Staging(StageError::Invalid)),
            "{case}: bundle_invalid, got {ended:?}"
        );
        assert_eq!(blobs(&server), before, "{case}: blobs/ unchanged");
        assert_tmp_empty(&server, case);
    }

    let good = Archive::new()
        .blob(&wanted_sha, &wanted)
        .blob(&other_sha, &other)
        .finish(&store_id);
    for good_bytes in [600, 2048, good.len() as u64 - 1] {
        let reader = BreaksMidway {
            bytes: io::Cursor::new(good.clone()),
            good: good_bytes,
        };
        let ended = restore_from(&server, Box::new(reader), good.len() as u64).await;
        match &ended {
            Ended::Staging(StageError::Read(error)) => assert!(
                is_reader_broke(error),
                "after {good_bytes} bytes: the reader's own error, got {error:?}"
            ),
            other => panic!("after {good_bytes} bytes: the reader's error, got {other:?}"),
        }
        assert_eq!(blobs(&server), before, "after {good_bytes} bytes: blobs/");
        assert_tmp_empty(&server, "a reader that broke");
    }

    let foreign = Archive::new()
        .blob(&wanted_sha, &wanted)
        .finish(FOREIGN_STORE_ID);
    let ended = restore_tar(&server, foreign).await;
    assert!(
        matches!(ended, Ended::Staging(StageError::OtherDatabase)),
        "another database's archive: model_archive_of_another_db, got {ended:?}"
    );
    assert_eq!(blobs(&server), before, "another database's archive: blobs/");
    assert_tmp_empty(&server, "another database's archive");

    let ended = restore_tar(&server, good).await;
    assert_restored(&ended, counts(1, 0, 1, 0, 0));
    assert_eq!(
        blobs(&server)[&wanted_sha],
        wanted,
        "the refusals left the store usable"
    );
}

/// R4. A restore needs `2 × archive + 1 GiB` free in the store, and runs alone: a move or a
/// second restore is refused while one holds the store.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_needs_room_and_runs_alone() {
    const FREE: u64 = 512 * 1024 * 1024;
    let low = Arc::new(AtomicU64::new(FREE));
    let seams = Seams {
        point: None,
        fs: Some(fs_seam({
            let low = Arc::clone(&low);
            move |event| {
                if let FsEvent::FreeSpace { free, .. } = event {
                    let value = low.load(Ordering::SeqCst);
                    if value != 0 {
                        **free = Some(value);
                    }
                }
                Ok(())
            }
        })),
    };
    let server = server_with(seams).await;
    let wanted = onnx_model(1);
    let wanted_sha = missing(&server, "wanted.onnx", &wanted).await;
    let tar = Archive::new()
        .blob(&wanted_sha, &wanted)
        .finish(&store_id(&server).await);
    let archive_bytes: u64 = 4096;

    match server.models.model_files_restore(archive_bytes).await {
        Ok(_) => panic!("a restore with too little room must be refused"),
        Err(error) => {
            assert_eq!(error.code(), "insufficient_storage");
            assert_eq!(error.status(), StatusCode::INSUFFICIENT_STORAGE);
            let params = Value::Object(error.params());
            assert_eq!(
                params,
                json!({ "needed_bytes": 2 * archive_bytes + GIB, "free_bytes": FREE }),
                "2 × archive + 1 GiB"
            );
        }
    }
    assert_tmp_empty(&server, "a refused restore");

    low.store(0, Ordering::SeqCst);
    let held = server
        .models
        .model_files_restore(tar.len() as u64)
        .await
        .expect("a restore with room starts");

    let volume = TempDir::new().unwrap();
    let target = volume.path().join("moved");
    let (status, body) = server
        .put_json(
            "/ai-settings/model-store",
            ADMIN,
            &json!({ "path": target.to_str().unwrap() }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "model_store_busy", "{body}");
    assert!(!target.exists(), "a refused move makes no folder");

    match server.models.model_files_restore(tar.len() as u64).await {
        Ok(_) => panic!("a second restore must be refused while one holds the slot"),
        Err(error) => {
            assert_eq!(error.code(), "model_restore_in_progress");
            assert_eq!(error.status(), StatusCode::CONFLICT);
        }
    }

    drop(held);
    let ended = restore_tar(&server, tar).await;
    assert_restored(&ended, counts(1, 0, 0, 0, 0));
}

/// Sets `stop` once `after` bytes went out, then keeps reading.
struct StopsMidway {
    bytes: io::Cursor<Vec<u8>>,
    after: u64,
    stop: Arc<AtomicBool>,
}

impl Read for StopsMidway {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.bytes.position() >= self.after {
            self.stop.store(true, Ordering::SeqCst);
        }
        let take = buf.len().min(64 * 1024);
        self.bytes.read(&mut buf[..take])
    }
}

/// R5. A stop while staging leaves nothing. A crash in the middle of the commit leaves the blobs
/// placed so far; the next open empties `tmp/`, and the next restore counts them present and
/// places the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_survives_stop_and_crash() {
    let points = Points::default();
    let server = server_with(points.seams()).await;
    let first = large_model(1, 2 * MIB);
    let second = large_model(2, 2 * MIB);
    let first_sha = missing(&server, "first.pt", &first).await;
    let second_sha = missing(&server, "second.pt", &second).await;
    let tar = Archive::new()
        .blob(&first_sha, &first)
        .blob(&second_sha, &second)
        .finish(&store_id(&server).await);
    let before = blobs(&server);

    let restore = server
        .models
        .model_files_restore(tar.len() as u64)
        .await
        .expect("the restore starts");
    let stop = Arc::new(AtomicBool::new(false));
    let reader = StopsMidway {
        bytes: io::Cursor::new(tar.clone()),
        after: (MIB as u64) + 4096,
        stop: Arc::clone(&stop),
    };
    let (restore, staged) = stage(restore, Box::new(reader), Arc::clone(&stop)).await;
    assert!(
        matches!(staged, Err(StageError::Stopped)),
        "a stop while staging ends it: {staged:?}"
    );
    drop(restore);
    assert_eq!(blobs(&server), before, "a stopped restore places nothing");
    assert_tmp_empty(&server, "a stopped restore");

    let restore = server
        .models
        .model_files_restore(tar.len() as u64)
        .await
        .expect("the slot is free again after a stop");
    let (restore, staged) = stage(
        restore,
        Box::new(io::Cursor::new(tar.clone())),
        Arc::new(AtomicBool::new(false)),
    )
    .await;
    staged.expect("the archive stages");
    let pause = points.hold(|point| matches!(point, Point::RestorePlaced { .. }));
    let commit = tokio::spawn(restore.commit());
    pause.entered.notified().await;
    let placed = points
        .seen()
        .into_iter()
        .find_map(|point| match point {
            Point::RestorePlaced { sha256 } => Some(sha256),
            _ => None,
        })
        .expect("the commit reached RestorePlaced");
    commit.abort();
    let _ = commit.await;
    let server = server.restart_with(Seams::default()).await;

    assert_tmp_empty(&server, "after the reopen");
    let after_crash = blobs(&server);
    let (placed_bytes, rest_sha, rest) = if placed == first_sha {
        (&first, &second_sha, &second)
    } else {
        assert_eq!(
            placed, second_sha,
            "RestorePlaced names a blob of the archive"
        );
        (&second, &first_sha, &first)
    };
    assert_eq!(
        after_crash.get(&placed),
        Some(placed_bytes),
        "the blob placed before the crash stays"
    );
    assert!(
        !after_crash.contains_key(rest_sha),
        "the rest was never placed"
    );

    let ended = restore_tar(&server, tar).await;
    assert_restored(&ended, counts(1, 1, 0, 0, 0));
    let after = blobs(&server);
    assert_eq!(after.get(rest_sha), Some(rest));
    assert_eq!(after.get(&placed), Some(placed_bytes));
    assert_tmp_empty(&server, "after the second restore");
}
