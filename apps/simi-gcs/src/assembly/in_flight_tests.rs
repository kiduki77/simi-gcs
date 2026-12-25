//! G4-35 design rows R1, R2 and R15 (frozen): an in-flight proposal reaches the real G4-34 intake
//! through the assembly's frame decoding and the field sink, nothing becomes a mission or an upload
//! without an operator's approval, and the approved mission uploads only once the vehicle is on
//! the ground. The vehicle, the routes and the saved plans are `ops-mission`'s upload rig; the
//! flight is `ops-records`' in-flight rig, every frame encoded as MAVLink and decoded by
//! [`live_frame`]. The other frozen rows are in `crates/ops-records/tests/in_flight.rs`.

#[path = "../../../../crates/ops-records/tests/in_flight_support/mod.rs"]
mod in_flight_support;
#[allow(
    clippy::duplicate_mod,
    reason = "rehearsal_tests.rs keeps its own private copy of the upload rig"
)]
#[path = "../../../../crates/ops-mission/tests/safety_support/mod.rs"]
mod safety_support;
#[allow(
    clippy::duplicate_mod,
    reason = "rehearsal_tests.rs keeps its own private copy of the upload rig"
)]
#[path = "../../../../crates/ops-mission/tests/upload_support/mod.rs"]
mod upload_support;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::ws::Message;
use futures_util::StreamExt as _;
use ops_api::{Airborne, AltitudeLimit, FixType, MavlinkFrame, MissionState};
use ops_mission::buildings::{BuildingData, KeptVworld, PackageBuildings, Reading};
use ops_mission::http::FenceSource;
use ops_mission::reshoot::{Geoid, ReshootInputs, reshoots};
use ops_mission::vworld::Bbox;
use ops_records::in_flight::{
    CellCounts, InFlightAnalysis, InFlightBook, InFlightReason, InFlightRequest, InFlightState,
    IntakeState, LiveFrame, LiveMessage, ShutterCounts,
};
use serde_json::{Value, json};
use simi_http::{Api, ApiContext};
use simi_mavlink::mavlink::MavHeader;
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    ATTITUDE_DATA, CAMERA_TRIGGER_DATA, GIMBAL_DEVICE_ATTITUDE_STATUS_DATA,
    GLOBAL_POSITION_INT_DATA, GPS_RAW_INT_DATA, GimbalDeviceFlags, GpsFixType, HEARTBEAT_DATA,
    MISSION_CURRENT_DATA, MavAutopilot, MavMessage, MavModeFlag, MavState, MavType,
    MissionState as WireMissionState,
};
use simi_store::StoreError;
use tokio::sync::watch;

use super::live_frame;
use crate::assembly::field_analysis::FieldReshootSink;
use crate::assembly::stream::in_flight_messages;
use in_flight_support::{
    Decode, Flight, FlightConfig, N_M, Rig, RigConfig, Site, in_cut_band, target_centroids,
};
use safety_support::Vehicle;
use upload_support::{
    HOME, Operator, PREFIX, UploadRig, call_router, flat, ground, refusal,
    request as upload_request,
};

/// The in-flight vehicle is the upload rig's vehicle 1.
const VEHICLE: u8 = 1;
const REQUESTS: &str = "/api/ops/v1/reshoot-requests";
const UPLOAD: &str = "/api/ops/v1/vehicles/1/mission";

struct NoBuildings;

impl BuildingData for NoBuildings {
    fn package_buildings(&self) -> Reading<'_, Vec<PackageBuildings>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn vworld_buildings(&self, _: Bbox) -> Reading<'_, KeptVworld> {
        Box::pin(async {
            Ok(KeptVworld {
                features: Vec::new(),
                covered: true,
                truncated: false,
            })
        })
    }
}

/// Sea level [`N_M`] above the ellipsoid, as the vehicle's `alt_ellipsoid` reports it.
struct SeaLevel;

impl Geoid for SeaLevel {
    fn undulation_m(&self, _: f64, _: f64) -> Option<f64> {
        Some(N_M)
    }
}

