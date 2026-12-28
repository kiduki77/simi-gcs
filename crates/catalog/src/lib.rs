//! The parts catalog as the GCS holds it: read only, seeded from the
//! catalog files shipped in the binary, and grown by the `.simicatalog`
//! snapshot files Studio exports.
//!
//! The binary applies [`MIGRATIONS`], builds one [`Catalog`], calls
//! [`Catalog::seed_shipped`] before serving, nests [`Catalog::routes`]
//! under `/api/catalog/v1`, and hands the [`Catalog`] to other contexts as
//! their [`CatalogRead`].
//!
//! The shipped files are the old GCS's catalog (`assets/*.json`, catalog
//! format 1, and `assets/photos/`), copied unchanged. A part's id is its
//! catalog key with `/` written as `__`. A revision is a [`PartEntry`],
//! its photo included, and revisions are never rewritten or deleted.
//!
//! Every revision records its origin, shipped or imported. Seeding runs at
//! every start and writes a shipped entry only when no revision of the part
//! has its content and the latest revision is shipped: a new part gets
//! revision 1, new content the next revision. An admin import wins over
//! shipped data, so a part whose latest revision was imported keeps it, and
//! the list marks it `shipped_update_available` when this binary ships
//! content no revision has. An import ([`Catalog::import`]) writes a part
//! whose content differs from its latest revision as the next revision.
//!
//! [`PartEntry`]: catalog_api::PartEntry

mod bundle;
mod db;
mod error;
mod import;
mod routes;

use std::sync::Arc;

use catalog_api::{
    CatalogFuture, CatalogRead, CatalogUnavailable, PartDetail, PartKind, PartRef, PartSummary,
};
use simi_store::{Durability, MigrationSet, Store};
use tokio::sync::Semaphore;

use crate::db::{Origin, Outcome, PutError};

pub use bundle::BundleError;
pub use error::{CatalogError, SeedError};
pub use import::SnapshotImport;

mod shipped {
    include!(concat!(env!("OUT_DIR"), "/embedded.rs"));
}

/// The `catalog_parts`, `catalog_photos`, and `catalog_shipped` tables.
pub const MIGRATIONS: MigrationSet =
    simi_store::migrations!("catalog", ["0001_catalog", "0002_revision_photos"]);

/// What one seeding run wrote.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SeedSummary {
    pub added: usize,
    pub revised: usize,
    pub unchanged: usize,
    /// Parts whose shipped content is new but whose latest revision was
    /// imported, so nothing was written.
    pub held: usize,
}

/// Cheap to clone.
#[derive(Clone)]
pub struct Catalog {
    store: Store,
    /// One permit: an import holds its file, parsed form, and photos in
    /// memory, so imports run one at a time.
    import_slot: Arc<Semaphore>,
}

impl Catalog {
    /// `store` must have [`MIGRATIONS`] applied.
    pub fn new(store: Store) -> Catalog {
        Catalog {
            store,
            import_slot: Arc::new(Semaphore::new(1)),
        }
    }

    /// Brings the tables up to the catalog shipped in this binary.
    pub async fn seed_shipped(&self) -> Result<SeedSummary, SeedError> {
        self.seed(shipped::EMBEDDED).await
    }

    async fn seed(
        &self,
        files: &'static [(&'static str, &'static [u8])],
    ) -> Result<SeedSummary, SeedError> {
        let parts = bundle::parse(files)?;
        let summary = self
            .store
            .write(Durability::Normal, move |tx| {
                let mut summary = SeedSummary::default();
                for part in &parts {
                    let photo = part.photo.as_ref();
                    match db::put_revision(tx, &part.entry, photo, Origin::Shipped) {
                        Ok(Outcome::Added(_)) => summary.added += 1,
                        Ok(Outcome::Revised(_)) => summary.revised += 1,
                        Ok(Outcome::Unchanged) => summary.unchanged += 1,
                        Ok(Outcome::Held) => {
                            summary.held += 1;
                            tracing::info!("shipped update available for {}", part.entry.id);
                        }
                        Err(PutError::KindChanged(id)) => return Err(SeedError::KindChanged(id)),
                        Err(PutError::Sql(error)) => return Err(error.into()),
                    }
                }
                db::replace_shipped(tx, parts.iter().map(|part| &part.entry))?;
                Ok(summary)
            })
            .await?;
        tracing::info!(?summary, "catalog seeded");
        Ok(summary)
    }
}

