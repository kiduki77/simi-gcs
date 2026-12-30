//! G4-16 rows H1 to H3: the held-mission book over a real store with every migration, rows written
//! by SQL as the upload writes them, and the product upload port's hook.

use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use ops_api::link::BoxFuture;
use ops_api::{
    Firmware, FleetSnapshot, IdentityState, LinkId, LinkState, MavlinkFrame, Priority,
    ProgressBasis, ProgressUnknown, RouteSummary, Stamp, Sysid, UploadId,
};
use ops_mission::safety::FirmwareName;
use ops_mission::upload::{MissionAtArm, mission_at_arm};
use ops_mission::vworld::SpatialHost;
use ops_mission::vworld::client::ApiKey;
use ops_vehicle::{Fences, Fleet, HeldMission, HeldMissions, LinkView, LinkViews};
use serde_json::{Value, json};
use simi_mavlink::mavlink::MavHeader;
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    HEARTBEAT_DATA, MISSION_CURRENT_DATA, MavAutopilot, MavMessage, MavModeFlag, MavType,
    MissionState as WireState,
};
use simi_store::rusqlite::params;
use simi_store::{Durability, Store, StoreError};
use tempfile::TempDir;
use tokio::sync::{broadcast, watch};

use super::MissionBook;
use crate::assembly::ops::{Ops, SettingsAltitudeLimit, SigningStart};
use crate::assembly::platform::settings::Settings;
use crate::assembly::upload::{self, UploadParts};
use crate::assembly::upload_gate::{CapabilityAsk, Companions, Mounted, Mounts, MountsUnreadable};

const L1: LinkId = LinkId::new(1);
const STARTED_MS: i64 = 1_765_188_900_000;

fn sysid(value: u8) -> Sysid {
    Sysid::new(value).expect("a vehicle sysid")
}

fn every_sysid() -> impl Iterator<Item = Sysid> {
    (1..=u8::MAX).filter_map(Sysid::new)
}

async fn open_store(dir: &TempDir) -> Store {
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store.migrate(crate::MIGRATIONS).await.unwrap();
    store
}

/// A wire of `len` items in seq order, as `mission_uploads.wire_json` stores it.
fn wire(len: usize) -> String {
    let items: Vec<Value> = (0..len)
        .map(|seq| {
            json!({
                "seq": seq, "frame": 3, "command": 16, "current": 0, "autocontinue": 1,
                "param1": 0.0, "param2": 0.0, "param3": 0.0, "param4": null,
                "x": 375_000_000, "y": 1_274_400_000, "z": 30.0,
            })
        })
        .collect();
    Value::from(items).to_string()
}

/// One `mission_uploads` row.
struct Row {
    sysid: u8,
    outcome: &'static str,
    firmware: &'static str,
    wire: String,
    /// `failure_json.onboard` of a failed row.
    onboard: Option<&'static str>,
    cleared: bool,
}

impl Row {
    fn uploaded(sysid: u8, firmware: &'static str, wire_len: usize) -> Row {
        Row {
            sysid,
            outcome: "uploaded",
            firmware,
            wire: wire(wire_len),
            onboard: None,
            cleared: false,
        }
    }
}

async fn insert(store: &Store, row: Row) -> i64 {
    store
        .write(Durability::Normal, move |tx| {
            let finished = (row.outcome != "sending").then_some(STARTED_MS + 2_000);
            let failure = row
                .onboard
                .map(|onboard| json!({"code": "mission_rejected", "onboard": onboard}).to_string());
            tx.execute(
                "INSERT INTO mission_uploads (sysid, library_key, revision, actor, \
                 started_at_ms, finished_at_ms, outcome, failure_json, record_json, wire_json, \
                 cleared_at_ms) \
                 VALUES (?1, 'north-line', 1, 'operator', ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    row.sysid,
                    STARTED_MS,
                    finished,
                    row.outcome,
                    failure,
                    json!({"firmware": row.firmware}).to_string(),
                    row.wire,
                    row.cleared.then_some(STARTED_MS + 60_000),
                ],
            )?;
            Ok::<_, StoreError>(tx.last_insert_rowid())
        })
        .await
        .unwrap()
}

async fn execute(store: &Store, sql: String) {
    store
        .write(Durability::Normal, move |tx| {
            tx.execute_batch(&sql).map_err(StoreError::from)
        })
        .await
        .unwrap();
}

