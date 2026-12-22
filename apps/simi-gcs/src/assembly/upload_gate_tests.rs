//! The upload gate's registry adapters (G5-30): the companion asked now through the capability
//! facts, and the mounts resolved in the catalog. The gate itself is `tests/appendix_c.rs`.

use std::collections::BTreeSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use catalog_api::{
    CameraSpec, CatalogFuture, CatalogUnavailable, PartId, PartKind, PartRef, Shutter,
};
use fleet_registry::{MountRequest, PayloadUnitInput};
use ops_api::{MissionError, ParamError, ParamName, ParamReading};
use ops_mission::plan::{RallyPoint, SlotRef, StepRef};
use ops_mission::safety::{FenceSet, RallyFault, VehicleIdentity};
use ops_mission::{Expanded, OrderedMission};
use serde_json::json;
use simi_http::{Actor, Role};
use simi_mavlink::Firmware;
use simi_mavlink::mavlink::dialects::ardupilotmega::{MavCmd, MavFrame};

use super::*;
use crate::assembly::models::CapabilityAnswer;
use crate::assembly::models::tests::{companion, fleet, secs};
use crate::assembly::upload_gate::{CAPABILITY_ASK, UnknownReason};
use ops_mission::upload::UploadGate;

fn sysid(value: u8) -> Sysid {
    Sysid::new(value).unwrap()
}

fn answered(status: u16, body: &[u8]) -> CapabilityAnswer {
    CapabilityAnswer::Answered {
        status,
        body: body.to_vec(),
    }
}

fn words(words: &[&str]) -> CapabilityAsk {
    CapabilityAsk::Report(Some(words.iter().map(|word| (*word).to_owned()).collect()))
}

#[tokio::test]
async fn the_companion_is_asked_now_and_a_cached_report_never_answers() {
    let fleet = fleet().await;
    let one = companion(1);
    fleet.enroll(1, &one).await;
    let companions = RegistryCompanions(Arc::new(RegistryFacts::new(
        fleet.registry.clone(),
        fleet.agents.clone(),
    )));
    let photo = json!({ "capabilities": ["mission_photo"] }).to_string();

    fleet
        .agents
        .script(&one, answered(200, photo.as_bytes()), Duration::ZERO);
    assert_eq!(
        companions.ask(sysid(1), CAPABILITY_ASK).await,
        words(&["mission_photo"])
    );
    assert_eq!(fleet.agents.calls_to(one.address), 1);

    let cases = [
        (CapabilityAnswer::Unreachable, UnknownReason::Unreachable),
        (answered(404, b""), UnknownReason::AgentTooOld),
        (answered(200, b"not json"), UnknownReason::Unreadable),
    ];
    for (answer, reason) in cases {
        fleet.agents.script(&one, answer, Duration::ZERO);
        assert_eq!(
            companions.ask(sysid(1), CAPABILITY_ASK).await,
            CapabilityAsk::Unknown(reason),
            "{reason:?}: the report cached from the first ask lists mission_photo"
        );
    }

    fleet.agents.script(&one, no_list(), Duration::ZERO);
    assert_eq!(
        companions.ask(sysid(1), CAPABILITY_ASK).await,
        CapabilityAsk::Report(None),
        "a fresh report without a list"
    );
    assert_eq!(fleet.agents.calls_to(one.address), 5, "every upload asks");
}

fn no_list() -> CapabilityAnswer {
    answered(200, json!({ "compute": null }).to_string().as_bytes())
}

#[tokio::test]
async fn an_ask_past_its_deadline_is_timed_out() {
    let fleet = fleet().await;
    let one = companion(1);
    fleet.enroll(1, &one).await;
    let companions = RegistryCompanions(Arc::new(RegistryFacts::new(
        fleet.registry.clone(),
        fleet.agents.clone(),
    )));
    let photo = json!({ "capabilities": ["mission_photo"] }).to_string();
    fleet.agents.script(
        &one,
        answered(200, photo.as_bytes()),
        CAPABILITY_ASK + secs(1),
    );
    tokio::time::pause();

    assert_eq!(
        companions.ask(sysid(1), CAPABILITY_ASK).await,
        CapabilityAsk::Unknown(UnknownReason::TimedOut)
    );
}

