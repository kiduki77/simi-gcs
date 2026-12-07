//! Wire rule versions (`dxsky_common/contract_versions.py`, old GCS `contract_compatibility.py`). The
//! agent reports the version of each rule it speaks in the `contracts` block of
//! `GET /api/v1/capabilities`. The GCS refuses a push or deploy when a rule it depends on is outside the
//! range it reads, and proceeds with an unknown verdict when the block is missing (an older agent).

use std::collections::BTreeMap;

use serde_json::Value;

/// One wire rule with a version number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Contract {
    ConfigSchema,
    DigestRule,
    Detection,
    Sortie,
    ErrorEnvelope,
    AiDeploy,
    ModelPackage,
}

/// The versions of one rule this GCS reads: `oldest..=current`, where `current` is what it writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContractVersion {
    pub current: u32,
    pub oldest: u32,
}

impl ContractVersion {
    pub fn accepts(self, version: i64) -> bool {
        i64::from(self.oldest) <= version && version <= i64::from(self.current)
    }
}

impl Contract {
    pub const ALL: [Self; 7] = [
        Self::ConfigSchema,
        Self::DigestRule,
        Self::Detection,
        Self::Sortie,
        Self::ErrorEnvelope,
        Self::AiDeploy,
        Self::ModelPackage,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::ConfigSchema => "config_schema",
            Self::DigestRule => "digest_rule",
            Self::Detection => "detection",
            Self::Sortie => "sortie",
            Self::ErrorEnvelope => "error_envelope",
            Self::AiDeploy => "ai_deploy",
            Self::ModelPackage => "model_package",
        }
    }

    /// Versions 2 to 6 of the config schema only added optional sections and fields, so a document
    /// without them is valid at every version. Sortie 2 added fields and UUID ids, so version 1
    /// listings still read.
    pub fn version(self) -> ContractVersion {
        let (current, oldest) = match self {
            Self::ConfigSchema => (6, 1),
            Self::Sortie => (2, 1),
            Self::DigestRule
            | Self::Detection
            | Self::ErrorEnvelope
            | Self::AiDeploy
            | Self::ModelPackage => (1, 1),
        };
        ContractVersion { current, oldest }
    }
}

/// The rules a config push depends on.
pub const PUSH_CONTRACTS: [Contract; 3] = [
    Contract::ConfigSchema,
    Contract::DigestRule,
    Contract::ErrorEnvelope,
];

/// The rules an AI model deploy depends on.
pub const AI_DEPLOY_CONTRACTS: [Contract; 3] = [
    Contract::ErrorEnvelope,
    Contract::AiDeploy,
    Contract::ModelPackage,
];

/// A config section a vehicle reads only from some schema version on. The GCS leaves it out of pushes
/// to older vehicles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feature {
    MavlinkSigning,
    AiTaskRegions,
    CameraProfile,
    VideoRecord,
}

impl Feature {
    pub fn floor(self) -> (Contract, u32) {
        let minimum = match self {
            Self::MavlinkSigning => 2,
            Self::AiTaskRegions => 3,
            Self::CameraProfile => 5,
            Self::VideoRecord => 6,
        };
        (Contract::ConfigSchema, minimum)
    }
}

/// The `contracts` block an agent reported. Names this GCS does not know are kept, so the block reads
/// back as reported.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReportedContracts(BTreeMap<String, i64>);

impl ReportedContracts {
    /// `None` when the capabilities have no `contracts` object (an agent older than the block).
    /// Values that are not integers are dropped.
    pub fn from_capabilities(capabilities: &Value) -> Option<Self> {
        let block = capabilities.get("contracts")?.as_object()?;
        Some(Self(
            block
                .iter()
                .filter_map(|(name, value)| Some((name.clone(), value.as_i64()?)))
                .collect(),
        ))
    }

    pub fn get(&self, contract: Contract) -> Option<i64> {
        self.0.get(contract.name()).copied()
    }

    /// `None` when the vehicle did not report the schema the feature depends on. A vehicle newer than
    /// this GCS is `Some(false)`: its schema is not one this GCS writes.
    pub fn supports(&self, feature: Feature) -> Option<bool> {
        let (contract, minimum) = feature.floor();
        let version = self.get(contract)?;
        Some(version >= i64::from(minimum) && contract.version().accepts(version))
    }
}

impl FromIterator<(String, i64)> for ReportedContracts {
    fn from_iter<I: IntoIterator<Item = (String, i64)>>(iter: I) -> Self {
        Self(iter.into_iter().collect())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContractVerdict {
    Compatible,
    /// No block, or the block lacks a needed rule. Not a refusal: older agents keep working.
    Unknown,
    /// Rules the vehicle reported outside this GCS's range, as `(rule, vehicle version)`.
    Mismatch(Vec<(Contract, i64)>),
}

/// Judges the rules one operation depends on against what the vehicle reported.
pub fn verdict(reported: Option<&ReportedContracts>, needed: &[Contract]) -> ContractVerdict {
    let Some(reported) = reported else {
        return ContractVerdict::Unknown;
    };
    let mismatched: Vec<(Contract, i64)> = needed
        .iter()
        .filter_map(|&contract| Some((contract, reported.get(contract)?)))
        .filter(|&(contract, version)| !contract.version().accepts(version))
        .collect();
    if !mismatched.is_empty() {
        ContractVerdict::Mismatch(mismatched)
    } else if needed
        .iter()
        .any(|&contract| reported.get(contract).is_none())
    {
        ContractVerdict::Unknown
    } else {
        ContractVerdict::Compatible
    }
}