fn fix_type(fix: FixType) -> GpsFixType {
    match fix {
        FixType::NoGps | FixType::Other(_) => GpsFixType::GPS_FIX_TYPE_NO_GPS,
        FixType::NoFix => GpsFixType::GPS_FIX_TYPE_NO_FIX,
        FixType::Fix2d => GpsFixType::GPS_FIX_TYPE_2D_FIX,
        FixType::Fix3d => GpsFixType::GPS_FIX_TYPE_3D_FIX,
        FixType::Dgps => GpsFixType::GPS_FIX_TYPE_DGPS,
        FixType::RtkFloat => GpsFixType::GPS_FIX_TYPE_RTK_FLOAT,
        FixType::RtkFixed => GpsFixType::GPS_FIX_TYPE_RTK_FIXED,
        FixType::Static => GpsFixType::GPS_FIX_TYPE_STATIC,
        FixType::Ppp => GpsFixType::GPS_FIX_TYPE_PPP,
    }
}

fn mission_state(state: MissionState) -> WireMissionState {
    match state {
        MissionState::Unknown => WireMissionState::MISSION_STATE_UNKNOWN,
        MissionState::NoMission => WireMissionState::MISSION_STATE_NO_MISSION,
        MissionState::NotStarted => WireMissionState::MISSION_STATE_NOT_STARTED,
        MissionState::Active => WireMissionState::MISSION_STATE_ACTIVE,
        MissionState::Paused => WireMissionState::MISSION_STATE_PAUSED,
        MissionState::Complete => WireMissionState::MISSION_STATE_COMPLETE,
    }
}

/// The MAVLink frame PX4 sends for what the rig's frame says.
fn on_the_wire(frame: &LiveFrame) -> MavlinkFrame {
    let message = match frame.message.clone() {
        LiveMessage::Heartbeat { armed } => {
            let mut base_mode = MavModeFlag::MAV_MODE_FLAG_CUSTOM_MODE_ENABLED;
            if armed {
                base_mode |= MavModeFlag::MAV_MODE_FLAG_SAFETY_ARMED;
            }
            MavMessage::HEARTBEAT(HEARTBEAT_DATA {
                custom_mode: 0x0404_0000,
                mavtype: MavType::MAV_TYPE_QUADROTOR,
                autopilot: MavAutopilot::MAV_AUTOPILOT_PX4,
                base_mode,
                system_status: MavState::MAV_STATE_ACTIVE,
                mavlink_version: 3,
            })
        }
        LiveMessage::GlobalPosition {
            time_boot_ms,
            lat_e7,
            lon_e7,
            alt_mm,
            relative_alt_mm,
            vx,
            vy,
            vz,
        } => MavMessage::GLOBAL_POSITION_INT(GLOBAL_POSITION_INT_DATA {
            time_boot_ms,
            lat: lat_e7,
            lon: lon_e7,
            alt: alt_mm,
            relative_alt: relative_alt_mm,
            vx,
            vy,
            vz,
            hdg: u16::MAX,
        }),
        LiveMessage::Attitude {
            time_boot_ms,
            roll,
            pitch,
            yaw,
        } => MavMessage::ATTITUDE(ATTITUDE_DATA {
            time_boot_ms,
            roll,
            pitch,
            yaw,
            ..ATTITUDE_DATA::DEFAULT
        }),
        LiveMessage::GpsRaw {
            time_usec,
            fix,
            alt_ellipsoid_mm,
            h_acc_mm,
            v_acc_mm,
        } => MavMessage::GPS_RAW_INT(GPS_RAW_INT_DATA {
            time_usec,
            fix_type: fix_type(fix),
            satellites_visible: 24,
            eph: 60,
            epv: 90,
            alt_ellipsoid: alt_ellipsoid_mm.unwrap_or(0),
            h_acc: h_acc_mm.unwrap_or(0),
            v_acc: v_acc_mm.unwrap_or(0),
            ..GPS_RAW_INT_DATA::DEFAULT
        }),
        LiveMessage::MissionCurrent { seq, state } => {
            MavMessage::MISSION_CURRENT(MISSION_CURRENT_DATA {
                seq,
                total: 64,
                mission_state: mission_state(state),
                ..MISSION_CURRENT_DATA::DEFAULT
            })
        }
        LiveMessage::CameraTrigger { time_usec, seq } => {
            MavMessage::CAMERA_TRIGGER(CAMERA_TRIGGER_DATA { time_usec, seq })
        }
        LiveMessage::GimbalAttitude {
            time_boot_ms,
            q,
            flags,
        } => MavMessage::GIMBAL_DEVICE_ATTITUDE_STATUS(GIMBAL_DEVICE_ATTITUDE_STATUS_DATA {
            time_boot_ms,
            q,
            flags: GimbalDeviceFlags::from_bits_truncate(flags),
            ..GIMBAL_DEVICE_ATTITUDE_STATUS_DATA::DEFAULT
        }),
    };
    MavlinkFrame {
        link: frame.link,
        header: MavHeader {
            system_id: u32::from(frame.sysid.get()),
            component_id: frame.component,
            sequence: 0,
        },
        message,
        signed: false,
        received: frame.received,
    }
}

