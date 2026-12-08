//! The catalog files shipped in the binary: `*.json` in catalog format 1
//! (one file per maker family) and the photos their entries name. The
//! format is the old GCS's, kept so the files copy over unchanged.

use catalog_api::{
    CameraSpec, GimbalAxis, GimbalProtocol, GimbalSpec, PartDetail, PartId, PartKind, PartRef,
    PartSpec, PartSummary,
};
use serde::Deserialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

const CATALOG_FORMAT: u32 = 1;
const MAX_NAME_CHARS: usize = 100;
const MAX_NOTE_CHARS: usize = 300;

/// One shipped part, checked and ready to seed.
pub(crate) struct ShippedPart<'a> {
    pub(crate) id: PartId,
    pub(crate) kind: PartKind,
    /// The entry as compact JSON with sorted keys, so the same entry
    /// always hashes the same whatever the file's key order or spacing.
    pub(crate) entry: String,
    pub(crate) entry_sha256: String,
    pub(crate) photo: Option<Photo<'a>>,
}

pub(crate) struct Photo<'a> {
    pub(crate) content_type: &'static str,
    pub(crate) sha256: String,
    pub(crate) bytes: &'a [u8],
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
    parts: Vec<Value>,
}

/// One part as a catalog file writes it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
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
    /// `{ value, basis, evidence? }` by item name.
    items: Map<String, Value>,
}

impl Entry {
    /// Reads an entry the store holds. Seeding wrote it after [`parse`]
    /// checked it, so only a damaged database fails here.
    pub(crate) fn from_stored(entry: &str) -> Result<Entry, String> {
        serde_json::from_str(entry).map_err(|error| error.to_string())
    }

    pub(crate) fn summary(&self, part: PartRef, has_photo: bool) -> Result<PartSummary, String> {
        Ok(PartSummary {
            part,
            vendor: self.vendor.clone(),
            model_name: self.model_name.clone(),
            spec: self.spec()?,
            has_photo,
        })
    }

    pub(crate) fn detail(self, part: PartRef, has_photo: bool) -> Result<PartDetail, String> {
        let summary = self.summary(part, has_photo)?;
        Ok(PartDetail {
            summary,
            source_urls: self.source_urls,
            note: self.note,
            items: self.items,
        })
    }

    fn spec(&self) -> Result<PartSpec, String> {
        let values = || {
            Value::Object(
                self.items
                    .iter()
                    .filter_map(|(name, item)| Some((name.clone(), item.get("value")?.clone())))
                    .collect(),
            )
        };
        let camera = || {
            serde_json::from_value::<CameraSpec>(values())
                .map_err(|error| format!("camera items: {error}"))
        };
        let gimbal = || {
            serde_json::from_value::<GimbalItems>(values())
                .map_err(|error| format!("gimbal items: {error}"))?
                .spec()
        };
        Ok(match self.kind {
            PartKind::Motor => PartSpec::Motor,
            PartKind::Propeller => PartSpec::Propeller,
            PartKind::Frame => PartSpec::Frame,
            PartKind::Battery => PartSpec::Battery,
            PartKind::Esc => PartSpec::Esc,
            PartKind::MiscPayload => PartSpec::MiscPayload,
            PartKind::Camera => PartSpec::Camera { camera: camera()? },
            PartKind::Gimbal => PartSpec::Gimbal { gimbal: gimbal()? },
            PartKind::GimbalCamera => PartSpec::GimbalCamera {
                camera: camera()?,
                gimbal: gimbal()?,
            },
        })
    }

    fn problem(&self) -> Option<String> {
        let mut halves = self.catalog_key.split('/');
        let key_ok = matches!(
            (halves.next(), halves.next(), halves.next()),
            (Some(vendor), Some(model), None) if is_key_word(vendor) && is_key_word(model)
        );
        if !key_ok {
            return Some("catalog_key is not <vendor>/<model> in a-z, 0-9 and '-'".to_owned());
        }
        for (field, value) in [("vendor", &self.vendor), ("model_name", &self.model_name)] {
            if value.trim().is_empty() || value.chars().count() > MAX_NAME_CHARS {
                return Some(format!(
                    "{field} is empty or over {MAX_NAME_CHARS} characters"
                ));
            }
        }
        if self.source_urls.is_empty()
            || !self.source_urls.iter().all(|url| {
                (url.starts_with("https://") || url.starts_with("http://"))
                    && !url.contains(char::is_whitespace)
            })
        {
            return Some("source_urls needs one or more http(s) addresses".to_owned());
        }
        if self
            .note
            .as_ref()
            .is_some_and(|note| note.chars().count() > MAX_NOTE_CHARS)
        {
            return Some(format!("note is over {MAX_NOTE_CHARS} characters"));
        }
        self.spec().err()
    }
}