/// What a fresh read of the records says `sysid` holds, by the design's count rule.
async fn fresh(store: &Store, sysid: Sysid) -> HeldMission {
    match mission_at_arm(store, sysid, i64::MAX).await {
        Ok(MissionAtArm::Uploaded(held)) => {
            let (firmware, items) = match held.firmware {
                FirmwareName::ArduPilot => (Firmware::ArduPilot, held.wire.len().checked_sub(1)),
                FirmwareName::Px4 => (Firmware::Px4, Some(held.wire.len())),
            };
            match items.and_then(|items| u16::try_from(items).ok()) {
                Some(items) => HeldMission::Upload {
                    id: UploadId(held.id),
                    firmware,
                    items,
                },
                None => HeldMission::Unknown,
            }
        }
        Ok(MissionAtArm::NoUpload) => HeldMission::NoUpload,
        Ok(MissionAtArm::Unknown) | Err(_) => HeldMission::Unknown,
    }
}

/// A fleet the test feeds: its frames and the link manager's per-vehicle views.
struct FleetRig {
    fleet: Fleet,
    frames: broadcast::Sender<MavlinkFrame>,
    views: watch::Sender<LinkViews>,
    _fences: watch::Sender<Fences>,
}

impl FleetRig {
    fn new() -> FleetRig {
        let (frames, frames_rx) = broadcast::channel(1_024);
        let (views, views_rx) = watch::channel(LinkViews::new());
        let (fences, fences_rx) = watch::channel(Fences::NotLoaded);
        let fleet = Fleet::spawn(frames_rx, views_rx, LinkViews::clone, fences_rx);
        FleetRig {
            fleet,
            frames,
            views,
            _fences: fences,
        }
    }

    fn book(&self) -> HeldMissions {
        self.fleet.held_missions().borrow().clone()
    }

    /// The link manager lists `id` alive on L1 with an open identity.
    fn join(&self, id: u8) {
        self.views.send_modify(|views| {
            views.insert(
                sysid(id),
                LinkView {
                    link: LinkState::Alive {
                        route: RouteSummary {
                            link: L1,
                            autopilot_component: 1,
                            priority: Priority(10),
                            signed: false,
                        },
                        last_heartbeat: Stamp::now(),
                    },
                    identity: IdentityState::Ok,
                    sim: false,
                    sole_boards: std::collections::BTreeMap::new(),
                },
            );
        });
    }
}

fn frame(id: u8, message: MavMessage) -> MavlinkFrame {
    MavlinkFrame {
        link: L1,
        header: MavHeader {
            system_id: u32::from(id),
            component_id: 1,
            sequence: 0,
        },
        message,
        signed: false,
        received: Stamp::now(),
    }
}

fn ardupilot_heartbeat() -> MavMessage {
    MavMessage::HEARTBEAT(HEARTBEAT_DATA {
        custom_mode: 4,
        mavtype: MavType::MAV_TYPE_QUADROTOR,
        autopilot: MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
        base_mode: MavModeFlag::MAV_MODE_FLAG_CUSTOM_MODE_ENABLED,
        ..HEARTBEAT_DATA::DEFAULT
    })
}

/// H1.
#[tokio::test]
async fn startup_scan_reads_every_record() {
    let dir = TempDir::new().unwrap();
    let store = open_store(&dir).await;
    let three = insert(&store, Row::uploaded(3, "ardupilot", 6)).await;
    insert(
        &store,
        Row {
            cleared: true,
            ..Row::uploaded(4, "ardupilot", 6)
        },
    )
    .await;
    insert(&store, Row::uploaded(5, "ardupilot", 6)).await;
    insert(
        &store,
        Row {
            outcome: "interrupted",
            ..Row::uploaded(5, "ardupilot", 6)
        },
    )
    .await;
    let six = insert(&store, Row::uploaded(6, "px4", 4)).await;
    insert(
        &store,
        Row {
            outcome: "failed",
            onboard: Some("untouched"),
            ..Row::uploaded(6, "px4", 9)
        },
    )
    .await;

    let rig = FleetRig::new();
    let book = MissionBook::spawn(store.clone(), rig.fleet.clone());
    book.settled().await;

    let held = rig.book();
    let want = |id: u8| match id {
        3 => HeldMission::Upload {
            id: UploadId(three),
            firmware: Firmware::ArduPilot,
            items: 5,
        },
        5 => HeldMission::Unknown,
        6 => HeldMission::Upload {
            id: UploadId(six),
            firmware: Firmware::Px4,
            items: 4,
        },
        _ => HeldMission::NoUpload,
    };
    for id in every_sysid() {
        assert_eq!(
            held.get(&id),
            Some(&want(id.get())),
            "sysid {}: the scan covers every sysid",
            id.get()
        );
        assert_eq!(held.get(&id).copied(), Some(fresh(&store, id).await));
    }
}

