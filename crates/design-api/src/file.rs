//! `.simidesign`: one JSON object `{ format, version, design, digest }`, where `digest` is the
//! [`ContentHash`] of the object without `digest`. [`read_design`] checks everything a file can
//! get wrong before anyone reads the design.

use catalog_api::{PartProblem, PartRef};
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value};
use simi_wire::{ContentHash, StrictJsonError, canonical_json, strict_text};

use crate::{StationId, VehicleDesign, VehicleDesignRef};

pub const DESIGN_FORMAT: &str = "simi-vehicle-design";
pub const DESIGN_VERSION: u64 = 1;
pub const MAX_DESIGN_BYTES: usize = 4 * 1024 * 1024;
/// JSON values in the file, counting every scalar, array, and object. The shipped catalog's
/// largest part, a motor with its thrust table, has 1 048, so `MAX_PARTS` such parts take
/// 67 000 and the rest of a design a few hundred.
pub const MAX_DESIGN_VALUES: usize = 200_000;

/// A design whose file checked out, with the reference that names it.
#[derive(Debug, Clone, PartialEq)]
pub struct DesignFile {
    design: VehicleDesign,
    reference: VehicleDesignRef,
}

/// The object a file holds, `digest` aside.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    format: String,
    version: u64,
    design: VehicleDesign,
}

impl Body {
    fn of(design: VehicleDesign) -> Body {
        Body {
            format: DESIGN_FORMAT.to_owned(),
            version: DESIGN_VERSION,
            design,
        }
    }
}

fn digest_of(body: &Body) -> Result<ContentHash, DesignError> {
    // NaN and infinities are the only values without a canonical form, and `check` refuses
    // them wherever a design holds a float.
    ContentHash::of(body).map_err(|error| DesignError::Unreadable(error.to_string()))
}

/// `-0.0` and `0.0` read as the same float but write differently, so a design that computes a
/// zero both ways would have two digests.
fn is_negative_zero(number: &Number) -> bool {
    number.is_f64()
        && number
            .as_f64()
            .is_some_and(|float| float == 0.0 && float.is_sign_negative())
}

fn has_negative_zero(value: &Value) -> bool {
    match value {
        Value::Number(number) => is_negative_zero(number),
        Value::Array(items) => items.iter().any(has_negative_zero),
        Value::Object(object) => object.values().any(has_negative_zero),
        _ => false,
    }
}

fn zero_negative_zeros(value: &mut Value) {
    match value {
        Value::Number(number) if is_negative_zero(number) => *value = Value::from(0.0),
        Value::Array(items) => items.iter_mut().for_each(zero_negative_zeros),
        Value::Object(object) => object.values_mut().for_each(zero_negative_zeros),
        _ => {}
    }
}

impl DesignFile {
    /// The file a writer such as Studio means to export. Every `-0.0` becomes `0.0`.
    pub fn new(design: VehicleDesign) -> Result<DesignFile, DesignError> {
        let mut body = serde_json::to_value(Body::of(design))
            .map_err(|error| DesignError::Unreadable(error.to_string()))?;
        zero_negative_zeros(&mut body);
        let body: Body = serde_json::from_value(body)
            .map_err(|error| DesignError::Unreadable(error.to_string()))?;
        body.design.check().map_err(DesignError::Invalid)?;
        let content_hash = digest_of(&body)?;
        Ok(DesignFile {
            reference: VehicleDesignRef {
                id: body.design.id.clone(),
                revision: body.design.revision,
                content_hash,
            },
            design: body.design,
        })
    }

    /// Canonical JSON, so one design always writes the same bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut body = serde_json::to_value(Body::of(self.design.clone()))
            .expect("a checked design serializes");
        body["digest"] = Value::String(self.reference.content_hash.to_string());
        canonical_json(&body)
            .expect("a checked design has a canonical form")
            .into_bytes()
    }

    pub fn design(&self) -> &VehicleDesign {
        &self.design
    }

    pub fn reference(&self) -> &VehicleDesignRef {
        &self.reference
    }
}

