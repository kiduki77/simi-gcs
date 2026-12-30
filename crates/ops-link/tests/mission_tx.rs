//! Mission and fence transfers through the link manager, against a scripted vehicle on a fake
//! link. The vehicle side answers the way the MAVLink mission protocol says, or breaks it on
//! purpose.

mod support;

use std::time::Duration;

use ops_api::{
    BoardId, Downloaded, LinkAdmin, LinkControl, LinkId, LinkRole, LinkUnavailable, MissionError,
    Onboard, ParamError, ParamName, Sysid,
};
use ops_link::{LinkManager, MISSION_RETRIES, MISSION_RETRY, MISSION_TIMEOUT};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    AUTOPILOT_VERSION_DATA, MISSION_ACK_DATA, MISSION_COUNT_DATA, MISSION_ITEM_INT_DATA,
    MISSION_REQUEST_INT_DATA, MavAutopilot, MavCmd, MavFrame, MavMessage, MavMissionResult,
    MavMissionType, MavType,
};
use simi_mavlink::{
    CodecError, FenceKind, FencePolygon, FirmwareVersion, MissionKind, Vertex, WireItem,
};
use support::fleet::*;
use support::*;
use tokio::task::JoinHandle;

const V: u8 = 11;
const PX4_1_18: u32 = 0x0112_0000;
const PX4_1_17: u32 = 0x0111_0000;

/// The vehicle end of one fake link.
struct Vehicle {
    fake: FakeLink,
    seen: usize,
}

impl Vehicle {
    /// Mission protocol messages the GCS sent to the vehicle since the last call.
    fn sent(&mut self) -> Vec<MavMessage> {
        let all = self.fake.sent();
        let new = all[self.seen..]
            .iter()
            .filter(|(_, header, message)| {
                header.component_id == simi_mavlink::GCS_COMPONENT_ID && is_mission(message)
            })
            .map(|(_, _, message)| message.clone())
            .collect();
        self.seen = all.len();
        new
    }

    fn reply(&self, message: &MavMessage) {
        self.fake.deliver(from(V, 1, message));
    }

    /// Keeps heartbeating every 500 ms until `at`, so the link keeps hearing the vehicle.
    async fn heartbeat_until(&self, at: std::time::Instant) {
        while now() < at {
            self.fake
                .deliver(heartbeat(MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA));
            run_until((now() + Duration::from_millis(500)).min(at)).await;
        }
        settle_all().await;
    }

    async fn request(&mut self, seq: u16, kind: MavMissionType) -> MISSION_ITEM_INT_DATA {
        self.reply(&MavMessage::MISSION_REQUEST_INT(MISSION_REQUEST_INT_DATA {
            seq,
            target_system: 255,
            target_component: 0,
            mission_type: kind,
        }));
        settle_all().await;
        match self.sent().as_slice() {
            [MavMessage::MISSION_ITEM_INT(item)] => item.clone(),
            other => panic!("asked for item {seq}, got {other:?}"),
        }
    }

    /// Takes an upload the way ArduPilot and PX4 do and returns what it stored.
    async fn take_upload(&mut self, kind: MavMissionType) -> Vec<MISSION_ITEM_INT_DATA> {
        let count = match self.sent().as_slice() {
            [MavMessage::MISSION_COUNT(count)] => count.count,
            other => panic!("expected MISSION_COUNT, got {other:?}"),
        };
        let mut items = Vec::new();
        for seq in 0..count {
            items.push(self.request(seq, kind).await);
        }
        self.reply(&ack(MavMissionResult::MAV_MISSION_ACCEPTED, kind));
        settle_all().await;
        items
    }

