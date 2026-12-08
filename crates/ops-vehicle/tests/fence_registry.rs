//! The fence registry against a real store: unread until the table is read, and unread again
//! while any stored row is bad. Persistence across a restart is tested on the binary.

use std::time::Duration;

use ops_api::{FenceKind, FenceName};
use ops_vehicle::Fences;
use ops_vehicle::fence::{AppliesTo, FenceDraft, FenceRegistry, MIGRATIONS};
use simi_geo::{LonLat, ValidPolygon};
use simi_store::{Durability, Store, StoreError};

async fn store(dir: &tempfile::TempDir) -> Store {
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store.migrate(&[MIGRATIONS]).await.unwrap();
    store
}

async fn loaded(registry: &FenceRegistry) -> Fences {
    let mut fences = registry.subscribe();
    tokio::time::timeout(
        Duration::from_secs(10),
        fences.wait_for(|fences| matches!(fences, Fences::Loaded(_))),
    )
    .await
    .expect("the registry read the table")
    .unwrap()
    .clone()
}

fn draft(name: &str) -> FenceDraft {
    let ring = [
        (127.0, 37.5),
        (127.01, 37.5),
        (127.01, 37.51),
        (127.0, 37.51),
    ]
    .into_iter()
    .map(|(lon, lat)| LonLat { lon, lat })
    .collect();
    FenceDraft {
        name: FenceName::new(name).unwrap(),
        kind: FenceKind::KeepIn,
        polygon: ValidPolygon::from_ring(ring).unwrap(),
        applies_to: AppliesTo::All,
    }
}

async fn insert_raw(store: &Store, polygon: &str) {
    let polygon = polygon.to_owned();
    store
        .write(Durability::Critical, move |tx| {
            tx.execute(
                "INSERT INTO fences VALUES ('broken', 'keep_out', ?1, 'null', 1, 'test', 0)",
                [polygon],
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn writes_publish_the_whole_table_and_a_failed_audit_rolls_back() {
    let dir = tempfile::tempdir().unwrap();
    let registry = FenceRegistry::open(store(&dir).await);
    let Fences::Loaded(set) = loaded(&registry).await else {
        unreachable!()
    };
    assert!(set.is_empty());

    let written = registry
        .put(draft("field"), "admin".to_owned(), |_, _| Ok(()))
        .await
        .unwrap();
    assert_eq!(written.fence.revision, 1);
    let Fences::Loaded(set) = registry.current() else {
        panic!("loaded after a write")
    };
    assert_eq!(set.len(), 1);

    let refused = registry
        .put(draft("other"), "admin".to_owned(), |_, _| {
            Err(simi_store::rusqlite::Error::InvalidQuery)
        })
        .await;
    assert!(refused.is_err(), "a failed audit rolls the write back");
    let Fences::Loaded(set) = registry.current() else {
        panic!("still loaded")
    };
    assert_eq!(set.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_bad_stored_row_keeps_the_registry_unread_until_it_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir).await;
    insert_raw(&store, r#"{"type":"Point","coordinates":[127.0,37.5]}"#).await;

    let registry = FenceRegistry::open(store.clone());
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert!(
            matches!(registry.current(), Fences::NotLoaded),
            "one bad fence leaves every move unknown, not unfenced"
        );
    }

    store
        .write(Durability::Critical, |tx| {
            tx.execute("DELETE FROM fences WHERE name = 'broken'", [])?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    let Fences::Loaded(set) = loaded(&registry).await else {
        unreachable!()
    };
    assert!(set.is_empty(), "the retry reads the fixed table");
}
