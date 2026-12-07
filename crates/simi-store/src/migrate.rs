use rusqlite::Transaction;

use crate::StoreError;

/// One SQL file, `NNNN_name.sql`. The version is the four-digit prefix.
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    name: &'static str,
    version: u32,
    sql: &'static str,
}

impl Migration {
    /// Panics, at compile time when used in a `const`, unless `name` is
    /// `NNNN_` followed by at least one character.
    pub const fn new(name: &'static str, sql: &'static str) -> Migration {
        let bytes = name.as_bytes();
        assert!(
            bytes.len() > 5 && bytes[4] == b'_',
            "migration name must look like NNNN_name"
        );
        let mut version = 0;
        let mut i = 0;
        while i < 4 {
            assert!(
                bytes[i].is_ascii_digit(),
                "migration name must start with four digits"
            );
            version = version * 10 + (bytes[i] - b'0') as u32;
            i += 1;
        }
        Migration { name, version, sql }
    }
}

/// The migrations one domain owns, in the order they apply.
#[derive(Debug, Clone, Copy)]
pub struct MigrationSet {
    domain: &'static str,
    migrations: &'static [Migration],
}

impl MigrationSet {
    /// Panics, at compile time when used in a `const`, unless versions
    /// strictly increase.
    pub const fn new(domain: &'static str, migrations: &'static [Migration]) -> MigrationSet {
        assert!(!domain.is_empty(), "migration domain must not be empty");
        let mut i = 1;
        while i < migrations.len() {
            assert!(
                migrations[i - 1].version < migrations[i].version,
                "migration versions must strictly increase"
            );
            i += 1;
        }
        MigrationSet { domain, migrations }
    }
}

/// Builds a [`MigrationSet`] from `migrations/<name>.sql` files in the
/// calling crate.
///
/// ```ignore
/// pub const MIGRATIONS: simi_store::MigrationSet =
///     simi_store::migrations!("accounts", ["0001_users", "0002_sessions"]);
/// ```
#[macro_export]
macro_rules! migrations {
    ($domain:literal, [$($name:literal),* $(,)?]) => {{
        const MIGRATIONS: &[$crate::Migration] = &[$(
            $crate::Migration::new(
                $name,
                include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations/", $name, ".sql")),
            )
        ),*];
        $crate::MigrationSet::new($domain, MIGRATIONS)
    }};
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub domain: &'static str,
    pub name: &'static str,
}

pub(crate) fn apply(
    tx: &Transaction<'_>,
    sets: &[MigrationSet],
) -> Result<Vec<Applied>, StoreError> {
    for (i, set) in sets.iter().enumerate() {
        if sets[..i].iter().any(|other| other.domain == set.domain) {
            return Err(StoreError::DuplicateDomain { domain: set.domain });
        }
    }
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            domain TEXT NOT NULL,
            version INTEGER NOT NULL,
            name TEXT NOT NULL,
            applied_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
            PRIMARY KEY (domain, version)
        ) STRICT",
    )?;
    let mut applied = Vec::new();
    for set in sets {
        let pending = pending(tx, set)?;
        for migration in pending {
            tx.execute_batch(migration.sql)
                .map_err(|source| StoreError::MigrationFailed {
                    domain: set.domain,
                    name: migration.name,
                    source,
                })?;
            tx.execute(
                "INSERT INTO schema_migrations (domain, version, name) VALUES (?1, ?2, ?3)",
                (set.domain, migration.version, migration.name),
            )?;
            applied.push(Applied {
                domain: set.domain,
                name: migration.name,
            });
        }
    }
    Ok(applied)
}

/// The recorded versions must be a prefix of the set; the rest is pending.
fn pending<'s>(tx: &Transaction<'_>, set: &'s MigrationSet) -> Result<&'s [Migration], StoreError> {
    let mut statement =
        tx.prepare("SELECT version FROM schema_migrations WHERE domain = ?1 ORDER BY version")?;
    let recorded = statement
        .query_map([set.domain], |row| row.get::<_, u32>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for (i, &version) in recorded.iter().enumerate() {
        if set.migrations.get(i).map(|m| m.version) != Some(version) {
            return Err(StoreError::MigrationHistoryMismatch {
                domain: set.domain,
                version,
            });
        }
    }
    Ok(&set.migrations[recorded.len()..])
}
