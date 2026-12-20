//! The mission upload's vehicle port over the fleet and the link (G4-09).

use std::sync::Arc;
use std::time::Instant;

use fleet_setup::params::Params;
use ops_api::link::BoxFuture;
use ops_api::{
    AltitudeLimit, Downloaded, Freshness, IdentityState, LinkState, LinkUnavailable, MavlinkFrame,
    MissionError, Sysid, VehicleSnapshot, VehicleStates,
};
use ops_link::LinkManager;
use ops_mission::Library;
use ops_mission::expand::OrderedMission;
use ops_mission::http::FenceSource;
use ops_mission::plan::PlanPoint;
use ops_mission::safety::{HeldPush, PassCache, SafetyVehicle};
use ops_mission::terrain::Terrain;
use ops_mission::upload::http::UploadApi;
use ops_mission::upload::resume::{ResumeStep, ResumeStepFailure, ResumeView};
use ops_mission::upload::{
    FirmwareVersion, GateRefusal, HomeFault, HomeReading, MissionKind, StateRefusal, UploadGate,
    UploadState, UploadVehicle, WireItem,
};
use ops_mission::vworld::SpatialHost;
use ops_mission::vworld::store::SpatialStore;
use ops_vehicle::{DecodedTelemetry, decode, telemetry_counts};
use simi_store::Store;
use tokio::sync::broadcast::error::RecvError;

use super::ops::Ops;

/// The home `frame` gives for `sysid`: a HOME_POSITION from its autopilot, on a link whose
/// telemetry counts under `identity` (spec A-15). Its position and reported altitude above sea
/// level, in metres.
pub(crate) fn home_reading(
    frame: &MavlinkFrame,
    sysid: Sysid,
    identity: &IdentityState,
) -> Option<(PlanPoint, f64)> {
    if frame.header.system_id != u32::from(sysid.get()) || !telemetry_counts(identity, frame.link) {
        return None;
    }
    decode(frame)?
        .telemetry
        .into_iter()
        .find_map(|telemetry| match telemetry {
            DecodedTelemetry::Home(home) => Some((
                PlanPoint {
                    lat_deg: home.position.lat_deg,
                    lon_deg: home.position.lon_deg,
                },
                home.amsl_m,
            )),
            _ => None,
        })
}

/// The vehicle as an upload step reads it at `now`, in the spec A-15 order: the link, then the
/// identity, then the airborne verdict. An identity whose observations are not trusted is refused
/// before the verdict reads them.
fn vehicle_state(
    snapshot: &VehicleSnapshot,
    firmware_version: Option<FirmwareVersion>,
    now: Instant,
) -> Result<UploadState, StateRefusal> {
    if matches!(snapshot.link, LinkState::NeverSeen | LinkState::Lost { .. }) {
        return Err(StateRefusal::Link(LinkUnavailable::NoRoute));
    }
    match &snapshot.identity {
        IdentityState::Conflict { .. } => {
            return Err(StateRefusal::Link(LinkUnavailable::IdentityConflict));
        }
        IdentityState::Restricted { routable, .. } if routable.is_empty() => {
            return Err(StateRefusal::Link(LinkUnavailable::IdentityRestricted));
        }
        _ => {}
    }
    Ok(UploadState {
        profile: snapshot.profile,
        firmware_version,
        epoch: snapshot.link_epoch,
        airborne: ops_vehicle::status::airborne(&snapshot.armed, &snapshot.altitude, now),
        gps_fix: match snapshot.gps.as_of(now) {
            Freshness::Fresh { value, .. } => Some(value.fix),
            Freshness::Stale { .. } | Freshness::Unknown => None,
        },
    })
}

struct VehicleUpload {
    states: Arc<dyn VehicleStates>,
    params: Params,
    manager: LinkManager,
}

impl UploadVehicle for VehicleUpload {
    fn state(&self, sysid: Sysid, now: Instant) -> Result<UploadState, StateRefusal> {
        let snapshot = self
            .states
            .snapshot(sysid)
            .ok_or(StateRefusal::UnknownVehicle)?;
        let version = self
            .params
            .firmware_version(sysid)
            .filter(|(epoch, ..)| *epoch == snapshot.link_epoch)
            .map(|(_, version, _)| version);
        vehicle_state(&snapshot, version, now)
    }

