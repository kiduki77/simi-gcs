//! Onboard fences (spec OPS-17) against a scripted flight controller: a vehicle has a record only
//! after its fence read back exactly as sent, uploading to or clearing an armed vehicle's fence
//! takes a second confirmation (`GuardSite::OnboardFenceUpload`, `GuardSite::OnboardFenceClear`),
//! and no upload makes a flying vehicle breach the fence it receives.

mod support;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ops_api::link::{BoxFuture, CommandAnswer};
use ops_api::{
    ArmedGuard, Availability, Downloaded, FenceKind, FenceName, IdentityState, LinkAdminError,
    LinkControl, LinkId, LinkSpec, LinkStatus, MissionError, MissionTransfer, Onboard, ParamError,
    ParamName, ParamReading, RejectReason, Sysid, SystemClock, TargetComponent, VehicleStates,
    Verb,
};
use ops_vehicle::Fences;
use ops_vehicle::fence::{
    AppliesTo, BreachAction, Fence, FenceSet, OnboardError, OnboardFences, SetHash,
};
use simi_geo::{LonLat, ValidPolygon};
use simi_http::{Actor, DomainError, Role};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    GLOBAL_POSITION_INT_DATA, MISSION_ITEM_INT_DATA, MavMessage, MavType,
};
use simi_mavlink::{
    FencePolygon, IntType, MavCommand, MissionKind, ParamType, ParamValue, fence_codec,
};
use simi_store::{Store, StoreError};
use support::*;
use tokio::sync::watch;

/// How the scripted vehicle takes an upload.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Takes {
    Whole,
    /// Stores the first half, then goes silent.
    HalfThenSilent,
    /// Accepts, but stores the first vertex one unit (about 1 cm) off.
    Shifted,
}

type Hook = Box<dyn FnOnce() + Send>;

#[derive(Clone)]
struct Vehicle {
    takes: Arc<Mutex<Takes>>,
    stored: Arc<Mutex<Vec<MISSION_ITEM_INT_DATA>>>,
    params: Arc<Mutex<BTreeMap<String, i64>>>,
    /// Every write in order: `NAME=value`, `items`, `clear`.
    writes: Arc<Mutex<Vec<String>>>,
    /// Runs once, right after the vehicle stores uploaded items.
    after_items: Arc<Mutex<Option<Hook>>>,
}

impl Vehicle {
    fn ardupilot() -> Self {
        let params = [("FENCE_ENABLE", 0), ("FENCE_TYPE", 3), ("FENCE_ACTION", 0)]
            .map(|(name, value)| (name.to_owned(), value));
        Self {
            takes: Arc::new(Mutex::new(Takes::Whole)),
            stored: Arc::default(),
            params: Arc::new(Mutex::new(params.into())),
            writes: Arc::default(),
            after_items: Arc::default(),
        }
    }

    fn writes(&self) -> Vec<String> {
        self.writes.lock().unwrap().clone()
    }

    fn untouched(&self) -> bool {
        self.writes().is_empty()
    }

    fn param(&self, name: &str) -> i64 {
        self.params.lock().unwrap()[name]
    }

    fn set_param(&self, name: &str, value: i64) {
        self.params.lock().unwrap().insert(name.to_owned(), value);
    }

    fn items(&self) -> Vec<MISSION_ITEM_INT_DATA> {
        self.stored.lock().unwrap().clone()
    }

    fn reading(name: &ParamName, value: i64) -> ParamReading {
        ParamReading {
            name: name.clone(),
            value: ParamValue::Int(value),
            ty: ParamType::Int(IntType::I8),
            index: 0,
            count: 1,
        }
    }
}

impl MissionTransfer for Vehicle {
    fn upload_fence(
        &self,
        _: Sysid,
        polygons: Vec<FencePolygon>,
    ) -> BoxFuture<'_, Result<(), MissionError>> {
        Box::pin(async move {
            let items = fence_codec::encode(&polygons).map_err(MissionError::Codec)?;
            let mut wire: Vec<MISSION_ITEM_INT_DATA> = items
                .iter()
                .enumerate()
                .map(|(seq, item)| item.to_wire(seq as u16, 255, 0, MissionKind::Fence))
                .collect();
            self.writes.lock().unwrap().push("items".to_owned());
            let takes = *self.takes.lock().unwrap();
            match takes {
                Takes::Whole => {}
                Takes::HalfThenSilent => {
                    wire.truncate(wire.len() / 2);
                    *self.stored.lock().unwrap() = wire;
                    return Err(MissionError::NoResponse {
                        onboard: Onboard::Unknown,
                    });
                }
                Takes::Shifted => wire[0].x += 1,
            }
            *self.stored.lock().unwrap() = wire;
            let hook = self.after_items.lock().unwrap().take();
            if let Some(hook) = hook {
                hook();
                settle().await;
            }
            Ok(())
        })
    }

    fn download_fence(
        &self,
        _: Sysid,
    ) -> BoxFuture<'_, Result<Downloaded<Vec<FencePolygon>>, MissionError>> {
        Box::pin(async move {
            let wire = self.items();
            let decoded = fence_codec::decode(&wire);
            Ok(Downloaded { wire, decoded })
        })
    }

    fn clear_fence(&self, _: Sysid) -> BoxFuture<'_, Result<(), MissionError>> {
        Box::pin(async move {
            self.writes.lock().unwrap().push("clear".to_owned());
            self.stored.lock().unwrap().clear();
            Ok(())
        })
    }

    fn set_mission_current(&self, _: Sysid, _: u16) -> BoxFuture<'_, Result<(), MissionError>> {
        unimplemented!("fences only")
    }
}

