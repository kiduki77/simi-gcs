//! The mission safety push and start check over the real vehicle: `ops-mission`'s ports
//! implemented with `fleet-setup` parameter reads and writes, `ops-link` rally transfers and
//! `ops-vehicle` onboard fences.

use std::sync::Arc;
use std::time::Instant;

use fleet_setup::params::{
    InvalidValue, NoCurrentList, ParamWrites, Params, SafetyRow, SafetyWanted, SafetyWrite,
    WriteError,
};
use ops_api::link::{BoxFuture, CommandAnswer};
use ops_api::{
    Blocker, EarlierCopies, FenceName, LinkAdminError, LinkControl, LinkEpoch, LinkId, LinkSpec,
    LinkStatus, LinkUnavailable, MavCommand, MissionError, ParamEncodeError, ParamError, ParamName,
    ParamReading, ParamType, Profile, QueuedBy, SafetyVerify, Sysid, TargetComponent,
    UnverifiedCause, VehicleStates, VerifyReuse,
};
use ops_link::{LinkManager, RallyItem};
use ops_mission::Library;
use ops_mission::plan::{FenceAction, PlanPoint, RallyPoint};
use ops_mission::safety::fence_rtl::read_shapes;
use ops_mission::safety::http::SafetyApi;
use ops_mission::safety::{
    FenceFault, FenceHash, FenceSet, FenceShape, IndexRefusal, ParamIndex, ParamWrite, PassCache,
    PortError, RallyFault, Reuse, RowOutcome, SafetyReader, SafetyVehicle, VehicleIdentity,
    VehicleTurns, Wanted, verify_safety,
};
use ops_vehicle::fence::{BreachAction, OnboardError, OnboardFences, SetHash};
use ops_vehicle::fresh::fresh_value;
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

pub(crate) fn safety_links(link: Arc<dyn LinkControl>, turns: VehicleTurns) -> SafetyLinks {
    SafetyLinks {
        readiness: Arc::new(QueuedReads {
            link: Arc::clone(&link),
            turns,
        }),
        safety: link,
    }
}

/// A link whose parameter reads wait while a safety job holds the vehicle's turn.
struct QueuedReads {
    link: Arc<dyn LinkControl>,
    turns: VehicleTurns,
}

impl LinkControl for QueuedReads {
    fn add_link(&self, spec: LinkSpec) -> BoxFuture<'_, Result<LinkId, LinkAdminError>> {
        self.link.add_link(spec)
    }

    fn remove_link(&self, link: LinkId) -> BoxFuture<'_, Result<(), LinkAdminError>> {
        self.link.remove_link(link)
    }

    fn link_statuses(&self) -> Vec<LinkStatus> {
        self.link.link_statuses()
    }

    fn queue_command(
        &self,
        sysid: Sysid,
        component: TargetComponent,
        command: MavCommand,
        by: QueuedBy,
        earlier: EarlierCopies,
    ) -> BoxFuture<'_, CommandAnswer> {
        self.link
            .queue_command(sysid, component, command, by, earlier)
    }

    fn stop_resends(&self, sysid: Sysid, keep: Option<MavCommand>) -> BoxFuture<'_, ()> {
        self.link.stop_resends(sysid, keep)
    }

    fn read_param(
        &self,
        sysid: Sysid,
        name: ParamName,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
        Box::pin(async move {
            let _turn = self.turns.take_for_read(sysid).await;
            self.link.read_param(sysid, name).await
        })
    }

    fn write_param(
        &self,
        sysid: Sysid,
        name: ParamName,
        value: f64,
        ty: ParamType,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
        self.link.write_param(sysid, name, value, ty)
    }

    fn fetch_params(&self, sysid: Sysid) -> BoxFuture<'_, Result<Vec<ParamReading>, ParamError>> {
        self.link.fetch_params(sysid)
    }
}

/// `ops-mission`'s safety ports over the vehicle.
pub(crate) struct VehicleSafety {
    /// The plain link: safety reads run while their caller holds the turn.
    pub link: Arc<dyn LinkControl>,
    pub states: Arc<dyn VehicleStates>,
    pub params: Params,
    pub writes: ParamWrites,
    pub manager: LinkManager,
    pub onboard: OnboardFences,
}

