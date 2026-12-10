//! The firmware tables (design 4.11): `(firmware, names the list has, choice)` to one row per
//! parameter name. Bit rows of one name are merged, so no two fields own one bit.

use std::collections::BTreeSet;

use ops_api::ParamName;
use serde::{Deserialize, Serialize};
use simi_mavlink::{Firmware, ParamValue};
use utoipa::ToSchema;

use super::{LinkLossChoice, ParamIndex, PortError, ReadSet, SafetyError};
use crate::plan::SafetyProfile;

/// The field of the profile, or the always-on RC row, a row serves.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SafetyField {
    RtlAlt,
    GcsLinkLoss,
    RcLoss,
    Battery,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Wanted {
    Value(f64),
    /// The bits of `mask` become those of `set`; every other bit stays the vehicle's.
    Bits { mask: u32, set: u32 },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParamWrite {
    pub name: ParamName,
    pub wanted: Wanted,
    pub fields: BTreeSet<SafetyField>,
}

/// The rows to write for `profile` and `choice` on the vehicle whose list is `index` and whose
/// values are `read`.
pub fn rows(
    _index: &ParamIndex,
    _read: &ReadSet,
    _profile: &SafetyProfile,
    _choice: LinkLossChoice,
) -> Result<Vec<ParamWrite>, SafetyError> {
    todo!()
}

/// Every name the table may write or read on `firmware`, across the releases it supports.
pub fn table_names(_firmware: Firmware) -> &'static [&'static str] {
    todo!()
}

/// How one row of a write call ended.
#[derive(Debug, Clone, PartialEq)]
pub enum RowOutcome {
    Unchanged(ParamValue),
    Written {
        previous: ParamValue,
        read: ParamValue,
        sends: u8,
    },
    Rejected {
        previous: ParamValue,
        read: ParamValue,
    },
    Unknown {
        previous: ParamValue,
    },
    Refused(PortError),
    NotAttempted,
}