impl LinkControl for Vehicle {
    fn add_link(&self, _: LinkSpec) -> BoxFuture<'_, Result<LinkId, LinkAdminError>> {
        unimplemented!("parameters only")
    }

    fn remove_link(&self, _: LinkId) -> BoxFuture<'_, Result<(), LinkAdminError>> {
        unimplemented!("parameters only")
    }

    fn link_statuses(&self) -> Vec<LinkStatus> {
        Vec::new()
    }

    fn queue_command(
        &self,
        _: Sysid,
        _: TargetComponent,
        _: MavCommand,
        _: ops_api::QueuedBy,
        _: ops_api::EarlierCopies,
    ) -> BoxFuture<'_, CommandAnswer> {
        unimplemented!("parameters only")
    }

    fn stop_resends(&self, _: Sysid, _: Option<MavCommand>) -> BoxFuture<'_, ()> {
        unimplemented!("parameters only")
    }

    fn read_param(
        &self,
        _: Sysid,
        name: ParamName,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
        let value = self.params.lock().unwrap().get(name.as_str()).copied();
        Box::pin(async move {
            value
                .map(|value| Self::reading(&name, value))
                .ok_or(ParamError::NoResponse)
        })
    }

    fn write_param(
        &self,
        _: Sysid,
        name: ParamName,
        value: f64,
        _: ParamType,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
        self.set_param(name.as_str(), value as i64);
        self.writes
            .lock()
            .unwrap()
            .push(format!("{}={}", name.as_str(), value as i64));
        Box::pin(async move { Ok(Self::reading(&name, value as i64)) })
    }

    fn fetch_params(&self, _: Sysid) -> BoxFuture<'_, Result<Vec<ParamReading>, ParamError>> {
        unimplemented!("parameters only")
    }
}

fn square(name: &str, kind: FenceKind, lon: f64, lat: f64, side: f64) -> Fence {
    let ring = [
        (lon, lat),
        (lon + side, lat),
        (lon + side, lat + side),
        (lon, lat + side),
    ]
    .into_iter()
    .map(|(lon, lat)| LonLat { lon, lat })
    .collect();
    Fence::new(
        FenceName::new(name).unwrap(),
        kind,
        ValidPolygon::from_ring(ring).unwrap(),
        AppliesTo::All,
        1,
        "admin".to_owned(),
        0,
    )
}

fn names(names: &[&str]) -> Vec<FenceName> {
    names
        .iter()
        .map(|name| FenceName::new(name).unwrap())
        .collect()
}

fn admin() -> Actor {
    Actor::User {
        id: 1,
        username: "admin".to_owned(),
        role: Role::Admin,
    }
}

struct Gcs {
    rig: Rig,
    vehicle: Vehicle,
    fences: watch::Sender<Fences>,
    store: Store,
    onboard: OnboardFences,
    _dir: tempfile::TempDir,
}

async fn gcs() -> Gcs {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, ops_vehicle::fence::MIGRATIONS])
        .await
        .unwrap();
    let rig = Rig::new();
    let vehicle = Vehicle::ardupilot();
    let set = FenceSet::new([
        square("field", FenceKind::KeepIn, 127.0, 37.49, 0.02),
        square("school", FenceKind::KeepOut, 127.012, 37.502, 0.002),
    ]);
    let fences = watch::Sender::new(Fences::Loaded(Arc::new(set)));
    let states: Arc<dyn VehicleStates> = Arc::new(rig.fleet.clone());
    let onboard = OnboardFences::new(
        Arc::new(vehicle.clone()),
        Arc::new(vehicle.clone()),
        Arc::clone(&states),
        ArmedGuard::new(states, Arc::new(SystemClock)),
        Arc::new(SystemClock),
        fences.subscribe(),
        store.clone(),
        Arc::new(|sysid: Sysid| format!("drone {}", sysid.get())),
    );
    Gcs {
        rig,
        vehicle,
        fences,
        store,
        onboard,
        _dir: dir,
    }
}