    fn next_home(&self, sysid: Sysid) -> BoxFuture<'_, Result<HomeReading, HomeFault>> {
        let mut frames = self.manager.subscribe_frames();
        Box::pin(async move {
            let epoch = self
                .states
                .snapshot(sysid)
                .ok_or(HomeFault::EpochChanged)?
                .link_epoch;
            loop {
                let frame = match frames.recv().await {
                    Ok(frame) => frame,
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => std::future::pending().await,
                };
                let snapshot = self.states.snapshot(sysid).ok_or(HomeFault::EpochChanged)?;
                if snapshot.link_epoch != epoch {
                    return Err(HomeFault::EpochChanged);
                }
                if !snapshot.identity.observations_trusted() {
                    return Err(HomeFault::IdentityUntrusted);
                }
                if let Some((position, reported_amsl_m)) =
                    home_reading(&frame, sysid, &snapshot.identity)
                {
                    return Ok(HomeReading {
                        position,
                        reported_amsl_m,
                        at: frame.received,
                        epoch,
                    });
                }
            }
        })
    }

    fn send_mission<'a>(
        &'a self,
        sysid: Sysid,
        items: &'a [WireItem],
        _pushed: &'a HeldPush,
    ) -> BoxFuture<'a, Result<(), MissionError>> {
        Box::pin(self.manager.upload_mission(sysid, items))
    }

    fn download_mission(
        &self,
        sysid: Sysid,
    ) -> BoxFuture<'_, Result<Downloaded<Vec<WireItem>>, MissionError>> {
        Box::pin(self.manager.download_mission(sysid))
    }

    fn clear_mission(&self, sysid: Sysid) -> BoxFuture<'_, Result<(), MissionError>> {
        Box::pin(self.manager.clear_mission(sysid, MissionKind::Mission))
    }

    fn resume_view(&self, _sysid: Sysid, _now: Instant) -> Result<ResumeView, StateRefusal> {
        todo!("G4-12: the resume's view of the fleet")
    }

    fn resume(
        &self,
        _sysid: Sysid,
        _item: u16,
    ) -> BoxFuture<'_, Result<Vec<ResumeStep>, ResumeStepFailure>> {
        todo!("G4-12: the resume sequencer through the commander")
    }
}

/// Spec appendix C-1 to C-4 arrive with G5-30. Until then every mission passes.
struct NoGate;

impl UploadGate for NoGate {
    fn check<'a>(
        &'a self,
        _sysid: Sysid,
        _mission: &'a OrderedMission,
    ) -> BoxFuture<'a, Result<(), GateRefusal>> {
        Box::pin(async { Ok(()) })
    }
}

/// What the upload shares with the rest of the assembly.
pub(crate) struct UploadParts {
    pub store: Store,
    pub library: Library,
    pub params: Params,
    /// The safety push's vehicle and pass cache, shared with the safety routes and the start
    /// check.
    pub safety: Arc<dyn SafetyVehicle>,
    pub cache: PassCache,
    pub fences: Arc<dyn FenceSource>,
    pub terrain: Terrain,
    pub spatial_host: Arc<dyn SpatialHost>,
    pub limit: Arc<dyn AltitudeLimit>,
}

/// The upload's vehicle, gate and shared parts, for its routes and the rehearsal's.
pub(crate) fn api(ops: &Ops, parts: UploadParts) -> UploadApi {
    UploadApi {
        vehicle: Arc::new(VehicleUpload {
            states: Arc::clone(&ops.vehicles),
            params: parts.params,
            manager: ops.manager.clone(),
        }),
        gate: Arc::new(NoGate),
        safety: parts.safety,
        turns: ops.turns.clone(),
        guard: ops.guard.clone(),
        spatial: SpatialStore::new(parts.store.clone()),
        store: parts.store,
        cache: parts.cache,
        library: parts.library,
        fences: parts.fences,
        terrain: parts.terrain,
        spatial_host: parts.spatial_host,
        limit: parts.limit,
    }
}

#[cfg(test)]
#[path = "upload_tests.rs"]
mod tests;

