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

/// The child reads the model whole; a cap below its size stops it.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn inspect_model_memory_capped() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("big.onnx");
    let file = std::fs::File::create(&path).unwrap();
    file.set_len(256 * 1024 * 1024).unwrap();
    drop(file);
    let capped = inspector().with_limits(64 * 1024 * 1024, 0, Duration::from_secs(60));
    let rejected = capped.inspect(&path).await.unwrap_err();
    assert_eq!(rejected.reason, "inspection_memory_limit");
}