/// Checks, in this order, the size, strict JSON, `format` and `version`, the digest against
/// the content, that no float is `-0.0`, the shape, that the file is the canonical form of its
/// design, and the design's own rules. Nothing is trusted before the digest matches.
pub fn read_design(bytes: &[u8]) -> Result<DesignFile, DesignError> {
    if bytes.len() > MAX_DESIGN_BYTES {
        return Err(DesignError::TooLarge);
    }
    let mut object = strict_text::parse_object_capped(bytes, MAX_DESIGN_VALUES).map_err(
        |error| match error {
            StrictJsonError::TooManyValues(_) => DesignError::TooManyValues,
            error => DesignError::Unreadable(error.to_string()),
        },
    )?;
    if object.get("format").and_then(Value::as_str) != Some(DESIGN_FORMAT) {
        return Err(DesignError::NotADesign);
    }
    match object.get("version").and_then(Value::as_u64) {
        Some(DESIGN_VERSION) => {}
        Some(version) => return Err(DesignError::UnsupportedVersion(version)),
        None => {
            return Err(DesignError::Unreadable(
                "version is not an integer".to_owned(),
            ));
        }
    }
    let digest = match object.remove("digest") {
        Some(Value::String(text)) => text.parse::<ContentHash>().map_err(|_| {
            DesignError::Unreadable("digest is not 64 lowercase hex digits".to_owned())
        })?,
        _ => return Err(DesignError::Unreadable("digest is missing".to_owned())),
    };
    let body = Value::Object(object);
    let computed =
        ContentHash::of_value(&body).map_err(|error| DesignError::Unreadable(error.to_string()))?;
    if computed != digest {
        return Err(DesignError::DigestMismatch);
    }
    if has_negative_zero(&body) {
        return Err(DesignError::NotCanonical);
    }
    let body: Body =
        serde_json::from_value(body).map_err(|error| DesignError::Unreadable(error.to_string()))?;
    // An integer where the type has a float, or a null left out, reads fine but writes back
    // differently, and then the design would have two digests.
    if digest_of(&body)? != digest {
        return Err(DesignError::NotCanonical);
    }
    body.design.check().map_err(DesignError::Invalid)?;
    Ok(DesignFile {
        reference: VehicleDesignRef {
            id: body.design.id.clone(),
            revision: body.design.revision,
            content_hash: digest,
        },
        design: body.design,
    })
}

/// [`read_design`], and the file must be the one `expected` names.
pub fn verify(bytes: &[u8], expected: &VehicleDesignRef) -> Result<DesignFile, DesignError> {
    let file = read_design(bytes)?;
    if file.reference != *expected {
        return Err(DesignError::ReferenceMismatch);
    }
    Ok(file)
}

/// Why a design file is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DesignError {
    #[error("design file is over {MAX_DESIGN_BYTES} bytes")]
    TooLarge,
    #[error("not a {DESIGN_FORMAT} file")]
    NotADesign,
    #[error("design version {0} is not {DESIGN_VERSION}")]
    UnsupportedVersion(u64),
    /// Not strict JSON, or a field missing, unknown, or of the wrong type.
    #[error("design file is unreadable: {0}")]
    Unreadable(String),
    #[error("design file has over {MAX_DESIGN_VALUES} JSON values")]
    TooManyValues,
    #[error("design digest does not match its content")]
    DigestMismatch,
    /// The content reads as a design but is not the form the design writes, such as `2` for
    /// the float `2.0`, `-0.0` for `0.0`, or a `null` left out.
    #[error("design file is not the canonical form of its design")]
    NotCanonical,
    #[error("design is invalid: {0}")]
    Invalid(DesignProblem),
    /// The file is a valid design, not the one asked for.
    #[error("design file is not the design referenced")]
    ReferenceMismatch,
}

impl DesignError {
    /// The snake case name an error envelope carries.
    pub fn code(&self) -> &'static str {
        match self {
            DesignError::TooLarge => "too_large",
            DesignError::NotADesign => "not_a_design",
            DesignError::UnsupportedVersion(_) => "unsupported_version",
            DesignError::Unreadable(_) => "unreadable",
            DesignError::TooManyValues => "too_many_values",
            DesignError::DigestMismatch => "digest_mismatch",
            DesignError::NotCanonical => "not_canonical",
            DesignError::Invalid(problem) => problem.code(),
            DesignError::ReferenceMismatch => "reference_mismatch",
        }
    }
}