/// A position report at `lat`, `lon`, 20 m above home.
fn at(lat: f64, lon: f64) -> MavMessage {
    MavMessage::GLOBAL_POSITION_INT(GLOBAL_POSITION_INT_DATA {
        lat: (lat * 1e7).round() as i32,
        lon: (lon * 1e7).round() as i32,
        relative_alt: 20_000,
        hdg: 9_000,
        ..GLOBAL_POSITION_INT_DATA::DEFAULT
    })
}

/// Inside "field", well clear of its edges and of "school".
const CLEAR: (f64, f64) = (37.5, 127.005);
/// North of "field".
const OUTSIDE_FIELD: (f64, f64) = (37.52, 127.01);
/// In the middle of "school".
const IN_SCHOOL: (f64, f64) = (37.503, 127.013);

fn param(error: &OnboardError, key: &str) -> serde_json::Value {
    error.params().get(key).cloned().unwrap_or_default()
}

impl Gcs {
    /// The vehicle armed and flying at `here`.
    async fn flying_at(&self, here: (f64, f64)) {
        self.rig.identity(1, IdentityState::Ok);
        self.rig.send(L1, 1, heartbeat(GUIDED, true));
        self.rig.send(L1, 1, at(here.0, here.1));
        settle().await;
    }

    async fn upload(
        &self,
        fences: &[&str],
        action: BreachAction,
        confirm: Option<&str>,
    ) -> Result<ops_vehicle::fence::Uploaded, OnboardError> {
        self.onboard
            .upload(
                sysid(1),
                names(fences),
                action,
                confirm.map(str::to_owned),
                admin(),
            )
            .await
    }

    async fn vehicle_seen(&self, armed: bool) {
        self.rig.identity(1, IdentityState::Ok);
        self.rig.send(L1, 1, heartbeat(GUIDED, armed));
        settle().await;
        assert!(self.rig.snapshot(1).is_some(), "the fleet knows sysid 1");
    }

    async fn audits(&self) -> Vec<(String, serde_json::Value)> {
        self.store
            .read(|conn| {
                let mut statement =
                    conn.prepare("SELECT kind, params_json FROM audit_events ORDER BY id")?;
                let rows = statement
                    .query_map([], |row| Ok((row.get(0)?, row.get::<_, String>(1)?)))?
                    .collect::<Result<Vec<(String, String)>, _>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
            .into_iter()
            .map(|(kind, params)| (kind, serde_json::from_str(&params).unwrap()))
            .collect()
    }
}

#[tokio::test]
async fn an_upload_is_recorded_with_the_hash_of_what_the_vehicle_stores() {
    let gcs = gcs().await;
    gcs.vehicle_seen(false).await;

    let uploaded = gcs
        .onboard
        .upload(
            sysid(1),
            names(&["school", "field"]),
            BreachAction::Rtl,
            None,
            admin(),
        )
        .await
        .unwrap();

    assert_eq!(uploaded.vertices, 8);
    assert_eq!(uploaded.record.fences, names(&["field", "school"]));
    assert_eq!(
        uploaded.record.set_hash,
        SetHash::stored(&gcs.vehicle.items())
    );
    assert_eq!(uploaded.record.action, BreachAction::Rtl);
    assert_eq!(uploaded.record.verified_by, "user:admin");
    assert_eq!(gcs.vehicle.param("FENCE_ENABLE"), 1);
    assert_eq!(
        gcs.vehicle.param("FENCE_TYPE"),
        7,
        "the polygon bit joins the others"
    );
    assert_eq!(gcs.vehicle.param("FENCE_ACTION"), 1);
    assert_eq!(
        gcs.onboard.record(sysid(1)).await.unwrap(),
        Some(uploaded.record.clone())
    );
    let audits = gcs.audits().await;
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].0, "ops.onboard_fence.upload");
    assert_eq!(audits[0].1["outcome"], "verified");
    assert_eq!(audits[0].1["set_hash"], uploaded.record.set_hash.hex());

    let verified = gcs.onboard.verify(sysid(1), admin()).await.unwrap();
    assert!(verified.verified);
    assert_eq!(verified.readback.set_hash, uploaded.record.set_hash);
    assert_eq!(verified.registry_changed, Some(false));
}