/// H2.
#[tokio::test]
async fn resolver_converges_to_the_records() {
    let dir = TempDir::new().unwrap();
    let store = open_store(&dir).await;
    let rig = FleetRig::new();
    let book = MissionBook::spawn(store.clone(), rig.fleet.clone());
    book.settled().await;

    let three = insert(
        &store,
        Row {
            outcome: "sending",
            ..Row::uploaded(3, "ardupilot", 6)
        },
    )
    .await;
    book.mark(sysid(3));
    execute(
        &store,
        format!(
            "UPDATE mission_uploads SET outcome = 'uploaded', finished_at_ms = {} WHERE id = {three}",
            STARTED_MS + 2_000
        ),
    )
    .await;
    book.mark(sysid(3));
    book.settled().await;
    assert_eq!(
        rig.book().get(&sysid(3)).copied(),
        Some(fresh(&store, sysid(3)).await)
    );
    assert_eq!(
        rig.book().get(&sysid(3)),
        Some(&HeldMission::Upload {
            id: UploadId(three),
            firmware: Firmware::ArduPilot,
            items: 5,
        }),
        "the second mark read the outcome"
    );

    insert(
        &store,
        Row {
            wire: "[]".to_owned(),
            ..Row::uploaded(7, "ardupilot", 0)
        },
    )
    .await;
    book.mark(sysid(7));
    insert(&store, Row::uploaded(8, "px4", 65_536)).await;
    book.mark(sysid(8));
    book.settled().await;
    assert_eq!(
        rig.book().get(&sysid(7)),
        Some(&HeldMission::Unknown),
        "an ArduPilot wire with no home item"
    );
    assert_eq!(
        rig.book().get(&sysid(8)),
        Some(&HeldMission::Unknown),
        "a count that does not fit u16"
    );

    let nine = insert(&store, Row::uploaded(9, "ardupilot", 6)).await;
    book.mark(sysid(9));
    book.settled().await;
    assert!(matches!(
        rig.book().get(&sysid(9)),
        Some(HeldMission::Upload { .. })
    ));
    execute(
        &store,
        format!("UPDATE mission_uploads SET wire_json = '{{' WHERE id = {nine}"),
    )
    .await;
    book.mark(sysid(9));
    book.settled().await;
    assert_eq!(
        rig.book().get(&sysid(9)),
        Some(&HeldMission::Unknown),
        "a failed read is unknown, never the old upload"
    );

    execute(
        &store,
        format!(
            "UPDATE mission_uploads SET wire_json = '{}' WHERE id = {nine}",
            wire(6)
        ),
    )
    .await;
    book.mark(sysid(10));
    book.settled().await;
    assert_eq!(
        rig.book().get(&sysid(9)),
        Some(&HeldMission::Unknown),
        "no retry: only a mark reads sysid 9 again"
    );
    book.mark(sysid(9));
    book.settled().await;
    assert_eq!(
        rig.book().get(&sysid(9)),
        Some(&HeldMission::Upload {
            id: UploadId(nine),
            firmware: Firmware::ArduPilot,
            items: 5,
        })
    );
}

struct NoAirspace;

impl SpatialHost for NoAirspace {
    fn key(&self) -> simi_http::BoxFuture<'_, Option<ApiKey>> {
        Box::pin(async { None })
    }

    fn max_age_days(&self) -> simi_http::BoxFuture<'_, u32> {
        Box::pin(async { 28 })
    }
}

struct NoMounts;

impl Mounts for NoMounts {
    fn mounted(&self, _: Sysid) -> BoxFuture<'_, Result<Vec<Mounted>, MountsUnreadable>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

struct NoCompanions;

impl Companions for NoCompanions {
    fn ask(&self, _: Sysid, _: Duration) -> BoxFuture<'_, CapabilityAsk> {
        Box::pin(async { CapabilityAsk::NoCompanion })
    }
}

/// The upload port's parts as `assemble` builds them, over `ops`.
fn upload_parts(ops: &Ops, store: &Store, dir: &TempDir) -> UploadParts {
    let library = ops_mission::Library::new(store.clone());
    let params = fleet_setup::params::Params::spawn(
        Arc::new(ops.manager.clone()),
        Arc::clone(&ops.vehicles),
        ops.manager.subscribe_frames(),
    );
    let writes =
        fleet_setup::params::ParamWrites::new(params.clone(), ops.guard.clone(), store.clone());
    let (_, safety, cache) = crate::assembly::safety::routes(
        ops,
        store.clone(),
        library.clone(),
        params.clone(),
        writes,
    );
    let settings = Settings::new(store.clone());
    UploadParts {
        store: store.clone(),
        library,
        params,
        safety,
        cache,
        fences: crate::assembly::missions::fence_source(ops.fences.clone()),
        terrain: crate::assembly::terrain::terrain(
            dir.path(),
            crate::assembly::terrain::Glo30Https::new(
                settings.clone(),
                ops_mission::terrain::GLO30_BASE_URL,
            ),
        ),
        spatial_host: Arc::new(NoAirspace),
        limit: Arc::new(SettingsAltitudeLimit::new(settings)),
        mounts: Arc::new(NoMounts),
        companions: Arc::new(NoCompanions),
    }
}

