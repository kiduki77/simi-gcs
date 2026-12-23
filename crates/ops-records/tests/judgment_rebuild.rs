//! Design G6-09 row S17: `POST /archive/cache/rebuild` naming sorties keeps their judgment rows,
//! which are keyed by every input, and a whole rebuild empties them.

mod support;

use axum::http::StatusCode;
use serde_json::json;
use support::judgment::*;
use support::{Options, gcs_with};

const HOME: (f64, f64) = (37.5, 127.0);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_rebuild_and_judgments() {
    let gcs = gcs_with(Options {
        filler: false,
        ..Options::default()
    })
    .await;
    let fakes = Fakes::default();
    fakes
        .context
        .set_upload(3, flown(survey_plan(HOME, -90.0, "k001", 1), 1));
    let a = hold_survey(&gcs, 1, 3, HOME, 6, T0).await;
    let judging = start_judging(&gcs, &fakes).await;
    let first = judging.judged(&a).await;
    assert_eq!(fakes.engine.calls(), 1);

    let named = json!({ "keys": [key_json(&a)] });
    let (status, fill) = gcs
        .call("POST", "/archive/cache/rebuild", Some(named))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{fill}");
    let kept = judging.judged(&a).await;
    assert_eq!(kept["input_key"], first["input_key"]);
    assert_eq!(kept["computed_at_ms"], first["computed_at_ms"]);
    assert_eq!(
        fakes.engine.calls(),
        1,
        "a named rebuild keeps the judgment row"
    );

    let (status, fill) = gcs
        .call("POST", "/archive/cache/rebuild", Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{fill}");
    assert!(
        stored_keys(&judging.cache).await.is_empty(),
        "a whole rebuild empties the judgment rows"
    );
    let again = judging.judged(&a).await;
    assert_eq!(again["input_key"], first["input_key"], "the same inputs");
    assert_eq!(
        fakes.engine.calls(),
        2,
        "judged again after a whole rebuild"
    );
    judging.stop().await;
}