#[tokio::test]
async fn a_partial_upload_leaves_no_record() {
    let gcs = gcs().await;
    gcs.vehicle_seen(false).await;
    gcs.onboard
        .upload(
            sysid(1),
            names(&["field"]),
            BreachAction::Land,
            None,
            admin(),
        )
        .await
        .unwrap();
    *gcs.vehicle.takes.lock().unwrap() = Takes::HalfThenSilent;

    let failed = gcs
        .onboard
        .upload(
            sysid(1),
            names(&["field", "school"]),
            BreachAction::Land,
            None,
            admin(),
        )
        .await
        .unwrap_err();

    assert_eq!(
        failed,
        OnboardError::Transfer(MissionError::NoResponse {
            onboard: Onboard::Unknown
        })
    );
    assert_eq!(
        gcs.vehicle.items().len(),
        4,
        "the vehicle holds part of the set"
    );
    assert_eq!(
        gcs.onboard.record(sysid(1)).await.unwrap(),
        None,
        "the earlier record no longer vouches for the vehicle"
    );
    let audits = gcs.audits().await;
    assert_eq!(audits.last().unwrap().1["outcome"], "failed");
    assert_eq!(audits.last().unwrap().1["error"], "fence_no_response");
    assert_eq!(audits.last().unwrap().1["onboard"], "unknown");
}

#[tokio::test]
async fn a_read_back_that_differs_is_never_recorded() {
    let gcs = gcs().await;
    gcs.vehicle_seen(false).await;
    *gcs.vehicle.takes.lock().unwrap() = Takes::Shifted;

    let failed = gcs
        .onboard
        .upload(
            sysid(1),
            names(&["field"]),
            BreachAction::Brake,
            None,
            admin(),
        )
        .await
        .unwrap_err();

    let OnboardError::NotVerified { expected, readback } = failed else {
        panic!("expected a verification failure, got {failed:?}")
    };
    assert_ne!(
        expected, readback.set_hash,
        "one unit off is a different fence"
    );
    assert!(readback.enabled);
    assert_eq!(readback.action, Some(BreachAction::Brake));
    assert_eq!(gcs.onboard.record(sysid(1)).await.unwrap(), None);
}

#[tokio::test]
async fn a_verify_that_finds_the_vehicle_changed_drops_the_record() {
    let gcs = gcs().await;
    gcs.vehicle_seen(false).await;
    gcs.onboard
        .upload(
            sysid(1),
            names(&["field"]),
            BreachAction::Rtl,
            None,
            admin(),
        )
        .await
        .unwrap();
    gcs.fences.send_modify(|fences| {
        *fences = Fences::Loaded(Arc::new(FenceSet::new([square(
            "field",
            FenceKind::KeepIn,
            127.0,
            37.49,
            0.03,
        )])));
    });
    let verified = gcs.onboard.verify(sysid(1), admin()).await.unwrap();
    assert!(
        verified.verified,
        "the vehicle still holds what was uploaded"
    );
    assert_eq!(verified.registry_changed, Some(true));

    gcs.vehicle.set_param("FENCE_ACTION", 2);
    let verified = gcs.onboard.verify(sysid(1), admin()).await.unwrap();
    assert!(!verified.verified);
    assert_eq!(verified.readback.action, Some(BreachAction::Land));
    assert!(verified.record.is_some());
    assert_eq!(gcs.onboard.record(sysid(1)).await.unwrap(), None);
    let audits = gcs.audits().await;
    assert_eq!(audits.last().unwrap().0, "ops.onboard_fence.verify");
    assert_eq!(audits.last().unwrap().1["outcome"], "mismatch");
}

#[tokio::test]
async fn uploads_are_refused_before_anything_is_sent() {
    let gcs = gcs().await;
    assert_eq!(
        gcs.onboard
            .upload(
                sysid(1),
                names(&["field"]),
                BreachAction::Rtl,
                None,
                admin()
            )
            .await,
        Err(OnboardError::UnknownVehicle)
    );
    gcs.vehicle_seen(false).await;
    for (fences, refused) in [
        (vec![], OnboardError::NoFences),
        (
            names(&["field", "lake"]),
            OnboardError::UnknownFence(FenceName::new("lake").unwrap()),
        ),
    ] {
        assert_eq!(
            gcs.onboard
                .upload(sysid(1), fences, BreachAction::Rtl, None, admin())
                .await,
            Err(refused)
        );
    }
    gcs.fences.send_replace(Fences::NotLoaded);
    assert_eq!(
        gcs.onboard
            .upload(
                sysid(1),
                names(&["field"]),
                BreachAction::Rtl,
                None,
                admin()
            )
            .await,
        Err(OnboardError::RegistryUnread)
    );
    assert!(gcs.vehicle.items().is_empty());
    assert_eq!(gcs.vehicle.param("FENCE_ENABLE"), 0);
    assert!(
        gcs.audits().await.is_empty(),
        "nothing touched, nothing audited"
    );
}

