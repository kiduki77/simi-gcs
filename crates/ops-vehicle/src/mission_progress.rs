//! Mission progress in the operator's item numbers (spec OPS-27): the vehicle's MISSION_CURRENT
//! and MISSION_ITEM_REACHED read against the upload record this GCS holds for it.

use std::collections::BTreeMap;

use ops_api::{
    ItemNumber, MissionCurrent, MissionProgress, MissionState, ProgressBasis, ProgressUnknown,
    Sysid, UploadId,
};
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
    MissionProgress {
        state: current.state,
        basis: basis(profile, current, held, reached_seq).unwrap_or_else(ProgressBasis::Unknown),
    }
}

fn basis(
    profile: Profile,
    current: &MissionCurrent,
    held: &HeldMission,
    reached_seq: Option<u16>,
) -> Result<ProgressBasis, ProgressUnknown> {
    let Profile::Resolved { firmware } = profile else {
        return Err(ProgressUnknown::FirmwareUnknown);
    };
    let (upload, recorded, items) = match *held {
        HeldMission::NoUpload => return Err(ProgressUnknown::NoRecord),
        HeldMission::Unknown => return Err(ProgressUnknown::RecordUnknown),
        HeldMission::Upload {
            id,
            firmware,
            items,
        } => (id, firmware, items),
    };
    if current.state == MissionState::NoMission {
        return Err(ProgressUnknown::CountMismatch);
    }
    if recorded != firmware {
        return Err(ProgressUnknown::FirmwareMismatch);
    }
    match current.total {
        None => return Err(ProgressUnknown::CountUnreported),
        Some(total) if total != items => return Err(ProgressUnknown::CountMismatch),
        Some(_) => {}
    }
    let current_item = item_number(firmware, current.seq, items)?;
    let reached_item = match reached_seq {
        Some(seq) => item_number(firmware, seq, items)?,
        None => None,
    };
    Ok(ProgressBasis::Upload {
        upload,
        total_items: items,
        current_item,
        reached_item,
    })
}

/// The record item a wire seq names. ArduPilot keeps home at seq 0 and numbers the items from 1;
/// PX4 numbers them from 0. A seq past the record's items is a mission the record does not
/// describe.
fn item_number(
    firmware: Firmware,
    seq: u16,
    items: u16,
) -> Result<Option<ItemNumber>, ProgressUnknown> {
    let number = match firmware {
        Firmware::ArduPilot => seq,
        Firmware::Px4 => seq.checked_add(1).ok_or(ProgressUnknown::CountMismatch)?,
    };
    if number > items {
        return Err(ProgressUnknown::CountMismatch);
    }
    Ok(ItemNumber::new(number))
}
