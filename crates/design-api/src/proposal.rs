//! `ParamProposal`: parameter values proposed for one vehicle design on one firmware. The GCS
//! shows a proposal beside the vehicle's values and writes only the rows an administrator picks,
//! and only to a vehicle linked to the proposal's design (spec FLT-36). `FORMAT.md` in this crate
//! is the format's reference.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use simi_wire::strict_text;
use utoipa::ToSchema;

use crate::{ParamName, VehicleDesignRef};

pub const PROPOSAL_FORMAT: &str = "simi-param-proposal";
pub const PROPOSAL_VERSION: u64 = 1;
/// The most rows one GCS parameter batch may change.
pub const MAX_PROPOSAL_ITEMS: usize = 256;
pub const MAX_PROPOSAL_BYTES: usize = 256 * 1024;
const MAX_REASON_CHARS: usize = 500;
const MAX_SOURCE_CHARS: usize = 100;
/// Every JSON value a full proposal can hold, with room to spare. A file of tiny values past it
/// would grow many times in memory before its shape is checked.
const MAX_PROPOSAL_VALUES: usize = 8 * MAX_PROPOSAL_ITEMS;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ParamProposal {
    pub format: String,
    pub version: u64,
    pub design: VehicleDesignRef,
    pub firmware: ProposalFirmware,
    pub items: Vec<ProposalItem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ProposalFirmware {
    Px4,
    Ardupilot,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ProposalItem {
    #[schema(value_type = String, pattern = "^[A-Z0-9_]{1,16}$")]
    pub name: ParamName,
    pub value: f64,
    /// Why this value, 1 to 500 characters.
    pub reason: String,
    /// What produced the value, 1 to 100 characters.
    pub source: String,
}

/// What is wrong with a proposal, shown to the administrator verbatim.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{problem}")]
pub struct ProposalInvalid {
    pub problem: String,
}

/// Reads a proposal file and checks everything a file can get wrong: its size, strict JSON with no
/// duplicate key, `format` and `version`, the shape with no unknown field, 1 to
/// [`MAX_PROPOSAL_ITEMS`] items each naming a different parameter with a finite value, and the
/// length of each reason and source.
pub fn read_proposal(bytes: &[u8]) -> Result<ParamProposal, ProposalInvalid> {
    if bytes.len() > MAX_PROPOSAL_BYTES {
        return Err(invalid(format!(
            "the file is over {MAX_PROPOSAL_BYTES} bytes"
        )));
    }
    let object = strict_text::parse_object_capped(bytes, MAX_PROPOSAL_VALUES)
        .map_err(|error| invalid(format!("not a strict JSON object: {error}")))?;
    if object.get("format").and_then(serde_json::Value::as_str) != Some(PROPOSAL_FORMAT) {
        return Err(invalid(format!("not a {PROPOSAL_FORMAT} file")));
    }
    if object.get("version").and_then(serde_json::Value::as_u64) != Some(PROPOSAL_VERSION) {
        return Err(invalid(format!("version is not {PROPOSAL_VERSION}")));
    }
    let proposal: ParamProposal = serde_json::from_value(serde_json::Value::Object(object))
        .map_err(|error| invalid(error.to_string()))?;
    if !(1..=MAX_PROPOSAL_ITEMS).contains(&proposal.items.len()) {
        return Err(invalid(format!(
            "a proposal has 1 to {MAX_PROPOSAL_ITEMS} items, not {}",
            proposal.items.len()
        )));
    }
    let mut names = BTreeSet::new();
    for item in &proposal.items {
        let name = item.name.as_str();
        if !names.insert(name) {
            return Err(invalid(format!("{name} is proposed twice")));
        }
        if !item.value.is_finite() {
            return Err(invalid(format!("{name} has no finite value")));
        }
        if !(1..=MAX_REASON_CHARS).contains(&item.reason.chars().count()) {
            return Err(invalid(format!(
                "{name}: a reason is 1 to {MAX_REASON_CHARS} characters"
            )));
        }
        if !(1..=MAX_SOURCE_CHARS).contains(&item.source.chars().count()) {
            return Err(invalid(format!(
                "{name}: a source is 1 to {MAX_SOURCE_CHARS} characters"
            )));
        }
    }
    Ok(proposal)
}

fn invalid(problem: String) -> ProposalInvalid {
    ProposalInvalid { problem }
}
