//! Reshoot requests (G4-34): the operator routes, judged over the PC's terrain, kept buildings and
//! airspace, the registered fences, the altitude limit setting and the EGM2008 geoid. The field
//! analyser (G6-20) takes the [`ReshootIntake`] handle, never the decisions; the paired Studio
//! (G5-19) is not built yet.

use std::sync::Arc;

use ops_mission::reshoot::{Geoid, ReshootDecisions, ReshootInputs, ReshootIntake};
use simi_http::Routes;

/// The EGM2008 grid the sortie archive joins photos with (G6-18).
struct Egm2008;

impl Geoid for Egm2008 {
    fn undulation_m(&self, lat_deg: f64, lon_deg: f64) -> Option<f64> {
        ops_records::capture_join::geoid_undulation_m(lat_deg, lon_deg)
    }
}

pub(crate) struct ReshootParts {
    pub store: simi_store::Store,
    pub library: ops_mission::Library,
    pub terrain: ops_mission::terrain::Terrain,
    pub buildings: Arc<dyn ops_mission::buildings::BuildingData>,
    pub spatial_host: Arc<dyn ops_mission::vworld::SpatialHost>,
    pub fences: Arc<dyn ops_mission::http::FenceSource>,
    pub limit: Arc<dyn ops_api::AltitudeLimit>,
}

/// The two handles over one store and one set of inputs.
pub(crate) struct Reshoots {
    pub intake: ReshootIntake,
    pub decisions: ReshootDecisions,
}

pub(crate) fn reshoots(parts: ReshootParts) -> Reshoots {
    let inputs = ReshootInputs {
        terrain: parts.terrain,
        buildings: parts.buildings,
        spatial: ops_mission::vworld::store::SpatialStore::new(parts.store.clone()),
        spatial_host: parts.spatial_host,
        fences: parts.fences,
        limit: parts.limit,
        geoid: Arc::new(Egm2008),
    };
    let (intake, decisions) = ops_mission::reshoot::reshoots(parts.store, inputs, parts.library);
    Reshoots { intake, decisions }
}

pub(crate) fn routes(reshoots: &Reshoots) -> Routes {
    ops_mission::reshoot::http::routes(reshoots.intake.clone(), reshoots.decisions.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geoid_is_egm2008_over_korea_only() {
        let n = Egm2008
            .undulation_m(37.5, 127.0)
            .expect("Seoul is inside the grid");
        assert!((20.0..35.0).contains(&n), "{n}");
        assert_eq!(Egm2008.undulation_m(10.0, 127.0), None);
    }
}
