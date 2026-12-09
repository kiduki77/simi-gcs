//! Reshoot requests. A field GCS (G6-20) or Studio (S2-31) writes one and only G4-34 turns it into
//! a mission. This file holds the id for now, because world capture profiles (G4-33) refer to a
//! request before the request itself exists; G4-34 adds `ReshootRequest` and `parse` here.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

/// Chosen by whoever makes the request. Written as a lowercase hyphenated UUID.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, ToSchema,
)]
#[serde(transparent)]
#[schema(value_type = String, pattern = "^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$")]
pub struct ReshootRequestId(Uuid);

impl ReshootRequestId {
    pub fn from_uuid(uuid: Uuid) -> ReshootRequestId {
        ReshootRequestId(uuid)
    }

    pub fn as_uuid(&self) -> &Uuid {
        &self.0
    }
}

impl fmt::Display for ReshootRequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.hyphenated().fmt(f)
    }
}

impl FromStr for ReshootRequestId {
    type Err = uuid::Error;

    fn from_str(text: &str) -> Result<ReshootRequestId, uuid::Error> {
        Uuid::parse_str(text).map(ReshootRequestId)
    }
}