    /// Answers a download from `stored`.
    async fn give_download(&mut self, stored: &[MISSION_ITEM_INT_DATA], kind: MavMissionType) {
        assert!(matches!(
            self.sent().as_slice(),
            [MavMessage::MISSION_REQUEST_LIST(_)]
        ));
        self.reply(&count(stored.len() as u16, kind));
        settle_all().await;
        loop {
            match self.sent().as_slice() {
                [MavMessage::MISSION_REQUEST_INT(request)] => {
                    self.reply(&MavMessage::MISSION_ITEM_INT(addressed_to_gcs(
                        &stored[usize::from(request.seq)],
                    )));
                    settle_all().await;
                }
                [MavMessage::MISSION_ACK(ack)] => {
                    assert_eq!(ack.mavtype, MavMissionResult::MAV_MISSION_ACCEPTED);
                    return;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }
}

#[expect(deprecated, reason = "MISSION_REQUEST is part of the protocol")]
fn is_mission(message: &MavMessage) -> bool {
    matches!(
        message,
        MavMessage::MISSION_COUNT(_)
            | MavMessage::MISSION_ITEM_INT(_)
            | MavMessage::MISSION_REQUEST(_)
            | MavMessage::MISSION_REQUEST_INT(_)
            | MavMessage::MISSION_REQUEST_LIST(_)
            | MavMessage::MISSION_CLEAR_ALL(_)
            | MavMessage::MISSION_ACK(_)
    )
}

fn ack(result: MavMissionResult, kind: MavMissionType) -> MavMessage {
    MavMessage::MISSION_ACK(MISSION_ACK_DATA {
        target_system: 255,
        target_component: 0,
        mavtype: result,
        mission_type: kind,
        opaque_id: 0,
    })
}

fn count(count: u16, kind: MavMissionType) -> MavMessage {
    MavMessage::MISSION_COUNT(MISSION_COUNT_DATA {
        count,
        target_system: 255,
        target_component: 0,
        mission_type: kind,
        opaque_id: 0,
    })
}

fn addressed_to_gcs(item: &MISSION_ITEM_INT_DATA) -> MISSION_ITEM_INT_DATA {
    MISSION_ITEM_INT_DATA {
        target_system: 255,
        target_component: 0,
        ..item.clone()
    }
}

const MISSION: MavMissionType = MavMissionType::MAV_MISSION_TYPE_MISSION;
const FENCE: MavMissionType = MavMissionType::MAV_MISSION_TYPE_FENCE;

fn heartbeat(autopilot: MavAutopilot) -> Vec<u8> {
    from(
        V,
        1,
        &heartbeat_from(autopilot, MavType::MAV_TYPE_QUADROTOR),
    )
}

fn version(uid: u64, flight_sw_version: u32) -> Vec<u8> {
    let version = AUTOPILOT_VERSION_DATA {
        uid,
        flight_sw_version,
        ..AUTOPILOT_VERSION_DATA::DEFAULT
    };
    from(V, 1, &MavMessage::AUTOPILOT_VERSION(version))
}

/// Sysid 11 on one link, its firmware reported by HEARTBEAT and AUTOPILOT_VERSION.
async fn vehicle(autopilot: MavAutopilot, flight_sw_version: u32) -> (LinkManager, Vehicle) {
    let net = FakeNet::default();
    let manager = net.manager();
    let at = endpoint("10.0.0.1", 14550);
    manager
        .add_link(spec(at.clone(), LinkRole::Primary))
        .await
        .unwrap();
    settle_all().await;
    let fake = net.link(&at);
    fake.deliver(heartbeat(autopilot));
    settle_all().await;
    fake.deliver(version(1, flight_sw_version));
    settle_all().await;
    let mut vehicle = Vehicle { fake, seen: 0 };
    vehicle.sent();
    (manager, vehicle)
}

async fn ardupilot() -> (LinkManager, Vehicle) {
    vehicle(MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA, 0x0405_0700).await
}

fn sysid11() -> Sysid {
    sysid(V)
}

fn waypoint(x: i32) -> WireItem {
    WireItem {
        frame: MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT,
        command: MavCmd::MAV_CMD_NAV_WAYPOINT,
        current: 0,
        autocontinue: 1,
        params: [0.0; 4],
        x,
        y: 1_272_059_363,
        z: 30.0,
    }
}

fn jump(target: f32) -> WireItem {
    WireItem {
        frame: MavFrame::MAV_FRAME_MISSION,
        command: MavCmd::MAV_CMD_DO_JUMP,
        params: [target, 2.0, 0.0, 0.0],
        x: 0,
        y: 0,
        z: 0.0,
        ..waypoint(0)
    }
}

fn mission() -> Vec<WireItem> {
    vec![waypoint(345_611_195), waypoint(345_621_195), jump(0.0)]
}

fn upload(manager: &LinkManager, items: Vec<WireItem>) -> JoinHandle<Result<(), MissionError>> {
    let manager = manager.clone();
    tokio::spawn(async move { manager.upload_mission(sysid11(), &items).await })
}

fn download(manager: &LinkManager) -> JoinHandle<Result<Downloaded<Vec<WireItem>>, MissionError>> {
    let manager = manager.clone();
    tokio::spawn(async move { manager.download_mission(sysid11()).await })
}

async fn finished<T>(task: JoinHandle<T>) -> T {
    assert!(task.is_finished(), "the transfer is still running");
    task.await.unwrap()
}

#[tokio::test(start_paused = true)]
async fn an_ardupilot_upload_reads_back_as_the_same_mission() {
    let (manager, mut vehicle) = ardupilot().await;
    let task = upload(&manager, mission());
    settle_all().await;
    let stored = vehicle.take_upload(MISSION).await;
    assert_eq!(finished(task).await, Ok(()));

    assert_eq!(stored.len(), 4, "home in front");
    assert_eq!(stored[0].command, MavCmd::MAV_CMD_NAV_WAYPOINT);
    assert_eq!(stored[3].param1, 1.0, "the jump target moved past home");
    assert!(
        stored
            .iter()
            .all(|item| item.target_system == V && item.target_component == 1)
    );

    let task = download(&manager);
    settle_all().await;
    vehicle.give_download(&stored, MISSION).await;
    let read = finished(task).await.unwrap();
    assert_eq!(read.wire.len(), 4);
    assert_eq!(read.decoded, Ok(mission()));
}

#[tokio::test(start_paused = true)]
async fn a_download_with_a_bad_home_returns_the_raw_items_undecoded() {
    let (manager, mut vehicle) = ardupilot().await;
    let task = download(&manager);
    settle_all().await;
    let mut stored: Vec<_> = mission()
        .iter()
        .enumerate()
        .map(|(seq, item)| item.to_wire(seq as u16, 255, 0, MissionKind::Mission))
        .collect();
    stored[0].command = MavCmd::MAV_CMD_NAV_TAKEOFF;
    vehicle.give_download(&stored, MISSION).await;
    let read = finished(task).await.unwrap();
    assert_eq!(read.wire, stored);
    assert_eq!(read.decoded, Err(CodecError::BadHome));
}

#[tokio::test(start_paused = true)]
async fn a24_an_unverified_px4_never_receives_an_upload() {
    for flight_sw_version in [PX4_1_17, 0] {
        let (manager, mut vehicle) =
            vehicle(MavAutopilot::MAV_AUTOPILOT_PX4, flight_sw_version).await;
        let task = upload(&manager, mission());
        settle_all().await;
        let expected = (flight_sw_version != 0).then_some(FirmwareVersion {
            major: 1,
            minor: 17,
            patch: 0,
        });
        assert_eq!(
            finished(task).await,
            Err(MissionError::Codec(CodecError::Unverified {
                version: expected
            }))
        );
        let fence = vec![square(FenceKind::Inclusion)];
        assert_eq!(
            manager.upload_fence(sysid11(), &fence).await,
            Err(MissionError::Codec(CodecError::Unverified {
                version: expected
            }))
        );
        assert!(vehicle.sent().is_empty(), "nothing reached the vehicle");
        assert!(
            manager.begin_mission(sysid11()).await.is_ok(),
            "the slot was released"
        );
    }
}

/// issue-122 K1. PX4 reads a waypoint at 0,0 as 0°N 0°E, ArduPilot as "here".
#[tokio::test(start_paused = true)]
async fn a24_px4_link_never_sends_a_zero_position() {
    let (manager, mut vehicle) = vehicle(MavAutopilot::MAV_AUTOPILOT_PX4, PX4_1_18).await;
    let zero = WireItem {
        x: 0,
        y: 0,
        ..waypoint(0)
    };
    let task = upload(&manager, vec![waypoint(345_611_195), zero]);
    settle_all().await;
    assert!(
        vehicle.sent().is_empty(),
        "no MISSION_COUNT reached the vehicle"
    );
    assert_eq!(
        finished(task).await,
        Err(MissionError::Codec(CodecError::ZeroPosition { at: 1 }))
    );
}

#[tokio::test(start_paused = true)]
async fn a_verified_px4_takes_its_canonical_items_without_home() {
    let (manager, mut vehicle) = vehicle(MavAutopilot::MAV_AUTOPILOT_PX4, PX4_1_18).await;
    let task = upload(&manager, vec![waypoint(345_611_195)]);
    settle_all().await;
    let stored = vehicle.take_upload(MISSION).await;
    assert_eq!(finished(task).await, Ok(()));
    assert_eq!(stored.len(), 1);
    #[expect(deprecated, reason = "PX4 stores the INT frame variants")]
    let relative_int = MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT_INT;
    assert_eq!(stored[0].frame, relative_int);
}

#[tokio::test(start_paused = true)]
async fn an_accept_before_every_item_was_asked_for_is_not_success() {
    let (manager, mut vehicle) = ardupilot().await;
    let task = upload(&manager, mission());
    settle_all().await;
    vehicle.sent();
    vehicle.request(0, MISSION).await;
    vehicle.request(1, MISSION).await;
    vehicle.reply(&ack(MavMissionResult::MAV_MISSION_ACCEPTED, MISSION));
    settle_all().await;
    assert_eq!(
        finished(task).await,
        Err(MissionError::IncompleteAck {
            onboard: Onboard::Unknown
        })
    );
}

#[tokio::test(start_paused = true)]
async fn a_vehicle_refusal_ends_the_upload() {
    let (manager, mut vehicle) = ardupilot().await;
    let task = upload(&manager, mission());
    settle_all().await;
    vehicle.sent();
    vehicle.request(0, MISSION).await;
    vehicle.reply(&ack(MavMissionResult::MAV_MISSION_NO_SPACE, MISSION));
    settle_all().await;
    assert_eq!(
        finished(task).await,
        Err(MissionError::Rejected {
            result: MavMissionResult::MAV_MISSION_NO_SPACE,
            onboard: Onboard::Unknown
        })
    );
}

#[tokio::test(start_paused = true)]
async fn a_silent_vehicle_gets_five_resends_then_a_cancel() {
    let (manager, mut vehicle) = ardupilot().await;
    let task = upload(&manager, mission());
    settle_all().await;
    vehicle.sent();
    vehicle.request(0, MISSION).await;
    let start = now();
    vehicle
        .heartbeat_until(start + MISSION_RETRY * (MISSION_RETRIES + 1) + Duration::from_millis(10))
        .await;
    let sent = vehicle.sent();
    let resends = sent
        .iter()
        .filter(|m| matches!(m, MavMessage::MISSION_ITEM_INT(item) if item.seq == 0))
        .count();
    assert_eq!(
        resends, MISSION_RETRIES as usize,
        "the last item went again"
    );
    assert!(matches!(
        sent.last(),
        Some(MavMessage::MISSION_ACK(ack))
            if ack.mavtype == MavMissionResult::MAV_MISSION_OPERATION_CANCELLED
    ));
    assert_eq!(
        finished(task).await,
        Err(MissionError::NoResponse {
            onboard: Onboard::Unknown
        })
    );
}

#[tokio::test(start_paused = true)]
async fn a_vehicle_that_repeats_one_request_forever_fails_at_the_timeout() {
    let (manager, mut vehicle) = ardupilot().await;
    let task = upload(&manager, mission());
    settle_all().await;
    vehicle.sent();
    let start = now();
    let mut second = 0;
    while !task.is_finished() && second < 100 {
        second += 1;
        vehicle
            .fake
            .deliver(heartbeat(MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA));
        vehicle.request(0, MISSION).await;
        run_until(start + Duration::from_millis(500 * second)).await;
    }
    let elapsed = now() - start;
    assert!(
        elapsed >= MISSION_TIMEOUT && elapsed < MISSION_TIMEOUT + Duration::from_secs(1),
        "{elapsed:?}"
    );
    assert!(matches!(
        finished(task).await,
        Err(MissionError::NoResponse { .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn replies_meant_for_another_ground_station_are_ignored() {
    let (manager, mut vehicle) = ardupilot().await;
    let task = download(&manager);
    settle_all().await;
    vehicle.sent();
    let mut other = count(2, MISSION);
    if let MavMessage::MISSION_COUNT(count) = &mut other {
        count.target_system = 250;
    }
    vehicle.reply(&other);
    vehicle.reply(&count(0, FENCE));
    settle_all().await;
    assert!(vehicle.sent().is_empty(), "no reply was taken as ours");
    assert!(!task.is_finished());
    vehicle.reply(&count(0, MISSION));
    settle_all().await;
    assert!(matches!(
        vehicle.sent().as_slice(),
        [MavMessage::MISSION_ACK(_)]
    ));
    let read = finished(task).await.unwrap();
    assert!(read.wire.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a17_a_second_transfer_is_mission_busy() {
    let (manager, _vehicle) = ardupilot().await;
    let first = upload(&manager, mission());
    settle_all().await;
    assert_eq!(
        manager.download_fence(sysid11()).await,
        Err(MissionError::Busy)
    );
    assert_eq!(
        manager.clear_mission(sysid11(), MissionKind::Mission).await,
        Err(MissionError::Busy)
    );
    first.abort();
}

#[tokio::test(start_paused = true)]
async fn clear_waits_for_the_vehicle_ack() {
    let (manager, mut vehicle) = ardupilot().await;
    let task = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.clear_mission(sysid11(), MissionKind::Fence).await })
    };
    settle_all().await;
    assert!(matches!(
        vehicle.sent().as_slice(),
        [MavMessage::MISSION_CLEAR_ALL(clear)] if clear.mission_type == FENCE
    ));
    vehicle.reply(&ack(MavMissionResult::MAV_MISSION_ACCEPTED, FENCE));
    settle_all().await;
    assert_eq!(finished(task).await, Ok(()));
}

#[tokio::test(start_paused = true)]
async fn a_quad_that_reports_a_plane_airframe_gets_no_transfer_or_parameter_call() {
    let (manager, mut vehicle) = ardupilot().await;
    vehicle.fake.deliver(from(
        V,
        1,
        &heartbeat_from(
            MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
            MavType::MAV_TYPE_FIXED_WING,
        ),
    ));
    settle_all().await;
    let unsupported = CodecError::VehicleUnsupported { mav_type: 1 };
    for kind in [MissionKind::Mission, MissionKind::Fence] {
        assert_eq!(
            manager.clear_mission(sysid11(), kind).await,
            Err(MissionError::Codec(unsupported)),
            "{kind:?}"
        );
    }
    let task = upload(&manager, mission());
    settle_all().await;
    assert_eq!(finished(task).await, Err(MissionError::Codec(unsupported)));
    assert_eq!(
        manager
            .read_param(sysid11(), ParamName::new("RTL_ALT").unwrap())
            .await,
        Err(ParamError::VehicleUnsupported { mav_type: 1 })
    );
    assert!(vehicle.sent().is_empty(), "nothing reached the vehicle");
    assert!(
        !vehicle
            .fake
            .sent()
            .iter()
            .any(|(_, _, message)| matches!(message, MavMessage::PARAM_REQUEST_READ(_))),
        "no parameter request went out"
    );
    assert!(
        manager.begin_mission(sysid11()).await.is_ok(),
        "the slot was released"
    );
}

fn square(kind: FenceKind) -> FencePolygon {
    FencePolygon {
        kind,
        vertices: [(0, 0), (0, 1000), (1000, 1000), (1000, 0)]
            .map(|(dlat, dlon)| Vertex {
                lat_e7: 345_611_195 + dlat,
                lon_e7: 1_272_059_363 + dlon,
            })
            .to_vec(),
    }
}

#[tokio::test(start_paused = true)]
async fn a_fence_round_trips_as_polygons() {
    let (manager, mut vehicle) = ardupilot().await;
    let fence = vec![square(FenceKind::Inclusion), square(FenceKind::Exclusion)];
    let task = {
        let (manager, fence) = (manager.clone(), fence.clone());
        tokio::spawn(async move { manager.upload_fence(sysid11(), &fence).await })
    };
    settle_all().await;
    let stored = vehicle.take_upload(FENCE).await;
    assert_eq!(finished(task).await, Ok(()));
    assert_eq!(stored.len(), 8, "no home item in a fence");

    let task = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.download_fence(sysid11()).await })
    };
    settle_all().await;
    vehicle.give_download(&stored, FENCE).await;
    assert_eq!(finished(task).await.unwrap().decoded, Ok(fence));
}

#[tokio::test(start_paused = true)]
async fn a15_an_identity_conflict_mid_upload_stops_it_at_once() {
    let (manager, mut vehicle) = ardupilot().await;
    let task = upload(&manager, mission());
    settle_all().await;
    vehicle.sent();
    vehicle.request(0, MISSION).await;
    vehicle.fake.deliver(version(2, 0x0405_0700));
    settle_all().await;
    assert_eq!(
        finished(task).await,
        Err(MissionError::LinkUnavailable {
            reason: LinkUnavailable::IdentityConflict,
            onboard: Onboard::Unknown
        })
    );
    vehicle.reply(&MavMessage::MISSION_REQUEST_INT(MISSION_REQUEST_INT_DATA {
        seq: 1,
        target_system: 255,
        target_component: 0,
        mission_type: MISSION,
    }));
    run_until(now() + Duration::from_secs(3)).await;
    settle_all().await;
    assert!(vehicle.sent().is_empty(), "nothing more went to the sysid");
}

/// Sysid 11 heard on two links. Board 1 is kept by an administrator and both links name it.
async fn kept_on_two_links() -> (LinkManager, Vehicle, FakeLink, LinkId) {
    let net = FakeNet::default();
    let manager = net.manager();
    let (a, b) = (endpoint("10.0.0.1", 14550), endpoint("10.0.0.2", 14550));
    let primary = manager
        .add_link(spec(a.clone(), LinkRole::Primary))
        .await
        .unwrap();
    manager
        .add_link(spec(b.clone(), LinkRole::Secondary))
        .await
        .unwrap();
    settle_all().await;
    let (first, second) = (net.link(&a), net.link(&b));
    for fake in [&first, &second] {
        fake.deliver(heartbeat(MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA));
    }
    settle_all().await;
    first.deliver(version(2, 0x0405_0700));
    second.deliver(version(1, 0x0405_0700));
    settle_all().await;
    manager
        .acknowledge_identity(sysid11(), BoardId::Uid(1))
        .await
        .unwrap();
    first.deliver(version(1, 0x0405_0700));
    settle_all().await;
    assert_eq!(route_link(&manager, sysid11()), Some(primary));
    let mut vehicle = Vehicle {
        fake: first,
        seen: 0,
    };
    vehicle.sent();
    (manager, vehicle, second, primary)
}

#[tokio::test(start_paused = true)]
async fn a15_a_download_pinned_to_a_link_that_leaves_the_allow_list_fails() {
    let (manager, mut vehicle, second, _) = kept_on_two_links().await;
    let task = download(&manager);
    settle_all().await;
    assert!(matches!(
        vehicle.sent().as_slice(),
        [MavMessage::MISSION_REQUEST_LIST(_)]
    ));
    second.deliver(from(V, 1, &count(0, MISSION)));
    settle_all().await;
    assert!(
        !task.is_finished(),
        "a reply on another link is not this transfer's"
    );
    vehicle.reply(&count(3, MISSION));
    settle_all().await;
    vehicle.fake.deliver(version(2, 0x0405_0700));
    settle_all().await;
    assert_eq!(
        finished(task).await,
        Err(MissionError::LinkUnavailable {
            reason: LinkUnavailable::IdentityRestricted,
            onboard: Onboard::Untouched
        })
    );
    let mark = second.sent().len();
    let task = download(&manager);
    settle_all().await;
    assert!(
        second.sent()[mark..]
            .iter()
            .any(|(_, _, m)| matches!(m, MavMessage::MISSION_REQUEST_LIST(_))),
        "the next transfer runs on the link that still names the kept board"
    );
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn the_pinned_link_losing_the_vehicle_ends_the_transfer() {
    let (manager, mut vehicle) = ardupilot().await;
    let task = upload(&manager, mission());
    settle_all().await;
    vehicle.sent();
    vehicle.request(0, MISSION).await;
    let until = now() + ops_link::HEARTBEAT_TIMEOUT + Duration::from_millis(100);
    while now() < until {
        // Another vehicle keeps the link itself alive.
        vehicle.fake.deliver(autopilot_heartbeat(12));
        run_until(now() + Duration::from_millis(500)).await;
    }
    settle_all().await;
    assert_eq!(
        finished(task).await,
        Err(MissionError::LinkUnavailable {
            reason: LinkUnavailable::NoRoute,
            onboard: Onboard::Unknown
        }),
        "whatever answers on the link next may be another board"
    );
}

#[tokio::test(start_paused = true)]
async fn replies_from_component_zero_answer_for_the_autopilot() {
    let (manager, mut vehicle) = ardupilot().await;
    let task = download(&manager);
    settle_all().await;
    vehicle.sent();
    vehicle.fake.deliver(from(V, 0, &count(0, MISSION)));
    settle_all().await;
    assert!(finished(task).await.unwrap().wire.is_empty());
}

/// A PX4 1.15 board kept on the primary link while a dropped ArduPilot board keeps heartbeating
/// as the same sysid on the secondary.
#[tokio::test(start_paused = true)]
async fn a24_another_boards_heartbeat_never_picks_the_codec() {
    let net = FakeNet::default();
    let manager = net.manager();
    let (a, b) = (endpoint("10.0.0.1", 14550), endpoint("10.0.0.2", 14550));
    let primary = manager
        .add_link(spec(a.clone(), LinkRole::Primary))
        .await
        .unwrap();
    manager
        .add_link(spec(b.clone(), LinkRole::Secondary))
        .await
        .unwrap();
    settle_all().await;
    let (px4, dropped) = (net.link(&a), net.link(&b));
    px4.deliver(heartbeat(MavAutopilot::MAV_AUTOPILOT_PX4));
    dropped.deliver(heartbeat(MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA));
    settle_all().await;
    px4.deliver(version(1, PX4_1_17));
    dropped.deliver(version(2, 0x0405_0700));
    settle_all().await;
    manager
        .acknowledge_identity(sysid11(), BoardId::Uid(1))
        .await
        .unwrap();
    dropped.deliver(heartbeat(MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA));
    settle_all().await;
    assert_eq!(route_link(&manager, sysid11()), Some(primary));
    let mut vehicle = Vehicle { fake: px4, seen: 0 };
    vehicle.sent();

    assert_eq!(
        manager.upload_mission(sysid11(), &mission()).await,
        Err(MissionError::Codec(CodecError::Unverified {
            version: Some(FirmwareVersion {
                major: 1,
                minor: 17,
                patch: 0
            })
        }))
    );
    assert!(vehicle.sent().is_empty(), "nothing reached the PX4 board");
}

/// G4-22 R16: a rally download holds the vehicle's one mission slot, so a mission or fence
/// transfer that comes during it is `mission_busy` (A-17).
#[tokio::test(start_paused = true)]
async fn preview_rally_download_holds_mission_slot() {
    let (manager, _vehicle) = ardupilot().await;
    let rally = tokio::spawn({
        let manager = manager.clone();
        async move { manager.download_rally(sysid11()).await.map(drop) }
    });
    settle_all().await;
    assert!(
        !rally.is_finished(),
        "the vehicle has not answered the rally download"
    );
    assert_eq!(
        manager.upload_mission(sysid11(), &mission()).await,
        Err(MissionError::Busy)
    );
    assert_eq!(
        manager.download_fence(sysid11()).await,
        Err(MissionError::Busy)
    );
    rally.abort();
}

#[tokio::test(start_paused = true)]
#[expect(
    deprecated,
    reason = "PX4 moves the current item only by MISSION_SET_CURRENT"
)]
async fn set_mission_current_sends_one_message_under_the_mission_slot() {
    use simi_mavlink::mavlink::dialects::ardupilotmega::MISSION_SET_CURRENT_DATA;

    let (manager, vehicle) = vehicle(MavAutopilot::MAV_AUTOPILOT_PX4, PX4_1_18).await;
    let before = vehicle.fake.sent().len();
    assert_eq!(manager.set_mission_current(sysid11(), 4).await, Ok(()));
    settle_all().await;
    let sent: Vec<_> = vehicle.fake.sent()[before..]
        .iter()
        .filter_map(|(_, _, message)| match message {
            MavMessage::MISSION_SET_CURRENT(current) => Some(current.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        sent,
        [MISSION_SET_CURRENT_DATA {
            seq: 4,
            target_system: V,
            target_component: 1,
        }],
        "one message to the vehicle's autopilot, never resent"
    );

    let first = upload(&manager, mission());
    settle_all().await;
    assert_eq!(
        manager.set_mission_current(sysid11(), 4).await,
        Err(MissionError::Busy),
        "an upload holds the slot"
    );
    first.abort();
}
