//! SQL over `users` and `sessions`. Rows become typed values here and
//! nowhere else.

use std::collections::HashMap;

use simi_store::rusqlite::{self, Connection, OptionalExtension, Row, Transaction};

use crate::AccountRole;
use crate::error::AuthError;
use crate::session::{ABSOLUTE, IDLE, LiveEntry, SessionKey, SessionUser, StoredSession};
use crate::signup::ValidSignup;
use crate::users::{PendingSignup, User, UserDirectory};

const USER_COLUMNS: &str = "users.id, users.username, users.role, users.must_change";

/// Reads the four [`USER_COLUMNS`] starting at column `at`.
fn user_at(row: &Row<'_>, at: usize) -> rusqlite::Result<SessionUser> {
    Ok(SessionUser {
        id: row.get(at)?,
        username: row.get(at + 1)?,
        role: role_at(row, at + 2)?,
        must_change: row.get(at + 3)?,
    })
}

fn user(row: &Row<'_>) -> rusqlite::Result<SessionUser> {
    user_at(row, 0)
}

fn role_at(row: &Row<'_>, at: usize) -> rusqlite::Result<AccountRole> {
    let role: String = row.get(at)?;
    match role.as_str() {
        "admin" => Ok(AccountRole::Admin),
        "operator" => Ok(AccountRole::Operator),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            at,
            rusqlite::types::Type::Text,
            format!("unknown role {other:?}").into(),
        )),
    }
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
        // An id is never given twice (#137).
        "INSERT INTO users (id, username, password_hash, role, must_change)
         VALUES ((SELECT max(coalesce((SELECT max(id) FROM users), 0), last_id) + 1 FROM users_id_floor), ?1, ?2, ?3, 0)",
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
/// leaves that login without a session. Returns the user as the transaction
/// sees it, so a role changed during the login is the role the session gets.
pub(crate) fn insert_session(
    tx: &Transaction<'_>,
    key: &SessionKey,
    user_id: i64,
    verified_hash: &str,
    now_ms: i64,
) -> Result<SessionUser, AuthError> {
    let inserted = tx.execute(
        "INSERT INTO sessions (id_hash, user_id, created_at, last_seen)
         SELECT ?1, id, ?3, ?3 FROM users WHERE id = ?2 AND password_hash = ?4",
        (key.as_str(), user_id, now_ms, verified_hash),
    )?;
    if inserted == 0 {
        return Err(AuthError::InvalidCredentials);
    }
    user_by_id(tx, user_id)?.ok_or(AuthError::InvalidCredentials)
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

const DIRECTORY_COLUMNS: &str =
    "id, username, role, must_change, name, organization, contact, created_at";

fn directory_user(row: &Row<'_>) -> rusqlite::Result<User> {
    Ok(User {
        id: row.get(0)?,
        username: row.get(1)?,
        role: role_at(row, 2)?,
        must_change: row.get(3)?,
        name: row.get(4)?,
        organization: row.get(5)?,
        contact: row.get(6)?,
        created_at: row.get(7)?,
    })
}

fn directory_user_by_id(conn: &Connection, id: i64) -> Result<Option<User>, AuthError> {
    Ok(conn
        .query_row(
            &format!("SELECT {DIRECTORY_COLUMNS} FROM users WHERE id = ?1"),
            [id],
            directory_user,
        )
        .optional()?)
}

/// Every account and every waiting signup request, oldest first.
pub(crate) fn directory(conn: &Connection) -> Result<UserDirectory, AuthError> {
    let users = conn
        .prepare(&format!(
            "SELECT {DIRECTORY_COLUMNS} FROM users ORDER BY id"
        ))?
        .query_map([], directory_user)?
        .collect::<Result<_, _>>()?;
    let signup_requests = conn
        .prepare(
            "SELECT id, username, name, organization, contact, created_at
             FROM signup_requests ORDER BY id",
        )?
        .query_map([], |row| {
            Ok(PendingSignup {
                id: row.get(0)?,
                username: row.get(1)?,
                name: row.get(2)?,
                organization: row.get(3)?,
                contact: row.get(4)?,
                created_at: row.get(5)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(UserDirectory {
        users,
        signup_requests,
    })
}

pub(crate) fn username_exists(conn: &Connection, username: &str) -> Result<bool, AuthError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM users WHERE username = ?1)",
        [username],
        |row| row.get(0),
    )?)
}

/// Pending requests kept at most, so anonymous signups cannot grow the
/// table without bound.
const MAX_PENDING_SIGNUPS: i64 = 200;

/// Queues the request in place of any pending one for the same name, after
/// dropping requests older than 30 days. Returns `None` when
/// [`MAX_PENDING_SIGNUPS`] are already waiting.
pub(crate) fn queue_signup_request(
    tx: &Transaction<'_>,
    form: &ValidSignup,
    password_hash: &str,
) -> Result<Option<i64>, AuthError> {
    tx.execute(
        "DELETE FROM signup_requests
         WHERE created_at < strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-30 days')",
        [],
    )?;
    let waiting: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM signup_requests WHERE username = ?1)",
        [&form.username],
        |row| row.get(0),
    )?;
    if waiting {
        return Ok(None);
    }
    let pending: i64 =
        tx.query_row("SELECT count(*) FROM signup_requests", [], |row| row.get(0))?;
    if pending >= MAX_PENDING_SIGNUPS {
        return Ok(None);
    }
    tx.execute(
        // An id is never given twice (#137).
        "INSERT INTO signup_requests (id, username, password_hash, name, organization, contact)
         VALUES ((SELECT max(coalesce((SELECT max(id) FROM signup_requests), 0), last_id) + 1 FROM signup_requests_id_floor), ?1, ?2, ?3, ?4, ?5)",
        (
            &form.username,
            password_hash,
            &form.name,
            &form.organization,
            &form.contact,
        ),
    )?;
    Ok(Some(tx.last_insert_rowid()))
}

