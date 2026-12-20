//! Mission and fence transfers with one vehicle, as other areas see them. `ops-link` runs them
//! over the MAVLink mission protocol; each holds the vehicle's mission slot (spec A-17).

use simi_mavlink::mavlink::dialects::ardupilotmega::{MISSION_ITEM_INT_DATA, MavMissionResult};
use simi_mavlink::{CodecError, FencePolygon};

use crate::link::{BoxFuture, LinkUnavailable};
use crate::vehicle::Sysid;

/// What the vehicle holds after a failed transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Onboard {
    /// Nothing that changes the vehicle's items was sent.
    Untouched,
    /// An upload or clear began. The vehicle may hold its old items, part of the new ones, or
    /// none; read them back before relying on them.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MissionError {
    /// No link may carry the transfer, or the one it began on stopped carrying it.
    LinkUnavailable {
        reason: LinkUnavailable,
        onboard: Onboard,
    },
    /// Another mission or fence transfer with this vehicle is running (`mission_busy`).
    Busy,
    /// The items cannot be encoded for this vehicle. Nothing was sent.
    Codec(CodecError),
    /// The vehicle stopped answering.
    NoResponse { onboard: Onboard },
    /// The vehicle refused the transfer.
    Rejected {
        result: MavMissionResult,
        onboard: Onboard,
    },
    /// The vehicle reported the upload accepted before it asked for every item.
    IncompleteAck { onboard: Onboard },
}

impl MissionError {
    pub fn onboard(&self) -> Onboard {
        match *self {
            Self::LinkUnavailable { onboard, .. }
            | Self::NoResponse { onboard }
            | Self::Rejected { onboard, .. }
            | Self::IncompleteAck { onboard } => onboard,
            Self::Busy | Self::Codec(_) => Onboard::Untouched,
        }
    }
}

/// What a download read: the items as the vehicle sent them, and those items decoded. A decode
/// failure does not fail the download (spec A-24).
#[derive(Debug, Clone, PartialEq)]
pub struct Downloaded<T> {
    pub wire: Vec<MISSION_ITEM_INT_DATA>,
    pub decoded: Result<T, CodecError>,
}

/// Fence transfers and the mission's current item. Callers that change what a vehicle holds
/// decide about [`crate::ArmedGuard`] first; this trait only moves items.
pub trait MissionTransfer: Send + Sync {
    /// Replaces the vehicle's fence with `polygons`. The firmware gate for missions applies
    /// (spec A-24), and a set the codec refuses is never sent.
    fn upload_fence(
        &self,
        sysid: Sysid,
        polygons: Vec<FencePolygon>,
    ) -> BoxFuture<'_, Result<(), MissionError>>;

    fn download_fence(
        &self,
        sysid: Sysid,
    ) -> BoxFuture<'_, Result<Downloaded<Vec<FencePolygon>>, MissionError>>;

    fn clear_fence(&self, sysid: Sysid) -> BoxFuture<'_, Result<(), MissionError>>;

    /// One MISSION_SET_CURRENT for item `seq`, sent while holding the vehicle's mission slot.
    /// `Ok` once it is queued: the message has no ACK, so MISSION_CURRENT tells whether the
    /// vehicle took it.
    fn set_mission_current(
        &self,
        sysid: Sysid,
        seq: u16,
    ) -> BoxFuture<'_, Result<(), MissionError>>;
}