impl SafetyReader for VehicleSafety {
    fn identity(&self, sysid: Sysid) -> Option<VehicleIdentity> {
        let snapshot = self.states.snapshot(sysid)?;
        let Profile::Resolved { firmware } = snapshot.profile else {
            return None;
        };
        let reported = self
            .params
            .firmware_version(sysid)
            .filter(|(epoch, ..)| *epoch == snapshot.link_epoch);
        Some(VehicleIdentity {
            firmware,
            version: reported.map(|(_, version, _)| version),
            epoch: snapshot.link_epoch,
            build: reported.map(|(.., build)| build),
        })
    }

    fn read_param(
        &self,
        sysid: Sysid,
        name: ParamName,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
        self.link.read_param(sysid, name)
    }

    fn battery_remaining_reported(&self, sysid: Sysid) -> bool {
        self.states.snapshot(sysid).is_some_and(|snapshot| {
            fresh_value(&snapshot.battery, Instant::now())
                .is_some_and(|battery| battery.remaining_pct.is_some())
        })
    }

    fn download_rally(&self, sysid: Sysid) -> BoxFuture<'_, Result<Vec<RallyPoint>, RallyFault>> {
        Box::pin(async move {
            let downloaded = self
                .manager
                .download_rally(sysid)
                .await
                .map_err(RallyFault::Transfer)?;
            let items = downloaded.decoded.map_err(RallyFault::Decode)?;
            Ok(items
                .into_iter()
                .map(|item| RallyPoint {
                    at: PlanPoint {
                        lat_deg: item.lat_deg,
                        lon_deg: item.lon_deg,
                    },
                    alt_m: item.alt_m,
                })
                .collect())
        })
    }

    fn download_fence(&self, sysid: Sysid) -> BoxFuture<'_, Result<FenceSet, MissionError>> {
        Box::pin(async move {
            let downloaded = self.manager.download_fence(sysid).await?;
            Ok(FenceSet {
                shapes: read_shapes(&downloaded.wire),
                hash: fence_hash(SetHash::stored(&downloaded.wire)),
            })
        })
    }
}

impl SafetyVehicle for VehicleSafety {
    fn param_index(&self, sysid: Sysid) -> Result<ParamIndex, IndexRefusal> {
        let snapshot = self.states.snapshot(sysid).ok_or(IndexRefusal::NotLoaded)?;
        match snapshot.profile {
            Profile::Unresolved => return Err(IndexRefusal::ProfileUnresolved),
            Profile::Unsupported { mav_type } => {
                return Err(IndexRefusal::VehicleUnsupported { mav_type });
            }
            Profile::Resolved { .. } => {}
        }
        let (epoch, list) = self
            .params
            .list_now(sysid)
            .map_err(|refusal| match refusal {
                NoCurrentList::Fetching => IndexRefusal::ListBusy,
                NoCurrentList::UnknownVehicle | NoCurrentList::NotLoaded => IndexRefusal::NotLoaded,
            })?;
        let reported = self
            .params
            .firmware_version(sysid)
            .filter(|(at, ..)| *at == epoch);
        Ok(ParamIndex {
            identity: VehicleIdentity {
                firmware: list.firmware,
                version: reported.map(|(_, version, _)| version),
                epoch,
                build: reported.map(|(.., build)| build),
            },
            types: list
                .params
                .iter()
                .map(|(name, param)| (name.clone(), param.ty))
                .collect(),
        })
    }

