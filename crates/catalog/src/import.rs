//! Importing a `.simicatalog` snapshot (G5-02). All or nothing: the file
//! is checked whole before the store sees it, and every revision it adds
//! commits in one transaction with its audit row.

use catalog_api::{CatalogSnapshot, PartRef};
use serde::{Deserialize, Serialize};
use simi_http::{Actor, EventKind};
use simi_store::Durability;
use utoipa::ToSchema;

use crate::db::{self, Origin, Outcome, PutError};
use crate::{Catalog, CatalogError};

pub(crate) const IMPORT: EventKind = EventKind::setting("catalog.snapshot.import");

/// What one import wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SnapshotImport {
    /// The snapshot's digest, 64 lowercase hex digits.
    pub digest: String,
    /// Parts the catalog did not have, each at revision 1.
    pub added: Vec<PartRef>,
    /// Parts whose content differed from their latest revision, each at
    /// its new revision. Earlier revisions are untouched.
    pub revised: Vec<PartRef>,
    /// Parts whose latest revision already had this content.
    pub unchanged: u32,
}

impl Catalog {
    /// Adds a revision for every part of `snapshot` whose content differs
    /// from the catalog's latest, and audits the import as `actor`, all in
    /// one transaction. `file_bytes` is the size of the file it came from.
    pub async fn import(
        &self,
        actor: &Actor,
        snapshot: CatalogSnapshot,
        file_bytes: usize,
    ) -> Result<SnapshotImport, CatalogError> {
        let actor = actor.clone();
        let summary = self
            .store
            .write(Durability::Critical, move |tx| {
                let mut summary = SnapshotImport {
                    digest: snapshot.digest().to_string(),
                    added: Vec::new(),
                    revised: Vec::new(),
                    unchanged: 0,
                };
                for entry in snapshot.parts() {
                    let photo = entry.photo_sha256.and_then(|sha| snapshot.photo(&sha));
                    match db::put_revision(tx, entry, photo, Origin::Imported) {
                        Ok(Outcome::Added(part)) => summary.added.push(part),
                        Ok(Outcome::Revised(part)) => summary.revised.push(part),
                        Ok(Outcome::Unchanged) => summary.unchanged += 1,
                        Ok(Outcome::Held) => unreachable!("only seeding holds a revision back"),
                        Err(PutError::KindChanged(id)) => {
                            return Err(CatalogError::PartKindChanged(id));
                        }
                        Err(PutError::Sql(error)) => return Err(error.into()),
                    }
                }
                simi_http::record_audit(
                    tx,
                    &actor,
                    IMPORT,
                    &format!("snapshots/{}", summary.digest),
                    &serde_json::json!({
                        "digest": summary.digest,
                        "file_bytes": file_bytes,
                        "parts": snapshot.parts().len(),
                        "photos": snapshot.photo_count(),
                        "added": summary.added.len(),
                        "revised": summary.revised.len(),
                        "unchanged": summary.unchanged,
                    }),
                )?;
                Ok(summary)
            })
            .await?;
        tracing::info!(
            digest = summary.digest,
            added = summary.added.len(),
            revised = summary.revised.len(),
            unchanged = summary.unchanged,
            "catalog snapshot imported"
        );
        Ok(summary)
    }
}
