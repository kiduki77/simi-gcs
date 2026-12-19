//! Acceptance tests for the lineage table (design G6-12, rows L4 and L5): an edge lands only with
//! the record its producer writes, and a retried producer never doubles or rewrites one.

use simi_store::lineage::{self, NodeKey};
use simi_store::{ConstraintKind, Durability, Store, StoreError};
use tempfile::TempDir;

const REVISION: &str = "mission_revision:0123456789abcdef0123456789abcdef.3";
const SORTIE: &str = "sortie:dx-0123456789ABCDEF.3-20261208T101500Z";

async fn open(dir: &TempDir) -> Store {
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store.migrate(&[lineage::MIGRATIONS]).await.unwrap();
    store
}

fn node(key: &str) -> NodeKey {
    NodeKey::parse(key).unwrap_or_else(|| panic!("{key} is a node key"))
}

/// Every stored edge: child, parent, relation, recorded_at_ms.
async fn rows(store: &Store) -> Vec<(String, String, String, i64)> {
    store
        .read(|conn| {
            let mut select = conn.prepare(
                "SELECT child, parent, relation, recorded_at_ms FROM lineage_parents
                 ORDER BY child, parent, relation",
            )?;
            let rows = select
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok::<_, StoreError>(rows)
        })
        .await
        .unwrap()
}

/// A producer's own refusal, raised after it linked the edge.
#[derive(Debug)]
enum ProducerError {
    Store(StoreError),
    Refused,
}

impl From<StoreError> for ProducerError {
    fn from(error: StoreError) -> Self {
        ProducerError::Store(error)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edge_commits_only_with_its_record() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir).await;

    let refused = store
        .write(Durability::Normal, |tx| {
            lineage::link(tx, &node(REVISION), &node(SORTIE), "reinspects", 100)?;
            Err::<(), _>(ProducerError::Refused)
        })
        .await;
    match refused {
        Err(ProducerError::Refused) => {}
        Err(ProducerError::Store(error)) => panic!("linking failed: {error}"),
        Ok(()) => panic!("the producer's refusal comes back"),
    }
    assert_eq!(
        rows(&store).await,
        Vec::new(),
        "a rolled-back record leaves no edge"
    );

    store
        .write(Durability::Normal, |tx| {
            lineage::link(tx, &node(REVISION), &node(SORTIE), "reinspects", 200)
        })
        .await
        .unwrap();
    assert_eq!(
        rows(&store).await,
        vec![(
            REVISION.to_owned(),
            SORTIE.to_owned(),
            "reinspects".to_owned(),
            200
        )],
        "a committed record keeps its edge"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn linking_is_idempotent_and_never_self() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir).await;
    let edge = vec![(
        REVISION.to_owned(),
        SORTIE.to_owned(),
        "reinspects".to_owned(),
        100,
    )];

    for at_ms in [100, 200] {
        store
            .write(Durability::Normal, move |tx| {
                lineage::link(tx, &node(REVISION), &node(SORTIE), "reinspects", at_ms)
            })
            .await
            .unwrap_or_else(|error| panic!("linking at {at_ms} succeeds: {error}"));
    }
    assert_eq!(
        rows(&store).await,
        edge,
        "a retried producer leaves one row with the first recorded_at_ms"
    );

    let refused = store
        .write(Durability::Normal, |tx| {
            lineage::link(tx, &node(SORTIE), &node(SORTIE), "reinspects", 300)
        })
        .await;
    assert!(
        matches!(
            &refused,
            Err(StoreError::Constraint {
                kind: ConstraintKind::Check,
                message,
            }) if message.contains("CHECK constraint failed")
        ),
        "a self edge is refused by the table's CHECK: {refused:?}"
    );
    assert_eq!(
        rows(&store).await,
        edge,
        "the refused self edge left nothing"
    );
}
