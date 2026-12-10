//! `RtlBelowTerrain`: the straight returns from every point of the flown path, sampled at the
//! terrain's resolution, toward every return target, against the highest ground under them.

use crate::terrain::Terrain;
use crate::terrain_follow::Followed;
use crate::validate::PlanIssue;

use super::EffectiveSafety;

/// The most straight returns one check reads.
pub const MAX_RETURN_LINES: usize = 20_000;
/// The most terrain cells one check reads.
pub const MAX_RETURN_CELLS: usize = 2_000_000;

/// `Ok` with warnings, or `Err` with every error.
pub async fn judge_returns(
    _followed: &Followed,
    _effective: &EffectiveSafety,
    _terrain: &Terrain,
) -> Result<Vec<PlanIssue>, Vec<PlanIssue>> {
    todo!()
}
