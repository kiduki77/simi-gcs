//! Onboard fences (spec OPS-17) against a scripted flight controller: a vehicle has a record only
//! after its fence read back exactly as sent, and clearing an armed vehicle's fence takes a second
//! confirmation (`GuardSite::OnboardFenceClear`).

mod support;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use ops_api::link::BoxFuture;
use ops_api::{
    ArmedGuard, Downloaded, FenceKind, FenceName, IdentityState, LinkAdminError, LinkControl,
    LinkId, LinkSigning, LinkSpec, LinkStatus, MissionError, MissionTransfer, Onboard, ParamError,
    ParamName, ParamReading, SendError, Sysid, SystemClock, TargetComponent, VehicleStates,
};
use ops_vehicle::Fences;
use ops_vehicle::fence::{
    AppliesTo, BreachAction, Fence, FenceSet, OnboardError, OnboardFences, SetHash,
};
use simi_geo::{LonLat, ValidPolygon};
use simi_http::{Actor, Role};
use simi_mavlink::mavlink::dialects::ardupilotmega::MISSION_ITEM_INT_DATA;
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

#[derive(Clone)]
struct Vehicle {
    takes: Arc<Mutex<Takes>>,
    stored: Arc<Mutex<Vec<MISSION_ITEM_INT_DATA>>>,
    params: Arc<Mutex<BTreeMap<String, i64>>>,
}

impl Vehicle {
    fn ardupilot() -> Self {
        let params = [("FENCE_ENABLE", 0), ("FENCE_TYPE", 3), ("FENCE_ACTION", 0)]
            .map(|(name, value)| (name.to_owned(), value));
        Self {
            takes: Arc::new(Mutex::new(Takes::Whole)),
            stored: Arc::default(),
            params: Arc::new(Mutex::new(params.into())),
        }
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
            self.stored.lock().unwrap().clear();
            Ok(())
        })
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

    fn set_link_signing(
        &self,
        _: LinkId,
        _: Option<LinkSigning>,
    ) -> BoxFuture<'_, Result<(), LinkAdminError>> {
        unimplemented!("parameters only")
    }

    fn send_command(
        &self,
        _: Sysid,
        _: TargetComponent,
        _: MavCommand,
    ) -> BoxFuture<'_, Result<(), SendError>> {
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

impl Gcs {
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
        .upload(sysid(1), names(&["field"]), BreachAction::Land, admin())
        .await
        .unwrap();
    *gcs.vehicle.takes.lock().unwrap() = Takes::HalfThenSilent;

    let failed = gcs
        .onboard
        .upload(
            sysid(1),
            names(&["field", "school"]),
            BreachAction::Land,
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
    assert_eq!(audits.last().unwrap().1["outcome"], "fence_no_response");
    assert_eq!(audits.last().unwrap().1["onboard"], "unknown");
}

#[tokio::test]
async fn a_read_back_that_differs_is_never_recorded() {
    let gcs = gcs().await;
    gcs.vehicle_seen(false).await;
    *gcs.vehicle.takes.lock().unwrap() = Takes::Shifted;

    let failed = gcs
        .onboard
        .upload(sysid(1), names(&["field"]), BreachAction::Brake, admin())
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
        .upload(sysid(1), names(&["field"]), BreachAction::Rtl, admin())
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
            .upload(sysid(1), names(&["field"]), BreachAction::Rtl, admin())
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
                .upload(sysid(1), fences, BreachAction::Rtl, admin())
                .await,
            Err(refused)
        );
    }
    gcs.fences.send_replace(Fences::NotLoaded);
    assert_eq!(
        gcs.onboard
            .upload(sysid(1), names(&["field"]), BreachAction::Rtl, admin())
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

#[tokio::test]
async fn b_site_onboard_fence_clear() {
    let gcs = gcs().await;
    gcs.vehicle_seen(false).await;
    gcs.onboard
        .upload(sysid(1), names(&["field"]), BreachAction::Rtl, admin())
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
    assert_eq!(params["confirmed"], true);
    assert_eq!(params["guard_site"], "onboard_fence_clear");
    assert_eq!(params["vehicle_name"], "drone 1");
    assert_eq!(params["reason"], "armed");

    gcs.rig.send(L1, 1, heartbeat(GUIDED, false));
    settle().await;
    gcs.onboard.clear(sysid(1), None, admin()).await.unwrap();
    assert_eq!(gcs.audits().await.pop().unwrap().1["confirmed"], false);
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