    fn write_params(
        &self,
        sysid: Sysid,
        epoch: LinkEpoch,
        writes: Vec<ParamWrite>,
    ) -> BoxFuture<'_, Result<Vec<RowOutcome>, PortError>> {
        Box::pin(async move {
            let writes = writes
                .into_iter()
                .map(|write| SafetyWrite {
                    name: write.name,
                    wanted: match write.wanted {
                        Wanted::Value(value) => SafetyWanted::Value(value),
                        Wanted::Bits { mask, set } => SafetyWanted::Bits { mask, set },
                    },
                })
                .collect();
            let rows = self
                .writes
                .write_mission_safety(sysid, epoch, writes)
                .await
                .map_err(|error| port_error(sysid, error))?;
            Ok(rows
                .into_iter()
                .map(|row| match row {
                    SafetyRow::Unchanged(value) => RowOutcome::Unchanged(value),
                    SafetyRow::Written {
                        previous,
                        read,
                        sends,
                    } => RowOutcome::Written {
                        previous,
                        read,
                        sends,
                    },
                    SafetyRow::Rejected { previous, read } => {
                        RowOutcome::Rejected { previous, read }
                    }
                    SafetyRow::Unknown { previous } => RowOutcome::Unknown { previous },
                    SafetyRow::Refused(error) => RowOutcome::Refused(port_error(sysid, error)),
                    SafetyRow::NotAttempted => RowOutcome::NotAttempted,
                })
                .collect())
        })
    }

    fn upload_rally(
        &self,
        sysid: Sysid,
        points: Vec<RallyPoint>,
    ) -> BoxFuture<'_, Result<(), RallyFault>> {
        Box::pin(async move {
            let items: Vec<RallyItem> = points
                .iter()
                .map(|point| RallyItem {
                    lat_deg: point.at.lat_deg,
                    lon_deg: point.at.lon_deg,
                    alt_m: point.alt_m,
                })
                .collect();
            self.manager
                .upload_rally(sysid, &items)
                .await
                .map_err(RallyFault::Transfer)
        })
    }

    fn planned_fence(&self, sysid: Sysid, names: Vec<FenceName>) -> Result<FenceSet, FenceFault> {
        let (polygons, hash) = self
            .onboard
            .planned(sysid, names)
            .map_err(|error| fence_fault(sysid, error))?;
        Ok(FenceSet {
            shapes: Ok(polygons.into_iter().map(FenceShape::Polygon).collect()),
            hash: fence_hash(hash),
        })
    }

    fn fence_holds(
        &self,
        sysid: Sysid,
        expected: FenceHash,
        action: FenceAction,
    ) -> BoxFuture<'_, Result<bool, FenceFault>> {
        Box::pin(async move {
            let expected =
                SetHash::parse(expected.as_str()).expect("a fence hash is 64 hex digits");
            self.onboard
                .holds(sysid, expected, breach_action(action))
                .await
                .map_err(|error| fence_fault(sysid, error))
        })
    }

    fn upload_fence(
        &self,
        sysid: Sysid,
        names: Vec<FenceName>,
        action: FenceAction,
        actor: Actor,
    ) -> BoxFuture<'_, Result<(), FenceFault>> {
        Box::pin(async move {
            self.onboard
                .upload(sysid, names, breach_action(action), None, actor)
                .await
                .map(|_| ())
                .map_err(|error| fence_fault(sysid, error))
        })
    }

    fn mission_on_vehicle(&self, sysid: Sysid) -> BoxFuture<'_, Result<bool, MissionError>> {
        Box::pin(async move {
            let downloaded = self.manager.download_mission(sysid).await?;
            Ok(!downloaded.wire.is_empty())
        })
    }

    fn home(&self, sysid: Sysid) -> Option<PlanPoint> {
        let home = self.states.snapshot(sysid)?.home?;
        Some(PlanPoint {
            lat_deg: home.position.lat_deg,
            lon_deg: home.position.lon_deg,
        })
    }
}

fn port_error(sysid: Sysid, error: WriteError) -> PortError {
    match error {
        WriteError::Blocked(reason) => PortError::Blocked(vec![Blocker { sysid, reason }]),
        WriteError::EpochChanged | WriteError::ListChanged => PortError::EpochChanged,
        WriteError::NotLoaded | WriteError::UnknownParam(_) => PortError::NotLoaded,
        WriteError::ListBusy => PortError::ListBusy,
        WriteError::Busy => PortError::WriteBusy,
        WriteError::Link(reason) => PortError::Link(reason),
        WriteError::UnknownVehicle => PortError::Link(LinkUnavailable::NoRoute),
        WriteError::InvalidValue { name, reason } => PortError::Invalid {
            name,
            reason: match reason {
                InvalidValue::NotFinite => ParamEncodeError::NotFinite,
                InvalidValue::NotInteger => ParamEncodeError::NotInteger,
                InvalidValue::OutOfTypeRange => ParamEncodeError::OutOfRange,
                InvalidValue::NotRepresentable => ParamEncodeError::NotRepresentable,
            },
        },
        WriteError::OutOfRange { name, .. } => PortError::Invalid {
            name,
            reason: ParamEncodeError::OutOfRange,
        },
        WriteError::Unconfirmed(name) | WriteError::Rejected { name, .. } => {
            PortError::Unread(name)
        }
        // Batch-only refusals: a safety write never meets them.
        WriteError::NoChanges
        | WriteError::TooManyChanges
        | WriteError::DuplicateParam(_)
        | WriteError::MetadataUnverified(_)
        | WriteError::PlanDigestMismatch
        | WriteError::BatchNotFound => PortError::EpochChanged,
    }
}

