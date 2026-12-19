//! G4-11 rows the design leaves to the implementer: refusals before the vehicle is read or the
//! clear is sent, the link's codec gate, and a clear whose audit cannot be written.

mod safety_support;
mod upload_support;

use ops_api::{LinkUnavailable, MissionError, Onboard};
use ops_mission::upload::StateRefusal;
use serde_json::json;
use simi_mavlink::{CodecError, FirmwareVersion};
use upload_support::{UploadRig, refusal};

const CLEAR: &str = "ops.mission.clear";

const AUDIT_TRAP: &str = "CREATE TRIGGER trap BEFORE INSERT ON audit_events \
                          BEGIN SELECT RAISE(ABORT, 'disk full'); END;";

#[tokio::test]
async fn clear_out_of_range_sysid_is_unknown() {
    let up = UploadRig::ardupilot().await;
    for sysid in [0, 251, 255] {
        let (status, body) = up
            .call(
                "DELETE",
                &format!("/api/ops/v1/vehicles/{sysid}/mission"),
                None,
            )
            .await;

        assert_eq!(status, 404, "sysid {sysid}: {body}");
        assert_eq!(refusal(&body).0, "unknown_vehicle");
    }
    assert_eq!(up.uploads.states_read(), 0, "nothing was read");
    assert_eq!(up.uploads.clears(), 0, "nothing was sent");
    assert!(up.audits(CLEAR).await.is_empty());
}

#[tokio::test]
async fn clear_refused_by_vehicle_state_sends_nothing() {
    let cases = [
        (StateRefusal::UnknownVehicle, 404, "unknown_vehicle"),
        (
            StateRefusal::Link(LinkUnavailable::NoRoute),
            503,
            "link_down",
        ),
        (
            StateRefusal::Link(LinkUnavailable::IdentityConflict),
            409,
            "vehicle_identity_conflict",
        ),
    ];
    for (refused, want_status, want_code) in cases {
        let up = UploadRig::ardupilot().await;
        up.uploads.refuse(refused);

        let (status, body) = up.clear().await;

        assert_eq!(status, want_status, "{want_code}: {body}");
        assert_eq!(refusal(&body).0, want_code);
        assert_eq!(up.uploads.clears(), 0, "{want_code}: nothing was sent");
        assert!(up.audits(CLEAR).await.is_empty(), "{want_code}");
    }
}

#[tokio::test]
async fn clear_codec_unverified_is_audited_untouched() {
    let up = UploadRig::ardupilot().await;
    up.uploads
        .fail_clears([MissionError::Codec(CodecError::Unverified {
            version: Some(FirmwareVersion {
                major: 1,
                minor: 13,
                patch: 0,
            }),
        })]);

    let (status, body) = up.clear().await;

    assert_eq!(status, 409, "{body}");
    assert_eq!(refusal(&body).0, "codec_unverified");
    assert_eq!(
        up.audits(CLEAR).await,
        [json!({
            "sysid": 1,
            "upload_id": null,
            "outcome": "failed",
            "code": "codec_unverified",
            "onboard": "untouched",
        })]
    );
}

#[tokio::test]
async fn clear_failure_with_audit_failure_keeps_its_code() {
    let up = UploadRig::ardupilot().await;
    up.uploads.fail_clears([MissionError::NoResponse {
        onboard: Onboard::Unknown,
    }]);
    up.execute(AUDIT_TRAP).await;

    let (status, body) = up.clear().await;

    assert_eq!(status, 504, "{body}");
    assert_eq!(refusal(&body).0, "mission_no_response");
    assert_eq!(
        body["params"],
        json!({ "onboard": "unknown", "record_failed": true }),
        "no upload id is claimed"
    );
    assert_eq!(up.uploads.clears(), 1);
}

#[tokio::test]
async fn clear_without_record_audit_failure_reported() {
    let up = UploadRig::ardupilot().await;
    up.execute(AUDIT_TRAP).await;

    let (status, body) = up.clear().await;

    assert_eq!(status, 500, "{body}");
    assert_eq!(refusal(&body).0, "record_failed");
    assert_eq!(body["params"], json!({ "cleared": true }));
    assert_eq!(up.uploads.clears(), 1, "the clear went out");
}
