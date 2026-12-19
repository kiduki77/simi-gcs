//! Which record was made from which, for every domain (spec REC-26). The table knows no domain:
//! a node is a `<kind>:<id>` key and a relation is the producer's word. Producers add an edge
//! with [`link`] in the transaction that writes the child record, so neither lands without the
//! other.

use rusqlite::Transaction;

use crate::{MigrationSet, StoreError};

pub const MIGRATIONS: MigrationSet = crate::migrations!("lineage", ["0001_lineage"]);

/// `<kind>:<id>`: kind `[a-z_]{1,32}`, id `[A-Za-z0-9._-]{1,160}`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeKey(String);

impl NodeKey {
    /// `None` unless `key` is `<kind>:<id>` as above.
    pub fn parse(_key: &str) -> Option<NodeKey> {
        todo!("G6-12: NodeKey::parse")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Records that `child` was made from `parent`. Linking an edge already held changes nothing and
/// keeps its first `recorded_at_ms`. A self edge is refused by the table's `CHECK`.
pub fn link(
    _tx: &Transaction<'_>,
    _child: &NodeKey,
    _parent: &NodeKey,
    _relation: &str,
    _at_ms: i64,
) -> Result<(), StoreError> {
    todo!("G6-12: lineage::link")
}