/// Makes the request an operator account and removes the request. A
/// username taken since the request came is refused, and the request stays.
pub(crate) fn approve_signup(tx: &Transaction<'_>, request_id: i64) -> Result<User, AuthError> {
    let inserted = tx.execute(
        // An id is never given twice (#137).
        "INSERT INTO users (id, username, password_hash, role, must_change, name, organization,
             contact)
         SELECT (SELECT max(coalesce((SELECT max(id) FROM users), 0), last_id) + 1 FROM users_id_floor),
             username, password_hash, 'operator', 0, name, organization, contact
         FROM signup_requests WHERE id = ?1",
        [request_id],
    )?;
    if inserted == 0 {
        return Err(AuthError::SignupRequestNotFound);
    }
    let user_id = tx.last_insert_rowid();
    tx.execute("DELETE FROM signup_requests WHERE id = ?1", [request_id])?;
    directory_user_by_id(tx, user_id)?.ok_or(AuthError::UserNotFound)
}

/// Removes the request and returns the username it asked for.
pub(crate) fn reject_signup(tx: &Transaction<'_>, request_id: i64) -> Result<String, AuthError> {
    tx.query_row(
        "DELETE FROM signup_requests WHERE id = ?1 RETURNING username",
        [request_id],
        |row| row.get(0),
    )
    .optional()?
    .ok_or(AuthError::SignupRequestNotFound)
}

/// Refuses with `last_admin` when `user` is the only admin.
fn ensure_not_last_admin(tx: &Transaction<'_>, user: &User) -> Result<(), AuthError> {
    if user.role != AccountRole::Admin {
        return Ok(());
    }
    let other_admins: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM users WHERE role = 'admin' AND id != ?1)",
        [user.id],
        |row| row.get(0),
    )?;
    if other_admins {
        Ok(())
    } else {
        Err(AuthError::LastAdmin)
    }
}

