//! `RtlLeavesFence`: every straight return judged against every fence that can turn on (G4-37,
//! spec appendix C-7).

use simi_mavlink::mavlink::dialects::ardupilotmega::MISSION_ITEM_INT_DATA;
use simi_mavlink::{FenceKind, FencePolygon, Vertex};

use crate::terrain_follow::Followed;
use crate::validate::PlanIssue;

use super::SafetyPlan;

/// One fence item set as the vehicle stores it, or as an upload of the planned fences leaves it.
#[derive(Debug, Clone, PartialEq)]
pub struct FenceSet {
    pub shapes: Result<Vec<FenceShape>, UnknownFenceItems>,
    pub hash: FenceHash,
}

/// The 64-character lowercase hex of the G2-17 `SetHash` of a fence item set.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FenceHash(String);

impl FenceHash {
    pub fn parse(hex: &str) -> Option<FenceHash> {
        let valid = hex.len() == 64
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        valid.then(|| FenceHash(hex.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum FenceShape {
    Polygon(FencePolygon),
    Circle {
        kind: FenceKind,
        centre: Vertex,
        radius_m: f32,
    },
}

/// The wire holds an item that is neither a vertex of a whole polygon nor a circle.
#[derive(Debug, Clone, PartialEq)]
pub struct UnknownFenceItems;

/// The fence shapes of a downloaded fence item set.
pub fn read_shapes(_wire: &[MISSION_ITEM_INT_DATA]) -> Result<Vec<FenceShape>, UnknownFenceItems> {
    todo!("G4-37: read polygon runs and circle items")
}

/// Judges every return of `followed` against the fences `plan` holds. Inside every acting fence
/// drops `rtl_fence_not_judged` from `plan`; a return that leaves one is `rtl_leaves_fence`.
pub fn judge_return_fences(
    _followed: &Followed,
    _plan: &mut SafetyPlan,
) -> Result<(), Vec<PlanIssue>> {
    todo!("G4-37: judge the swept returns against the fence model")
}