/// A disarmed HEARTBEAT in GUIDED from an airframe of `mavtype`.
fn heartbeat_of(mavtype: MavType) -> MavMessage {
    let MavMessage::HEARTBEAT(mut data) = heartbeat(GUIDED, false) else {
        unreachable!("heartbeat() builds a HEARTBEAT")
    };
    data.mavtype = mavtype;
    MavMessage::HEARTBEAT(data)
}

#[tokio::test]
async fn an_unsupported_vehicle_gets_no_fence() {
    let gcs = gcs().await;
    gcs.rig.identity(1, IdentityState::Ok);
    gcs.rig
        .send(L1, 1, heartbeat_of(MavType::MAV_TYPE_FIXED_WING));
    settle().await;
    assert!(gcs.rig.snapshot(1).is_some(), "the plane is still shown");
    let unsupported = OnboardError::VehicleUnsupported { mav_type: 1 };
    let refused = gcs
        .upload(&["field"], BreachAction::Rtl, None)
        .await
        .unwrap_err();
    assert_eq!(refused, unsupported);
    assert_eq!(refused.code(), "vehicle_unsupported");
    assert_eq!(param(&refused, "mav_type"), 1);
    assert_eq!(
        gcs.onboard.verify(sysid(1), admin()).await.unwrap_err(),
        unsupported
    );
    assert_eq!(
        gcs.onboard.clear(sysid(1), None, admin()).await,
        Err(unsupported)
    );
    assert!(gcs.vehicle.items().is_empty());
    assert!(gcs.vehicle.untouched());
}

#[tokio::test]
async fn a_quad_that_reports_a_plane_airframe_is_refused_from_then_on() {
    let gcs = gcs().await;
    gcs.vehicle_seen(false).await;
    let preview = |gcs: &Gcs| {
        gcs.rig
            .snapshot(1)
            .unwrap()
            .availability
            .get(Verb::Arm)
            .clone()
    };
    assert_eq!(preview(&gcs), Availability::Allowed);

    gcs.rig
        .send(L1, 1, heartbeat_of(MavType::MAV_TYPE_FIXED_WING));
    settle().await;
    let unsupported = RejectReason::VehicleUnsupported { mav_type: 1 };
    assert_eq!(preview(&gcs), Availability::Blocked(unsupported));
    assert_eq!(
        gcs.upload(&["field"], BreachAction::Rtl, None)
            .await
            .unwrap_err(),
        OnboardError::VehicleUnsupported { mav_type: 1 }
    );
    assert!(gcs.vehicle.untouched());
}

#[tokio::test]
async fn b_site_onboard_fence_clear() {
    let gcs = gcs().await;
    gcs.vehicle_seen(false).await;
    gcs.onboard
        .upload(
            sysid(1),
            names(&["field"]),
            BreachAction::Rtl,
            None,
            admin(),
        )
        .await
        .unwrap();
    gcs.rig.send(L1, 1, heartbeat(GUIDED, true));
    settle().await;

    for confirm in [None, Some("drone 2"), Some("1")] {
        assert_eq!(
            gcs.onboard
                .clear(sysid(1), confirm.map(str::to_owned), admin())
                .await,
            Err(OnboardError::ConfirmRequired {
                vehicle_name: "drone 1".to_owned(),
                reason: ops_api::BlockReason::Armed,
            }),
            "{confirm:?}"
        );
    }
    assert_eq!(
        gcs.vehicle.param("FENCE_ENABLE"),
        1,
        "an unconfirmed clear leaves the fence on"
    );
    assert_eq!(gcs.vehicle.items().len(), 4);

    gcs.onboard
        .clear(sysid(1), Some("drone 1".to_owned()), admin())
        .await
        .unwrap();
    assert_eq!(gcs.vehicle.param("FENCE_ENABLE"), 0);
    assert!(gcs.vehicle.items().is_empty());
    assert_eq!(gcs.onboard.record(sysid(1)).await.unwrap(), None);
    let (kind, params) = gcs.audits().await.pop().unwrap();
    assert_eq!(kind, "ops.onboard_fence.clear");
    assert_eq!(params["outcome"], "done");
    assert_eq!(params["confirmed"], true);
    assert_eq!(params["guard_site"], "onboard_fence_clear");
    assert_eq!(params["vehicle_name"], "drone 1");
    assert_eq!(params["reason"], "armed");

    gcs.rig.send(L1, 1, heartbeat(GUIDED, false));
    settle().await;
    gcs.onboard.clear(sysid(1), None, admin()).await.unwrap();
    assert_eq!(gcs.audits().await.pop().unwrap().1["confirmed"], false);
}

