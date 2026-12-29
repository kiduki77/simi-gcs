//! G4-16 routine rows: the JSON spelling of mission progress, and MISSION_ITEM_REACHED merging
//! from MAVLink while the companion computer leads.

mod support;

use ops_api::{
    Firmware, IdentityState, ItemNumber, MissionProgress, MissionState, Position, ProgressBasis,
    ProgressUnknown, Source, UploadId,
};
use ops_vehicle::http::MissionProgress as Json;
use ops_vehicle::{DecodedTelemetry, HeldMission};
use serde_json::{Value, json};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    MISSION_CURRENT_DATA, MISSION_ITEM_REACHED_DATA, MavMessage, MissionState as WireState,
};

use support::*;

fn spelled(state: MissionState, basis: ProgressBasis) -> Value {
    serde_json::to_value(Json::from(MissionProgress { state, basis })).unwrap()
}

#[test]
fn every_state_and_reason_has_its_snake_case_name() {
    let unknown = ProgressBasis::Unknown(ProgressUnknown::NoRecord);
    for (state, name) in [
        (MissionState::Unknown, "unknown"),
        (MissionState::NoMission, "no_mission"),
        (MissionState::NotStarted, "not_started"),
        (MissionState::Active, "active"),
        (MissionState::Paused, "paused"),
        (MissionState::Complete, "complete"),
    ] {
        assert_eq!(spelled(state, unknown)["state"], name);
    }
    for (reason, name) in [
        (ProgressUnknown::FirmwareUnknown, "firmware_unknown"),
        (ProgressUnknown::NoRecord, "no_record"),
        (ProgressUnknown::RecordUnknown, "record_unknown"),
        (ProgressUnknown::FirmwareMismatch, "firmware_mismatch"),
        (ProgressUnknown::CountUnreported, "count_unreported"),
        (ProgressUnknown::CountMismatch, "count_mismatch"),
    ] {
        assert_eq!(
            spelled(MissionState::Paused, ProgressBasis::Unknown(reason)),
            json!({
                "state": "paused",
                "current_item": null,
                "total_items": null,
                "reached_item": null,
                "basis": { "kind": "unknown", "reason": name },
            })
        );
    }
    assert_eq!(
        spelled(
            MissionState::Complete,
            ProgressBasis::Upload {
                upload: UploadId(12),
                total_items: 4,
                current_item: ItemNumber::new(4),
                reached_item: ItemNumber::new(4),
            }
        ),
        json!({
            "state": "complete",
            "current_item": 4,
            "total_items": 4,
            "reached_item": 4,
            "basis": { "kind": "upload", "upload_id": 12 },
        })
    );
}

#[tokio::test(start_paused = true)]
async fn item_reached_merges_from_mavlink_while_the_companion_leads() {
    let rig = Rig::new();
    rig.fleet.hold_mission(
        sysid(3),
        HeldMission::Upload {
            id: UploadId(7),
            firmware: Firmware::ArduPilot,
            items: 5,
        },
    );
    rig.identity(3, IdentityState::Ok);
    rig.send(L1, 3, heartbeat(GUIDED, true));
    rig.fleet
        .companion(
            sysid(3),
            now(),
            vec![DecodedTelemetry::Position(Position {
                lat_deg: 37.1,
                lon_deg: 127.0,
            })],
        )
        .unwrap();
    rig.send(
        L1,
        3,
        MavMessage::MISSION_CURRENT(MISSION_CURRENT_DATA {
            seq: 3,
            total: 5,
            mission_state: WireState::MISSION_STATE_ACTIVE,
            ..MISSION_CURRENT_DATA::DEFAULT
        }),
    );
    rig.send(
        L1,
        3,
        MavMessage::MISSION_ITEM_REACHED(MISSION_ITEM_REACHED_DATA { seq: 2 }),
    );
    settle().await;
    let vehicle = rig.vehicle(3);
    assert_eq!(vehicle.source.current, Source::Companion);
    assert_eq!(
        vehicle
            .mission_progress
            .value()
            .map(|progress| progress.basis),
        Some(ProgressBasis::Upload {
            upload: UploadId(7),
            total_items: 5,
            current_item: ItemNumber::new(3),
            reached_item: ItemNumber::new(2),
        })
    );
}
