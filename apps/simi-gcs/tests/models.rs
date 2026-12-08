//! The model registry with this binary as its sandboxed inspector.

use std::path::Path;
use std::time::{Duration, Instant};

use base64::Engine as _;
use fleet_models::{Config, FleetModels, Import, ImportState, SandboxInspector};
use simi_store::rusqlite::params;
use simi_store::{Durability, Store, StoreError};
use simi_wire::release::{FileDigest, TrustedKeys};

fn fixture_case(id: &str) -> serde_json::Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../parity/fixtures/models/registration_checks.json"
    );
    let fixture: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == id)
        .unwrap()
        .clone()
}

fn input(case: &serde_json::Value) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(case["input_b64"].as_str().unwrap())
        .unwrap()
}

fn inspector() -> SandboxInspector {
    SandboxInspector::new(env!("CARGO_BIN_EXE_simi-gcs").into())
}

async fn open(store: &Store, root: &Path) -> FleetModels {
    let config = Config {
        artifacts: root.join("model-artifacts"),
        inspector: inspector(),
        trusted: TrustedKeys::default(),
        limits: fleet_models::UploadLimits::default(),
    };
    FleetModels::open(store.clone(), config).await.unwrap()
}

async fn settled(models: &FleetModels, id: &str) -> Import {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let import = models.import(id).await.unwrap();
        if import.state != ImportState::Checking {
            return import;
        }
        assert!(Instant::now() < deadline, "import {id} still checking");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn import_resumes_interrupted() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(&root.path().join("gcs.db")).unwrap();
    store.migrate(&[fleet_models::MIGRATIONS]).await.unwrap();
    let case = fixture_case("confirm_rfdetr");
    let model = input(&case);

    // A run that stored an upload and stopped while checking it.
    let first = open(&store, root.path()).await;
    let id = "0123456789abcdef0123456789abcdef";
    let dir = root.path().join("model-artifacts/imports").join(id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("upload"), &model).unwrap();
    let (sha, size) = (FileDigest::of(&model).to_string(), model.len() as i64);
    store
        .write(Durability::Normal, move |tx| {
            tx.execute(
                "INSERT INTO model_imports (id, source_format, filename, state, blob_sha256, \
                 blob_size, checks, created_by, created_at, updated_at) \
                 VALUES (?1, 'onnx', 'det.onnx', 'checking', ?2, ?3, '[]', 'user:admin', 1, 1)",
                params![id, sha, size],
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    drop(first);

    let models = open(&store, root.path()).await;
    assert_eq!(
        models.import(id).await.unwrap().state,
        ImportState::Interrupted
    );
    assert_eq!(models.list().await.unwrap().imports.len(), 1);

    models.recheck(id).await.unwrap();
    let draft = settled(&models, id).await;
    assert_eq!(draft.state, ImportState::NeedsSettings, "{draft:?}");
    let suggested = draft.draft.as_ref().unwrap().suggested_adapter.as_deref();
    assert_eq!(suggested, Some("rfdetr-v1"));
    assert!(
        models.recheck(id).await.is_err(),
        "only an interrupted import rechecks"
    );

    let confirmation = serde_json::from_value(case["confirmation"].clone()).unwrap();
    models.confirm(id, confirmation).await.unwrap();
    let registered = settled(&models, id).await;
    assert_eq!(registered.state, ImportState::Registered, "{registered:?}");

    let list = models.list().await.unwrap();
    assert!(list.imports.is_empty());
    let model_id = registered.model_id.unwrap();
    let version = registered.version.unwrap();
    assert_eq!(list.models[0].model_id, model_id);
    let detail = models.version(&model_id, &version).await.unwrap();
    assert_eq!(
        detail.release_digest,
        case["release_digest"].as_str().unwrap()
    );
    assert_eq!(detail.inspection["opset"], case["inspection"]["opset"]);
    // Removed right after the row commits.
    let deadline = Instant::now() + Duration::from_secs(10);
    while dir.exists() {
        assert!(
            Instant::now() < deadline,
            "a registered import's upload is removed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let blob = root
        .path()
        .join("model-artifacts/blobs")
        .join(format!("{}.onnx", detail.blob_sha256));
    assert_eq!(std::fs::read(blob).unwrap(), model);
}

#[tokio::test(flavor = "multi_thread")]
async fn inspect_model_runs_in_a_child() {
    let root = tempfile::tempdir().unwrap();
    let case = fixture_case("draft_yolo");
    let path = root.path().join("m.onnx");
    std::fs::write(&path, input(&case)).unwrap();
    let inspection = inspector().inspect(&path).await.unwrap();
    assert_eq!(
        serde_json::to_value(&inspection).unwrap()["outputs"],
        case["inspection"]["outputs"]
    );

    std::fs::write(&path, b"not a model").unwrap();
    assert_eq!(
        inspector().inspect(&path).await.unwrap_err().reason,
        "not_onnx"
    );
}

fn varint(mut value: u64, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// The key and length of a length-delimited protobuf field.
fn field_head(number: u64, len: u64) -> Vec<u8> {
    let mut out = Vec::new();
    varint(number << 3 | 2, &mut out);
    varint(len, &mut out);
    out
}

fn field(number: u64, data: &[u8]) -> Vec<u8> {
    [field_head(number, data.len() as u64), data.to_vec()].concat()
}

/// `ir_version` 8 and opset 17, then `graph`.
fn model_head() -> Vec<u8> {
    [vec![0x08, 8], field(8, &[0x10, 17])].concat()
}

/// A 1 GiB model, almost all of it one initializer's `raw_data`. The parser
/// seeks past tensor data, so the fixed cap holds whatever the file's size.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_model_inspects_under_the_fixed_cap() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("big.onnx");
    let raw: u64 = 1024 * 1024 * 1024;
    let raw_field = [field_head(9, raw)].concat();
    let initializer_len = raw_field.len() as u64 + raw;
    let initializer = field_head(5, initializer_len);
    let graph = field_head(7, initializer.len() as u64 + initializer_len);
    let head = [model_head(), graph, initializer, raw_field].concat();
    std::fs::write(&path, &head).unwrap();
    let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(head.len() as u64 + raw).unwrap();
    drop(file);
    let verdict = inspector().inspect(&path).await;
    let reason = verdict
        .as_ref()
        .err()
        .map(|rejected| rejected.reason.as_str());
    assert!(
        !matches!(
            reason,
            Some("inspection_memory_limit" | "inspection_crashed" | "inspection_timeout")
        ),
        "{verdict:?}"
    );
}

/// The names the parser keeps count against the cap: 100k nodes with 1 KiB
/// output names need about 100 MiB, more than a 64 MiB child has.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn inspect_model_memory_capped() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("names.onnx");
    let mut nodes = Vec::new();
    for index in 0..100_000 {
        let name = format!("{index:01024}");
        let node = [field(2, name.as_bytes()), field(4, b"Identity")].concat();
        nodes.extend(field(1, &node));
    }
    let model = [model_head(), field(7, &nodes)].concat();
    std::fs::write(&path, model).unwrap();
    let capped = inspector().with_limits(64 * 1024 * 1024, Duration::from_secs(60));
    let rejected = capped.inspect(&path).await.unwrap_err();
    assert_eq!(rejected.reason, "inspection_memory_limit");
}