#[tokio::test]
async fn a_clear_audits_how_it_ended() {
    let gcs = gcs().await;
    gcs.vehicle_seen(false).await;
    gcs.vehicle.params.lock().unwrap().remove("FENCE_ENABLE");

    let failed = gcs
        .onboard
        .clear(sysid(1), None, admin())
        .await
        .unwrap_err();

    assert_eq!(failed.code(), "fence_disable_failed");
    let (kind, params) = gcs
        .audits()
        .await
        .pop()
        .expect("the failed clear is audited");
    assert_eq!(kind, "ops.onboard_fence.clear");
    assert_eq!(params["outcome"], "failed");
    assert_eq!(params["error"], "fence_disable_failed");
    assert_eq!(params["onboard"], "untouched");
}

#[tokio::test]
async fn an_upload_never_makes_a_flying_vehicle_breach_its_new_fence() {
    for (here, fences, breached) in [
        (OUTSIDE_FIELD, vec!["field"], vec!["field"]),
        (IN_SCHOOL, vec!["field", "school"], vec!["school"]),
    ] {
        let gcs = gcs().await;
        gcs.flying_at(here).await;
        for confirm in [None, Some("drone 1")] {
            let refused = gcs
                .upload(&fences, BreachAction::Land, confirm)
                .await
                .unwrap_err();
            assert_eq!(
                refused.code(),
                "vehicle_would_breach",
                "{here:?} {confirm:?}"
            );
            assert_eq!(refused.status(), 409);
            assert_eq!(param(&refused, "fences"), serde_json::json!(breached));
            assert_eq!(param(&refused, "reason"), "wrong_side");
        }
        assert!(
            gcs.vehicle.untouched(),
            "nothing reaches the vehicle: {:?}",
            gcs.vehicle.writes()
        );
        assert!(gcs.audits().await.is_empty());
    }
}

#[tokio::test]
async fn an_upload_to_a_flying_vehicle_whose_position_is_not_fresh_is_refused() {
    let gcs = gcs().await;
    gcs.rig.identity(1, IdentityState::Ok);
    gcs.rig.send(L1, 1, heartbeat(GUIDED, true));
    settle().await;
    let unknown = gcs
        .upload(&["field"], BreachAction::Rtl, Some("drone 1"))
        .await
        .unwrap_err();
    assert_eq!(unknown.code(), "vehicle_would_breach");
    assert_eq!(param(&unknown, "reason"), "position_unknown");

    let long_ago = {
        let now = now();
        ops_api::Stamp {
            wall: now.wall - Duration::from_secs(10),
            mono: now.mono - Duration::from_secs(10),
        }
    };
    gcs.rig.send_late(L1, 1, at(CLEAR.0, CLEAR.1), long_ago);
    settle().await;
    let stale = gcs
        .upload(&["field"], BreachAction::Rtl, Some("drone 1"))
        .await
        .unwrap_err();
    assert_eq!(stale.code(), "vehicle_would_breach");
    assert_eq!(param(&stale, "reason"), "position_unknown");
    assert!(gcs.vehicle.untouched());
}

#[tokio::test]
async fn b_site_onboard_fence_upload() {
    let gcs = gcs().await;
    gcs.flying_at(CLEAR).await;

    for confirm in [None, Some("drone 2"), Some("1")] {
        let refused = gcs
            .upload(&["field", "school"], BreachAction::Rtl, confirm)
            .await
            .unwrap_err();
        assert_eq!(
            refused,
            OnboardError::ConfirmRequired {
                vehicle_name: "drone 1".to_owned(),
                reason: ops_api::BlockReason::Armed,
            },
            "{confirm:?}"
        );
    }
    assert!(gcs.vehicle.untouched());

    gcs.upload(&["field", "school"], BreachAction::Rtl, Some("drone 1"))
        .await
        .unwrap();
    assert_eq!(gcs.vehicle.param("FENCE_ENABLE"), 1);
    let (kind, params) = gcs.audits().await.pop().unwrap();
    assert_eq!(kind, "ops.onboard_fence.upload");
    assert_eq!(params["outcome"], "verified");
    assert_eq!(params["confirmed"], true);
    assert_eq!(params["guard_site"], "onboard_fence_upload");
    assert_eq!(params["vehicle_name"], "drone 1");
    assert_eq!(params["reason"], "armed");
}

#[tokio::test]
async fn ardupilot_gets_the_action_before_the_items_and_the_enable_last() {
    let gcs = gcs().await;
    gcs.vehicle_seen(false).await;
    gcs.upload(&["field"], BreachAction::Land, None)
        .await
        .unwrap();
    assert_eq!(
        gcs.vehicle.writes(),
        ["FENCE_ACTION=2", "items", "FENCE_TYPE=7", "FENCE_ENABLE=1"],
        "a fence already on never enforces the new polygon with the old action"
    );
}