#[cfg(test)]
mod state_tests {
    use std::time::{Duration, SystemTime};

    use ops_api::{
        Airborne, Altitude, Armed, ArmedBasis, Availabilities, Availability, BoardId, FixType,
        Fresh, GpsFix, LinkId, Priority, RouteSummary, Stamp, VehicleOrigin,
    };

    use super::*;

    fn alive() -> LinkState {
        LinkState::Alive {
            route: RouteSummary {
                link: LinkId::new(1),
                autopilot_component: 1,
                priority: Priority(0),
                signed: false,
            },
            last_heartbeat: Stamp::now(),
        }
    }

    /// Armed, fresh, 20 m above home: flying, whoever reads it.
    fn flying(link: LinkState, identity: IdentityState) -> VehicleSnapshot {
        let now = Stamp::now();
        let mut snapshot = VehicleSnapshot::unobserved(
            Sysid::new(1).unwrap(),
            VehicleOrigin::Real,
            link,
            identity,
            Availabilities::from_fn(|_| Availability::Allowed),
            now,
        );
        snapshot.armed = Fresh::observed((Armed::Armed, ArmedBasis::Telemetry), now);
        snapshot.altitude = Fresh::observed(Altitude { above_home_m: 20.0 }, now);
        snapshot
    }

    #[test]
    fn trusted_identity_reads_the_shared_verdict() {
        let now = Instant::now();
        let trusted = vehicle_state(&flying(alive(), IdentityState::Ok), None, now).unwrap();
        assert_eq!(trusted.airborne, Airborne::Yes);

        let restricted = IdentityState::Restricted {
            kept: BoardId::Uid(7),
            routable: vec![LinkId::new(1)],
        };
        let kept = vehicle_state(&flying(alive(), restricted), None, now).unwrap();
        assert_eq!(kept.airborne, Airborne::Yes, "the kept board is trusted");

        let mut landed = flying(alive(), IdentityState::Ok);
        landed.armed = Fresh::observed(
            (Armed::Disarmed, ArmedBasis::Telemetry),
            Stamp {
                wall: SystemTime::now(),
                mono: now,
            },
        );
        landed.altitude = Fresh::unknown();
        let state = vehicle_state(&landed, None, now + Duration::from_millis(1)).unwrap();
        assert_eq!(state.airborne, Airborne::No);
    }

    #[test]
    fn gps_fix_reads_only_while_fresh() {
        let now = Instant::now();
        let mut snapshot = flying(alive(), IdentityState::Ok);
        let seen = Stamp {
            wall: SystemTime::now(),
            mono: now,
        };
        snapshot.gps = Fresh::observed(
            GpsFix {
                fix: FixType::RtkFixed,
                satellites: Some(21),
                hdop: None,
            },
            seen,
        );
        let fresh = vehicle_state(&snapshot, None, now).unwrap();
        assert_eq!(fresh.gps_fix, Some(FixType::RtkFixed));

        let stale = vehicle_state(&snapshot, None, now + ops_api::STALE_AFTER).unwrap();
        assert_eq!(stale.gps_fix, None, "a stale RTK fix is not trusted");

        snapshot.gps = Fresh::unknown();
        let unknown = vehicle_state(&snapshot, None, now).unwrap();
        assert_eq!(unknown.gps_fix, None);
    }

    #[test]
    fn link_and_identity_refuse_before_the_verdict() {
        let now = Instant::now();
        let cases = [
            (
                flying(LinkState::NeverSeen, IdentityState::Ok),
                LinkUnavailable::NoRoute,
            ),
            (
                flying(
                    alive(),
                    IdentityState::Conflict {
                        links: vec![LinkId::new(1), LinkId::new(2)],
                    },
                ),
                LinkUnavailable::IdentityConflict,
            ),
            (
                flying(
                    alive(),
                    IdentityState::Restricted {
                        kept: BoardId::Uid(7),
                        routable: Vec::new(),
                    },
                ),
                LinkUnavailable::IdentityRestricted,
            ),
        ];
        for (snapshot, reason) in cases {
            assert_eq!(
                vehicle_state(&snapshot, None, now),
                Err(StateRefusal::Link(reason))
            );
        }
    }
}
