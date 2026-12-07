use rusqlite::ErrorCode;
use rusqlite::ffi;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// Another process holds the store's lock file. `pid` is `None` when the
    /// holder's pid file could not be read.
    #[error("store is already open in another process (pid {pid:?})")]
    AlreadyRunning { pid: Option<u32> },
    /// The database stayed locked by another connection past `busy_timeout`.
    #[error("database stayed locked past busy_timeout")]
    Busy,
    #[error("{kind:?} constraint failed: {message}")]
    Constraint {
        kind: ConstraintKind,
        message: String,
    },
    /// The disk, or the database's page limit, is full.
    #[error("database or disk is full")]
    DiskFull,
    #[error("store is closed")]
    Closed,
    #[error("database journal mode is {mode}, WAL is required")]
    WalUnavailable { mode: String },
    #[error("migration domain {domain} is listed more than once")]
    DuplicateDomain { domain: &'static str },
    /// The database records a migration this build does not have at that
    /// position, such as a database written by a newer build.
    #[error("database has migration {domain} {version} that this build does not expect")]
    MigrationHistoryMismatch { domain: &'static str, version: u32 },
    #[error("migration {domain} {name} failed")]
    MigrationFailed {
        domain: &'static str,
        name: &'static str,
        #[source]
        source: rusqlite::Error,
    },
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Sqlite(rusqlite::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConstraintKind {
    Unique,
    PrimaryKey,
    ForeignKey,
    NotNull,
    Check,
    Other,
}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        let rusqlite::Error::SqliteFailure(failure, message) = &error else {
            return StoreError::Sqlite(error);
        };
        match failure.code {
            ErrorCode::DatabaseBusy => StoreError::Busy,
            ErrorCode::DiskFull => StoreError::DiskFull,
            ErrorCode::ConstraintViolation => StoreError::Constraint {
                kind: constraint_kind(failure.extended_code),
                message: message.clone().unwrap_or_default(),
            },
            _ => StoreError::Sqlite(error),
        }
    }
}

fn constraint_kind(extended_code: i32) -> ConstraintKind {
    match extended_code {
        ffi::SQLITE_CONSTRAINT_UNIQUE => ConstraintKind::Unique,
        ffi::SQLITE_CONSTRAINT_PRIMARYKEY => ConstraintKind::PrimaryKey,
        ffi::SQLITE_CONSTRAINT_FOREIGNKEY => ConstraintKind::ForeignKey,
        ffi::SQLITE_CONSTRAINT_NOTNULL => ConstraintKind::NotNull,
        ffi::SQLITE_CONSTRAINT_CHECK => ConstraintKind::Check,
        _ => ConstraintKind::Other,
    }
}
