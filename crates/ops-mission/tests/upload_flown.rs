//! What the upload records say a vehicle held when it armed: the plan a sortie flew (REC-07).

mod safety_support;
mod upload_support;

use std::time::{SystemTime, UNIX_EPOCH};

use ops_api::{MissionError, Onboard};
use ops_mission::safety::FirmwareName;
use ops_mission::upload::{HeldUpload, MissionAtArm, UploadedItem, mission_at_arm};
use safety_support::sysid;
use simi_mavlink::mavlink::dialects::ardupilotmega::MavMissionResult;
use upload_support::{UploadRig, hop, request};

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

async fn at_arm(up: &UploadRig, armed_at_ms: i64) -> MissionAtArm {
    mission_at_arm(&up.rig.store, sysid(1), armed_at_ms)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_arm_after_an_upload_flies_what_the_vehicle_was_sent() {
    let up = UploadRig::ardupilot().await;
    let key = up.save(hop()).await;
    let before = now_ms() - 1;

    let (status, record) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 200, "{record}");

    let wire: Vec<UploadedItem> = serde_json::from_value(record["wire"].clone()).unwrap();
    assert_eq!(
        at_arm(&up, now_ms()).await,
        MissionAtArm::Uploaded(HeldUpload {
            id: record["id"].as_i64().unwrap(),
            library_key: key,
            revision: 1,
            firmware: FirmwareName::ArduPilot,
            finished_at_ms: record["finished_at_ms"].as_i64().unwrap(),
            wire,
        })
    );
    assert_eq!(
        at_arm(&up, before).await,
        MissionAtArm::NoUpload,
        "an arm before the upload began flew none of it"
    );
    assert_eq!(
        mission_at_arm(&up.rig.store, sysid(2), now_ms())
            .await
            .unwrap(),
        MissionAtArm::NoUpload,
        "another vehicle's upload is not this one's"
    );
}

#[tokio::test]
async fn a_failed_upload_counts_only_when_it_may_have_changed_the_mission() {
    let up = UploadRig::ardupilot().await;
    let key = up.save(hop()).await;
    let (status, first) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 200, "{first}");

    up.uploads.fail_sends([MissionError::Rejected {
        result: MavMissionResult::MAV_MISSION_NO_SPACE,
        onboard: Onboard::Untouched,
    }]);
    let (status, body) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 502, "{body}");
    match at_arm(&up, now_ms()).await {
        MissionAtArm::Uploaded(held) => assert_eq!(
            held.id,
            first["id"].as_i64().unwrap(),
            "the vehicle kept the earlier mission"
        ),
        other => panic!("the earlier upload, not {other:?}"),
    }

    up.uploads.fail_sends([MissionError::NoResponse {
        onboard: Onboard::Unknown,
    }]);
    let (status, body) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 504, "{body}");
    assert_eq!(
        at_arm(&up, now_ms()).await,
        MissionAtArm::Unknown,
        "after a transfer that may have half replaced it, nobody knows the mission"
    );
}
