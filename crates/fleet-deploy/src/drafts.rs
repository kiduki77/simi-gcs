//! One draft per admin and deploy kind, kept as the kind's JSON.

use simi_store::StoreError;
use simi_store::rusqlite::{Connection, OptionalExtension, Transaction, params};

pub fn get(conn: &Connection, owner: i64, kind: &str) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT body FROM drafts WHERE owner_id = ?1 AND kind = ?2",
            params![owner, kind],
            |row| row.get(0),
        )
        .optional()?)
}

pub fn put(
    tx: &Transaction<'_>,
    owner: i64,
    kind: &str,
    body: &str,
    now: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO drafts (owner_id, kind, body, updated_at) VALUES (?1, ?2, ?3, ?4) \
         ON CONFLICT (owner_id, kind) DO UPDATE SET body = excluded.body, \
         updated_at = excluded.updated_at",
        params![owner, kind, body, now],
    )?;
    Ok(())
}

pub fn delete(tx: &Transaction<'_>, owner: i64, kind: &str) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM drafts WHERE owner_id = ?1 AND kind = ?2",
        params![owner, kind],
    )?;
    Ok(())
}
