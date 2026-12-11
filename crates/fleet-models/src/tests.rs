use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use simi_http::{BoxFuture, Role};
use tempfile::TempDir;

use super::*;

const REVOKED_AT_MS: i64 = 1_765_000_000_500;

/// Ports for a test that never reaches them.
struct NoPorts;

impl VehicleFacts for NoPorts {
    fn known(&self) -> BoxFuture<'_, Result<Vec<VehicleAi>, PortUnavailable>> {
        Box::pin(async { Err(PortUnavailable) })
    }

    fn refresh(
        &self,
        _per_vehicle: Duration,
        _overall: Duration,
    ) -> BoxFuture<'_, Result<Vec<(VehicleAi, Option<Asked>)>, PortUnavailable>> {
        Box::pin(async { Err(PortUnavailable) })
    }
}

impl RecordSigners for NoPorts {
    fn trust(
        &self,
        _fingerprint: CertificateFingerprint,
    ) -> BoxFuture<'_, Result<SignerTrust, PortUnavailable>> {
        Box::pin(async { Err(PortUnavailable) })
    }
}

impl ModelDeployments for NoPorts {
    fn open_jobs(&self, _sha256: String) -> BoxFuture<'_, Result<Vec<OpenJob>, PortUnavailable>> {
        Box::pin(async { Err(PortUnavailable) })
    }
}

fn no_ports() -> Ports {
    let ports = Arc::new(NoPorts);
    Ports {
        facts: ports.clone(),
        signers: ports.clone(),
        deployments: ports,
    }
}

/// A revocation row whose models row is gone, written the only way the triggers allow: approve,
/// revoke, delete.
async fn tombstone(store: &Store, sha256: &str) {
    let sha256 = sha256.to_owned();
    store
        .write(Durability::Critical, move |tx| {
            tx.execute(
                "INSERT INTO models (sha256, format, size, filename, labels, uploaded_by, \
                 uploaded_at, approval, approved_by, approved_at, approval_basis, \
                 approval_reason, evidence_digest, counted_studio, counted_person) \
                 VALUES (?1, 'onnx', 16, 'det.onnx', '[]', 'user:admin', 1, 'approved', \
                 'user:admin', 2, 'standard', 'bench passed', ?2, 0, 1)",
                params![sha256, "e".repeat(64)],
            )?;
            tx.execute(
                "INSERT INTO model_revocations (sha256, revoked_by, revoked_at, reason) \
                 VALUES (?1, 'user:admin', ?2, 'false positives')",
                params![sha256, REVOKED_AT_MS],
            )?;
            tx.execute("DELETE FROM models WHERE sha256 = ?1", [&sha256])?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
}

async fn count(store: &Store, sql: &'static str) -> i64 {
    store
        .read(move |conn| Ok::<_, StoreError>(conn.query_row(sql, [], |row| row.get(0))?))
        .await
        .unwrap()
}

#[tokio::test]
async fn insert_refuses_a_tombstoned_sha256() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, MIGRATIONS])
        .await
        .unwrap();
    let artifacts = dir.path().join("model-artifacts");
    let models = FleetModels::open(
        store.clone(),
        Config {
            artifacts: artifacts.clone(),
            max_upload_bytes: 1024 * 1024,
        },
        no_ports(),
    )
    .await
    .unwrap();

    let bytes = b"\x08\x08tombstoned model".to_vec();
    let sha256 = hex::encode(Sha256::digest(&bytes));
    tombstone(&store, &sha256).await;

    let temp = artifacts.join("tmp").join("upload-1");
    std::fs::write(&temp, &bytes).unwrap();
    let stored = Stored {
        temp: temp.clone(),
        sha256: sha256.clone(),
        size: bytes.len() as u64,
        format: ModelFormat::Onnx,
        filename: "det.onnx".to_owned(),
    };
    let actor = Actor::User {
        id: 1,
        username: "admin".to_owned(),
        role: Role::Admin,
    };
    let result = models.add(stored, ModelInfo::default(), &actor).await;

    assert!(
        matches!(
            result,
            Err(ModelsError::ModelRevoked {
                revoked_at_ms: REVOKED_AT_MS
            })
        ),
        "a tombstoned sha256 is refused with its revocation time: {result:?}"
    );
    assert_eq!(
        count(&store, "SELECT count(*) FROM models").await,
        0,
        "no models row"
    );
    assert_eq!(
        count(&store, "SELECT count(*) FROM model_revocations").await,
        1,
        "the tombstone stays"
    );
    assert!(
        !artifacts.join("blobs").join(&sha256).exists(),
        "the blob this call placed is removed"
    );
    assert!(!temp.exists(), "the temp file is gone");
    assert_eq!(
        std::fs::read_dir(artifacts.join("tmp")).unwrap().count(),
        0,
        "tmp/ holds nothing"
    );
}
