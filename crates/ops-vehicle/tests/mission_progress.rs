//! G4-16 mission progress, rows P1 to P18 of the design: the pure `progress` rule, and a fleet fed
//! MAVLink frames against the held-mission book, read as snapshots and as vehicle JSON.

mod support;

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Request};
use ops_api::{
    BoardId, Clock, Firmware, IdentityState, ItemNumber, MissionCurrent, MissionProgress,
    MissionState, Profile, ProgressBasis, ProgressUnknown, Stamp, UploadId,
};
use ops_vehicle::http::Reader;
use ops_vehicle::{HeldMission, progress};
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    MISSION_CURRENT_DATA, MISSION_ITEM_REACHED_DATA, MavMessage, MissionState as WireState,
};
use simi_store::Store;
use tempfile::TempDir;
use tower::ServiceExt;

use support::*;

const AP: Profile = Profile::Resolved {
    firmware: Firmware::ArduPilot,
};
const PX4: Profile = Profile::Resolved {
    firmware: Firmware::Px4,
};

fn upload(id: i64, firmware: Firmware, items: u16) -> HeldMission {
    HeldMission::Upload {
        id: UploadId(id),
        firmware,
        items,
    }
}

fn current(seq: u16, total: Option<u16>, state: MissionState) -> MissionCurrent {
    MissionCurrent { seq, total, state }
}

fn item(number: u16) -> Option<ItemNumber> {
    Some(ItemNumber::new(number).expect("item numbers start at 1"))
}

fn numbers(
    id: i64,
    total_items: u16,
    current_item: Option<ItemNumber>,
    reached_item: Option<ItemNumber>,
) -> ProgressBasis {
    ProgressBasis::Upload {
        upload: UploadId(id),
        total_items,
        current_item,
        reached_item,
    }
}

fn unknown(reason: ProgressUnknown) -> ProgressBasis {
    ProgressBasis::Unknown(reason)
}

fn mission_current(seq: u16, total: u16, state: WireState) -> MavMessage {
    MavMessage::MISSION_CURRENT(MISSION_CURRENT_DATA {
        seq,
        total,
        mission_state: state,
        ..MISSION_CURRENT_DATA::DEFAULT
    })
}

fn item_reached(seq: u16) -> MavMessage {
    MavMessage::MISSION_ITEM_REACHED(MISSION_ITEM_REACHED_DATA { seq })
}

/// The link manager lists `id` and its autopilot heartbeats once on `firmware`.
fn join(rig: &Rig, id: u8, firmware: Firmware) {
    rig.identity(id, IdentityState::Ok);
    heartbeat_on(rig, id, firmware);
}

fn heartbeat_on(rig: &Rig, id: u8, firmware: Firmware) {
    let beat = match firmware {
        Firmware::ArduPilot => heartbeat(GUIDED, false),
        Firmware::Px4 => px4_heartbeat(GUIDED, false),
    };
    rig.send(L1, id, beat);
}

fn progress_of(rig: &Rig, id: u8) -> Option<MissionProgress> {
    rig.vehicle(id).mission_progress.value().copied()
}

fn basis_of(rig: &Rig, id: u8) -> Option<ProgressBasis> {
    progress_of(rig, id).map(|progress| progress.basis)
}

/// The fleet's own clock: the paused test clock.
struct TestClock;

impl Clock for TestClock {
    fn now(&self) -> Stamp {
        now()
    }
}

fn vehicle_json(rig: &Rig, reader: &Reader, id: u8) -> Value {
    serde_json::to_value(reader.vehicle(&rig.vehicle(id), now().mono)).unwrap()
}

struct Operator;

impl Authenticator for Operator {
    fn identify<'a>(&'a self, _: &'a HeaderMap) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        Box::pin(async {
            Ok(Some(Actor::User {
                id: 1,
                username: "operator".to_owned(),
                role: Role::Operator,
            }))
        })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

