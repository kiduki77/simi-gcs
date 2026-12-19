//! G4-36 row S3: the altitude port commands read is the saved map settings, read again on every
//! call, and an unreadable document is an error, never a made-up limit.

use ops_api::AltitudeLimit;
use simi_store::{Durability, Store, StoreError};

use super::SettingsAltitudeLimit;
use crate::assembly::platform::settings::{MIGRATIONS, Settings};

async fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store.migrate(&[MIGRATIONS]).await.unwrap();
    (dir, store)
}

/// Saves `doc_json` as the map section, as an admin's PUT leaves it.
async fn save_map(store: &Store, version: i64, doc_json: &'static str) {
    store
        .write(Durability::Normal, move |tx| {
            tx.execute(
                "INSERT INTO settings (section, version, doc_json) VALUES ('map', ?1, ?2)
                 ON CONFLICT (section) DO UPDATE
                 SET version = excluded.version, doc_json = excluded.doc_json",
                (version, doc_json),
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn altitude_limit_port_reads_settings() {
    let (_dir, store) = store().await;
    let port = SettingsAltitudeLimit::new(Settings::new(store.clone()));

    let fresh = port.max_agl().await.expect("a fresh store has the default");
    assert_eq!(fresh.get(), 150, "the default limit");

    save_map(
        &store,
        1,
        r#"{"terrain":{"online_fallback":true},"airspace":{"max_age_days":28},
            "altitude":{"default_max_agl_m":400}}"#,
    )
    .await;
    let raised = port.max_agl().await.expect("saved settings read");
    assert_eq!(raised.get(), 400, "the next read sees the saved limit");

    save_map(&store, 2, r#"{"terrain":7}"#).await;
    assert!(
        port.max_agl().await.is_err(),
        "a document that does not read back is no limit"
    );
}
