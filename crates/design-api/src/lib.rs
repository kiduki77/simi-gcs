//! `VehicleDesign`, the vehicle design Simi Studio writes and the GCS links to a registered
//! vehicle, and `.simidesign`, the file that carries one. `FORMAT.md` in this crate is the
//! format's reference; Studio and the GCS both read and write it through these types.
//!
//! A design is immutable. Studio names it by its spec and the spec's revision
//! ([`VehicleDesign::id`], [`VehicleDesign::revision`]), and the file's digest names its
//! content, so a [`VehicleDesignRef`] kept with a vehicle always resolves to the same values.

mod design;
mod file;
mod proposal;

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use utoipa::ToSchema;

pub use catalog_api::{ContentHash, PartEntry, PartId, PartKind, PartRef};
pub use design::{
    Airframe, BodyPosition, BomLine, CodeVersion, DesignSummary, Environment, Inertia,
    MAX_DESIGN_NAME_CHARS, MAX_PARTS, MAX_STATIONS, MultirotorLayout, OperatingPoint,
    ParamBaseline, ParamName, Rotor, Spin, Station, VehicleDesign,
};
pub use file::{
    DESIGN_FORMAT, DESIGN_VERSION, DesignError, DesignFile, DesignProblem, MAX_DESIGN_BYTES,
    MAX_DESIGN_VALUES, read_design, verify,
};
pub use proposal::{
    MAX_PROPOSAL_BYTES, MAX_PROPOSAL_ITEMS, PROPOSAL_FORMAT, PROPOSAL_VERSION, ParamProposal,
    ProposalFirmware, ProposalInvalid, ProposalItem, read_proposal,
};

/// Which design, at which revision, with which content. `content_hash` is the file's
/// `digest`, the [`ContentHash`] of everything in the file but the digest.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
pub struct VehicleDesignRef {
    pub id: DesignId,
    pub revision: u32,
    #[serde(serialize_with = "hash_text", deserialize_with = "hash_from_text")]
    #[schema(value_type = String, pattern = "^[0-9a-f]{64}$")]
    pub content_hash: ContentHash,
}

fn hash_text<S: Serializer>(hash: &ContentHash, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(hash)
}

fn hash_from_text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<ContentHash, D::Error> {
    let text = String::deserialize(deserializer)?;
    text.parse()
        .map_err(|_| serde::de::Error::custom("not 64 lowercase hex digits"))
}

/// 1 to `max` characters of `a-z`, `0-9`, `-`, and `_`, starting with a letter or digit: the
/// rule [`catalog_api::PartId`] has, so ids fit one URL path segment.
fn is_slug(text: &str, max: usize) -> bool {
    let mut chars = text.chars();
    text.len() <= max
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// Studio's spec id. Every revision of one spec has the same id.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema)]
#[serde(try_from = "String", into = "String")]
#[schema(value_type = String, pattern = "^[a-z0-9][a-z0-9_-]{0,99}$", example = "x500-survey")]
pub struct DesignId(String);

impl DesignId {
    pub const MAX_CHARS: usize = 100;

    pub fn parse(text: &str) -> Result<DesignId, InvalidId> {
        is_slug(text, Self::MAX_CHARS)
            .then(|| DesignId(text.to_owned()))
            .ok_or(InvalidId)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Where on the airframe a payload mounts, such as `primary`. Mount records name it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema)]
#[serde(try_from = "String", into = "String")]
#[schema(value_type = String, pattern = "^[a-z0-9][a-z0-9_-]{0,31}$", example = "primary")]
pub struct StationId(String);

impl StationId {
    pub const MAX_CHARS: usize = 32;

    pub fn parse(text: &str) -> Result<StationId, InvalidId> {
        is_slug(text, Self::MAX_CHARS)
            .then(|| StationId(text.to_owned()))
            .ok_or(InvalidId)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

macro_rules! string_newtype {
    ($name:ident) => {
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl TryFrom<String> for $name {
            type Error = InvalidId;

            fn try_from(text: String) -> Result<$name, InvalidId> {
                $name::parse(&text)
            }
        }

        impl From<$name> for String {
            fn from(id: $name) -> String {
                id.0
            }
        }
    };
}

string_newtype!(DesignId);
string_newtype!(StationId);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("an id is lowercase a-z, 0-9, '-' and '_', starting with a letter or digit")]
pub struct InvalidId;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_take_one_path_segment_of_lowercase_ascii() {
        assert!(DesignId::parse("6f1c2a9e-0d4b-4c1e-9a77-2b0f5c3d8e11").is_ok());
        assert!(StationId::parse("primary").is_ok());
        for invalid in ["", "Primary", "a/b", "-a", "a b"] {
            assert_eq!(DesignId::parse(invalid), Err(InvalidId), "{invalid}");
            assert_eq!(StationId::parse(invalid), Err(InvalidId), "{invalid}");
        }
        assert!(StationId::parse(&"a".repeat(32)).is_ok());
        assert!(StationId::parse(&"a".repeat(33)).is_err());
    }
}
