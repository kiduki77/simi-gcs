//! `POST /vehicles/{sysid}/mission` and `GET /vehicles/{sysid}/mission/uploads` under
//! `/api/ops/v1`.

use std::sync::Arc;

use ops_api::{AltitudeLimit, ArmedGuard};
use simi_http::Routes;
use simi_store::Store;

use super::{UploadGate, UploadVehicle};
use crate::http::FenceSource;
use crate::library::Library;
use crate::safety::{PassCache, SafetyVehicle, VehicleTurns};
use crate::terrain::Terrain;
use crate::vworld::SpatialHost;
use crate::vworld::store::SpatialStore;

/// What both routes need. Cheap to clone.
#[derive(Clone)]
pub struct UploadApi {
    pub vehicle: Arc<dyn UploadVehicle>,
    pub gate: Arc<dyn UploadGate>,
    pub safety: Arc<dyn SafetyVehicle>,
    pub turns: VehicleTurns,
    pub guard: ArmedGuard,
    pub store: Store,
    pub cache: PassCache,
    pub library: Library,
    pub fences: Arc<dyn FenceSource>,
    pub terrain: Terrain,
    pub spatial: SpatialStore,
    /// `map.airspace.max_age_days`.
    pub spatial_host: Arc<dyn SpatialHost>,
    pub limit: Arc<dyn AltitudeLimit>,
}

pub fn routes(api: UploadApi) -> Routes {
    drop(api);
    todo!("G4-09")
}
