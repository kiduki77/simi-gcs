//! Which record was made from which, for every domain (spec REC-26). The table knows no domain:
//! a node is a `<kind>:<id>` key and a relation is the producer's word. Producers add an edge
//! with [`link`] in the transaction that writes the child record, so neither lands without the
//! other. Nothing changes or removes an edge.

use rusqlite::{Connection, Transaction, params, params_from_iter, types::Value};

use crate::{MigrationSet, StoreError};

pub const MIGRATIONS: MigrationSet = crate::migrations!("lineage", ["0001_lineage"]);

/// `<kind>:<id>`: kind `[a-z_]{1,32}`, id `[A-Za-z0-9._-]{1,160}`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeKey(String);

impl NodeKey {
    /// `None` unless `key` is `<kind>:<id>` as above.
    pub fn parse(key: &str) -> Option<NodeKey> {
        let (kind, id) = key.split_once(':')?;
        let kind_ok = (1..=32).contains(&kind.len())
            && kind.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
        let id_ok = (1..=160).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        (kind_ok && id_ok).then(|| NodeKey(key.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One stored row, verbatim. The reader decides whether it is in its vocabulary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredEdge {
    pub child: String,
    pub parent: String,
    pub relation: String,
    pub recorded_at_ms: i64,
}

/// Records that `child` was made from `parent`. Linking an edge already held changes nothing and
/// keeps its first `recorded_at_ms`. A self edge is refused by the table's `CHECK`.
pub fn link(
    tx: &Transaction<'_>,
    child: &NodeKey,
    parent: &NodeKey,
    relation: &str,
    at_ms: i64,
) -> Result<(), StoreError> {
    // Not `INSERT OR IGNORE`, which would also swallow the CHECK.
    tx.execute(
        "INSERT INTO lineage_parents (child, parent, relation, recorded_at_ms)
         VALUES (?1, ?2, ?3, ?4) ON CONFLICT (child, parent, relation) DO NOTHING",
        params![child.as_str(), parent.as_str(), relation, at_ms],
    )?;
    Ok(())
}

/// Every stored edge whose child lies at most `max_depth` hops from a root, each root at its
/// given depth, so a parent may lie one hop past `max_depth`. One recursive query; each edge once,
/// in key order. Cycles end at the depth bound.
pub fn ancestors(
    conn: &Connection,
    roots: &[(NodeKey, u8)],
    max_depth: u8,
) -> Result<Vec<StoredEdge>, StoreError> {
    if roots.is_empty() {
        return Ok(Vec::new());
    }
    let values = (0..roots.len())
        .map(|i| format!("(?{}, ?{})", 2 * i + 2, 2 * i + 3))
        .collect::<Vec<_>>()
        .join(", ");
    let mut args = vec![Value::Integer(i64::from(max_depth))];
    for (key, depth) in roots {
        args.push(Value::Text(key.as_str().to_owned()));
        args.push(Value::Integer(i64::from(*depth)));
    }
    let mut select = conn.prepare(&format!(
        "WITH RECURSIVE
             roots(node, depth) AS (VALUES {values}),
             walk(node, depth) AS (
                 SELECT node, depth FROM roots
                 UNION
                 SELECT p.parent, w.depth + 1 FROM walk w
                 JOIN lineage_parents p ON p.child = w.node
                 WHERE w.depth < ?1
             )
         SELECT DISTINCT p.child, p.parent, p.relation, p.recorded_at_ms
         FROM walk w JOIN lineage_parents p ON p.child = w.node
         WHERE w.depth <= ?1
         ORDER BY p.child, p.parent, p.relation"
    ))?;
    let rows = select.query_map(params_from_iter(args), stored_edge)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// At most `limit` stored edges whose parent is `node`, newest first.
pub fn children(
    conn: &Connection,
    node: &NodeKey,
    limit: usize,
) -> Result<Vec<StoredEdge>, StoreError> {
    let mut select = conn.prepare(
        "SELECT child, parent, relation, recorded_at_ms FROM lineage_parents
         WHERE parent = ?1 ORDER BY recorded_at_ms DESC, child, relation LIMIT ?2",
    )?;
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let rows = select.query_map(params![node.as_str(), limit], stored_edge)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn stored_edge(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredEdge> {
    Ok(StoredEdge {
        child: row.get(0)?,
        parent: row.get(1)?,
        relation: row.get(2)?,
        recorded_at_ms: row.get(3)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(text: &str) -> NodeKey {
        NodeKey::parse(text).unwrap()
    }

    fn table(edges: &[(&str, &str)]) -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../migrations/0001_lineage.sql"))
            .unwrap();
        let tx = conn.transaction().unwrap();
        for (at, (child, parent)) in (0..).zip(edges) {
            link(&tx, &key(child), &key(parent), "r", at).unwrap();
        }
        tx.commit().unwrap();
        conn
    }

    fn pairs(edges: &[StoredEdge]) -> Vec<(&str, &str)> {
        edges
            .iter()
            .map(|edge| (edge.child.as_str(), edge.parent.as_str()))
            .collect()
    }

    #[test]
    fn keys_hold_only_the_allowed_bytes() {
        for good in ["a:b", "mission_revision:0a.3", "sortie:dx-0A_b.3-T"] {
            assert!(NodeKey::parse(good).is_some(), "{good}");
        }
        let long_id = format!("a:{}", "x".repeat(161));
        let long_kind = format!("{}:x", "a".repeat(33));
        for bad in [
            "", "a", ":b", "a:", "A:b", "a-b:c", "a:b/c", "a:b:c", &long_id, &long_kind,
        ] {
            assert!(NodeKey::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn the_walk_ends_on_a_cycle_and_at_the_depth_bound() {
        let conn = table(&[
            ("n:1", "n:2"),
            ("n:2", "n:3"),
            ("n:3", "n:1"),
            ("n:3", "n:4"),
        ]);
        let all = ancestors(&conn, &[(key("n:1"), 0)], 16).unwrap();
        assert_eq!(
            pairs(&all),
            [
                ("n:1", "n:2"),
                ("n:2", "n:3"),
                ("n:3", "n:1"),
                ("n:3", "n:4")
            ]
        );
        let near = ancestors(&conn, &[(key("n:1"), 0)], 1).unwrap();
        assert_eq!(pairs(&near), [("n:1", "n:2"), ("n:2", "n:3")]);
        let deep_root = ancestors(&conn, &[(key("n:1"), 16)], 16).unwrap();
        assert_eq!(pairs(&deep_root), [("n:1", "n:2")]);
    }

    #[test]
    fn children_come_newest_first_up_to_the_limit() {
        let conn = table(&[
            ("n:1", "n:0"),
            ("n:2", "n:0"),
            ("n:3", "n:0"),
            ("n:4", "n:3"),
        ]);
        let newest = children(&conn, &key("n:0"), 2).unwrap();
        assert_eq!(pairs(&newest), [("n:3", "n:0"), ("n:2", "n:0")]);
    }
}