impl CatalogRead for Catalog {
    fn parts(
        &self,
        kind: Option<PartKind>,
    ) -> CatalogFuture<'_, Result<Vec<PartSummary>, CatalogUnavailable>> {
        Box::pin(async move {
            self.store
                .read(move |conn| db::latest_parts(conn, kind))
                .await
                .map_err(|_: CatalogError| CatalogUnavailable)
        })
    }

    fn resolve(
        &self,
        part: PartRef,
    ) -> CatalogFuture<'_, Result<Option<PartDetail>, CatalogUnavailable>> {
        Box::pin(async move {
            self.store
                .read(move |conn| db::part(conn, &part.id, Some(part.revision)))
                .await
                .map_err(|_: CatalogError| CatalogUnavailable)
        })
    }
}

/// Every error type of this crate with its `parity/error_semantics/table.tsv` claims.
pub fn error_situations() -> Vec<simi_http::ErrorSituations> {
    vec![simi_http::situations_of::<crate::error::CatalogError>()]
}

#[cfg(test)]
mod tests {
    use catalog_api::{CatalogSnapshot, PartEntry, PartId};
    use simi_http::{Actor, Role};

    use super::*;

    const SONY: &str = "sony__ilx-lr1-sel35f28z";

    async fn seeded() -> (Catalog, tempfile::TempDir) {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[simi_http::MIGRATIONS, MIGRATIONS])
            .await
            .unwrap();
        let catalog = Catalog::new(store);
        catalog.seed_shipped().await.unwrap();
        (catalog, dir)
    }

    /// The shipped files with `edit` applied to one file's bytes.
    fn shipped_with(
        name: &str,
        edit: impl FnOnce(&[u8]) -> Vec<u8>,
    ) -> &'static [(&'static str, &'static [u8])] {
        let mut edit = Some(edit);
        let files: Vec<(&'static str, &'static [u8])> = shipped::EMBEDDED
            .iter()
            .map(|&(file, bytes)| match edit.take_if(|_| file == name) {
                Some(edit) => (file, &*Vec::leak(edit(bytes))),
                None => (file, bytes),
            })
            .collect();
        Vec::leak(files)
    }

    fn sony_ref(revision: u32) -> PartRef {
        PartRef {
            id: PartId::parse(SONY).unwrap(),
            revision,
        }
    }

    #[tokio::test]
    async fn a_changed_entry_adds_a_revision_and_keeps_the_old_one() {
        let (catalog, _dir) = seeded().await;
        let changed = shipped_with("cameras_sony.json", |bytes| {
            String::from_utf8(bytes.to_vec())
                .unwrap()
                .replacen("\"value\": 0.0357", "\"value\": 0.0358", 1)
                .into_bytes()
        });
        let summary = catalog.seed(changed).await.unwrap();
        assert_eq!((summary.added, summary.revised), (0, 1));
        assert_eq!(summary.unchanged, 167);

        let width = |detail: Option<PartDetail>| {
            detail
                .unwrap()
                .summary
                .spec
                .camera()
                .unwrap()
                .sensor_width_m
        };
        assert_eq!(width(catalog.resolve(sony_ref(1)).await.unwrap()), 0.0357);
        assert_eq!(width(catalog.resolve(sony_ref(2)).await.unwrap()), 0.0358);
        assert_eq!(catalog.resolve(sony_ref(3)).await.unwrap(), None);
        let cameras = catalog.parts(Some(PartKind::Camera)).await.unwrap();
        let sony = cameras.iter().find(|part| part.part.id.as_str() == SONY);
        assert_eq!(sony.unwrap().part.revision, 2);

        let again = catalog.seed(changed).await.unwrap();
        assert_eq!((again.revised, again.unchanged), (0, 168));
    }

    /// The shipped files with the Sony camera's sensor width set to `width`.
    fn sony_width(width: &str) -> &'static [(&'static str, &'static [u8])] {
        let width = format!("\"value\": {width}");
        shipped_with("cameras_sony.json", move |bytes| {
            String::from_utf8(bytes.to_vec())
                .unwrap()
                .replacen("\"value\": 0.0357", &width, 1)
                .into_bytes()
        })
    }

    async fn sony_listed(catalog: &Catalog) -> PartSummary {
        let parts = catalog.parts(Some(PartKind::Camera)).await.unwrap();
        parts
            .into_iter()
            .find(|part| part.part.id.as_str() == SONY)
            .unwrap()
    }

    #[tokio::test]
    async fn an_imported_revision_wins_over_a_newer_binary() {
        let (catalog, _dir) = seeded().await;
        let shipped = catalog.resolve(sony_ref(1)).await.unwrap().unwrap();
        let mut items = shipped.items;
        items["sensor_width_m"]["value"] = 0.0359.into();
        let imported = PartEntry {
            id: shipped.summary.part.id,
            kind: PartKind::Camera,
            vendor: shipped.summary.vendor,
            model_name: shipped.summary.model_name,
            source_urls: shipped.source_urls,
            note: shipped.note,
            items,
            photo_sha256: None,
        };
        let admin = Actor::User {
            id: 1,
            username: "admin".to_owned(),
            role: Role::Admin,
        };
        let snapshot = CatalogSnapshot::new(vec![imported], Vec::new()).unwrap();
        catalog.import(&admin, snapshot, 0).await.unwrap();
        assert!(!sony_listed(&catalog).await.shipped_update_available);

        let newer = sony_width("0.0358");
        for _ in 0..2 {
            let summary = catalog.seed(newer).await.unwrap();
            assert_eq!(
                summary,
                SeedSummary {
                    added: 0,
                    revised: 0,
                    unchanged: 167,
                    held: 1,
                }
            );
            let sony = sony_listed(&catalog).await;
            assert_eq!(sony.part.revision, 2, "the imported revision stays latest");
            assert_eq!(sony.spec.camera().unwrap().sensor_width_m, 0.0359);
            assert!(sony.shipped_update_available);
            assert_eq!(catalog.resolve(sony_ref(3)).await.unwrap(), None);
        }

        let summary = catalog.seed_shipped().await.unwrap();
        assert_eq!((summary.unchanged, summary.held), (168, 0));
        assert!(
            !sony_listed(&catalog).await.shipped_update_available,
            "revision 1 already has what this binary ships"
        );
    }

    #[tokio::test]
    async fn a_changed_photo_adds_a_revision() {
        let (catalog, _dir) = seeded().await;
        let other = shipped::EMBEDDED
            .iter()
            .find(|(name, _)| *name == "photos/siyi__a8-mini.webp")
            .unwrap()
            .1;
        let changed = shipped_with("photos/sony__ilx-lr1-sel35f28z.webp", |_| other.to_vec());
        let summary = catalog.seed(changed).await.unwrap();
        assert_eq!((summary.revised, summary.unchanged), (1, 167));
        assert!(catalog.resolve(sony_ref(2)).await.unwrap().is_some());
        let id = PartId::parse(SONY).unwrap();
        let photo = catalog
            .store
            .read(move |conn| db::photo(conn, &id, None))
            .await
            .unwrap();
        let db::PhotoLookup::Found(photo) = photo else {
            panic!("the photo is gone");
        };
        assert_eq!(photo.bytes, other);
    }

    #[test]
    fn a_broken_entry_fails_the_bundle() {
        let broken = shipped_with("cameras_sony.json", |bytes| {
            String::from_utf8(bytes.to_vec())
                .unwrap()
                .replacen("\"shutter\": {", "\"shutter_kind\": {", 1)
                .into_bytes()
        });
        let error = bundle::parse(broken)
            .err()
            .expect("a camera without shutter");
        assert!(
            error.to_string().starts_with("cameras_sony.json[0]"),
            "{error}"
        );
    }
}
