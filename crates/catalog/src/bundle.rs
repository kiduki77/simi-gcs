//! The catalog files shipped in the binary: `*.json` in catalog format 1
//! (one file per maker family) and the photos their entries name. The
//! format is the old GCS's, kept so the files copy over unchanged. Each
//! entry becomes a [`PartEntry`] whose id is its catalog key with `/`
//! written as `__`.

use catalog_api::{PartEntry, PartId, PartKind, PartPhoto};
use serde::Deserialize;
use serde_json::{Map, Value};

const CATALOG_FORMAT: u32 = 1;

/// One shipped part, checked and ready to seed.
pub(crate) struct ShippedPart {
    pub(crate) entry: PartEntry,
    pub(crate) photo: Option<PartPhoto>,
}

#[derive(Debug, thiserror::Error)]
#[error("{place}: {reason}")]
pub struct BundleError {
    place: String,
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogFile {
    catalog_format: u32,
    parts: Vec<Entry>,
}

/// One part as a catalog file writes it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    catalog_key: String,
    kind: PartKind,
    vendor: String,
    model_name: String,
    source_urls: Vec<String>,
    #[serde(default)]
    note: Option<String>,
    /// A path relative to the catalog folder, such as `photos/x.webp`.
    #[serde(default)]
    photo: Option<String>,
    items: Map<String, Value>,
}

fn is_key_word(word: &str) -> bool {
    !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Checks every catalog file in `files` (path relative to the catalog
/// folder, contents) and returns its parts in file order. Any broken entry,
/// missing photo, or repeated id fails the whole bundle: it ships in the
/// binary, so a test catches it before a release does.
pub(crate) fn parse(files: &[(&str, &[u8])]) -> Result<Vec<ShippedPart>, BundleError> {
    let mut parts: Vec<ShippedPart> = Vec::new();
    for (name, bytes) in files.iter().filter(|(name, _)| name.ends_with(".json")) {
        let fail = |reason: String| BundleError {
            place: (*name).to_owned(),
            reason,
        };
        let file: CatalogFile =
            serde_json::from_slice(bytes).map_err(|error| fail(error.to_string()))?;
        if file.catalog_format != CATALOG_FORMAT {
            return Err(fail(format!(
                "catalog_format is {}, expected {CATALOG_FORMAT}",
                file.catalog_format
            )));
        }
        for (index, entry) in file.parts.into_iter().enumerate() {
            let Entry {
                catalog_key,
                kind,
                vendor,
                model_name,
                source_urls,
                note,
                photo: photo_path,
                items,
            } = entry;
            let fail = |reason: String| BundleError {
                place: format!("{name}[{index}]"),
                reason: format!("{catalog_key}: {reason}"),
            };
            let mut halves = catalog_key.split('/');
            let key_ok = matches!(
                (halves.next(), halves.next(), halves.next()),
                (Some(vendor), Some(model), None) if is_key_word(vendor) && is_key_word(model)
            );
            if !key_ok {
                return Err(fail(
                    "catalog_key is not <vendor>/<model> in a-z, 0-9 and '-'".to_owned(),
                ));
            }
            let id = PartId::parse(&catalog_key.replace('/', "__"))
                .map_err(|error| fail(error.to_string()))?;
            if parts.iter().any(|part| part.entry.id == id) {
                return Err(fail(format!("part {id} appears twice")));
            }
            let photo = match &photo_path {
                None => None,
                Some(path) => Some(photo(files, path).map_err(&fail)?),
            };
            let shipped = PartEntry {
                id,
                kind,
                vendor,
                model_name,
                source_urls,
                note,
                items,
                photo_sha256: photo.as_ref().map(|photo| photo.sha256),
            };
            shipped
                .check()
                .map_err(|problem| fail(problem.to_string()))?;
            parts.push(ShippedPart {
                entry: shipped,
                photo,
            });
        }
    }
    Ok(parts)
}

fn photo(files: &[(&str, &[u8])], path: &str) -> Result<PartPhoto, String> {
    let (_, bytes) = files
        .iter()
        .find(|(name, _)| *name == path)
        .ok_or_else(|| format!("photo {path} is not in the bundle"))?;
    PartPhoto::new(bytes.to_vec()).ok_or_else(|| format!("photo {path} is not webp, png, or jpeg"))
}
