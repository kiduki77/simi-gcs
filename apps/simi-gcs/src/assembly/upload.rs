//! The mission upload's vehicle port over the fleet and the link (G4-09).

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use catalog_api::{CatalogRead, PartDetail, PartSpec, PartSummary};
use fleet_registry::Payloads;
use fleet_setup::params::Params;
use ops_api::link::BoxFuture;
use ops_api::{
    AltitudeLimit, Downloaded, FieldGroup, Fresh, Freshness, IdentityState, LinkState,
    LinkUnavailable, MavlinkFrame, MissionError, MissionTransfer, Position, RejectReason, Sysid,
    VehicleSnapshot, VehicleStates,
};
use ops_link::LinkManager;
use ops_mission::Library;
use ops_mission::http::FenceSource;
use ops_mission::plan::PlanPoint;
use ops_mission::safety::{HeldPush, PassCache, SafetyReader, SafetyVehicle};
use ops_mission::terrain::Terrain;
use ops_mission::upload::http::UploadApi;
use ops_mission::upload::resume::{ResumeStep, ResumeStepFailure, ResumeView, VehicleView};
use ops_mission::upload::{
    FirmwareVersion, HomeFault, HomeReading, MissionKind, StateRefusal, UploadError, UploadState,
    UploadVehicle, WireItem,
};
use ops_mission::vworld::SpatialHost;
use ops_mission::vworld::store::SpatialStore;
use ops_vehicle::command::http::CommandError;
use ops_vehicle::{
    Commander, DecodedTelemetry, IssueError, ItemNo, ResumeFault, ResumeStage, ResumeStopped,
    decode, telemetry_counts,
};
use simi_http::DomainError;
use simi_store::Store;
use tokio::sync::broadcast::error::RecvError;

use super::held_missions::MissionBook;
use super::models::RegistryFacts;
use super::ops::Ops;
use super::upload_gate::{
    CapabilityAsk, CaptureGate, Companions, Mounted, MountedCamera, Mounts, MountsUnreadable,
    capability_ask,
};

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
    reachable(snapshot)?;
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

/// The link, then the identity (spec A-15).
fn reachable(snapshot: &VehicleSnapshot) -> Result<(), StateRefusal> {
    if matches!(snapshot.link, LinkState::NeverSeen | LinkState::Lost { .. }) {
        return Err(StateRefusal::Link(LinkUnavailable::NoRoute));
    }
    match &snapshot.identity {
        IdentityState::Conflict { .. } => {
            Err(StateRefusal::Link(LinkUnavailable::IdentityConflict))
        }
        IdentityState::Restricted { routable, .. } if routable.is_empty() => {
            Err(StateRefusal::Link(LinkUnavailable::IdentityRestricted))
        }
        _ => Ok(()),
    }
}

fn fresh<T>(field: &Fresh<T>, now: Instant) -> Option<&T> {
    match field.as_of(now) {
        Freshness::Fresh { value, .. } => Some(value),
        Freshness::Stale { .. } | Freshness::Unknown => None,
    }
}

fn plan_point(position: Position) -> PlanPoint {
    PlanPoint {
        lat_deg: position.lat_deg,
        lon_deg: position.lon_deg,
    }
}

/// One vehicle as a resume judges it at `now`. A vehicle whose observations are not trusted
/// shows nothing (spec A-15).
fn vehicle_view(snapshot: &VehicleSnapshot, now: Instant) -> VehicleView {
    let trusted = snapshot.identity.observations_trusted();
    let armed = fresh(&snapshot.armed, now).filter(|_| trusted);
    VehicleView {
        sysid: snapshot.sysid,
        profile: snapshot.profile,
        trusted,
        armed_fresh: armed.map(|(armed, _)| *armed),
        armed_last: snapshot
            .armed
            .value()
            .filter(|_| trusted)
            .map(|(armed, _)| *armed),
        armed_basis: armed.map(|(_, basis)| *basis),
        mode: fresh(&snapshot.mode, now)
            .filter(|_| trusted)
            .and_then(|mode| mode.category()),
        mission: fresh(&snapshot.mission, now)
            .filter(|_| trusted)
            .map(|mission| (mission.seq, mission.state)),
        position: fresh(&snapshot.position, now)
            .filter(|_| trusted)
            .map(|position| plan_point(*position)),
        alt_above_home_m: fresh(&snapshot.altitude, now)
            .filter(|_| trusted)
            .map(|altitude| altitude.above_home_m),
        home: snapshot
            .home
            .filter(|_| trusted)
            .map(|home| plan_point(home.position)),
    }
}

