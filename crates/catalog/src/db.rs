use catalog_api::{PartDetail, PartEntry, PartId, PartKind, PartPhoto, PartRef, PartSummary};
use simi_store::rusqlite::{self, Connection, OptionalExtension, params};

use crate::error::CatalogError;

/// Who writes a revision, which decides when it is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    /// Seeding from the binary. Content any revision already has is not
    /// written again, and nothing is written over an imported latest
    /// revision: an admin import wins over shipped data.
    Shipped,
    /// An admin import. A snapshot states each part's current content, so
    /// only the latest revision counts as already having it.
    Imported,
}

impl Origin {
    fn as_str(self) -> &'static str {
        match self {
            Origin::Shipped => "shipped",
            Origin::Imported => "imported",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    Added(PartRef),
    Revised(PartRef),
    Unchanged,
    /// Shipped content no revision has, not written because the latest
    /// revision was imported.
    Held,
}

#[derive(Debug)]
pub(crate) enum PutError {
    /// A part keeps its kind across revisions.
    KindChanged(PartId),
    Sql(rusqlite::Error),
}

impl From<rusqlite::Error> for PutError {
    fn from(error: rusqlite::Error) -> Self {
        PutError::Sql(error)
    }
}

/// Writes `entry` as the part's next revision unless `origin`'s rule
/// finds it already stored or holds it back. `photo` is the photo
/// `entry.photo_sha256` names. Only a difference is written, so running it
/// again, or after a crash, ends in the same rows.
pub(crate) fn put_revision(
    tx: &Connection,
    entry: &PartEntry,
    photo: Option<&PartPhoto>,
    origin: Origin,
) -> Result<Outcome, PutError> {
    let id = entry.id.as_str();
    let (text, hash) = entry.canonical();
    let hash = hash.to_string();
    let latest: Option<(u32, String, String, String)> = tx
        .prepare_cached(
            "SELECT revision, kind, entry_sha256, origin FROM catalog_parts WHERE id = ?1
             ORDER BY revision DESC LIMIT 1",
        )?
        .query_row([id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .optional()?;
    let revision = match latest {
        None => 1,
        Some((_, kind, _, _)) if kind != entry.kind.as_str() => {
            return Err(PutError::KindChanged(entry.id.clone()));
        }
        Some((_, _, latest_hash, _)) if latest_hash == hash => return Ok(Outcome::Unchanged),
        Some((revision, _, _, latest_origin)) => {
            if origin == Origin::Shipped {
                let known: bool = tx
                    .prepare_cached(
                        "SELECT EXISTS (SELECT 1 FROM catalog_parts
                         WHERE id = ?1 AND entry_sha256 = ?2)",
                    )?
                    .query_row(params![id, hash], |row| row.get(0))?;
                if known {
                    return Ok(Outcome::Unchanged);
                }
                if latest_origin == Origin::Imported.as_str() {
                    return Ok(Outcome::Held);
                }
            }
            revision + 1
        }
    };
    if let Some(photo) = photo {
        tx.prepare_cached(
            "INSERT INTO catalog_photos (sha256, content_type, bytes) VALUES (?1, ?2, ?3)
             ON CONFLICT (sha256) DO NOTHING",
        )?
        .execute(params![
            photo.sha256.to_string(),
            photo.content_type,
            photo.bytes
        ])?;
    }
    tx.prepare_cached(
        "INSERT INTO catalog_parts (id, revision, kind, entry, entry_sha256, photo_sha256, origin)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?
    .execute(params![
        id,
        revision,
        entry.kind.as_str(),
        text,
        hash,
        entry.photo_sha256.map(|sha| sha.to_string()),
        origin.as_str()
    ])?;
    let part = PartRef {
        id: entry.id.clone(),
        revision,
    };
    Ok(if revision == 1 {
        Outcome::Added(part)
    } else {
        Outcome::Revised(part)
    })
}

/// Records the parts the running binary ships, replacing the last
/// seeding's list.
pub(crate) fn replace_shipped<'a>(
    tx: &Connection,
    entries: impl IntoIterator<Item = &'a PartEntry>,
) -> rusqlite::Result<()> {
    tx.execute("DELETE FROM catalog_shipped", [])?;
    let mut insert =
        tx.prepare_cached("INSERT INTO catalog_shipped (id, entry_sha256) VALUES (?1, ?2)")?;
    for entry in entries {
        insert.execute(params![entry.id.as_str(), entry.canonical().1.to_string()])?;
    }
    Ok(())
}

/// Whether part `p.id` has a shipped update held back: the binary ships
/// content that no revision of the part has. Seeding writes such content
/// unless the latest revision was imported, so only that case is left.
const SHIPPED_UPDATE_AVAILABLE: &str = "EXISTS (SELECT 1 FROM catalog_shipped s
     WHERE s.id = p.id AND NOT EXISTS (SELECT 1 FROM catalog_parts q
         WHERE q.id = s.id AND q.entry_sha256 = s.entry_sha256))";

pub(crate) fn latest_parts(
    conn: &Connection,
    kind: Option<PartKind>,
) -> Result<Vec<PartSummary>, CatalogError> {
    let mut statement = conn.prepare(&format!(
        "SELECT p.id, p.revision, p.entry, {SHIPPED_UPDATE_AVAILABLE} FROM catalog_parts p
         WHERE p.revision = (SELECT MAX(revision) FROM catalog_parts WHERE id = p.id)
           AND (?1 IS NULL OR p.kind = ?1)"
    ))?;
    let rows = statement.query_map([kind.map(PartKind::as_str)], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, u32>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, bool>(3)?,
        ))
    })?;
    let mut parts = Vec::new();
    for row in rows {
        let (id, revision, entry, shipped_update) = row?;
        let part = stored_ref(&id, revision)?;
        let summary = stored_entry(&entry)
            .and_then(|entry| entry.summary(part, shipped_update))
            .map_err(|reason| damaged(&id, revision, &reason))?;
        parts.push(summary);
    }
    parts.sort_by(|a, b| {
        (&a.vendor, &a.model_name, &a.part.id).cmp(&(&b.vendor, &b.model_name, &b.part.id))
    });
    Ok(parts)
}

