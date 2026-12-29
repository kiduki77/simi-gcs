//! Mission progress in the operator's item numbers (spec OPS-27): the vehicle's MISSION_CURRENT
//! and MISSION_ITEM_REACHED read against the upload record this GCS holds for it.

use std::collections::BTreeMap;

use ops_api::{MissionCurrent, MissionProgress, Sysid, UploadId};
use simi_mavlink::{Firmware, Profile};

/// What this GCS's upload records say a vehicle holds now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldMission {
    NoUpload,
    Unknown,
    /// `items` is the record's logical item count, home excluded.
    Upload {
        id: UploadId,
        firmware: Firmware,
        items: u16,
    },
}

/// A sysid missing from the book reads as [`HeldMission::Unknown`].
pub type HeldMissions = BTreeMap<Sysid, HeldMission>;

/// The progress `current` and the last reached wire seq show against `held`, for a vehicle of
/// `profile`.
pub fn progress(
    profile: Profile,
    current: &MissionCurrent,
    held: &HeldMission,
    reached_seq: Option<u16>,
) -> MissionProgress {
    let _ = (profile, current, held, reached_seq);
    todo!("G4-16")
}
