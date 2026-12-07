use std::io;
use std::path::Path;

use rusqlite::Connection;

use crate::StoreError;

/// Writes a consistent, compacted copy of the database to `dest`, which must
/// not exist yet. Runs on a reader connection, so writes keep flowing.
pub(crate) fn vacuum_into(conn: &Connection, dest: &Path) -> Result<(), StoreError> {
    let dest = dest.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "snapshot path is not valid UTF-8",
        )
    })?;
    conn.execute("VACUUM INTO ?1", [dest])?;
    Ok(())
}
