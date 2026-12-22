//! Choosing what to reshoot: low cells grouped into targets, a local grid or short strips per
//! target, and a greedy pick by gain over cost inside the budget.

use world_api::manifest::WorldRef;
use world_api::reshoot::{
    CaptureSetId, ReshootBasis, ReshootBudget, ReshootRequest, ReshootRequestId, RequestSource,
};

use crate::ground::GroundModel;
use crate::map::QualityMap;
use crate::tables::Weights;

/// What the request carries besides the targets. The caller chooses the id, so the same input
/// makes the same request.
#[derive(Debug, Clone, PartialEq)]
pub struct RequestHeader {
    pub id: ReshootRequestId,
    pub world: Option<WorldRef>,
    pub capture: CaptureSetId,
    pub round: u16,
    pub created_at: i64,
    pub source: RequestSource,
    pub basis: ReshootBasis,
}

/// The request for the map's worst places that fits `budget`, or `None` when no place needs a
/// reshoot or none fits.
pub fn plan_reshoot(
    map: &QualityMap,
    ground: &dyn GroundModel,
    budget: &ReshootBudget,
    header: &RequestHeader,
    weights: &Weights,
) -> Option<ReshootRequest> {
    let _ = (map, ground, budget, header, weights);
    todo!()
}
