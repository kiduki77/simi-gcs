//! G6-21: a GCS restart while the predictor helper runs, a row the frozen suite leaves to the
//! implementer.

mod field_support;
mod support;

use field_support::*;
use ops_records::field_analysis::{FieldAnalysis, FieldState};
use world_api::reshoot::AnalysisStage;

const S1: &str = "3-20261208T101500Z";
const DIGEST: &str = "intent-a";

fn terminal(analysis: &FieldAnalysis) -> bool {
    matches!(
        analysis.state,
        FieldState::Planned
            | FieldState::NotAnalysable
            | FieldState::Abandoned
            | FieldState::Interrupted
    )
}

#[tokio::test(start_paused = true)]
async fn restart_during_predictor_reruns_it() {
    let field = field().await;
    field.predictor().script([
        PredictorEnd::scores(|_, _| Some(0.0)).held(),
        PredictorEnd::scores(|_, _| Some(0.0)),
    ]);
    field
        .fly(&Flight::world(S1, 0, survey(PHOTOS)), capture_plan(DIGEST))
        .await;
    // The helper's process dies with its child handle (`cli-sandbox` kills on drop); the fake
    // only shows that the requeued run starts it again.
    tokio::select! {
        _ = field.predictor().until_started(1) => {}
        done = field.until(S1, terminal) => panic!("ended before the predictor: {done:?}"),
    }
    let field = field.restart().await;
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    assert_eq!(
        field.predictor().starts(),
        2,
        "the requeued run starts it again"
    );
    let stages: Vec<AnalysisStage> = done.stages.iter().map(|stage| stage.stage).collect();
    assert_eq!(
        stages
            .iter()
            .filter(|s| **s == AnalysisStage::Predictor)
            .count(),
        1,
        "{stages:?}"
    );
    assert_eq!(
        done.quality_map.as_ref().and_then(|map| map.stages.last()),
        Some(&AnalysisStage::Predictor)
    );
}