fn resume_step(stage: ResumeStage) -> ResumeStep {
    match stage {
        ResumeStage::SetCurrent => ResumeStep::SetCurrent,
        ResumeStage::SetMode => ResumeStep::SetMode,
        ResumeStage::Arm => ResumeStep::Arm,
        ResumeStage::MissionStart => ResumeStep::MissionStart,
    }
}

/// Where the sequencer stopped, as the response carries it: a command step with the command
/// route's code, the current item with the upload's transfer code, and the resume's own codes.
/// A vehicle that no longer shows landed and disarmed when the current item is moved is refused
/// as the route's own check would refuse it.
fn resume_failure(stopped: ResumeStopped) -> ResumeStepFailure {
    let own = |code: &'static str, status: StatusCode| (code, status, simi_http::Params::new());
    let (code, status, params) = match stopped.fault {
        ResumeFault::Issue(IssueError::Rejected(
            RejectReason::Unknown(FieldGroup::Armed) | RejectReason::Stale(FieldGroup::Armed),
        )) if stopped.step == ResumeStage::SetCurrent => {
            own("resume_state_unknown", StatusCode::CONFLICT)
        }
        ResumeFault::Issue(IssueError::Rejected(RejectReason::AlreadyArmed))
            if stopped.step == ResumeStage::SetCurrent =>
        {
            own("resume_vehicle_armed", StatusCode::CONFLICT)
        }
        ResumeFault::Issue(error) => parts(&CommandError::Issue(error)),
        ResumeFault::SetCurrent(error) => parts(&UploadError::Transfer(error)),
        ResumeFault::SetCurrentUnconfirmed => {
            own("set_current_unconfirmed", StatusCode::GATEWAY_TIMEOUT)
        }
        ResumeFault::ArmUnconfirmed => own("arm_unconfirmed", StatusCode::GATEWAY_TIMEOUT),
        ResumeFault::TakenOver { mode } => {
            let mut params = simi_http::Params::new();
            params.insert("mode".to_owned(), mode.and_then(ops_api::Mode::name).into());
            ("resume_taken_over", StatusCode::CONFLICT, params)
        }
    };
    ResumeStepFailure {
        step: resume_step(stopped.step),
        sent: stopped.sent.into_iter().map(resume_step).collect(),
        code,
        status,
        params,
    }
}

fn parts(error: &impl DomainError) -> (&'static str, StatusCode, simi_http::Params) {
    (error.code(), error.status(), error.params())
}

struct VehicleUpload {
    states: Arc<dyn VehicleStates>,
    params: Params,
    manager: LinkManager,
    commander: Commander,
    transfer: Arc<dyn MissionTransfer>,
    book: MissionBook,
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

    fn resume_view(&self, sysid: Sysid, now: Instant) -> Result<ResumeView, StateRefusal> {
        let fleet = self.states.subscribe().borrow().clone();
        let own = fleet.get(&sysid).ok_or(StateRefusal::UnknownVehicle)?;
        reachable(own)?;
        Ok(ResumeView {
            own: vehicle_view(own, now),
            others: fleet
                .values()
                .filter(|other| other.sysid != sysid)
                .map(|other| vehicle_view(other, now))
                .collect(),
        })
    }

    fn resume(
        &self,
        sysid: Sysid,
        item: u16,
    ) -> BoxFuture<'_, Result<Vec<ResumeStep>, ResumeStepFailure>> {
        Box::pin(async move {
            self.commander
                .resume_mission(Arc::clone(&self.transfer), sysid, ItemNo(item))
                .await
                .map(|stages| stages.into_iter().map(resume_step).collect())
                .map_err(resume_failure)
        })
    }

    fn mission_recorded(&self, sysid: Sysid) {
        self.book.mark(sysid);
    }
}

