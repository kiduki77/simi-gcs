//! Reshoot requests (G4-34): the operator routes, judged over the PC's terrain, kept buildings and
//! airspace, the registered fences, the altitude limit setting and the EGM2008 geoid. The field
//! analyser (G6-20) and the paired Studio (G5-19) are not built yet; each takes the
//! [`ops_mission::reshoot::ReshootIntake`] handle from [`reshoots`], never the decisions.

use std::sync::Arc;

use ops_mission::reshoot::{Geoid, ReshootInputs, reshoots};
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

pub(crate) fn routes(parts: ReshootParts) -> Routes {
    let inputs = ReshootInputs {
        terrain: parts.terrain,
        buildings: parts.buildings,
        spatial: ops_mission::vworld::store::SpatialStore::new(parts.store.clone()),
        spatial_host: parts.spatial_host,
        fences: parts.fences,
        limit: parts.limit,
        geoid: Arc::new(Egm2008),
    };
    let (intake, decisions) = reshoots(parts.store, inputs, parts.library);
    ops_mission::reshoot::http::routes(intake, decisions)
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