#[tokio::test]
async fn a_vehicle_not_registered_has_no_companion() {
    let fleet = fleet().await;
    let one = companion(1);
    fleet.enroll(1, &one).await;
    fleet.agents.script(&one, no_list(), Duration::ZERO);
    let companions = RegistryCompanions(Arc::new(RegistryFacts::new(
        fleet.registry.clone(),
        fleet.agents.clone(),
    )));

    assert_eq!(
        companions.ask(sysid(2), CAPABILITY_ASK).await,
        CapabilityAsk::NoCompanion
    );
    assert_eq!(
        fleet.agents.calls_to(one.address),
        0,
        "only sysid 2 is asked"
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Catalog {
    Serving,
    Unavailable,
    /// Every revision is gone.
    Empty,
}

/// `cam` revision 1 is a camera made by "Vendor Model", `pod` revision 1 a payload that is not.
struct FakeCatalog(Mutex<Catalog>);

fn camera() -> CameraSpec {
    CameraSpec {
        sensor_width_m: 0.0132,
        sensor_height_m: 0.0088,
        focal_length_m: 0.0088,
        hfov_rad: None,
        image_width_px: 5472,
        image_height_px: 3648,
        shutter: Shutter::Mechanical,
        min_capture_interval_s: 1.0,
        optical_zoom_max_ratio: 1.0,
        digital_zoom_max_ratio: 1.0,
        video_width_px: 3840,
        video_height_px: 2160,
        video_frame_rate_hz: 30.0,
        f_number: 2.8,
    }
}

impl CatalogRead for FakeCatalog {
    fn parts(
        &self,
        _: Option<PartKind>,
    ) -> CatalogFuture<'_, Result<Vec<PartSummary>, CatalogUnavailable>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn resolve(
        &self,
        part: PartRef,
    ) -> CatalogFuture<'_, Result<Option<PartDetail>, CatalogUnavailable>> {
        let state = *self.0.lock().unwrap();
        Box::pin(async move {
            let spec = match (state, part.id.as_str(), part.revision) {
                (Catalog::Unavailable, ..) => return Err(CatalogUnavailable),
                (Catalog::Empty, ..) => return Ok(None),
                (Catalog::Serving, "cam", 1) => PartSpec::Camera { camera: camera() },
                (Catalog::Serving, "pod", 1) => PartSpec::MiscPayload,
                _ => return Ok(None),
            };
            Ok(Some(PartDetail {
                summary: PartSummary {
                    part,
                    vendor: "Vendor".to_owned(),
                    model_name: "Model".to_owned(),
                    spec,
                    has_photo: false,
                    shipped_update_available: false,
                },
                source_urls: Vec::new(),
                note: None,
                items: serde_json::Map::new(),
            }))
        })
    }
}

fn admin() -> Actor {
    Actor::User {
        id: 1,
        username: "admin".to_owned(),
        role: Role::Admin,
    }
}