/// The mounts the upload gate compares the survey camera with: what each station holds now, the
/// part resolved in the catalog. A catalog that cannot be read leaves the camera unknown.
pub(crate) struct RegistryMounts {
    pub payloads: Payloads,
    pub catalog: Arc<dyn CatalogRead>,
}

impl Mounts for RegistryMounts {
    fn mounted(&self, sysid: Sysid) -> BoxFuture<'_, Result<Vec<Mounted>, MountsUnreadable>> {
        Box::pin(async move {
            let now = self
                .payloads
                .audit_time(None)
                .await
                .map_err(|_| MountsUnreadable)?;
            let mounts = self
                .payloads
                .mounts_at(sysid, &now)
                .await
                .map_err(|_| MountsUnreadable)?;
            let mut mounted = Vec::with_capacity(mounts.len());
            for mount in mounts {
                let detail = self
                    .catalog
                    .resolve(mount.part)
                    .await
                    .map_err(|_| MountsUnreadable)?;
                mounted.push(Mounted {
                    station: mount.station.as_str().to_owned(),
                    camera: detail.and_then(mounted_camera),
                });
            }
            Ok(mounted)
        })
    }
}

fn mounted_camera(detail: PartDetail) -> Option<MountedCamera> {
    let PartSummary {
        vendor,
        model_name,
        spec,
        ..
    } = detail.summary;
    match spec {
        PartSpec::Camera { camera } | PartSpec::GimbalCamera { camera, .. } => {
            Some(MountedCamera {
                name: format!("{vendor} {model_name}"),
                spec: camera,
            })
        }
        _ => None,
    }
}

/// The companions the upload gate asks, through the registry's capability facts. A vehicle the
/// registry does not know has no companion.
pub(crate) struct RegistryCompanions(pub Arc<RegistryFacts>);

impl Companions for RegistryCompanions {
    fn ask(&self, sysid: Sysid, within: Duration) -> BoxFuture<'_, CapabilityAsk> {
        Box::pin(async move {
            let started = tokio::time::Instant::now();
            let rows = self
                .0
                .refresh_where(|id| id == sysid.get(), within, within)
                .await;
            let asked_for = started.elapsed();
            rows.into_iter()
                .find(|(registered, _)| registered.vehicle.sysid == sysid.get())
                .map_or(CapabilityAsk::NoCompanion, |(registered, asked)| {
                    capability_ask(&registered.vehicle.observed, asked, asked_for)
                })
        })
    }
}

/// What the upload shares with the rest of the assembly.
pub(crate) struct UploadParts {
    pub store: Store,
    pub library: Library,
    pub params: fleet_setup::params::Params,
    /// The safety push's vehicle and pass cache, shared with the safety routes and the start
    /// check.
    pub safety: Arc<dyn SafetyVehicle>,
    pub cache: PassCache,
    pub fences: Arc<dyn FenceSource>,
    pub terrain: Terrain,
    pub spatial_host: Arc<dyn SpatialHost>,
    pub limit: Arc<dyn AltitudeLimit>,
    /// The upload gate's mounts and companions (spec appendix C-1, C-2).
    pub mounts: Arc<dyn Mounts>,
    pub companions: Arc<dyn Companions>,
}

