//! A mission clear (G4-11) and the plan a sortie flew (REC-07): an upload cleared before the arm
//! was not on board.

mod safety_support;
mod upload_support;

use std::time::{SystemTime, UNIX_EPOCH};

use ops_mission::upload::{MissionAtArm, mission_at_arm};
use safety_support::sysid;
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
async fn an_upload_cleared_before_the_arm_was_not_flown() {
    let up = UploadRig::ardupilot().await;
    let key = up.save(hop()).await;
    let (status, record) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 200, "{record}");
    let uploaded_at = record["finished_at_ms"].as_i64().unwrap();

    let (status, body) = up.clear().await;
    assert_eq!(status, 204, "{body}");
    let cleared_at = up.records().await[0]["cleared_at_ms"].as_i64().unwrap();

    assert_eq!(
        at_arm(&up, cleared_at).await,
        MissionAtArm::NoUpload,
        "the clear removed the upload before the arm"
    );
    if cleared_at > uploaded_at {
        assert!(
            matches!(at_arm(&up, cleared_at - 1).await, MissionAtArm::Uploaded(held) if held.id == record["id"]),
            "an arm before the clear flew the upload"
        );
    }

    let (status, again) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 200, "{again}");
    assert!(
        matches!(at_arm(&up, now_ms() + 1).await, MissionAtArm::Uploaded(held) if held.id == again["id"]),
        "an upload after the clear is on board again"
    );
}
