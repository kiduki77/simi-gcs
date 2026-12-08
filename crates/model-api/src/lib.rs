//! Model packages: the `.dxmodel` format, its checks, and ONNX inspection.
//! Simi GCS registers models with it and Simi Studio builds them with it.
//!
//! The acceptance rules are the drone's (`dxsky_ai/manifest.py`,
//! `dxsky_ai/package.py`) and the old GCS's (`model_registry/`), word for
//! word: a refusal carries the same `stage` and `reason`.
//!
//! - [`package`] reads a `.dxmodel` zip and checks every entry before it
//!   unpacks the model. [`verify_package`] runs every step.
//! - [`manifest`] parses `manifest.json` v1 and `labels.txt`.
//! - [`onnx`] reads a model's opset, inputs, and outputs without running it,
//!   and checks them against a manifest.

pub mod adapters;
mod archive;
pub mod manifest;
pub mod onnx;
pub mod package;
mod pystr;

use serde::{Deserialize, Serialize};

pub use manifest::{Adapter, ModelManifest};
pub use onnx::{
    Dim, INSPECTION_MEMORY_BYTES, OnnxInspection, TensorInfo, inspect_onnx, inspect_onnx_path,
};
pub use package::{ExtractedPackage, SignatureState, VerifiedPackage, verify_package};

/// Which step refused a package. The screen says from it whether to rebuild
/// the zip, fix the manifest, or export the ONNX again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Format,
    Package,
    Manifest,
    Labels,
    Onnx,
    Signature,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Stage::Format => "format",
            Stage::Package => "package",
            Stage::Manifest => "manifest",
            Stage::Labels => "labels",
            Stage::Onnx => "onnx",
            Stage::Signature => "signature",
        }
    }
}

/// A package or model this format does not accept. `reason` is a snake case
/// code shared with the old GCS and the drone, such as `path_escape`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rejected {
    pub stage: Stage,
    pub reason: String,
}

impl Rejected {
    pub(crate) fn new(stage: Stage, reason: &str) -> Rejected {
        Rejected {
            stage,
            reason: reason.to_owned(),
        }
    }
}

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} refused: {}", self.stage.as_str(), self.reason)
    }
}

impl std::error::Error for Rejected {}
