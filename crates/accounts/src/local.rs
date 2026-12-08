//! The account CLI's password reset, for an operator at the server's console
//! who is locked out. Access to the machine is the credential.
//!
//! The server holds the store's instance lock, so the CLI cannot open a
//! [`simi_store::Store`] while it runs. It writes through one plain SQLite
//! connection instead, in one `BEGIN IMMEDIATE` transaction that waits on
//! the server's writer through `busy_timeout`. The server ends the user's
//! sessions at its next resync ([`RESYNC_EVERY`](crate::RESYNC_EVERY)).

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use simi_http::EventKind;
use simi_store::StoreError;
use simi_store::rusqlite::{Connection, OpenFlags, TransactionBehavior};

use crate::error::AuthError;
use crate::{db, password};

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const CLI_PASSWORD_RESET: EventKind = EventKind::setting("accounts.cli_password_reset");

#[derive(Debug)]
pub enum LocalResetError {
    /// No database file at this path. The CLI never creates one.
    NoDatabase(PathBuf),
    UnknownUser(String),
    /// Opening, locking, or committing failed.
    Store(StoreError),
    /// A statement of the reset failed. The cause is logged.
    Accounts(AuthError),
}

impl fmt::Display for LocalResetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LocalResetError::NoDatabase(path) => write!(f, "no database at {}", path.display()),
            LocalResetError::UnknownUser(name) => write!(f, "no account named {name:?}"),
            LocalResetError::Store(error) => write!(f, "{error}"),
            LocalResetError::Accounts(error) => {
                write!(f, "reset failed: {}", simi_http::DomainError::code(error))
            }
        }
    }
}

impl std::error::Error for LocalResetError {}

impl From<simi_store::rusqlite::Error> for LocalResetError {
    fn from(error: simi_store::rusqlite::Error) -> Self {
        LocalResetError::Store(error.into())
    }
}

/// Gives `username` a new random password and returns it. The user must
/// change it at next login. Every session of theirs is revoked, and the
/// reset is audited with actor [`simi_http::LOCAL_ACTOR`]. Works whether or
/// not the server is running on `db`.
pub fn reset_password_locally(db: &Path, username: &str) -> Result<String, LocalResetError> {
    if !db.is_file() {
        return Err(LocalResetError::NoDatabase(db.to_owned()));
    }
    let mut conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    let temporary = password::temporary();
    let password_hash = password::hash(&temporary);
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let user = match db::reset_password_by_name(&tx, username.trim(), &password_hash) {
        Ok(user) => user,
        Err(AuthError::UserNotFound) => {
            return Err(LocalResetError::UnknownUser(username.to_owned()));
        }
        Err(error) => return Err(LocalResetError::Accounts(error)),
    };
    simi_http::record_local_audit(
        &tx,
        CLI_PASSWORD_RESET,
        &format!("users/{}", user.id),
        &serde_json::json!({ "username": user.username, "role": user.role }),
    )?;
    tx.commit()?;
    Ok(temporary)
}
