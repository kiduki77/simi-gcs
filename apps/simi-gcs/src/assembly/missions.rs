//! The mission routes, which judge plans against the fence registry, the mission library, whose
//! `.plan` exports carry the registered fences, and the flight time estimate, which reads the
//! vehicle's linked design.

use std::sync::Arc;

use design_api::VehicleDesign;
use fleet_registry::{Registry, RegistryError};
use ops_api::Sysid;
use ops_api::link::BoxFuture;
use ops_mission::endurance::{DesignUnavailable, EnduranceDesigns};
use ops_mission::http::FenceSource;
use ops_mission::validate::PlanFences;
use ops_mission::{Library, PlanFence};
use ops_vehicle::FenceRegistry;
use ops_vehicle::fence::{AppliesTo, Fences};
use simi_http::Routes;

struct RegistryFences(FenceRegistry);

impl FenceSource for RegistryFences {
    fn plan_fences(&self) -> PlanFences {
        match self.0.current() {
            Fences::NotLoaded => PlanFences::NotLoaded,
            Fences::Loaded(set) => PlanFences::Loaded(
                set.iter()
                    .map(|fence| PlanFence {
                        name: fence.name.clone(),
                        kind: fence.kind,
                        polygon: fence.polygon.clone(),
                        for_all_vehicles: fence.applies_to == AppliesTo::All,
                    })
                    .collect(),
            ),
        }
    }
}

/// The fence registry as the plan check reads it.
pub(crate) fn fence_source(fences: FenceRegistry) -> Arc<dyn FenceSource> {
    Arc::new(RegistryFences(fences))
}

pub fn routes(fences: FenceRegistry) -> Routes {
    ops_mission::http::routes(Arc::new(RegistryFences(fences)))
}

pub fn library_routes(fences: FenceRegistry, library: Library) -> Routes {
    ops_mission::library_http::routes(library, Arc::new(RegistryFences(fences)))
}

/// The registry's design link. An unregistered vehicle has no design.
struct LinkedDesigns(Registry);

impl EnduranceDesigns for LinkedDesigns {
    fn linked(
        &self,
        sysid: Sysid,
    ) -> BoxFuture<'_, Result<Option<VehicleDesign>, DesignUnavailable>> {
        Box::pin(async move {
            match self.0.design_of(sysid).await {
                Ok(linked) => Ok(linked.map(|(file, _)| file.design().clone())),
                Err(RegistryError::VehicleNotRegistered) => Ok(None),
                Err(error) => {
                    tracing::warn!(%error, sysid = sysid.get(), "linked design not read");
                    Err(DesignUnavailable)
                }
            }
        })
    }
}

pub fn endurance_routes(registry: Registry) -> Routes {
    ops_mission::endurance::routes(Arc::new(LinkedDesigns(registry)))
}