/// A rule of `FORMAT.md` the design breaks.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DesignProblem {
    #[error("revision is 0")]
    Revision,
    #[error("name is empty, over 100 characters, or has control characters")]
    Name,
    #[error("summary has a mass, current, time, or moment of inertia out of range")]
    Summary,
    #[error("over {} part lines", crate::MAX_PARTS)]
    TooManyParts,
    #[error("part {}@{}: entry id differs or revision is 0", .0.id, .0.revision)]
    PartRef(PartRef),
    #[error("part {}@{}: quantity is 0", .0.id, .0.revision)]
    PartQuantity(PartRef),
    #[error("part {}@{}: {}", .0.id, .0.revision, .1)]
    PartInvalid(PartRef, PartProblem),
    #[error("part {}@{}: listed twice", .0.id, .0.revision)]
    PartDuplicate(PartRef),
    #[error("part {}@{}: not in parts", .0.id, .0.revision)]
    PartMissing(PartRef),
    #[error("part {}@{}: the wrong kind for where it is used", .0.id, .0.revision)]
    PartKind(PartRef),
    #[error("{found} rotors where the airframe has {expected}")]
    RotorCount { expected: usize, found: usize },
    #[error("rotor {0}: a constant or hover value is not positive")]
    Rotor(usize),
    #[error("over {} stations", crate::MAX_STATIONS)]
    TooManyStations,
    #[error("station {0}: listed twice")]
    StationDuplicate(StationId),
    #[error("station {0}: label is empty, over 100 characters, or has control characters")]
    StationLabel(StationId),
    #[error("value {0}: not {{ value, basis }} with a known basis")]
    Value(String),
    #[error("environment_baseline has a value that is not positive")]
    Environment,
    #[error("code needs a crate_version and a 40 digit git_sha")]
    Code,
    #[error("catalog is not 64 lowercase hex digits")]
    Catalog,
}

impl DesignProblem {
    pub fn code(&self) -> &'static str {
        match self {
            DesignProblem::Revision => "revision",
            DesignProblem::Name => "name",
            DesignProblem::Summary => "summary",
            DesignProblem::TooManyParts => "too_many_parts",
            DesignProblem::PartRef(_) => "part_ref",
            DesignProblem::PartQuantity(_) => "part_quantity",
            DesignProblem::PartInvalid(..) => "part_invalid",
            DesignProblem::PartDuplicate(_) => "part_duplicate",
            DesignProblem::PartMissing(_) => "part_missing",
            DesignProblem::PartKind(_) => "part_kind",
            DesignProblem::RotorCount { .. } => "rotor_count",
            DesignProblem::Rotor(_) => "rotor",
            DesignProblem::TooManyStations => "too_many_stations",
            DesignProblem::StationDuplicate(_) => "station_duplicate",
            DesignProblem::StationLabel(_) => "station_label",
            DesignProblem::Value(_) => "value",
            DesignProblem::Environment => "environment",
            DesignProblem::Code => "code",
            DesignProblem::Catalog => "catalog",
        }
    }

    /// Where in the design: a part as `id@revision`, a station id, a value name, or a rotor
    /// index.
    pub fn at(&self) -> Option<String> {
        match self {
            DesignProblem::PartRef(part)
            | DesignProblem::PartQuantity(part)
            | DesignProblem::PartInvalid(part, _)
            | DesignProblem::PartDuplicate(part)
            | DesignProblem::PartMissing(part)
            | DesignProblem::PartKind(part) => Some(format!("{}@{}", part.id, part.revision)),
            DesignProblem::StationDuplicate(station) | DesignProblem::StationLabel(station) => {
                Some(station.to_string())
            }
            DesignProblem::Value(name) => Some(name.clone()),
            DesignProblem::Rotor(index) => Some(index.to_string()),
            _ => None,
        }
    }
}
