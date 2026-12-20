//! R9 for the field-less variants: a field Studio added inside `outcome` or a `queued` progress
//! is a bad response, not a silent pass.

mod rehearsal_support;
mod safety_support;
mod upload_support;

use rehearsal_support::{Answer, RehearsalRig, body, completed, hop};
use serde_json::{Value, json};

fn error_code(view: &Value) -> &str {
    assert_eq!(view["status"]["state"], "error", "{view}");
    view["status"]["code"].as_str().unwrap_or_default()
}

#[tokio::test(start_paused = true)]
async fn unknown_field_in_completed_outcome_is_not_a_pass() {
    let rr = RehearsalRig::ardupilot().await;
    let key = rr.up.save(hop()).await;
    let mut result = completed();
    result["outcome"] = json!({ "kind": "completed", "aborted_midway": true });
    rr.studio.finish_with(&result);

    let id = rr.accepted(&key, &body(1, None)).await;
    let view = rr.settled(&id).await;
    assert_eq!(error_code(&view), "studio_bad_response", "{view}");
}

#[tokio::test(start_paused = true)]
async fn unknown_field_in_queued_progress_is_a_bad_response() {
    let rr = RehearsalRig::ardupilot().await;
    let key = rr.up.save(hop()).await;
    rr.studio.progress_answers(Answer::Status(
        200,
        json!({ "state": "queued", "position": 3 }),
    ));

    let id = rr.accepted(&key, &body(1, None)).await;
    let view = rr.settled(&id).await;
    assert_eq!(error_code(&view), "studio_bad_response", "{view}");
}
