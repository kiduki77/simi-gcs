use catalog_api::{PartDetail, PartId, PartKind, PartRef, PartSummary};
use simi_store::rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::SeedSummary;
use crate::bundle::{Entry, ShippedPart};
use crate::error::CatalogError;

/// Brings the tables up to `parts`: a new id gets revision 1, an entry
/// that differs from the latest revision gets the next one, and a photo
/// whose bytes differ replaces the old. Only the difference is written, so
/// running it again, or after a crash, ends in the same rows.
pub(crate) fn seed(
    tx: &Transaction<'_>,
    parts: &[ShippedPart<'_>],
) -> simi_store::rusqlite::Result<SeedSummary> {
    let mut summary = SeedSummary::default();
    let mut latest = tx.prepare(
        "SELECT revision, entry_sha256 FROM catalog_parts WHERE id = ?1
         ORDER BY revision DESC LIMIT 1",
    )?;
    let mut insert = tx.prepare(
        "INSERT INTO catalog_parts (id, revision, kind, entry, entry_sha256)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    let mut photo_sha = tx.prepare("SELECT sha256 FROM catalog_photos WHERE part_id = ?1")?;
    let mut put_photo = tx.prepare(
        "INSERT INTO catalog_photos (part_id, content_type, sha256, bytes) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (part_id) DO UPDATE SET
             content_type = excluded.content_type, sha256 = excluded.sha256, bytes = excluded.bytes",
    )?;
    for part in parts {
        let id = part.id.as_str();
        let found: Option<(u32, String)> = latest
            .query_row([id], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        let revision = match found {
            Some((_, sha)) if sha == part.entry_sha256 => {
                summary.unchanged += 1;
                None
            }
            Some((revision, _)) => {
                summary.revised += 1;
                Some(revision + 1)
            }
            None => {
                summary.added += 1;
                Some(1)
            }
        };
        if let Some(revision) = revision {
            insert.execute(params![
                id,
                revision,
                part.kind.as_str(),
                part.entry,
                part.entry_sha256
            ])?;
        }
        if let Some(photo) = &part.photo {
            let stored: Option<String> = photo_sha.query_row([id], |row| row.get(0)).optional()?;
            if stored.as_deref() != Some(photo.sha256.as_str()) {
                put_photo.execute(params![id, photo.content_type, photo.sha256, photo.bytes])?;
                summary.photos_written += 1;
            }
        }
    }
    Ok(summary)
}

pub(crate) fn latest_parts(
    conn: &Connection,
    kind: Option<PartKind>,
) -> Result<Vec<PartSummary>, CatalogError> {
    let mut statement = conn.prepare(
        "SELECT p.id, p.revision, p.entry, ph.part_id IS NOT NULL
         FROM catalog_parts p LEFT JOIN catalog_photos ph ON ph.part_id = p.id
         WHERE p.revision = (SELECT MAX(revision) FROM catalog_parts WHERE id = p.id)
           AND (?1 IS NULL OR p.kind = ?1)",
    )?;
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
        let (id, revision, entry, has_photo) = row?;
        let part = stored_ref(&id, revision)?;
        let summary = Entry::from_stored(&entry)
            .and_then(|entry| entry.summary(part, has_photo))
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
            "SELECT p.revision, p.entry,
                    EXISTS (SELECT 1 FROM catalog_photos WHERE part_id = p.id)
             FROM catalog_parts p
             WHERE p.id = ?1 AND (?2 IS NULL OR p.revision = ?2)
             ORDER BY p.revision DESC LIMIT 1",
            params![id.as_str(), revision],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((revision, entry, has_photo)) = found else {
        return Ok(None);
    };
    let part = PartRef {
        id: id.clone(),
        revision,
    };
    Entry::from_stored(&entry)
        .and_then(|entry| entry.detail(part, has_photo))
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

pub(crate) fn photo(conn: &Connection, id: &PartId) -> Result<PhotoLookup, CatalogError> {
    let photo = conn
        .query_row(
            "SELECT content_type, sha256, bytes FROM catalog_photos WHERE part_id = ?1",
            [id.as_str()],
            |row| {
                Ok(StoredPhoto {
                    content_type: row.get(0)?,
                    sha256: row.get(1)?,
                    bytes: row.get(2)?,
                })
            },
        )
        .optional()?;
    if let Some(photo) = photo {
        return Ok(PhotoLookup::Found(photo));
    }
    let part_exists: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM catalog_parts WHERE id = ?1)",
        [id.as_str()],
        |row| row.get(0),
    )?;
    Ok(if part_exists {
        PhotoLookup::NoPhoto
    } else {
        PhotoLookup::NoPart
    })
}

fn stored_ref(id: &str, revision: u32) -> Result<PartRef, CatalogError> {
    let id = PartId::parse(id).map_err(|_| damaged(id, revision, "id is not a part id"))?;
    Ok(PartRef { id, revision })
}

fn damaged(id: &str, revision: u32, reason: &str) -> CatalogError {
    tracing::error!(id, revision, reason, "stored catalog part is unreadable");
    CatalogError::StorageUnavailable
}