fn basis(fleet: &FleetSnapshot, id: u8) -> Option<ProgressBasis> {
    fleet
        .get(&sysid(id))?
        .mission_progress
        .value()
        .map(|progress| progress.basis)
}

fn mission_seq(fleet: &FleetSnapshot, id: u8) -> Option<u16> {
    fleet
        .get(&sysid(id))?
        .mission
        .value()
        .map(|mission| mission.seq)
}

/// H3.
#[tokio::test]
async fn progress_basis_follows_the_product_hook() {
    let dir = TempDir::new().unwrap();
    let store = open_store(&dir).await;
    let mut ops = Ops::start(
        store.clone(),
        crate::config::GcsConfig::default().mavlink_ports,
        Arc::new(|sysid: Sysid| sysid.get().to_string()),
        SigningStart::default(),
        None,
    )
    .await
    .unwrap();
    let rig = FleetRig::new();
    ops.fleet = rig.fleet.clone();
    ops.vehicles = Arc::new(rig.fleet.clone());
    let api = upload::api(&ops, upload_parts(&ops, &store, &dir));

    let mut book = rig.fleet.held_missions();
    book.wait_for(|book| book.get(&sysid(3)) == Some(&HeldMission::NoUpload))
        .await
        .unwrap();
    rig.join(3);
    rig.frames.send(frame(3, ardupilot_heartbeat())).unwrap();
    let seq = Arc::new(AtomicU16::new(1));
    let reports = tokio::spawn({
        let frames = rig.frames.clone();
        let seq = Arc::clone(&seq);
        async move {
            let mut ticks = tokio::time::interval(Duration::from_millis(50));
            loop {
                ticks.tick().await;
                let current = MavMessage::MISSION_CURRENT(MISSION_CURRENT_DATA {
                    seq: seq.load(Ordering::SeqCst),
                    total: 5,
                    mission_state: WireState::MISSION_STATE_ACTIVE,
                    ..MISSION_CURRENT_DATA::DEFAULT
                });
                let _ = frames.send(frame(3, current));
            }
        }
    });
    let mut fleet = ops.vehicles.subscribe();
    fleet
        .wait_for(|fleet| {
            basis(fleet, 3) == Some(ProgressBasis::Unknown(ProgressUnknown::NoRecord))
        })
        .await
        .unwrap();

    let id = insert(
        &store,
        Row {
            outcome: "sending",
            ..Row::uploaded(3, "ardupilot", 6)
        },
    )
    .await;
    seq.store(2, Ordering::SeqCst);
    fleet
        .wait_for(|fleet| mission_seq(fleet, 3) == Some(2))
        .await
        .unwrap();
    assert_eq!(
        basis(&fleet.borrow(), 3),
        Some(ProgressBasis::Unknown(ProgressUnknown::NoRecord)),
        "no call, no change"
    );

    api.vehicle.mission_recorded(sysid(3));
    fleet
        .wait_for(|fleet| {
            basis(fleet, 3) == Some(ProgressBasis::Unknown(ProgressUnknown::RecordUnknown))
        })
        .await
        .unwrap();

    execute(
        &store,
        format!(
            "UPDATE mission_uploads SET outcome = 'uploaded', finished_at_ms = {} WHERE id = {id}",
            STARTED_MS + 2_000
        ),
    )
    .await;
    api.vehicle.mission_recorded(sysid(3));
    fleet
        .wait_for(|fleet| {
            matches!(
                basis(fleet, 3),
                Some(ProgressBasis::Upload { upload, .. }) if upload == UploadId(id)
            )
        })
        .await
        .unwrap();
    assert_eq!(
        basis(&fleet.borrow(), 3),
        Some(ProgressBasis::Upload {
            upload: UploadId(id),
            total_items: 5,
            current_item: ops_api::ItemNumber::new(2),
            reached_item: None,
        })
    );

    execute(
        &store,
        format!(
            "UPDATE mission_uploads SET cleared_at_ms = {} WHERE id = {id}",
            STARTED_MS + 60_000
        ),
    )
    .await;
    api.vehicle.mission_recorded(sysid(3));
    fleet
        .wait_for(|fleet| {
            basis(fleet, 3) == Some(ProgressBasis::Unknown(ProgressUnknown::NoRecord))
        })
        .await
        .unwrap();
    reports.abort();
}