fn is_key_word(word: &str) -> bool {
    !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// The gimbal items as the catalog file writes them, one flat name per
/// axis limit.
#[derive(Deserialize)]
struct GimbalItems {
    roll_min_rad: Option<f64>,
    roll_max_rad: Option<f64>,
    roll_max_rate_rad_s: Option<f64>,
    pitch_min_rad: Option<f64>,
    pitch_max_rad: Option<f64>,
    pitch_max_rate_rad_s: Option<f64>,
    yaw_min_rad: Option<f64>,
    yaw_max_rad: Option<f64>,
    yaw_max_rate_rad_s: Option<f64>,
    control_protocol: GimbalProtocol,
    stabilization_accuracy_rad: f64,
    max_payload_mass_kg: f64,
    power_idle_w: f64,
}

impl GimbalItems {
    fn spec(self) -> Result<GimbalSpec, String> {
        Ok(GimbalSpec {
            roll: axis(
                "roll",
                self.roll_min_rad,
                self.roll_max_rad,
                self.roll_max_rate_rad_s,
            )?,
            pitch: axis(
                "pitch",
                self.pitch_min_rad,
                self.pitch_max_rad,
                self.pitch_max_rate_rad_s,
            )?,
            yaw: axis(
                "yaw",
                self.yaw_min_rad,
                self.yaw_max_rad,
                self.yaw_max_rate_rad_s,
            )?,
            control_protocol: self.control_protocol,
            stabilization_accuracy_rad: self.stabilization_accuracy_rad,
            max_payload_mass_kg: self.max_payload_mass_kg,
            power_idle_w: self.power_idle_w,
        })
    }
}

fn axis(
    name: &str,
    min_rad: Option<f64>,
    max_rad: Option<f64>,
    max_rate_rad_s: Option<f64>,
) -> Result<Option<GimbalAxis>, String> {
    match (min_rad, max_rad, max_rate_rad_s) {
        (None, None, None) => Ok(None),
        (Some(min_rad), Some(max_rad), Some(max_rate_rad_s)) if min_rad <= max_rad => {
            Ok(Some(GimbalAxis {
                min_rad,
                max_rad,
                max_rate_rad_s,
            }))
        }
        _ => Err(format!(
            "{name} axis needs min, max and rate together, min not above max"
        )),
    }
}

/// Checks every catalog file in `files` (path relative to the catalog
/// folder, contents) and returns its parts in file order. Any broken entry,
/// missing photo, or repeated id fails the whole bundle: it ships in the
/// binary, so a test catches it before a release does.
pub(crate) fn parse<'a>(files: &[(&str, &'a [u8])]) -> Result<Vec<ShippedPart<'a>>, BundleError> {
    let mut parts: Vec<ShippedPart<'a>> = Vec::new();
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
        for (index, value) in file.parts.into_iter().enumerate() {
            let fail = |reason: String| BundleError {
                place: format!("{name}[{index}]"),
                reason,
            };
            let canonical = serde_json::to_string(&value).expect("a JSON value serializes");
            let entry: Entry =
                serde_json::from_value(value).map_err(|error| fail(error.to_string()))?;
            if let Some(reason) = entry.problem() {
                return Err(fail(format!("{}: {reason}", entry.catalog_key)));
            }
            let id = PartId::parse(&entry.catalog_key.replace('/', "__"))
                .map_err(|error| fail(error.to_string()))?;
            if parts.iter().any(|part| part.id == id) {
                return Err(fail(format!("part {id} appears twice")));
            }
            let photo = match &entry.photo {
                None => None,
                Some(path) => Some(photo(files, path).map_err(fail)?),
            };
            parts.push(ShippedPart {
                id,
                kind: entry.kind,
                entry_sha256: sha256_hex(canonical.as_bytes()),
                entry: canonical,
                photo,
            });
        }
    }
    Ok(parts)
}

fn photo<'a>(files: &[(&str, &'a [u8])], path: &str) -> Result<Photo<'a>, String> {
    let (_, bytes) = files
        .iter()
        .find(|(name, _)| *name == path)
        .ok_or_else(|| format!("photo {path} is not in the bundle"))?;
    let content_type =
        image_type(bytes).ok_or_else(|| format!("photo {path} is not webp, png, or jpeg"))?;
    Ok(Photo {
        content_type,
        sha256: sha256_hex(bytes),
        bytes,
    })
}

/// The type by content, never by file name.
fn image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else {
        None
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
