//! `ParamProposal`: parameter values proposed for one vehicle design on one firmware. The GCS
//! shows a proposal beside the vehicle's values and writes only the rows an administrator picks,
//! and only to a vehicle linked to the proposal's design (spec FLT-36). `FORMAT.md` in this crate
//! is the format's reference.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::{ParamName, VehicleDesignRef};

pub const PROPOSAL_FORMAT: &str = "simi-param-proposal";
pub const PROPOSAL_VERSION: u64 = 1;
/// The most rows one GCS parameter batch may change.
pub const MAX_PROPOSAL_ITEMS: usize = 256;
pub const MAX_PROPOSAL_BYTES: usize = 256 * 1024;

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

/// Reads a proposal file and checks everything a file can get wrong.
pub fn read_proposal(bytes: &[u8]) -> Result<ParamProposal, ProposalInvalid> {
    let _ = bytes;
    todo!("G5-18: read_proposal")
}