/// Every frame goes over the wire and back through the assembly's decoding.
fn through_the_wire() -> Decode {
    Arc::new(|frame: LiveFrame| live_frame(&on_the_wire(&frame), &frame.identity))
}

/// The upload rig, G4-34 intake and decisions on its store, and the in-flight analyser filing
/// into that intake. The flight is the standard capture over a site at the rig's home.
struct Live {
    up: UploadRig,
    router: Router,
    rig: Rig,
    site: Site,
}

impl Live {
    async fn new() -> Live {
        let up = UploadRig::new(Vehicle::px4(), ground(flat)).await;
        up.keep_airspace(&[]).await;
        let inputs = ReshootInputs {
            terrain: up.ground.terrain.clone(),
            buildings: Arc::new(NoBuildings),
            spatial: up.spatial.clone(),
            spatial_host: Arc::clone(&up.api.spatial_host),
            fences: Arc::clone(&up.fences) as Arc<dyn FenceSource>,
            limit: Arc::clone(&up.limit) as Arc<dyn AltitudeLimit>,
            geoid: Arc::new(SeaLevel),
        };
        let (intake, decisions) = reshoots(up.rig.store.clone(), inputs, up.library.clone());
        let router = Api::new(ApiContext::new(up.rig.store.clone(), Arc::new(Operator)))
            .nest(PREFIX, ops_mission::upload::http::routes(up.api.clone()))
            .nest(
                PREFIX,
                ops_mission::reshoot::http::routes(intake.clone(), decisions),
            )
            .into_parts()
            .0;
        let rig = Rig::with(RigConfig {
            store: Some(up.rig.store.clone()),
            sink: Some(Arc::new(FieldReshootSink::new(intake))),
            decode: Some(through_the_wire()),
            paused: false,
            ..RigConfig::default()
        })
        .await;
        Live {
            up,
            router,
            rig,
            site: Site {
                origin: (HOME.lat_deg, HOME.lon_deg),
            },
        }
    }

    async fn call(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        call_router(&self.router, method, path, body).await
    }

    async fn count(&self, sql: &'static str) -> i64 {
        self.up
            .rig
            .store
            .read(move |conn| {
                conn.query_row(sql, [], |row| row.get::<_, i64>(0))
                    .map_err(StoreError::from)
            })
            .await
            .unwrap()
    }

