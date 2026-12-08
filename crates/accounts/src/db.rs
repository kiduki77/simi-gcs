//! SQL over `users` and `sessions`. Rows become typed values here and
//! nowhere else.

use std::collections::HashMap;

use simi_store::rusqlite::{self, Connection, OptionalExtension, Row, Transaction};

use crate::AccountRole;
use crate::error::AuthError;
use crate::session::{ABSOLUTE, IDLE, LiveEntry, SessionKey, SessionUser, StoredSession};

const USER_COLUMNS: &str = "users.id, users.username, users.role, users.must_change";

/// Reads the four [`USER_COLUMNS`] starting at column `at`.
fn user_at(row: &Row<'_>, at: usize) -> rusqlite::Result<SessionUser> {
    let role: String = row.get(at + 2)?;
    let role = match role.as_str() {
        "admin" => AccountRole::Admin,
        "operator" => AccountRole::Operator,
        other => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                at + 2,
                rusqlite::types::Type::Text,
                format!("unknown role {other:?}").into(),
            ));
        }
    };
    Ok(SessionUser {
        id: row.get(at)?,
        username: row.get(at + 1)?,
        role,
        must_change: row.get(at + 3)?,
    })
}

fn user(row: &Row<'_>) -> rusqlite::Result<SessionUser> {
    user_at(row, 0)
}

fn role_column(role: AccountRole) -> &'static str {
    match role {
        AccountRole::Admin => "admin",
        AccountRole::Operator => "operator",
    }
}

/// The user and stored password hash for a login, matched without case.
pub(crate) fn login_candidate(
    conn: &Connection,
    username: &str,
) -> Result<Option<(SessionUser, String)>, AuthError> {
    Ok(conn
        .query_row(
            &format!("SELECT {USER_COLUMNS}, users.password_hash FROM users WHERE username = ?1"),
            [username],
            |row| Ok((user(row)?, row.get(4)?)),
        )
        .optional()?)
}

pub(crate) fn user_by_id(conn: &Connection, id: i64) -> Result<Option<SessionUser>, AuthError> {
    Ok(conn
        .query_row(
            &format!("SELECT {USER_COLUMNS} FROM users WHERE id = ?1"),
            [id],
            user,
        )
        .optional()?)
}

pub(crate) fn admin_exists(conn: &Connection) -> Result<bool, AuthError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM users WHERE role = 'admin')",
        [],
        |row| row.get(0),
    )?)
}

/// Inserts the first admin and their session in the caller's transaction,
/// or refuses when an admin already exists. Run on the writer, the check and
/// the insert cannot be split by another request.
pub(crate) fn insert_first_admin(
    tx: &Transaction<'_>,
    username: &str,
    password_hash: &str,
    key: &SessionKey,
    now_ms: i64,
) -> Result<SessionUser, AuthError> {
    if admin_exists(tx)? {
        return Err(AuthError::FirstAdminExists);
    }
    tx.execute(
        "INSERT INTO users (username, password_hash, role, must_change) VALUES (?1, ?2, ?3, 0)",
        (username, password_hash, role_column(AccountRole::Admin)),
    )?;
    let created = SessionUser {
        id: tx.last_insert_rowid(),
        username: username.to_owned(),
        role: AccountRole::Admin,
        must_change: false,
    };
    insert_session(tx, key, created.id, password_hash, now_ms)?;
    Ok(created)
}

/// Inserts a session only while the user's stored hash is still the one the
/// password was verified against, so a reset that lands during a login
/// leaves that login without a session.
pub(crate) fn insert_session(
    tx: &Transaction<'_>,
    key: &SessionKey,
    user_id: i64,
    verified_hash: &str,
    now_ms: i64,
) -> Result<(), AuthError> {
    let inserted = tx.execute(
        "INSERT INTO sessions (id_hash, user_id, created_at, last_seen)
         SELECT ?1, id, ?3, ?3 FROM users WHERE id = ?2 AND password_hash = ?4",
        (key.as_str(), user_id, now_ms, verified_hash),
    )?;
    if inserted == 0 {
        return Err(AuthError::InvalidCredentials);
    }
    Ok(())
}

pub(crate) fn revoke_session(tx: &Transaction<'_>, key: &SessionKey) -> Result<(), AuthError> {
    tx.execute(
        "UPDATE sessions SET revoked = 1 WHERE id_hash = ?1",
        [key.as_str()],
    )?;
    Ok(())
}

/// The session's row with its user, when it exists and is not revoked.
/// Lifetimes are the caller's to judge.
pub(crate) fn live_session(
    conn: &Connection,
    key: &SessionKey,
) -> Result<Option<StoredSession>, AuthError> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {USER_COLUMNS}, sessions.created_at, sessions.last_seen
                 FROM sessions JOIN users ON users.id = sessions.user_id
                 WHERE sessions.id_hash = ?1 AND sessions.revoked = 0"
            ),
            [key.as_str()],
            |row| {
                Ok(StoredSession {
                    user: user(row)?,
                    created_at_ms: row.get(4)?,
                    last_seen_ms: row.get(5)?,
                })
            },
        )
        .optional()?)
}

/// For each key, its user as the table has it now. A key missing from the
/// result was revoked or deleted, possibly by another process.
pub(crate) fn unrevoked_users(
    conn: &Connection,
    keys: &[SessionKey],
) -> Result<HashMap<SessionKey, SessionUser>, AuthError> {
    let keys_json = serde_json::to_string(&keys.iter().map(SessionKey::as_str).collect::<Vec<_>>())
        .expect("strings serialize");
    let mut statement = conn.prepare(&format!(
        "SELECT sessions.id_hash, {USER_COLUMNS}
         FROM sessions JOIN users ON users.id = sessions.user_id
         WHERE sessions.revoked = 0 AND sessions.id_hash IN (SELECT value FROM json_each(?1))"
    ))?;
    let rows = statement.query_map([keys_json], |row| {
        Ok((SessionKey::from_column(row.get(0)?), user_at(row, 1)?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Writes when each live session was last used and deletes rows that are
/// revoked or past a lifetime.
pub(crate) fn record_use_and_purge(
    tx: &Transaction<'_>,
    live: &[LiveEntry],
    now_ms: i64,
) -> Result<(), AuthError> {
    let mut touch =
        tx.prepare("UPDATE sessions SET last_seen = ?2 WHERE id_hash = ?1 AND last_seen < ?2")?;
    for entry in live {
        touch.execute((entry.key.as_str(), entry.last_seen_ms))?;
    }
    tx.execute(
        "DELETE FROM sessions WHERE revoked = 1 OR created_at <= ?1 OR last_seen <= ?2",
        (now_ms - ms(ABSOLUTE), now_ms - ms(IDLE)),
    )?;
    Ok(())
}

fn ms(duration: std::time::Duration) -> i64 {
    i64::try_from(duration.as_millis()).expect("lifetimes fit in i64 milliseconds")
}
