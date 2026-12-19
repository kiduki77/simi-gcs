//! What the server's own sequencers are waiting to do for a vehicle (spec OPS-09, FLT-11, A-5,
//! A-22). The vehicle snapshot carries it so every reader sees the same wait.

use crate::safety::UnverifiedKind;
use crate::time::Stamp;
use crate::vehicle::{Position, Sysid};

/// The waits of one vehicle. Each is `None` when that sequencer holds nothing for it.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Pending {
    pub land_here: Option<LandHereWait>,
    pub pad_order: Option<PadOrderWait>,
}

/// A land_here waits for the vehicle to arrive at `target`, then lands it (spec A-5).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LandHereWait {
    /// The point the vehicle was sent to, after any fence clamp.
    pub target: Position,
    /// The wait gives up here and the vehicle stays where it is, with no landing.
    pub deadline: Stamp,
}

/// A registered pad order's id. The server numbers them from 1 in each run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PadOrderId(pub u64);

/// One vehicle's place in a pad order (spec FLT-11, A-22).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PadOrderWait {
    pub order: PadOrderId,
    /// The layer it climbs and descends in over its pad, metres above home.
    pub layer_m: f64,
    pub phase: PadPhase,
    /// Set while the order holds the vehicle in place.
    pub hold: Option<PadHold>,
    /// The vehicle it waits for. `None` before the first judgment or when nothing blocks it.
    pub waiting_for: Option<PadBlocker>,
    /// Why the order's last resume of this vehicle was refused by the safety check (spec C-8).
    pub resume_refused: Option<UnverifiedKind>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PadPhase {
    /// Not yet departed: higher layers leave first.
    Climb,
    /// Departed: lower layers land first.
    Landing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PadHold {
    /// The pause is on its way; a mission_start is already refused.
    Pausing,
    /// The vehicle accepted the pause.
    Held,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PadBlocker {
    pub sysid: Sysid,
    pub reason: WaitReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WaitReason {
    /// The other vehicle is where this one would go.
    PeerInTheWay,
    /// The other vehicle's state is unknown or stale, so it is not taken as out of the way. The
    /// operator can release this vehicle with any flight command.
    PeerUnknown,
}
