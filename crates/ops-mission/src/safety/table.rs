//! The judged-premise table (design 4.12): one typed table per firmware release. Every name that
//! changes the return altitude or path, the fence altitude cap, or a judged link, RC or battery
//! failsafe is written, compared, recorded, sealed after its stage, or exempt with a reason.

use ops_api::ParamName;
use simi_mavlink::{Firmware, FirmwareVersion};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Release {
    Copter45,
    Copter46,
    Copter47,
    Px4v118,
}

impl Release {
    pub const ALL: [Release; 4] = [
        Release::Copter45,
        Release::Copter46,
        Release::Copter47,
        Release::Px4v118,
    ];

    /// The table for `(major, minor)`. The patch is not looked at. `None` when there is none.
    pub fn of(_firmware: Firmware, _version: FirmwareVersion) -> Option<Release> {
        todo!("G4-22 Q1, Q2")
    }

    /// `"copter-4.5"`, `"copter-4.6"`, `"copter-4.7"` or `"px4-1.18"`.
    pub fn id(self) -> &'static str {
        todo!("G4-22 Q1")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Write,
    Premise,
    /// Read only, compared inside these bits.
    Bits(u32),
    FenceStage,
    RallyStage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum When {
    Always,
    Battery,
    BatteryInstance,
    GcsJudged,
    RcChannel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Missing {
    Refuse,
    Skip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Allow {
    Any,
    OneOf(&'static [i64]),
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableRow {
    pub name: ParamName,
    /// The spelling of a renamed name in another release, picked by which one the vehicle lists.
    pub pair: Option<ParamName>,
    pub kind: Kind,
    pub when: When,
    pub missing: Missing,
    pub allow: Allow,
}

/// The release's table with the `BATTn` (n = 2..9) and `RCn` rows spelled out.
pub fn table(_release: Release) -> Vec<TableRow> {
    todo!("G4-22 Q3")
}