/// The upload's vehicle, gate and shared parts, for its routes and the rehearsal's. Starts the
/// held-mission book on the current runtime.
pub(crate) fn api(ops: &Ops, parts: UploadParts) -> UploadApi {
    UploadApi {
        vehicle: Arc::new(VehicleUpload {
            states: Arc::clone(&ops.vehicles),
            params: parts.params,
            manager: ops.manager.clone(),
            commander: ops.commander.clone(),
            transfer: Arc::new(ops.manager.clone()),
            book: MissionBook::spawn(parts.store.clone(), ops.fleet.clone()),
        }),
        gate: Arc::new(CaptureGate {
            mounts: parts.mounts,
            companions: parts.companions,
            reader: Arc::clone(&parts.safety) as Arc<dyn SafetyReader>,
        }),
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
#[path = "upload_gate_tests.rs"]
mod gate_tests;

#[cfg(test)]
mod resume_tests {
    use ops_api::{
        Armed, ArmedBasis, Availabilities, Availability, Fresh, Mode, Stamp, VehicleOrigin,
    };
    use serde_json::{Value, json};

    use super::*;

    fn stopped(step: ResumeStage, fault: ResumeFault) -> ResumeStepFailure {
        resume_failure(ResumeStopped {
            step,
            sent: vec![ResumeStage::SetCurrent],
            fault,
        })
    }

    fn reply(failure: &ResumeStepFailure) -> (&'static str, u16, Value) {
        (
            failure.code,
            failure.status.as_u16(),
            Value::Object(failure.params.clone()),
        )
    }

    #[test]
    fn a_vehicle_no_longer_landed_answers_as_the_route_would() {
        for reason in [
            RejectReason::Unknown(FieldGroup::Armed),
            RejectReason::Stale(FieldGroup::Armed),
        ] {
            let failure = stopped(
                ResumeStage::SetCurrent,
                ResumeFault::Issue(IssueError::Rejected(reason)),
            );
            assert_eq!(reply(&failure), ("resume_state_unknown", 409, json!({})));
        }
        let armed = stopped(
            ResumeStage::SetCurrent,
            ResumeFault::Issue(IssueError::Rejected(RejectReason::AlreadyArmed)),
        );
        assert_eq!(reply(&armed).0, "resume_vehicle_armed");
        let held = stopped(
            ResumeStage::SetCurrent,
            ResumeFault::Issue(IssueError::Rejected(RejectReason::PadOrderHeld {
                waiting_for: None,
            })),
        );
        assert_eq!(reply(&held), ("pad_order_held", 409, json!({})));
    }

    #[test]
    fn each_fault_keeps_its_own_code_and_status() {
        let cases = [
            (
                ResumeFault::Issue(IssueError::Overtaken),
                ("overtaken", 409, json!({})),
            ),
            (
                ResumeFault::SetCurrent(MissionError::Busy),
                ("mission_busy", 409, json!({ "onboard": "untouched" })),
            ),
            (
                ResumeFault::SetCurrentUnconfirmed,
                ("set_current_unconfirmed", 504, json!({})),
            ),
            (
                ResumeFault::ArmUnconfirmed,
                ("arm_unconfirmed", 504, json!({})),
            ),
            (
                ResumeFault::TakenOver {
                    mode: Some(Mode::Unknown { custom_mode: None }),
                },
                ("resume_taken_over", 409, json!({ "mode": null })),
            ),
        ];
        for (fault, want) in cases {
            let failure = stopped(ResumeStage::Arm, fault.clone());
            assert_eq!(reply(&failure), want, "{fault:?}");
            assert_eq!(failure.step, ResumeStep::Arm);
            assert_eq!(failure.sent, [ResumeStep::SetCurrent]);
        }
    }

    #[test]
    fn an_untrusted_vehicle_shows_nothing_but_that() {
        let now = Stamp::now();
        let mut snapshot = VehicleSnapshot::unobserved(
            Sysid::new(2).unwrap(),
            VehicleOrigin::Real,
            LinkState::NeverSeen,
            IdentityState::Conflict { links: Vec::new() },
            Availabilities::from_fn(|_| Availability::Allowed),
            now,
        );
        snapshot.armed = Fresh::observed((Armed::Armed, ArmedBasis::Telemetry), now);
        let view = vehicle_view(&snapshot, now.mono);
        assert!(!view.trusted);
        assert_eq!(
            (view.armed_fresh, view.armed_last, view.armed_basis),
            (None, None, None)
        );

        snapshot.identity = IdentityState::Ok;
        let view = vehicle_view(&snapshot, now.mono);
        assert_eq!(view.armed_last, Some(Armed::Armed));
        let later = vehicle_view(&snapshot, now.mono + ops_api::STALE_AFTER);
        assert_eq!(
            (later.armed_fresh, later.armed_last),
            (None, Some(Armed::Armed)),
            "the last armed value however old"
        );
    }
}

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