#[tokio::test]
async fn mounts_resolve_each_station_and_an_unreadable_catalog_is_unreadable() {
    let fleet = fleet().await;
    fleet.enroll(1, &companion(1)).await;
    let catalog = Arc::new(FakeCatalog(Mutex::new(Catalog::Serving)));
    let payloads = Payloads::new(fleet.registry.clone(), catalog.clone());
    for (part, station) in [("cam", "primary"), ("pod", "secondary")] {
        let unit = payloads
            .create_unit(
                PayloadUnitInput {
                    part: PartRef {
                        id: PartId::parse(part).unwrap(),
                        revision: 1,
                    },
                    serial: None,
                    notes: String::new(),
                },
                admin(),
            )
            .await
            .unwrap();
        payloads
            .mount(
                sysid(1),
                MountRequest {
                    station: station.to_owned(),
                    unit: unit.id.as_str().to_owned(),
                    component: None,
                },
                admin(),
            )
            .await
            .unwrap();
    }
    let mounts = RegistryMounts {
        payloads,
        catalog: catalog.clone(),
    };

    assert_eq!(
        mounts.mounted(sysid(1)).await,
        Ok(vec![
            Mounted {
                station: "primary".to_owned(),
                camera: Some(MountedCamera {
                    name: "Vendor Model".to_owned(),
                    spec: camera(),
                }),
            },
            Mounted {
                station: "secondary".to_owned(),
                camera: None,
            },
        ])
    );
    assert_eq!(
        mounts.mounted(sysid(2)).await,
        Ok(Vec::new()),
        "nothing mounted"
    );

    *catalog.0.lock().unwrap() = Catalog::Empty;
    let stations: BTreeSet<(String, bool)> = mounts
        .mounted(sysid(1))
        .await
        .unwrap()
        .into_iter()
        .map(|mounted| (mounted.station, mounted.camera.is_some()))
        .collect();
    assert_eq!(
        stations,
        BTreeSet::from([
            ("primary".to_owned(), false),
            ("secondary".to_owned(), false)
        ]),
        "a revision gone is no camera"
    );

    *catalog.0.lock().unwrap() = Catalog::Unavailable;
    assert_eq!(mounts.mounted(sysid(1)).await, Err(MountsUnreadable));
}

/// Counts what the gate asked of the vehicle; answers no read.
#[derive(Default)]
struct Untouched {
    reads: AtomicUsize,
    mounts: AtomicUsize,
    asks: AtomicUsize,
}

impl SafetyReader for Untouched {
    fn identity(&self, _: Sysid) -> Option<VehicleIdentity> {
        None
    }

    fn read_param(
        &self,
        _: Sysid,
        _: ParamName,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(ParamError::NoResponse) })
    }

    fn battery_remaining_reported(&self, _: Sysid) -> bool {
        false
    }

    fn download_rally(&self, _: Sysid) -> BoxFuture<'_, Result<Vec<RallyPoint>, RallyFault>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn download_fence(&self, _: Sysid) -> BoxFuture<'_, Result<FenceSet, MissionError>> {
        Box::pin(async { Err(MissionError::Busy) })
    }
}

impl Mounts for Untouched {
    fn mounted(&self, _: Sysid) -> BoxFuture<'_, Result<Vec<Mounted>, MountsUnreadable>> {
        self.mounts.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(Vec::new()) })
    }
}

impl Companions for Untouched {
    fn ask(&self, _: Sysid, _: Duration) -> BoxFuture<'_, CapabilityAsk> {
        self.asks.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { CapabilityAsk::NoCompanion })
    }
}

/// A PX4 mission with a distance trigger switched off and a waypoint: nothing to capture.
fn no_capture() -> OrderedMission {
    let item = |command: MavCmd, param1: f32| Expanded {
        item: WireItem {
            frame: MavFrame::MAV_FRAME_MISSION,
            command,
            current: 0,
            autocontinue: 1,
            params: [param1, 0.0, 0.0, 0.0],
            x: 0,
            y: 0,
            z: 0.0,
        },
        from: StepRef {
            slot: SlotRef::Head,
            index: 0,
        },
        patrol: None,
    };
    OrderedMission {
        firmware: Firmware::Px4,
        lane: None,
        items: vec![
            item(MavCmd::MAV_CMD_NAV_WAYPOINT, 0.0),
            item(MavCmd::MAV_CMD_DO_SET_CAM_TRIGG_DIST, 0.0),
        ],
        survey: None,
    }
}

#[tokio::test]
async fn a_mission_with_nothing_to_capture_asks_and_reads_nothing() {
    let untouched = Arc::new(Untouched::default());
    let gate = CaptureGate {
        mounts: untouched.clone(),
        companions: untouched.clone(),
        reader: untouched.clone(),
    };

    assert_eq!(gate.check(sysid(1), &no_capture()).await, Ok(()));
    assert_eq!(
        untouched.asks.load(Ordering::SeqCst),
        0,
        "no capability ask"
    );
    assert_eq!(untouched.reads.load(Ordering::SeqCst), 0, "no trigger read");
    assert_eq!(
        untouched.mounts.load(Ordering::SeqCst),
        0,
        "no survey camera"
    );
}