#[tokio::test]
async fn a_failure_after_the_items_reports_the_vehicle_unknown_and_is_audited() {
    let gcs = gcs().await;
    gcs.vehicle_seen(false).await;
    gcs.upload(&["field"], BreachAction::Report, None)
        .await
        .unwrap();
    gcs.vehicle.params.lock().unwrap().remove("FENCE_TYPE");

    let failed = gcs
        .upload(&["field", "school"], BreachAction::Land, None)
        .await
        .unwrap_err();

    assert_eq!(failed.code(), "fence_enable_failed");
    assert_eq!(failed.onboard(), Onboard::Unknown);
    assert_eq!(param(&failed, "onboard"), "unknown");
    assert_eq!(
        gcs.vehicle.items().len(),
        8,
        "the new items are on the vehicle"
    );
    assert_eq!(gcs.onboard.record(sysid(1)).await.unwrap(), None);
    let (kind, params) = gcs.audits().await.pop().unwrap();
    assert_eq!(kind, "ops.onboard_fence.upload");
    assert_eq!(params["outcome"], "failed");
    assert_eq!(params["error"], "fence_enable_failed");
    assert_eq!(params["onboard"], "unknown");
}

#[tokio::test]
async fn a_vehicle_that_arms_during_an_upload_stops_it_before_the_fence_goes_on() {
    let gcs = gcs().await;
    gcs.vehicle_seen(false).await;
    let frames = gcs.rig.frames.clone();
    *gcs.vehicle.after_items.lock().unwrap() = Some(Box::new(move || {
        for message in [heartbeat(GUIDED, true), at(CLEAR.0, CLEAR.1)] {
            frames.send(frame(L1, 1, 1, message)).unwrap();
        }
    }));

    let stopped = gcs
        .upload(&["field"], BreachAction::Land, None)
        .await
        .unwrap_err();

    assert_eq!(stopped.code(), "confirm_required");
    assert_eq!(param(&stopped, "onboard"), "unknown");
    assert_eq!(gcs.vehicle.writes(), ["FENCE_ACTION=2", "items"]);
    assert_eq!(gcs.vehicle.param("FENCE_ENABLE"), 0);
    let (_, params) = gcs.audits().await.pop().unwrap();
    assert_eq!(params["outcome"], "blocked");
    assert_eq!(params["onboard"], "unknown");
}

#[test]
fn the_planned_hash_equals_the_hash_of_the_items_read_back() {
    let polygons = vec![FencePolygon {
        kind: fence_codec::FenceKind::Inclusion,
        vertices: (0..5)
            .map(|i| simi_mavlink::Vertex {
                lat_e7: 375_000_000 + i * 1_000,
                lon_e7: 1_270_000_000 - i * 700,
            })
            .collect(),
    }];
    let planned = fence_codec::encode(&polygons).unwrap();
    let mut read: Vec<MISSION_ITEM_INT_DATA> = planned
        .iter()
        .enumerate()
        .map(|(seq, item)| item.to_wire(seq as u16, 255, 0, MissionKind::Fence))
        .collect();
    // PX4 answers with another frame and fills the unused fields; those are not the fence.
    for item in &mut read {
        item.frame =
            simi_mavlink::mavlink::dialects::ardupilotmega::MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT;
        item.z = 12.0;
        item.autocontinue = 0;
    }
    assert_eq!(SetHash::planned(&planned), SetHash::stored(&read));
    read.swap(1, 2);
    assert_ne!(
        SetHash::planned(&planned),
        SetHash::stored(&read),
        "order is part of the fence"
    );
    read.swap(1, 2);
    read[3].param1 = 4.0;
    assert_ne!(SetHash::planned(&planned), SetHash::stored(&read));
}

mod readiness {
    use ops_vehicle::readiness::Sources;
    use ops_vehicle::{
        Check, Outcome, ReadinessCheckPort, ReadinessJudge, Thresholds, UnknownCause,
    };

    use super::*;

    impl Gcs {
        fn judge(&self) -> ReadinessJudge {
            self.judge_with(Vec::new())
        }

        fn judge_with(&self, ports: Vec<Arc<dyn ReadinessCheckPort>>) -> ReadinessJudge {
            ReadinessJudge::spawn(Sources {
                states: Arc::new(self.rig.fleet.clone()),
                link: Arc::new(self.vehicle.clone()),
                onboard: self.onboard.clone(),
                fences: self.fences.subscribe(),
                ports,
                clock: Arc::new(SystemClock),
                thresholds: Thresholds::default(),
            })
        }

        async fn link_lost(&self) {
            self.rig.lost(1);
            settle().await;
        }
    }