/// P1.
#[tokio::test(start_paused = true)]
async fn ardupilot_item_number_is_wire_seq() {
    let held = upload(7, Firmware::ArduPilot, 5);
    let want = MissionProgress {
        state: MissionState::Active,
        basis: numbers(7, 5, item(3), None),
    };
    assert_eq!(
        progress(AP, &current(3, Some(5), MissionState::Active), &held, None),
        want
    );

    let rig = Rig::new();
    join(&rig, 3, Firmware::ArduPilot);
    settle().await;
    rig.fleet.hold_mission(sysid(3), held);
    settle().await;
    rig.send(
        L1,
        3,
        mission_current(3, 5, WireState::MISSION_STATE_ACTIVE),
    );
    settle().await;
    let vehicle = rig.vehicle(3);
    assert_eq!(vehicle.mission_progress.value(), Some(&want));
    assert_eq!(
        vehicle.mission_progress.at(),
        vehicle.mission.at(),
        "progress is stamped with its MISSION_CURRENT"
    );
}

/// P2.
#[tokio::test(start_paused = true)]
async fn px4_item_number_is_wire_seq_plus_one() {
    let held = upload(7, Firmware::Px4, 5);
    let want = MissionProgress {
        state: MissionState::Active,
        basis: numbers(7, 5, item(3), None),
    };
    assert_eq!(
        progress(PX4, &current(2, Some(5), MissionState::Active), &held, None),
        want
    );

    let rig = Rig::new();
    rig.fleet.hold_mission(sysid(3), held);
    join(&rig, 3, Firmware::Px4);
    rig.send(
        L1,
        3,
        mission_current(2, 5, WireState::MISSION_STATE_ACTIVE),
    );
    settle().await;
    assert_eq!(progress_of(&rig, 3), Some(want));
}

/// P3.
#[test]
fn ardupilot_home_seq_has_no_item() {
    let held = upload(7, Firmware::ArduPilot, 5);
    let home = current(0, Some(5), MissionState::NotStarted);
    assert_eq!(
        progress(AP, &home, &held, None),
        MissionProgress {
            state: MissionState::NotStarted,
            basis: numbers(7, 5, None, None),
        },
        "seq 0 is home, not an item"
    );
    assert_eq!(
        progress(AP, &home, &held, Some(0)).basis,
        numbers(7, 5, None, None),
        "reaching home reaches no item"
    );
}

/// P4.
#[test]
fn progress_unknown_when_no_record() {
    let shown = progress(
        AP,
        &current(3, Some(5), MissionState::Active),
        &HeldMission::NoUpload,
        Some(2),
    );
    assert_eq!(
        shown,
        MissionProgress {
            state: MissionState::Active,
            basis: unknown(ProgressUnknown::NoRecord),
        }
    );
}

/// P5.
#[test]
fn progress_unknown_when_firmware_unresolved() {
    let held = upload(7, Firmware::ArduPilot, 5);
    for profile in [Profile::Unresolved, Profile::Unsupported { mav_type: 1 }] {
        let shown = progress(
            profile,
            &current(3, Some(5), MissionState::Active),
            &held,
            Some(2),
        );
        assert_eq!(
            shown.basis,
            unknown(ProgressUnknown::FirmwareUnknown),
            "{profile:?}"
        );
    }
}

/// P6.
#[tokio::test(start_paused = true)]
async fn progress_unknown_while_upload_unsettled() {
    let shown = progress(
        AP,
        &current(3, Some(5), MissionState::Active),
        &HeldMission::Unknown,
        Some(2),
    );
    assert_eq!(shown.basis, unknown(ProgressUnknown::RecordUnknown));

    let rig = Rig::new();
    rig.fleet
        .hold_mission(sysid(4), upload(9, Firmware::ArduPilot, 5));
    join(&rig, 3, Firmware::ArduPilot);
    rig.send(
        L1,
        3,
        mission_current(3, 5, WireState::MISSION_STATE_ACTIVE),
    );
    settle().await;
    assert_eq!(
        basis_of(&rig, 3),
        Some(unknown(ProgressUnknown::RecordUnknown)),
        "a sysid missing from the book is unknown, never another vehicle's record"
    );
}

/// P7.
#[test]
fn vehicle_count_must_match_record() {
    let held = upload(7, Firmware::ArduPilot, 5);
    assert_eq!(
        progress(AP, &current(3, Some(7), MissionState::Active), &held, None).basis,
        unknown(ProgressUnknown::CountMismatch)
    );
    assert_eq!(
        progress(AP, &current(3, None, MissionState::Active), &held, None).basis,
        unknown(ProgressUnknown::CountUnreported),
        "an unknown count is never a match"
    );
}

