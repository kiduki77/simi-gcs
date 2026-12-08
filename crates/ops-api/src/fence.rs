//! Geofence words every reader of a vehicle snapshot shares (spec OPS-15, OPS-16, A-6).

use crate::command::FenceName;
use crate::time::Stamp;
use crate::vehicle::{GpsFix, Position, Source};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FenceKind {
    /// The vehicle must stay inside.
    KeepIn,
    /// The vehicle must stay outside.
    KeepOut,
}

/// Why a fenced move (goto, land_here) is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FenceBlock {
    /// With no fresh position, only the target is judged, and it lies in the fence's 5 m band or
    /// beyond.
    Target,
    /// The straight path enters the fence's band and leaves it again: it crosses a keep-out zone
    /// or leaves a keep-in zone on the way.
    PathCrosses,
    /// The fence cut the move to less than 1 m.
    ShortMove,
    /// The vehicle is already in the fence's band or beyond, and the move does not take it
    /// steadily away from the boundary it crossed.
    TowardBreach,
    /// The target, or the vehicle's position, lies outside the area fences are judged in
    /// (UTM-K, EPSG:5179 around Korea). Fences there cannot be judged to the centimetre.
    OutsideArea,
}

/// The position sample a fence judgment rests on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PositionBasis {
    pub position: Position,
    pub at: Stamp,
    pub source: Source,
    /// The GPS fix fresh at `at`. `None` when no fresh fix was known.
    pub gps: Option<GpsFix>,
}

/// A vehicle outside a keep-in zone or inside a keep-out zone. Raised at the real boundary,
/// cleared once the vehicle is 3 m back inside the legal side (spec A-6).
#[derive(Debug, Clone, PartialEq)]
pub struct Breach {
    pub fence: FenceName,
    pub kind: FenceKind,
    /// The sample that raised it.
    pub basis: PositionBasis,
    /// From the boundary at `basis`.
    pub distance_m: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClearReason {
    /// The vehicle came 3 m back inside the legal side.
    Returned,
    /// The fence was deleted, or no longer applies to this vehicle.
    FenceRemoved,
    /// The fence's shape or kind changed; the next sample judges it afresh.
    FenceRedefined,
}