    async fn fence_outcome(judge: &ReadinessJudge) -> Outcome {
        let readiness = judge.of(sysid(1)).await.expect("the fleet knows sysid 1");
        readiness
            .checks
            .iter()
            .find(|check| check.id == "onboard_fence")
            .expect("an onboard fence check")
            .outcome
    }

    #[tokio::test]
    async fn the_onboard_fence_pass_ends_with_the_link_epoch_it_was_verified_in() {
        let gcs = gcs().await;
        gcs.vehicle_seen(false).await;
        gcs.upload(&["field"], BreachAction::Rtl, None)
            .await
            .unwrap();
        let judge = gcs.judge();
        assert_eq!(fence_outcome(&judge).await, Outcome::Pass);

        gcs.link_lost().await;
        assert_eq!(
            fence_outcome(&judge).await,
            Outcome::Unknown {
                cause: UnknownCause::Unreachable,
                reason: "vehicle_unreachable"
            }
        );

        gcs.vehicle.set_param("FENCE_ENABLE", 0);
        gcs.vehicle_seen(false).await;
        assert_eq!(
            fence_outcome(&judge).await,
            Outcome::Unknown {
                cause: UnknownCause::Unreadable,
                reason: "fence_unverified_since_reconnect"
            },
            "a vehicle with its fence off answers on the same sysid"
        );

        let verified = gcs.onboard.verify(sysid(1), admin()).await.unwrap();
        assert!(!verified.verified);
        assert_eq!(
            fence_outcome(&judge).await,
            Outcome::Fail {
                reason: "onboard_fence_not_verified"
            }
        );
    }

    #[tokio::test]
    async fn a_fresh_verify_after_a_reconnect_restores_the_pass() {
        let gcs = gcs().await;
        gcs.vehicle_seen(false).await;
        gcs.upload(&["field"], BreachAction::Rtl, None)
            .await
            .unwrap();
        let judge = gcs.judge();
        gcs.link_lost().await;
        gcs.vehicle_seen(false).await;
        assert_ne!(fence_outcome(&judge).await, Outcome::Pass);

        assert!(
            gcs.onboard
                .verify(sysid(1), admin())
                .await
                .unwrap()
                .verified
        );
        assert_eq!(fence_outcome(&judge).await, Outcome::Pass);
    }

    #[tokio::test]
    async fn the_onboard_fence_never_passes_for_a_vehicle_that_is_not_a_known_multirotor() {
        let gcs = gcs().await;
        let judge = gcs.judge();
        let unresolved = Outcome::Unknown {
            cause: UnknownCause::Unreadable,
            reason: "profile_unresolved",
        };
        gcs.rig.identity(1, IdentityState::Ok);
        gcs.rig.send(L1, 1, heartbeat_of(MavType::MAV_TYPE_GENERIC));
        settle().await;
        assert_eq!(fence_outcome(&judge).await, unresolved);

        gcs.vehicle_seen(false).await;
        gcs.upload(&["field"], BreachAction::Rtl, None)
            .await
            .unwrap();
        assert_eq!(fence_outcome(&judge).await, Outcome::Pass);

        gcs.rig
            .send(L1, 1, heartbeat_of(MavType::MAV_TYPE_FIXED_WING));
        settle().await;
        assert_eq!(
            fence_outcome(&judge).await,
            Outcome::Unknown {
                cause: UnknownCause::NotConfigured,
                reason: "onboard_fence_unsupported"
            }
        );

        gcs.rig.send(L1, 1, heartbeat_of(MavType::MAV_TYPE_GENERIC));
        settle().await;
        assert_eq!(
            fence_outcome(&judge).await,
            unresolved,
            "an airframe nobody resolved is not known to carry the verified fence"
        );
    }

    /// A port that never answers.
    struct Hung;

    impl ReadinessCheckPort for Hung {
        fn ids(&self) -> &'static [&'static str] {
            &["payload_power", "payload_link"]
        }

        fn checks(&self, _: Sysid) -> BoxFuture<'_, Vec<Check>> {
            Box::pin(std::future::pending())
        }
    }

    #[tokio::test]
    async fn a_port_that_does_not_answer_leaves_its_checks_unknown() {
        let gcs = gcs().await;
        gcs.vehicle_seen(false).await;
        let judge = gcs.judge_with(vec![Arc::new(Hung)]);
        let readiness = tokio::time::timeout(Duration::from_secs(2), judge.of(sysid(1)))
            .await
            .expect("the judge does not wait on the port")
            .unwrap();
        for id in Hung.ids() {
            let check = readiness.checks.iter().find(|c| c.id == *id).unwrap();
            assert_eq!(
                check.outcome,
                Outcome::Unknown {
                    cause: UnknownCause::Unreadable,
                    reason: "check_timed_out"
                }
            );
        }
    }
}
