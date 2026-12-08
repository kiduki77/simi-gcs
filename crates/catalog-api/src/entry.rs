//! One revision of one part as values: what a snapshot file carries and
//! what the catalog stores, whichever source the part came from.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use simi_wire::release::FileDigest;
use simi_wire::{ContentHash, canonical_json};

use crate::{
    CameraSpec, GimbalAxis, GimbalProtocol, GimbalSpec, PartDetail, PartId, PartKind, PartRef,
    PartSpec, PartSummary,
};

pub const MAX_NAME_CHARS: usize = 100;
pub const MAX_NOTE_CHARS: usize = 300;

/// A part's values at one revision. Two entries with equal fields are the
/// same revision content, so importing one the catalog already has as its
/// latest revision writes nothing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PartEntry {
    pub id: PartId,
    pub kind: PartKind,
    pub vendor: String,
    pub model_name: String,
    /// Where the values can be checked, the maker's page first.
    pub source_urls: Vec<String>,
    pub note: Option<String>,
    /// `{ value, basis, evidence? }` by item name. The spec items each kind
    /// needs are named by [`CameraSpec`] and the gimbal fields; any other
    /// name is kept as written.
    pub items: Map<String, Value>,
    pub photo_sha256: Option<PhotoSha256>,
}

impl PartEntry {
    /// Checks names, addresses, and note length, and derives the specs the
    /// kind needs from `items`.
    pub fn check(&self) -> Result<PartSpec, PartProblem> {
        for name in [&self.vendor, &self.model_name] {
            if name.trim().is_empty() || name.chars().count() > MAX_NAME_CHARS {
                return Err(PartProblem::Name);
            }
        }
        let url_ok = |url: &String| {
            (url.starts_with("https://") || url.starts_with("http://"))
                && !url.contains(char::is_whitespace)
        };
        if self.source_urls.is_empty() || !self.source_urls.iter().all(url_ok) {
            return Err(PartProblem::SourceUrls);
        }
        if self
            .note
            .as_ref()
            .is_some_and(|note| note.chars().count() > MAX_NOTE_CHARS)
        {
            return Err(PartProblem::Note);
        }
        self.spec().map_err(PartProblem::Specs)
    }

    /// Canonical JSON and its hash, the form the catalog stores and compares.
    pub fn canonical(&self) -> (String, ContentHash) {
        // Every field is a string, a string-keyed map, or a JSON number,
        // and a serde_json number is always finite.
        let text = canonical_json(self).expect("a part entry has a canonical form");
        let hash = ContentHash::of(self).expect("a part entry has a canonical form");
        (text, hash)
    }

    pub fn summary(
        &self,
        part: PartRef,
        shipped_update_available: bool,
    ) -> Result<PartSummary, String> {
        Ok(PartSummary {
            part,
            vendor: self.vendor.clone(),
            model_name: self.model_name.clone(),
            spec: self.spec()?,
            has_photo: self.photo_sha256.is_some(),
            shipped_update_available,
        })
    }

    pub fn detail(
        self,
        part: PartRef,
        shipped_update_available: bool,
    ) -> Result<PartDetail, String> {
        let summary = self.summary(part, shipped_update_available)?;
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
}

/// Why a [`PartEntry`] is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PartProblem {
    #[error("vendor or model_name is empty or over {MAX_NAME_CHARS} characters")]
    Name,
    #[error("source_urls needs one or more http(s) addresses")]
    SourceUrls,
    #[error("note is over {MAX_NOTE_CHARS} characters")]
    Note,
    /// The items do not give the specs the kind needs.
    #[error("{0}")]
    Specs(String),
}

impl PartProblem {
    /// The snake case name an error envelope carries.
    pub fn code(&self) -> &'static str {
        match self {
            PartProblem::Name => "name",
            PartProblem::SourceUrls => "source_urls",
            PartProblem::Note => "note",
            PartProblem::Specs(_) => "specs",
        }
    }
}

/// sha256 of a photo file's bytes, as 64 lowercase hex digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PhotoSha256(FileDigest);

impl PhotoSha256 {
    pub fn of(bytes: &[u8]) -> PhotoSha256 {
        PhotoSha256(FileDigest::of(bytes))
    }
}

impl fmt::Display for PhotoSha256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for PhotoSha256 {
    type Err = simi_wire::ParseDigestError;

    fn from_str(text: &str) -> Result<PhotoSha256, Self::Err> {
        text.parse().map(PhotoSha256)
    }
}

impl TryFrom<String> for PhotoSha256 {
    type Error = simi_wire::ParseDigestError;

    fn try_from(text: String) -> Result<PhotoSha256, Self::Error> {
        text.parse()
    }
}

impl From<PhotoSha256> for String {
    fn from(sha: PhotoSha256) -> String {
        sha.to_string()
    }
}

/// A part photo, its type read from its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartPhoto {
    pub sha256: PhotoSha256,
    pub content_type: &'static str,
    pub bytes: Vec<u8>,
}

impl PartPhoto {
    /// `None` when the bytes are not webp, png, or jpeg. The type comes
    /// from the content, never from a name.
    pub fn new(bytes: Vec<u8>) -> Option<PartPhoto> {
        let content_type =
            if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
                "image/webp"
            } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                "image/png"
            } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
                "image/jpeg"
            } else {
                return None;
            };
        Some(PartPhoto {
            sha256: PhotoSha256::of(&bytes),
            content_type,
            bytes,
        })
    }
}

/// The gimbal items as catalog files write them, one flat name per axis
/// limit.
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
