//! Archive and delete.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::Model;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ModelArchiveResult {
    pub model: Model,
    pub changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelDeleted {
    pub sha256: String,
    /// The blob could not be removed now. The next start removes it.
    pub files_deferred: bool,
    /// Vehicles whose last report, older than 60 s, shows no slot with the model.
    pub stale_sysids: Vec<u8>,
    /// Registered vehicles with no paired companion.
    pub unpaired_sysids: Vec<u8>,
    /// Paired vehicles never observed that the admin named.
    pub acknowledged_sysids: Vec<u8>,
}