    async fn texts(&self, sql: &'static str) -> Vec<String> {
        self.up
            .rig
            .store
            .read(move |conn| {
                let mut statement = conn.prepare(sql)?;
                let rows = statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
    }

    /// Nothing reached the vehicle and no upload was recorded.
    async fn vehicle_untouched(&self, when: &str) {
        assert!(self.up.param_sets().is_empty(), "{when}: no PARAM_SET");
        assert!(
            self.up.uploads.logical().is_empty(),
            "{when}: no mission transaction"
        );
        assert!(self.up.records().await.is_empty(), "{when}: no upload row");
    }

    /// Flies the capture over the site and waits for the in-flight analysis to end.
    async fn flown(&self) -> InFlightAnalysis {
        let flight = Flight::fly(FlightConfig {
            sysid: VEHICLE,
            site: self.site,
            ..FlightConfig::default()
        });
        self.rig.plans.set(VEHICLE, flight.plan());
        self.rig.play(&flight.events).await;
        self.rig.ended(VEHICLE).await
    }

    /// The flight proposed, the operator approves every kept target: the approval.
    async fn approved(&self) -> Value {
        let analysis = self.flown().await;
        let id = analysis.request.expect("a request").id.to_string();
        self.approved_from(&id).await
    }

    /// The operator approves every kept target of the request.
    async fn approved_from(&self, id: &str) -> Value {
        let (status, plan) = self
            .call("GET", &format!("{REQUESTS}/{id}/plan"), None)
            .await;
        assert_eq!(status, 200, "{plan}");
        let kept: Vec<Value> = plan["kept"].as_array().expect("kept targets").clone();
        assert!(!kept.is_empty(), "intake keeps the band: {plan}");
        let (status, approval) = self
            .call(
                "POST",
                &format!("{REQUESTS}/{id}/approve"),
                Some(&json!({ "sysid": VEHICLE, "accepted": kept })),
            )
            .await;
        assert_eq!(status, 200, "{approval}");
        approval
    }
}

fn upload_of(approval: &Value) -> Value {
    upload_request(
        approval["mission"]["key"].as_str().expect("a mission key"),
        approval["mission"]["revision"]
            .as_u64()
            .expect("a revision") as u32,
    )
}

// ---------------------------------------------------------------------------------------------
// R1.

#[tokio::test]
async fn inflight_proposal_requires_operator_approval() {
    let live = Live::new().await;

    let analysis = live.flown().await;

    assert_eq!(analysis.state, InFlightState::Proposed, "{analysis:?}");
    let request = analysis.request.clone().expect("a request");
    assert!(
        matches!(request.intake, IntakeState::Received | IntakeState::Planned),
        "{request:?}"
    );
    assert_eq!(
        live.texts("SELECT source FROM reshoot_requests").await,
        ["field"],
        "one request, taken in as the field analyser's"
    );
    let bodies = live.texts("SELECT body_json FROM reshoot_requests").await;
    let body: Value = serde_json::from_str(&bodies[0]).unwrap();
    assert_eq!(body["id"], request.id.to_string());
    assert_eq!(
        body["source"],
        json!({ "kind": "in_flight", "sysid": VEHICLE })
    );
    assert_eq!(body["analysis"], json!(["geometry"]));
    let filed: ops_records::field_analysis::ReshootRequest = serde_json::from_value(body).unwrap();
    let centroids = target_centroids(&live.site, &filed);
    assert!(!centroids.is_empty());
    assert!(
        centroids.iter().all(|c| in_cut_band(*c)),
        "targets over the middle line the cut left: {centroids:?}"
    );
    assert_eq!(live.count("SELECT COUNT(*) FROM missions").await, 0);
    assert_eq!(
        live.count("SELECT COUNT(*) FROM reshoot_approvals").await,
        0
    );
    live.vehicle_untouched("proposed").await;

    let approval = live.approved_from(&request.id.to_string()).await;
    let key = approval["mission"]["key"].as_str().unwrap().to_owned();
    let listed = live.up.library.list().await.unwrap();
    assert_eq!(listed.len(), 1);
    let mission = serde_json::to_value(&listed[0]).unwrap();
    assert_eq!(
        mission["source"],
        json!({ "kind": "reshoot", "request": request.id.to_string() })
    );
    assert_eq!(mission["key"], key);
    live.vehicle_untouched("approved").await;
}

// ---------------------------------------------------------------------------------------------
// R2.

#[tokio::test]
async fn inflight_append_refused_without_safety_decision() {
    let live = Live::new().await;
    let approval = live.approved().await;
    let upload = upload_of(&approval);

    for (airborne, state) in [(Airborne::Yes, "airborne"), (Airborne::Unknown, "unknown")] {
        live.up.uploads.set_airborne(airborne);
        let (status, body) = live.call("POST", UPLOAD, Some(&upload)).await;
        assert_eq!(status, 409, "{state}: {body}");
        assert_eq!(refusal(&body).0, "vehicle_airborne", "{body}");
        assert_eq!(body["params"]["state"], state, "{body}");
        live.vehicle_untouched(state).await;
    }

    live.up.uploads.set_airborne(Airborne::No);
    let (status, record) = live.call("POST", UPLOAD, Some(&upload)).await;
    assert_eq!(status, 200, "landed, in the same visit: {record}");
    assert_eq!(live.up.uploads.received().len(), 1, "one mission sent");
    assert_eq!(live.up.records().await.len(), 1);
}

// ---------------------------------------------------------------------------------------------
// R15.

fn analysis(sysid: u8, state: InFlightState, covered: u32) -> InFlightAnalysis {
    InFlightAnalysis {
        sysid,
        upload_id: Some(41),
        armed_at_ms: 1_798_074_003_000,
        state,
        reason: (state == InFlightState::NotAnalysable).then_some(InFlightReason::NothingJudged),
        shutters: ShutterCounts::default(),
        cells: CellCounts {
            covered,
            ..CellCounts::default()
        },
        quality_map: None,
        request: (state == InFlightState::Proposed).then(|| InFlightRequest {
            id: serde_json::from_value(json!("6a1f0c3e-58d2-8b4a-9c7e-0123456789ab")).unwrap(),
            targets: 2,
            intake: IntakeState::Received,
        }),
        notes: Vec::new(),
    }
}

/// The next `records` `in_flight_analysis_progress` frame's data.
async fn next_progress(frames: &mut (impl futures_util::Stream<Item = Message> + Unpin)) -> Value {
    loop {
        let next = tokio::time::timeout(Duration::from_secs(60), frames.next())
            .await
            .expect("a progress frame");
        let Some(Message::Text(text)) = next else {
            panic!("the stream ended");
        };
        let frame: Value = serde_json::from_str(text.as_str()).unwrap();
        assert_eq!(frame["type"], "records", "{frame}");
        if frame["data"]["type"] == "in_flight_analysis_progress" {
            return frame["data"]["data"].clone();
        }
    }
}

#[tokio::test(start_paused = true)]
async fn in_flight_progress_frames() {
    let (book, book_rx) = watch::channel(InFlightBook::new());
    let mut frames = in_flight_messages(book_rx);

    for state in [InFlightState::WaitingCapture, InFlightState::Capturing] {
        book.send_modify(|book| {
            book.insert(3, analysis(3, state, 0));
        });
        let frame = next_progress(&mut frames).await;
        assert_eq!(
            frame,
            json!({ "sysid": 3, "state": serde_json::to_value(state).unwrap(), "request": null }),
            "{state:?}"
        );
    }

    // A new map without a state change sends nothing: the next frame is the next state's.
    book.send_modify(|book| {
        book.insert(3, analysis(3, InFlightState::Capturing, 120));
    });
    book.send_modify(|book| {
        book.insert(3, analysis(3, InFlightState::Proposed, 120));
    });
    let frame = next_progress(&mut frames).await;
    assert_eq!(
        frame,
        json!({
            "sysid": 3,
            "state": "proposed",
            "request": "6a1f0c3e-58d2-8b4a-9c7e-0123456789ab",
        })
    );

    book.send_modify(|book| {
        book.insert(4, analysis(4, InFlightState::NotAnalysable, 0));
    });
    let frame = next_progress(&mut frames).await;
    assert_eq!(
        frame,
        json!({ "sysid": 4, "state": "not_analysable", "request": null }),
        "one frame for the vehicle that changed"
    );
}