/// P8.
#[test]
fn seq_outside_record_hides_numbers() {
    let cases = [
        ("ardupilot current", AP, Firmware::ArduPilot, 6, None),
        ("px4 current", PX4, Firmware::Px4, 5, None),
        ("ardupilot reached", AP, Firmware::ArduPilot, 3, Some(6)),
        ("px4 reached", PX4, Firmware::Px4, 2, Some(5)),
    ];
    for (case, profile, firmware, seq, reached) in cases {
        let shown = progress(
            profile,
            &current(seq, Some(5), MissionState::Active),
            &upload(7, firmware, 5),
            reached,
        );
        assert_eq!(
            shown.basis,
            unknown(ProgressUnknown::CountMismatch),
            "{case}"
        );
    }
}

/// P9.
#[test]
fn firmware_mismatch_hides_numbers() {
    let shown = progress(
        PX4,
        &current(2, Some(5), MissionState::Active),
        &upload(7, Firmware::ArduPilot, 5),
        None,
    );
    assert_eq!(shown.basis, unknown(ProgressUnknown::FirmwareMismatch));
}

/// P10.
#[test]
fn no_mission_reports_no_numbers() {
    let cases = [
        (
            upload(7, Firmware::ArduPilot, 5),
            ProgressUnknown::CountMismatch,
        ),
        (HeldMission::NoUpload, ProgressUnknown::NoRecord),
        (HeldMission::Unknown, ProgressUnknown::RecordUnknown),
    ];
    for (held, reason) in cases {
        let shown = progress(AP, &current(0, None, MissionState::NoMission), &held, None);
        assert_eq!(
            shown,
            MissionProgress {
                state: MissionState::NoMission,
                basis: unknown(reason),
            },
            "{held:?}"
        );
    }
}

/// P11.
#[tokio::test(start_paused = true)]
async fn reached_item_follows_item_reached() {
    let rig = Rig::new();
    rig.fleet
        .hold_mission(sysid(3), upload(7, Firmware::Px4, 5));
    join(&rig, 3, Firmware::Px4);
    rig.send(
        L1,
        3,
        mission_current(2, 5, WireState::MISSION_STATE_ACTIVE),
    );
    rig.send_from(L1, 3, 154, item_reached(1));
    settle().await;
    assert_eq!(
        basis_of(&rig, 3),
        Some(numbers(7, 5, item(3), None)),
        "a companion's ITEM_REACHED is not the autopilot's"
    );

    rig.send(L1, 3, item_reached(1));
    settle().await;
    assert_eq!(basis_of(&rig, 3), Some(numbers(7, 5, item(3), item(2))));

    rig.send_from(L1, 3, 154, item_reached(3));
    settle().await;
    assert_eq!(
        basis_of(&rig, 3),
        Some(numbers(7, 5, item(3), item(2))),
        "the frame from component 154 changes nothing"
    );
}

/// P12.
#[tokio::test(start_paused = true)]
async fn reached_item_resets_when_held_mission_changes() {
    let rig = Rig::new();
    rig.fleet
        .hold_mission(sysid(3), upload(7, Firmware::ArduPilot, 5));
    join(&rig, 3, Firmware::ArduPilot);
    rig.send(
        L1,
        3,
        mission_current(3, 5, WireState::MISSION_STATE_ACTIVE),
    );
    rig.send(L1, 3, item_reached(2));
    settle().await;
    assert_eq!(basis_of(&rig, 3), Some(numbers(7, 5, item(3), item(2))));

    rig.fleet
        .hold_mission(sysid(3), upload(8, Firmware::ArduPilot, 5));
    settle().await;
    assert_eq!(
        basis_of(&rig, 3),
        Some(unknown(ProgressUnknown::RecordUnknown)),
        "the last MISSION_CURRENT belongs to the old mission"
    );

    rig.send(
        L1,
        3,
        mission_current(1, 5, WireState::MISSION_STATE_ACTIVE),
    );
    settle().await;
    assert_eq!(
        basis_of(&rig, 3),
        Some(numbers(8, 5, item(1), None)),
        "the old reached item never carries over"
    );

    rig.fleet.hold_mission(sysid(3), HeldMission::NoUpload);
    settle().await;
    assert!(
        matches!(basis_of(&rig, 3), Some(ProgressBasis::Unknown(_))),
        "no numbers once the record is gone: {:?}",
        basis_of(&rig, 3)
    );
    rig.send(
        L1,
        3,
        mission_current(1, 5, WireState::MISSION_STATE_ACTIVE),
    );
    settle().await;
    assert_eq!(basis_of(&rig, 3), Some(unknown(ProgressUnknown::NoRecord)));
}