/// `revision` `None` is the latest.
pub(crate) fn part(
    conn: &Connection,
    id: &PartId,
    revision: Option<u32>,
) -> Result<Option<PartDetail>, CatalogError> {
    let found: Option<(u32, String, bool)> = conn
        .query_row(
            &format!(
                "SELECT p.revision, p.entry, {SHIPPED_UPDATE_AVAILABLE} FROM catalog_parts p
                 WHERE p.id = ?1 AND (?2 IS NULL OR p.revision = ?2)
                 ORDER BY p.revision DESC LIMIT 1"
            ),
            params![id.as_str(), revision],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((revision, entry, shipped_update)) = found else {
        return Ok(None);
    };
    let part = PartRef {
        id: id.clone(),
        revision,
    };
    stored_entry(&entry)
        .and_then(|entry| entry.detail(part, shipped_update))
        .map(Some)
        .map_err(|reason| damaged(id.as_str(), revision, &reason))
}

pub(crate) struct StoredPhoto {
    pub(crate) content_type: String,
    pub(crate) sha256: String,
    pub(crate) bytes: Vec<u8>,
}

pub(crate) enum PhotoLookup {
    NoPart,
    NoPhoto,
    Found(StoredPhoto),
}

/// The photo of the part at `revision`, `None` being the latest.
pub(crate) fn photo(
    conn: &Connection,
    id: &PartId,
    revision: Option<u32>,
) -> Result<PhotoLookup, CatalogError> {
    let found: Option<Option<String>> = conn
        .query_row(
            "SELECT photo_sha256 FROM catalog_parts
             WHERE id = ?1 AND (?2 IS NULL OR revision = ?2)
             ORDER BY revision DESC LIMIT 1",
            params![id.as_str(), revision],
            |row| row.get(0),
        )
        .optional()?;
    let sha256 = match found {
        None => return Ok(PhotoLookup::NoPart),
        Some(None) => return Ok(PhotoLookup::NoPhoto),
        Some(Some(sha256)) => sha256,
    };
    let photo = conn.query_row(
        "SELECT content_type, sha256, bytes FROM catalog_photos WHERE sha256 = ?1",
        [&sha256],
        |row| {
            Ok(StoredPhoto {
                content_type: row.get(0)?,
                sha256: row.get(1)?,
                bytes: row.get(2)?,
            })
        },
    )?;
    Ok(PhotoLookup::Found(photo))
}

/// Seeding and importing wrote the entry after checking it, so only a
/// damaged database fails here.
fn stored_entry(entry: &str) -> Result<PartEntry, String> {
    serde_json::from_str(entry).map_err(|error| error.to_string())
}

fn stored_ref(id: &str, revision: u32) -> Result<PartRef, CatalogError> {
    let id = PartId::parse(id).map_err(|_| damaged(id, revision, "id is not a part id"))?;
    Ok(PartRef { id, revision })
}

fn damaged(id: &str, revision: u32, reason: &str) -> CatalogError {
    tracing::error!(id, revision, reason, "stored catalog part is unreadable");
    CatalogError::StorageUnavailable
}