fn fence_hash(hash: SetHash) -> FenceHash {
    FenceHash::parse(&hash.hex()).expect("a SetHash is 64 lowercase hex digits")
}

fn breach_action(action: FenceAction) -> BreachAction {
    match action {
        FenceAction::Report => BreachAction::Report,
        FenceAction::Rtl => BreachAction::Rtl,
        FenceAction::Land => BreachAction::Land,
        FenceAction::Brake => BreachAction::Brake,
    }
}

fn fence_fault(sysid: Sysid, error: OnboardError) -> FenceFault {
    match error {
        OnboardError::AfterWrite(error) => fence_fault(sysid, *error),
        OnboardError::Transfer(error) => FenceFault::Transfer(error),
        OnboardError::Busy => FenceFault::Transfer(MissionError::Busy),
        OnboardError::RegistryUnread => FenceFault::RegistryUnread,
        OnboardError::WouldBreach { .. } => FenceFault::WouldBreach,
        OnboardError::ConfirmRequired { reason, .. } => {
            FenceFault::Blocked(vec![Blocker { sysid, reason }])
        }
        OnboardError::UnknownVehicle => FenceFault::Transfer(MissionError::LinkUnavailable {
            reason: LinkUnavailable::NoRoute,
            onboard: ops_api::Onboard::Untouched,
        }),
        OnboardError::NotVerified { .. }
        | OnboardError::Param { .. }
        | OnboardError::ProfileUnresolved
        | OnboardError::VehicleUnsupported { .. }
        | OnboardError::NoFences
        | OnboardError::UnknownFence(_)
        | OnboardError::UnknownFenceName(_)
        | OnboardError::NotForVehicle(_)
        | OnboardError::StorageUnavailable => FenceFault::NotVerified,
    }
}

/// The mission entry check over the vehicle, bound into the commander once assembled.
pub(crate) struct Verifier {
    pub vehicle: Arc<VehicleSafety>,
    pub turns: VehicleTurns,
    pub store: Store,
    pub cache: PassCache,
}

impl SafetyVerify for Verifier {
    fn verify(
        &self,
        sysid: Sysid,
        reuse: VerifyReuse,
    ) -> BoxFuture<'_, Result<(), UnverifiedCause>> {
        let reuse = match reuse {
            VerifyReuse::Fresh => Reuse::Fresh,
            VerifyReuse::RecentPass => Reuse::RecentPass,
        };
        Box::pin(verify_safety(
            self.vehicle.as_ref(),
            &self.turns,
            &self.store,
            &self.cache,
            sysid,
            reuse,
        ))
    }
}

/// The safety routes, with the start check bound into the commander over the same vehicle,
/// turns and pass cache. The vehicle and the cache are returned for the mission upload's push.
pub(crate) fn routes(
    ops: &Ops,
    store: Store,
    library: Library,
    params: Params,
    writes: ParamWrites,
) -> (Routes, Arc<VehicleSafety>, PassCache) {
    let vehicle = Arc::new(VehicleSafety {
        link: Arc::clone(&ops.safety_link),
        states: Arc::clone(&ops.vehicles),
        params,
        writes,
        manager: ops.manager.clone(),
        onboard: ops.onboard.clone(),
    });
    let cache = PassCache::new();
    let verifier = Verifier {
        vehicle: Arc::clone(&vehicle),
        turns: ops.turns.clone(),
        store: store.clone(),
        cache: cache.clone(),
    };
    if ops.verify.set(Arc::new(verifier)).is_err() {
        tracing::error!("the mission start check was bound twice");
    }
    let routes = ops_mission::safety::http::routes(SafetyApi {
        vehicle: Arc::clone(&vehicle) as Arc<dyn SafetyVehicle>,
        turns: ops.turns.clone(),
        guard: ops.guard.clone(),
        store,
        cache: cache.clone(),
        library,
    });
    (routes, vehicle, cache)
}