/// Revokes every live session of the user but `keep` and returns their
/// keys, so the caller can end them in memory once the transaction commits.
fn revoke_user_sessions(
    tx: &Transaction<'_>,
    user_id: i64,
    keep: Option<&SessionKey>,
) -> Result<Vec<SessionKey>, AuthError> {
    let keep = keep.map(SessionKey::as_str);
    let keys = tx
        .prepare(
            "SELECT id_hash FROM sessions WHERE user_id = ?1 AND revoked = 0 AND id_hash IS NOT ?2",
        )?
        .query_map((user_id, keep), |row| {
            Ok(SessionKey::from_column(row.get(0)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    tx.execute(
        "UPDATE sessions SET revoked = 1 WHERE user_id = ?1 AND id_hash IS NOT ?2",
        (user_id, keep),
    )?;
    Ok(keys)
}

/// Sets the role. A change ends the user's sessions, so no session goes on
/// with the role it logged in with.
pub(crate) fn set_role(
    tx: &Transaction<'_>,
    user_id: i64,
    role: AccountRole,
) -> Result<(User, Vec<SessionKey>), AuthError> {
    let mut user = directory_user_by_id(tx, user_id)?.ok_or(AuthError::UserNotFound)?;
    if user.role == role {
        return Ok((user, Vec::new()));
    }
    ensure_not_last_admin(tx, &user)?;
    tx.execute(
        "UPDATE users SET role = ?2 WHERE id = ?1",
        (user_id, role_column(role)),
    )?;
    user.role = role;
    Ok((user, revoke_user_sessions(tx, user_id, None)?))
}

/// Sets a new password the user must change at next login, and ends their
/// sessions.
pub(crate) fn reset_password(
    tx: &Transaction<'_>,
    user_id: i64,
    password_hash: &str,
) -> Result<Vec<SessionKey>, AuthError> {
    let updated = tx.execute(
        "UPDATE users SET password_hash = ?2, must_change = 1 WHERE id = ?1",
        (user_id, password_hash),
    )?;
    if updated == 0 {
        return Err(AuthError::UserNotFound);
    }
    revoke_user_sessions(tx, user_id, None)
}

/// Deletes the account with its sessions. Returns the account as it was.
pub(crate) fn delete_user(
    tx: &Transaction<'_>,
    user_id: i64,
) -> Result<(User, Vec<SessionKey>), AuthError> {
    let user = directory_user_by_id(tx, user_id)?.ok_or(AuthError::UserNotFound)?;
    ensure_not_last_admin(tx, &user)?;
    let keys = revoke_user_sessions(tx, user_id, None)?;
    tx.execute("DELETE FROM sessions WHERE user_id = ?1", [user_id])?;
    tx.execute("DELETE FROM users WHERE id = ?1", [user_id])?;
    Ok((user, keys))
}

pub(crate) fn password_hash_of(
    conn: &Connection,
    user_id: i64,
) -> Result<Option<String>, AuthError> {
    Ok(conn
        .query_row(
            "SELECT password_hash FROM users WHERE id = ?1",
            [user_id],
            |row| row.get(0),
        )
        .optional()?)
}

/// Replaces the password the user just proved they know, clears
/// `must_change`, and revokes every session of theirs but `keep`. A reset
/// that landed since the check makes `verified_hash` stale, and the change
/// is refused.
pub(crate) fn change_own_password(
    tx: &Transaction<'_>,
    user_id: i64,
    verified_hash: &str,
    new_hash: &str,
    keep: &SessionKey,
) -> Result<(SessionUser, Vec<SessionKey>), AuthError> {
    let updated = tx.execute(
        "UPDATE users SET password_hash = ?3, must_change = 0 WHERE id = ?1 AND password_hash = ?2",
        (user_id, verified_hash, new_hash),
    )?;
    if updated == 0 {
        return Err(AuthError::CurrentPasswordIncorrect);
    }
    let ended = revoke_user_sessions(tx, user_id, Some(keep))?;
    let user = user_by_id(tx, user_id)?.ok_or(AuthError::SessionExpired)?;
    Ok((user, ended))
}

/// The account CLI's reset, by username: a new password the user must
/// change at next login, and every session of theirs revoked.
pub(crate) fn reset_password_by_name(
    tx: &Transaction<'_>,
    username: &str,
    password_hash: &str,
) -> Result<SessionUser, AuthError> {
    let user = tx
        .query_row(
            &format!("SELECT {USER_COLUMNS} FROM users WHERE username = ?1"),
            [username],
            user,
        )
        .optional()?
        .ok_or(AuthError::UserNotFound)?;
    reset_password(tx, user.id, password_hash)?;
    Ok(SessionUser {
        must_change: true,
        ..user
    })
}
