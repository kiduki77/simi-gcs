//! Mission files (spec MIS-21): Simi JSON v1, which is a `MissionPlan` document as is, and the
//! QGroundControl `.plan`. An imported file is untrusted: it is size-bounded before it is read,
//! parsed into types here, and every refusal is a [`ImportError`].

use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

use crate::plan::MissionPlan;
use crate::qgc::{self, NotImported, QgcError, QgcPlanFile};

/// The largest file import reads. A full 750-item `.plan` is about 300 kB.
pub const MAX_IMPORT_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FileFormat {
    /// A Simi `MissionPlan` version 1, as the library stores it. Studio World runs it as is.
    Simi,
    /// A QGroundControl `.plan` for one vehicle.
    Qgc,
}

/// An exported file: a Simi plan, or a QGC `.plan` for one lane.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(untagged)]
pub enum MissionFile {
    Simi(MissionPlan),
    Qgc(QgcPlanFile),
}

#[derive(Debug, Clone, PartialEq)]
pub enum ImportError {
    TooLarge,
    NotJson {
        line: usize,
        column: usize,
    },
    /// A Simi file that is not a version 1 plan. `detail` is for a person, not a code.
    PlanInvalid {
        detail: String,
    },
    /// A QGC file names no mission, so the import must.
    NameRequired,
    Qgc(QgcError),
}

/// A file read into a plan.
#[derive(Debug, Clone, PartialEq)]
pub struct ReadFile {
    pub plan: MissionPlan,
    pub not_imported: NotImported,
}

/// Reads `bytes` as `format`. `name`, when given, names the mission instead of the file's own.
pub fn read(
    format: FileFormat,
    bytes: &[u8],
    name: Option<String>,
) -> Result<ReadFile, ImportError> {
    if bytes.len() > MAX_IMPORT_BYTES {
        return Err(ImportError::TooLarge);
    }
    let json: Value = serde_json::from_slice(bytes).map_err(|error| ImportError::NotJson {
        line: error.line(),
        column: error.column(),
    })?;
    match format {
        FileFormat::Simi => {
            let mut plan =
                MissionPlan::deserialize(&json).map_err(|error| ImportError::PlanInvalid {
                    detail: error.to_string(),
                })?;
            if let Some(name) = name {
                plan.name = name;
            }
            Ok(ReadFile {
                plan,
                not_imported: NotImported::default(),
            })
        }
        FileFormat::Qgc => {
            let name = name.ok_or(ImportError::NameRequired)?;
            let read = qgc::import(&json, name).map_err(ImportError::Qgc)?;
            Ok(ReadFile {
                plan: read.plan,
                not_imported: read.not_imported,
            })
        }
    }
}