/// P13.
#[tokio::test(start_paused = true)]
async fn reached_item_resets_on_link_epoch_change() {
    let rig = Rig::new();
    rig.fleet
        .hold_mission(sysid(3), upload(7, Firmware::ArduPilot, 5));
    rig.identity(
        3,
        IdentityState::Restricted {
            kept: BoardId::Uid(1),
            routable: vec![L1],
        },
    );
    heartbeat_on(&rig, 3, Firmware::ArduPilot);
    rig.send(
        L1,
        3,
        mission_current(3, 5, WireState::MISSION_STATE_ACTIVE),
    );
    rig.send(L1, 3, item_reached(2));
    settle().await;
    assert_eq!(basis_of(&rig, 3), Some(numbers(7, 5, item(3), item(2))));
    let epoch = rig.vehicle(3).link_epoch;

    rig.identity(
        3,
        IdentityState::Restricted {
            kept: BoardId::Uid(2),
            routable: vec![L1],
        },
    );
    settle().await;
    assert_ne!(rig.vehicle(3).link_epoch, epoch, "another board");
    assert!(
        !matches!(
            basis_of(&rig, 3),
            Some(ProgressBasis::Upload {
                reached_item: Some(_),
                ..
            })
        ),
        "another board reached nothing yet: {:?}",
        basis_of(&rig, 3)
    );

    rig.send(
        L1,
        3,
        mission_current(3, 5, WireState::MISSION_STATE_ACTIVE),
    );
    settle().await;
    assert_eq!(basis_of(&rig, 3), Some(numbers(7, 5, item(3), None)));
}

/// P14.
#[tokio::test(start_paused = true)]
async fn progress_freshness_follows_mission_current() {
    let rig = Rig::new();
    let reader = Reader::new(Arc::new(TestClock));
    rig.fleet
        .hold_mission(sysid(3), upload(7, Firmware::ArduPilot, 5));
    join(&rig, 3, Firmware::ArduPilot);
    settle().await;
    assert_eq!(
        vehicle_json(&rig, &reader, 3)["mission_progress"],
        json!({ "state": "unknown" }),
        "no MISSION_CURRENT, no progress"
    );

    rig.send(
        L1,
        3,
        mission_current(3, 5, WireState::MISSION_STATE_ACTIVE),
    );
    settle().await;
    let fresh = vehicle_json(&rig, &reader, 3);
    assert_eq!(fresh["mission_progress"]["state"], "fresh", "{fresh}");
    assert_eq!(
        fresh["mission_progress"]["at"], fresh["mission"]["at"],
        "{fresh}"
    );

    advance(Duration::from_secs(3)).await;
    let stale = vehicle_json(&rig, &reader, 3);
    assert_eq!(stale["mission_progress"]["state"], "stale", "{stale}");
    assert_eq!(
        stale["mission_progress"]["value"],
        fresh["mission_progress"]["value"]
    );
    assert_eq!(
        stale["mission_progress"]["at"],
        fresh["mission_progress"]["at"]
    );
}

/// P15.
#[tokio::test(start_paused = true)]
async fn held_mission_set_before_vehicle_joins_is_used() {
    let rig = Rig::new();
    rig.fleet
        .hold_mission(sysid(3), upload(7, Firmware::ArduPilot, 5));
    settle().await;
    join(&rig, 3, Firmware::ArduPilot);
    rig.send(
        L1,
        3,
        mission_current(3, 5, WireState::MISSION_STATE_ACTIVE),
    );
    settle().await;
    assert_eq!(
        basis_of(&rig, 3),
        Some(numbers(7, 5, item(3), None)),
        "the first MISSION_CURRENT pairs with the record the actor started with"
    );
}

