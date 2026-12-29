//! G4-16 row R1: the upload port hears `mission_recorded` after each committed change of a
//! vehicle's `mission_uploads` rows, so the held-mission book never reads a record older than
//! the one the hook announced.

mod safety_support;
mod upload_support;

use std::sync::Arc;

use ops_api::{MissionError, Onboard};
use simi_mavlink::mavlink::dialects::ardupilotmega::MavMissionResult;
use upload_support::{Recorded, UploadRig, hop, request};

fn reads(recorded: &[(u8, Option<Recorded>)]) -> Vec<Recorded> {
    recorded
        .iter()
        .map(|(sysid, held)| {
            assert_eq!(*sysid, 1, "the hook names the uploaded vehicle");
            held.expect("the fake read the records in the hook")
        })
        .collect()
}

/// R1.
#[tokio::test]
async fn mission_recorded_follows_each_row_change() {
    let up = Arc::new(UploadRig::ardupilot().await);
    up.uploads.read_records_when_recorded();
    let key = up.save(hop()).await;

    up.uploads.hold_sends();
    let upload = tokio::spawn({
        let up = Arc::clone(&up);
        let body = request(&key, 1);
        async move { up.upload(&body).await }
    });
    up.uploads.reached(1).await;
    assert_eq!(
        reads(&up.uploads.recorded()),
        [Recorded::Unknown],
        "the `sending` row was committed before the hook"
    );

    up.uploads.release_sends();
    let (status, record) = upload.await.unwrap();
    assert_eq!(status, 200, "{record}");
    let id = record["id"].as_i64().expect("the record's id");
    assert_eq!(
        reads(&up.uploads.recorded()),
        [Recorded::Unknown, Recorded::Uploaded(id)],
        "the outcome was committed before the hook"
    );

    let (status, body) = up.clear().await;
    assert_eq!(status, 204, "{body}");
    assert_eq!(
        reads(&up.uploads.recorded()),
        [
            Recorded::Unknown,
            Recorded::Uploaded(id),
            Recorded::NoUpload
        ],
        "the clear was committed before the hook"
    );

    up.uploads.fail_sends([MissionError::Rejected {
        result: MavMissionResult::MAV_MISSION_NO_SPACE,
        onboard: Onboard::Untouched,
    }]);
    let (status, body) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 502, "{body}");
    assert_eq!(
        reads(&up.uploads.recorded())[3..],
        [Recorded::Unknown, Recorded::NoUpload],
        "an untouched failure passes over to the cleared row before it"
    );

    up.uploads.fail_sends([MissionError::NoResponse {
        onboard: Onboard::Unknown,
    }]);
    let (status, body) = up.upload(&request(&key, 1)).await;
    assert_eq!(status, 504, "{body}");
    assert_eq!(
        reads(&up.uploads.recorded())[5..],
        [Recorded::Unknown, Recorded::Unknown],
        "a failure that may have changed the mission is unknown"
    );
    assert_eq!(up.uploads.recorded().len(), 7, "one call per row change");
}
