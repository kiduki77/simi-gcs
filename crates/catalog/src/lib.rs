//! The parts catalog as the GCS holds it: read only, seeded from the
//! catalog files shipped in the binary, and later grown by snapshot files
//! Studio exports (G5-02).
//!
//! The binary applies [`MIGRATIONS`], builds one [`Catalog`], calls
//! [`Catalog::seed_shipped`] before serving, nests [`Catalog::routes`]
//! under `/api/catalog/v1`, and hands the [`Catalog`] to other contexts as
//! their [`CatalogRead`].
//!
//! The shipped files are the old GCS's catalog (`assets/*.json`, catalog
//! format 1, and `assets/photos/`), copied unchanged. A part's id is its
//! catalog key with `/` written as `__`. Seeding runs at every start and
//! writes only what differs from the tables: a new part gets revision 1, a
//! changed entry the next revision, a changed photo replaces the old one.
//! Revisions are never rewritten or deleted.

mod bundle;
mod db;
mod error;
mod routes;

use catalog_api::{
    CatalogFuture, CatalogRead, CatalogUnavailable, PartDetail, PartKind, PartRef, PartSummary,
};
use simi_store::{Durability, MigrationSet, Store};

pub use bundle::BundleError;
pub use error::{CatalogError, SeedError};

mod shipped {
    include!(concat!(env!("OUT_DIR"), "/embedded.rs"));
}

/// The `catalog_parts` and `catalog_photos` tables.
pub const MIGRATIONS: MigrationSet = simi_store::migrations!("catalog", ["0001_catalog"]);

/// What one seeding run wrote.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SeedSummary {
    pub added: usize,
    pub revised: usize,
    pub unchanged: usize,
    pub photos_written: usize,
}

/// Cheap to clone.
#[derive(Clone)]
pub struct Catalog {
    store: Store,
}

impl Catalog {
    /// `store` must have [`MIGRATIONS`] applied.
    pub fn new(store: Store) -> Catalog {
        Catalog { store }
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
                db::seed(tx, &parts).map_err(SeedError::from)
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

#[cfg(test)]
mod tests {
    use catalog_api::PartId;

    use super::*;

    const SONY: &str = "sony__ilx-lr1-sel35f28z";

    async fn seeded() -> (Catalog, tempfile::TempDir) {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store.migrate(&[MIGRATIONS]).await.unwrap();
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

    #[tokio::test]
    async fn a_changed_photo_replaces_the_old_one() {
        let (catalog, _dir) = seeded().await;
        let other = shipped::EMBEDDED
            .iter()
            .find(|(name, _)| *name == "photos/siyi__a8-mini.webp")
            .unwrap()
            .1;
        let changed = shipped_with("photos/sony__ilx-lr1-sel35f28z.webp", |_| other.to_vec());
        let summary = catalog.seed(changed).await.unwrap();
        assert_eq!((summary.photos_written, summary.unchanged), (1, 168));
        let id = PartId::parse(SONY).unwrap();
        let photo = catalog
            .store
            .read(move |conn| db::photo(conn, &id))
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