/// P16.
#[tokio::test(start_paused = true)]
async fn vehicle_json_carries_mission_progress() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store.migrate(&[simi_http::MIGRATIONS]).await.unwrap();
    let rig = Rig::new();
    let (router, _) = Api::new(ApiContext::new(store, Arc::new(Operator)))
        .nest(
            "/api/ops/v1",
            ops_vehicle::http::routes(
                Arc::new(rig.fleet.clone()),
                Reader::new(Arc::new(TestClock)),
            ),
        )
        .into_parts();

    rig.fleet
        .hold_mission(sysid(3), upload(7, Firmware::ArduPilot, 5));
    rig.fleet.hold_mission(sysid(4), HeldMission::NoUpload);
    for id in [3, 4] {
        join(&rig, id, Firmware::ArduPilot);
        rig.send(
            L1,
            id,
            mission_current(3, 5, WireState::MISSION_STATE_ACTIVE),
        );
    }
    settle().await;

    let get = |id: u8| {
        let router = router.clone();
        async move {
            let request = Request::get(format!("/api/ops/v1/vehicles/{id}"))
                .header("host", "localhost")
                .body(Body::empty())
                .unwrap();
            let response = router.oneshot(request).await.unwrap();
            assert_eq!(response.status(), 200);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            serde_json::from_slice::<Value>(&bytes).unwrap()["vehicle"].clone()
        }
    };

    let held = get(3).await;
    assert_eq!(held["mission_progress"]["state"], "fresh", "{held}");
    assert_eq!(held["mission_progress"]["at"], held["mission"]["at"]);
    assert_eq!(
        held["mission_progress"]["value"],
        json!({
            "state": "active",
            "current_item": 3,
            "total_items": 5,
            "reached_item": null,
            "basis": { "kind": "upload", "upload_id": 7 },
        })
    );

    let unheld = get(4).await;
    assert_eq!(
        unheld["mission_progress"]["value"],
        json!({
            "state": "active",
            "current_item": null,
            "total_items": null,
            "reached_item": null,
            "basis": { "kind": "unknown", "reason": "no_record" },
        }),
        "{unheld}"
    );
}

/// P17.
#[tokio::test(start_paused = true)]
async fn book_change_for_another_vehicle_keeps_progress() {
    let rig = Rig::new();
    rig.fleet
        .hold_mission(sysid(3), upload(7, Firmware::ArduPilot, 5));
    join(&rig, 3, Firmware::ArduPilot);
    join(&rig, 4, Firmware::ArduPilot);
    rig.send(
        L1,
        3,
        mission_current(3, 5, WireState::MISSION_STATE_ACTIVE),
    );
    rig.send(L1, 3, item_reached(2));
    settle().await;
    assert_eq!(basis_of(&rig, 3), Some(numbers(7, 5, item(3), item(2))));

    rig.fleet
        .hold_mission(sysid(4), upload(9, Firmware::ArduPilot, 5));
    settle().await;
    assert_eq!(
        basis_of(&rig, 3),
        Some(numbers(7, 5, item(3), item(2))),
        "only vehicle 4's record changed"
    );
}

/// P18.
#[tokio::test(start_paused = true)]
async fn reached_item_drops_when_current_moves_back() {
    let rig = Rig::new();
    rig.fleet
        .hold_mission(sysid(3), upload(7, Firmware::ArduPilot, 5));
    join(&rig, 3, Firmware::ArduPilot);
    rig.send(
        L1,
        3,
        mission_current(5, 5, WireState::MISSION_STATE_COMPLETE),
    );
    rig.send(L1, 3, item_reached(5));
    settle().await;
    assert_eq!(
        progress_of(&rig, 3),
        Some(MissionProgress {
            state: MissionState::Complete,
            basis: numbers(7, 5, item(5), item(5)),
        })
    );

    rig.send(
        L1,
        3,
        mission_current(1, 5, WireState::MISSION_STATE_ACTIVE),
    );
    settle().await;
    assert_eq!(
        basis_of(&rig, 3),
        Some(numbers(7, 5, item(1), None)),
        "a reached item never stands ahead of the current one"
    );

    rig.send(L1, 3, item_reached(1));
    settle().await;
    assert_eq!(basis_of(&rig, 3), Some(numbers(7, 5, item(1), item(1))));
}
