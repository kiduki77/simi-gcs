//! The mission safety push and start check over the real vehicle: `ops-mission`'s ports
//! implemented with `fleet-setup` parameter reads and writes, `ops-link` rally transfers and
//! `ops-vehicle` onboard fences.

use std::sync::Arc;

use ops_api::link::BoxFuture;
use ops_api::{FenceName, LinkControl, LinkEpoch, MissionError, ParamError, ParamName, ParamReading, Sysid};
use ops_mission::Library;
use ops_mission::plan::{FenceAction, RallyPoint};
use ops_mission::safety::http::SafetyApi;
use ops_mission::safety::{
    FenceFault, IndexRefusal, ParamIndex, ParamWrite, PassCache, PortError, RallyFault,
    RowOutcome, SafetyReader, SafetyVehicle, VehicleIdentity, VehicleTurns,
};
use simi_http::{Actor, Routes};
use simi_store::Store;

use super::ops::Ops;

#[cfg(test)]
mod tests;

/// The link as the safety work and readiness see it. Readiness reads wait for the vehicle's turn;
/// safety reads run while their caller holds that turn, so they go on the plain link.
pub(crate) struct SafetyLinks {
    pub readiness: Arc<dyn LinkControl>,
    pub safety: Arc<dyn LinkControl>,
}

pub(crate) fn safety_links(_link: Arc<dyn LinkControl>, _turns: VehicleTurns) -> SafetyLinks {
    todo!()
}

/// `ops-mission`'s safety ports over the vehicle.
pub(crate) struct VehicleSafety;

impl SafetyReader for VehicleSafety {
    fn identity(&self, _sysid: Sysid) -> Option<VehicleIdentity> {
        todo!()
    }

    fn read_param(
        &self,
        _sysid: Sysid,
        _name: ParamName,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
        todo!()
    }
}

impl SafetyVehicle for VehicleSafety {
    fn param_index(&self, _sysid: Sysid) -> Result<ParamIndex, IndexRefusal> {
        todo!()
    }

    fn write_params(
        &self,
        _sysid: Sysid,
        _epoch: LinkEpoch,
        _writes: Vec<ParamWrite>,
    ) -> BoxFuture<'_, Result<Vec<RowOutcome>, PortError>> {
        todo!()
    }

    fn download_rally(&self, _sysid: Sysid) -> BoxFuture<'_, Result<Vec<RallyPoint>, RallyFault>> {
        todo!()
    }

    fn upload_rally(
        &self,
        _sysid: Sysid,
        _points: Vec<RallyPoint>,
    ) -> BoxFuture<'_, Result<(), RallyFault>> {
        todo!()
    }

    fn fence_holds(
        &self,
        _sysid: Sysid,
        _names: Vec<FenceName>,
        _action: FenceAction,
    ) -> BoxFuture<'_, Result<bool, FenceFault>> {
        todo!()
    }

    fn upload_fence(
        &self,
        _sysid: Sysid,
        _names: Vec<FenceName>,
        _action: FenceAction,
        _actor: Actor,
    ) -> BoxFuture<'_, Result<(), FenceFault>> {
        todo!()
    }

    fn mission_on_vehicle(&self, _sysid: Sysid) -> BoxFuture<'_, Result<bool, MissionError>> {
        todo!()
    }
}

pub fn routes(ops: &Ops, store: Store, library: Library) -> Routes {
    ops_mission::safety::http::routes(SafetyApi {
        vehicle: Arc::new(VehicleSafety),
        turns: ops.turns.clone(),
        guard: ops.guard.clone(),
        store,
        cache: PassCache::new(),
        library,
    })
}
