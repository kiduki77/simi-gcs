//! G6-21 predictor stage of the field analysis (appendix B `FieldAnalysis`): the frozen rows
//! P1, P3 to P9, P11 to P13 and P17 to P21 of `designs/G6-21.md`.
//!
//! The rig is `field_support`: vehicle 3 flies a world capture, the fake COLMAP registers it, and
//! a fake `PredictorRunner` stands for the helper. Each start of the fake records its step and
//! ends as the test scripted, writing `<dir>/outcome.json` as the helper would. The clock is
//! tokio's, paused, and moves only when a test or a fake child moves it.

mod field_support;
mod support;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::http::StatusCode;
use capture_quality::{
    PredictorLevel, PredictorOutcome, PredictorParams, PredictorResult, QualityMap, RegionError,
};
use field_support::*;
use ops_records::field_analysis::{
    AnalysisNote, FieldAnalysis, FieldMode, FieldState, FieldTrigger, HelperPredictorRunner,
    MAX_OUTCOME_BYTES, PredictorRunner, SfmReadError, SfmSubcommand, StepExit,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use world_api::reshoot::AnalysisStage;

const S1: &str = "3-20261208T101500Z";
const DIGEST: &str = "intent-a";
const THROTTLE_AUDIT: &str = "records.field_analysis_throttle";
/// One guard poll during a step.
const POLL: Duration = Duration::from_secs(2);
/// How often a deferred analysis asks the guard again.
const RECHECK: Duration = Duration::from_secs(30);
/// Longer than any budget.
const FOREVER: Duration = Duration::from_secs(100_000);

fn world(sortie: &str) -> Flight {
    Flight::world(sortie, 0, survey(PHOTOS))
}

fn stage_kinds(analysis: &FieldAnalysis) -> Vec<AnalysisStage> {
    analysis.stages.iter().map(|stage| stage.stage).collect()
}

fn map_stages(analysis: &FieldAnalysis) -> Vec<AnalysisStage> {
    analysis
        .quality_map
        .as_ref()
        .map(|map: &QualityMap| map.stages.clone())
        .unwrap_or_default()
}

/// The analysis's notes about the predictor, by their `predictor_` names.
fn predictor_notes(analysis: &FieldAnalysis) -> Vec<AnalysisNote> {
    analysis
        .notes
        .iter()
        .copied()
        .filter(|note| {
            serde_json::to_value(note)
                .unwrap()
                .as_str()
                .unwrap()
                .starts_with("predictor_")
        })
        .collect()
}

fn terminal(analysis: &FieldAnalysis) -> bool {
    matches!(
        analysis.state,
        FieldState::Planned
            | FieldState::NotAnalysable
            | FieldState::Abandoned
            | FieldState::Interrupted
    )
}

async fn until_id(field: &Field, id: i64, done: impl Fn(&FieldAnalysis) -> bool) -> FieldAnalysis {
    let mut book = field.analyses.subscribe();
    let found = book
        .wait_for(|book| book.get(&id).is_some_and(&done))
        .await
        .unwrap();
    let analysis = found.get(&id).unwrap().clone();
    drop(found);
    settle().await;
    analysis
}

async fn posted(field: &Field, flight: &Flight) -> FieldAnalysis {
    let (status, answer) = field.post(flight, json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    serde_json::from_value(answer).unwrap()
}

/// A fresh GPU field that flew `S1` and analysed it to the end with the fake's default answer.
async fn analysed_field() -> (Field, Flight) {
    let field = field().await;
    let s1 = world(S1);
    field.fly(&s1, capture_plan(DIGEST)).await;
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    (field, s1)
}

/// The newest analysis of `S1` once it defers; fails at once if it ends instead.
async fn deferred_or_done(field: &Field) -> FieldAnalysis {
    let analysis = field
        .until(S1, |analysis| {
            analysis.state == FieldState::Deferred || terminal(analysis)
        })
        .await;
    assert_eq!(analysis.state, FieldState::Deferred, "{analysis:?}");
    analysis
}

/// The `count`-th start of the helper. Fails at once if the newest analysis of `S1` ends first.
async fn predictor_started(field: &Field, count: usize) -> PredictorCall {
    tokio::select! {
        call = field.predictor().until_started(count) => call,
        done = field.until(S1, terminal) => {
            panic!("the analysis ended before predictor start {count}: {done:?}")
        }
    }
}

/// `ok` with a raw error of 0 for every region: the best score.
fn scored() -> PredictorEnd {
    PredictorEnd::scores(|_, _| Some(0.0))
}

fn throttle_audits_of(audits: &[Value], id: i64) -> Vec<Value> {
    audits
        .iter()
        .filter(|params| params["analysis_id"] == json!(id))
        .cloned()
        .collect()
}

fn ladder(s_per_photo: f64) -> Vec<PredictorLevel> {
    PREDICTOR_LEVELS
        .iter()
        .map(|level| PredictorLevel {
            s_per_photo,
            ..*level
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// P1.

#[tokio::test(start_paused = true)]
async fn predictor_skipped_without_gpu() {
    for what in ["cpu machine", "gpu, no helper"] {
        let field = if what == "cpu machine" {
            field_with(None).await
        } else {
            field_without_predictor(Some(rtx(8))).await
        };
        let s1 = world(S1);
        field.fly(&s1, capture_plan(DIGEST)).await;
        let done = field.until_done(S1).await;
        assert_eq!(done.state, FieldState::Planned, "{what}: {done:?}");
        assert_eq!(
            field.predictor().starts(),
            0,
            "{what}: helper never started"
        );
        assert_eq!(
            predictor_notes(&done),
            [AnalysisNote::PredictorUnavailable],
            "{what}: {:?}",
            done.notes
        );
        assert!(
            !stage_kinds(&done).contains(&AnalysisStage::Predictor),
            "{what}"
        );
        assert!(
            !map_stages(&done).contains(&AnalysisStage::Predictor),
            "{what}"
        );
        assert!(done.request.is_some(), "{what}: the request is still filed");
        assert_eq!(field.sink().requests().len(), 1, "{what}");
        assert!(
            !field.sink().requests()[0]
                .analysis
                .contains(&AnalysisStage::Predictor),
            "{what}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// P3, P4, P5.

#[tokio::test(start_paused = true)]
async fn predictor_reduces_resolution_on_low_vram() {
    let field = field().await;
    *field.machine().free_vram.lock().unwrap() = Some(5 << 30);
    field.predictor().script([scored()]);
    let s1 = world(S1);
    field.fly(&s1, capture_plan(DIGEST)).await;
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    let calls = field.predictor().calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].step.request.level, PREDICTOR_LEVELS[1],
        "starts at the first rung that fits"
    );
    let stage = done
        .stages
        .iter()
        .find(|stage| stage.stage == AnalysisStage::Predictor)
        .unwrap_or_else(|| panic!("{:?}", done.stages));
    assert_eq!(stage.long_edge_px, Some(PREDICTOR_LEVELS[1].long_edge_px));
    assert_eq!(
        predictor_notes(&done),
        [AnalysisNote::PredictorReducedResolution]
    );
}

#[tokio::test(start_paused = true)]
async fn predictor_steps_down_on_out_of_memory() {
    let oom = || PredictorEnd::result(PredictorResult::OutOfMemory);

    // Every rung runs out of memory: the map stays as Preview left it.
    let field = field().await;
    field.predictor().script([oom(), oom(), oom()]);
    let s1 = world(S1);
    field.fly(&s1, capture_plan(DIGEST)).await;
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    let levels: Vec<PredictorLevel> = field
        .predictor()
        .calls()
        .iter()
        .map(|call| call.step.request.level)
        .collect();
    assert_eq!(
        levels, PREDICTOR_LEVELS,
        "one start per rung, largest first"
    );
    assert_eq!(predictor_notes(&done), [AnalysisNote::PredictorOverMemory]);
    assert_eq!(
        map_stages(&done),
        [AnalysisStage::Geometry, AnalysisStage::PreviewSfm]
    );
    assert!(!stage_kinds(&done).contains(&AnalysisStage::Predictor));

    // The second rung scores.
    let field = field_support::field().await;
    field.predictor().script([oom(), scored()]);
    let s1 = world(S1);
    field.fly(&s1, capture_plan(DIGEST)).await;
    let done = field.until_done(S1).await;
    let calls = field.predictor().calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].step.request.level, PREDICTOR_LEVELS[1]);
    assert_ne!(
        calls[0].step.request.attempt, calls[1].step.request.attempt,
        "each start is its own attempt"
    );
    let stage = done
        .stages
        .iter()
        .find(|stage| stage.stage == AnalysisStage::Predictor)
        .unwrap_or_else(|| panic!("{:?}", done.stages));
    assert_eq!(stage.long_edge_px, Some(PREDICTOR_LEVELS[1].long_edge_px));
    assert!(!done.notes.contains(&AnalysisNote::PredictorOverMemory));

    // An auto run: a vehicle arms as the first rung ends, so the rerun waits for the clear.
    let field = field_support::field().await;
    field.predictor().script([oom().held(), scored()]);
    let s1 = world(S1);
    field.fly(&s1, capture_plan(DIGEST)).await;
    predictor_started(&field, 1).await;
    field.fleet().set(5, Seen::Armed);
    field.predictor().release_held();
    let deferred = deferred_or_done(&field).await;
    assert_eq!(deferred.blockers, [5]);
    assert_eq!(
        field.predictor().starts(),
        1,
        "the gate holds the next rung"
    );
    field.fleet().set(5, Seen::Disarmed);
    field.advance(RECHECK).await;
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    let calls = field.predictor().calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].step.request.level, PREDICTOR_LEVELS[1]);

    // A manual full run: a vehicle arms as the first rung ends, so the run throttles and the
    // predictor never starts again.
    let (field, s1) = analysed_field().await;
    let before = field.predictor().starts();
    field.predictor().script([oom().held()]);
    let started = posted(&field, &s1).await;
    assert_eq!(started.mode, FieldMode::Full);
    predictor_started(&field, before + 1).await;
    field.fleet().set(5, Seen::Armed);
    field.predictor().release_held();
    let done = until_id(&field, started.id, terminal).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    assert_eq!(done.mode, FieldMode::Throttled);
    assert_eq!(
        field.predictor().starts(),
        before + 1,
        "no rung under the throttle"
    );
    assert_eq!(
        predictor_notes(&done),
        [AnalysisNote::PredictorSkippedThrottled]
    );
    assert!(!stage_kinds(&done).contains(&AnalysisStage::Predictor));
    let audits = field.audits(THROTTLE_AUDIT).await;
    assert_eq!(
        throttle_audits_of(&audits, started.id).len(),
        1,
        "{audits:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn predictor_skipped_on_low_or_unknown_vram() {
    let last = PREDICTOR_LEVELS[PREDICTOR_LEVELS.len() - 1].vram_bytes;
    for free in [Some(last - 1), Some(0), None] {
        let field = field().await;
        *field.machine().free_vram.lock().unwrap() = free;
        field.predictor().script([scored()]);
        let s1 = world(S1);
        field.fly(&s1, capture_plan(DIGEST)).await;
        let done = field.until_done(S1).await;
        assert_eq!(done.state, FieldState::Planned, "{free:?}: {done:?}");
        assert_eq!(field.predictor().starts(), 0, "{free:?}: never started");
        assert_eq!(
            predictor_notes(&done),
            [AnalysisNote::PredictorLowVram],
            "{free:?}"
        );
        assert!(!stage_kinds(&done).contains(&AnalysisStage::Predictor));
    }
}

// ---------------------------------------------------------------------------------------------
// P6, P7, P8.

#[tokio::test(start_paused = true)]
async fn auto_run_kills_predictor_when_a_vehicle_arms() {
    let field = field().await;
    field.predictor().script([scored().held(), scored()]);
    let s1 = world(S1);
    field.fly(&s1, capture_plan(DIGEST)).await;
    let running = predictor_started(&field, 1).await;
    let sfm_steps = field.runner().calls().len();
    field.fleet().set(5, Seen::Armed);
    field.advance(POLL).await;
    let deferred = deferred_or_done(&field).await;
    assert!(
        running.killed.load(Ordering::SeqCst),
        "the helper is killed within one guard poll"
    );
    assert_eq!(deferred.blockers, [5]);
    assert_eq!(
        stage_kinds(&deferred),
        [AnalysisStage::Geometry, AnalysisStage::PreviewSfm]
    );
    assert_eq!(
        map_stages(&deferred),
        [AnalysisStage::Geometry, AnalysisStage::PreviewSfm],
        "no predictor stage from the killed run"
    );
    assert_eq!(field.predictor().starts(), 1);

    field.fleet().set(5, Seen::Disarmed);
    field.advance(RECHECK).await;
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    let calls = field.predictor().calls();
    assert_eq!(
        calls.len(),
        2,
        "the predictor step runs again from its start"
    );
    assert_eq!(calls[1].step.request.level, calls[0].step.request.level);
    assert_eq!(calls[1].step.request.images, calls[0].step.request.images);
    assert_eq!(calls[1].step.request.regions, calls[0].step.request.regions);
    assert_eq!(
        field.runner().calls().len(),
        sfm_steps,
        "no COLMAP step runs again"
    );
    assert_eq!(
        stage_kinds(&done)
            .iter()
            .filter(|stage| **stage == AnalysisStage::Predictor)
            .count(),
        1
    );
    assert_eq!(map_stages(&done).last(), Some(&AnalysisStage::Predictor));
}

#[tokio::test(start_paused = true)]
async fn manual_run_kills_predictor_when_a_vehicle_arms() {
    let (field, s1) = analysed_field().await;
    let before = field.predictor().starts();
    field.predictor().script([scored().held(), scored()]);
    let started = posted(&field, &s1).await;
    assert_eq!(
        (started.trigger, started.mode),
        (FieldTrigger::Manual, FieldMode::Full)
    );
    let running = predictor_started(&field, before + 1).await;
    field.fleet().set(5, Seen::Armed);
    field.advance(POLL).await;
    let done = until_id(&field, started.id, terminal).await;
    assert!(
        running.killed.load(Ordering::SeqCst),
        "the helper is killed"
    );
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    assert_eq!(done.mode, FieldMode::Throttled);
    assert_eq!(
        field.predictor().starts(),
        before + 1,
        "never started again while throttled"
    );
    assert_eq!(
        predictor_notes(&done),
        [AnalysisNote::PredictorSkippedThrottled]
    );
    assert!(!stage_kinds(&done).contains(&AnalysisStage::Predictor));
    assert!(!map_stages(&done).contains(&AnalysisStage::Predictor));
    let audits = field.audits(THROTTLE_AUDIT).await;
    let ours = throttle_audits_of(&audits, started.id);
    assert_eq!(ours.len(), 1, "{audits:?}");
    assert_eq!(ours[0]["sysids"], json!([3, 5]));
}

#[tokio::test(start_paused = true)]
async fn delete_during_predictor_kills_helper() {
    let field = field().await;
    let s1 = world(S1);
    let generation_dir = field
        .kept
        .archive
        .generation_dir(&s1.key(), std::num::NonZeroU64::new(1).unwrap());
    *field.predictor().watch.lock().unwrap() = Some(generation_dir.clone());
    field.predictor().script([scored().held()]);
    field.fly(&s1, capture_plan(DIGEST)).await;
    let running = predictor_started(&field, 1).await;
    assert!(generation_dir.exists());
    let (status, body) = field.delete(&s1).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["outcome"], "deleted", "the delete succeeds whole");
    assert!(running.killed.load(Ordering::SeqCst));
    assert_eq!(
        *running.watched_at_kill.lock().unwrap(),
        Some(true),
        "the helper was killed before the sortie moved"
    );
    let done = field.until_done(S1).await;
    while generation_dir.exists() {
        settle().await;
    }
    assert_eq!(done.state, FieldState::Abandoned, "{done:?}");
    assert_eq!(field.predictor().starts(), 1);
    assert!(field.sink().requests().is_empty());
}

// ---------------------------------------------------------------------------------------------
// P9.

/// An `ok` outcome whose JSON `change` alters, written as it is.
fn edited_ok(change: impl Fn(&mut Value) + Send + Sync + 'static) -> PredictorEnd {
    let ok = scored();
    let writes = Arc::clone(&ok.writes);
    PredictorEnd {
        writes: Arc::new(move |request| {
            let mut value: Value = serde_json::from_slice(&writes(request).unwrap()).unwrap();
            change(&mut value);
            Some(serde_json::to_vec(&value).unwrap())
        }),
        ..ok
    }
}

/// `ok` at the request's level and attempt with `regions` from the request's.
fn ok_regions(
    regions: impl Fn(Vec<RegionError>) -> Vec<RegionError> + Send + Sync + 'static,
) -> PredictorEnd {
    PredictorEnd::outcome(move |request| {
        let all = request
            .regions
            .iter()
            .map(|region| RegionError {
                id: region.id,
                error: Some(0.0),
            })
            .collect();
        outcome_for(
            request,
            PredictorResult::Ok {
                level: request.level,
                regions: regions(all),
                peak_vram_bytes: None,
            },
        )
    })
}

#[tokio::test(start_paused = true)]
async fn bad_predictor_outcome_is_never_blended() {
    let cases: Vec<(&str, PredictorEnd)> = vec![
        ("no outcome", PredictorEnd::silent(StepExit::Success)),
        (
            "not parseable",
            PredictorEnd::raw(b"{\"version\":1,\"attempt\":", StepExit::Success),
        ),
        (
            "unknown version",
            edited_ok(|value| value["version"] = json!(2)),
        ),
        (
            "unknown field",
            edited_ok(|value| value["result"]["confidence"] = json!(0.5)),
        ),
        (
            "unknown outcome field",
            edited_ok(|value| value["extra"] = json!(true)),
        ),
        (
            "another level",
            PredictorEnd::outcome(|request| {
                outcome_for(
                    request,
                    PredictorResult::Ok {
                        level: PREDICTOR_LEVELS[2],
                        regions: request
                            .regions
                            .iter()
                            .map(|region| RegionError {
                                id: region.id,
                                error: Some(0.0),
                            })
                            .collect(),
                        peak_vram_bytes: None,
                    },
                )
            }),
        ),
        (
            "another attempt",
            edited_ok(|value| {
                let attempt = value["attempt"].as_u64().unwrap();
                value["attempt"] = json!(attempt + 1);
            }),
        ),
        (
            "negative error",
            PredictorEnd::scores(|n, _| Some(if n == 0 { -0.25 } else { 0.0 })),
        ),
        (
            "a requested id missing",
            ok_regions(|mut regions| {
                regions.remove(0);
                regions
            }),
        ),
        (
            "a requested id repeated",
            ok_regions(|mut regions| {
                regions.push(regions[0]);
                regions
            }),
        ),
        (
            "an unknown id",
            ok_regions(|mut regions| {
                let unknown = regions.iter().map(|r| r.id).max().unwrap() + 1000;
                regions.push(RegionError {
                    id: unknown,
                    error: Some(0.0),
                });
                regions
            }),
        ),
        (
            "failed",
            PredictorEnd::result(PredictorResult::Failed {
                detail: "cuda error".to_owned(),
            }),
        ),
        (
            "bad_request",
            PredictorEnd::result(PredictorResult::BadRequest {
                detail: "regions".to_owned(),
            }),
        ),
    ];
    for (what, end) in cases {
        let field = field().await;
        field.predictor().script([end]);
        let s1 = world(S1);
        field.fly(&s1, capture_plan(DIGEST)).await;
        let done = field.until_done(S1).await;
        assert_eq!(done.state, FieldState::Planned, "{what}: {done:?}");
        assert_eq!(field.predictor().starts(), 1, "{what}");
        assert_eq!(
            predictor_notes(&done),
            [AnalysisNote::PredictorFailed],
            "{what}: {:?}",
            done.notes
        );
        assert!(
            !stage_kinds(&done).contains(&AnalysisStage::Predictor),
            "{what}"
        );
        assert_eq!(
            map_stages(&done),
            [AnalysisStage::Geometry, AnalysisStage::PreviewSfm],
            "{what}: the map is the previous stage's"
        );
        assert!(
            done.quality_map
                .as_ref()
                .unwrap()
                .cells
                .iter()
                .all(|cell| cell.predicted.is_none()),
            "{what}: nothing blended"
        );
    }

    // The product's runner reads `outcome.json` up to its byte cap.
    let dir = tempfile::TempDir::new().unwrap();
    let runner = HelperPredictorRunner::new(dir.path().join("models"));
    let work = dir.path().join("predictor");
    std::fs::create_dir_all(&work).unwrap();
    let file = work.join("outcome.json");
    assert!(matches!(runner.outcome(&work), Err(SfmReadError::Missing)));
    let outcome = PredictorOutcome {
        version: 1,
        attempt: 7,
        result: PredictorResult::Ok {
            level: PREDICTOR_LEVELS[0],
            regions: vec![RegionError {
                id: 1,
                error: Some(0.5),
            }],
            peak_vram_bytes: None,
        },
    };
    let bytes = serde_json::to_vec(&outcome).unwrap();
    let padded = |total: u64| {
        let mut padded = bytes.clone();
        padded.resize(usize::try_from(total).unwrap(), b' ');
        padded
    };
    std::fs::write(&file, &bytes).unwrap();
    assert_eq!(runner.outcome(&work).unwrap(), outcome);
    std::fs::write(&file, padded(MAX_OUTCOME_BYTES)).unwrap();
    assert_eq!(
        runner.outcome(&work).unwrap(),
        outcome,
        "at the cap still reads"
    );
    std::fs::write(&file, padded(MAX_OUTCOME_BYTES + 1)).unwrap();
    assert!(
        matches!(runner.outcome(&work), Err(SfmReadError::Corrupt(_))),
        "over the cap"
    );
    std::fs::write(&file, b"{\"version\":1,").unwrap();
    assert!(matches!(
        runner.outcome(&work),
        Err(SfmReadError::Corrupt(_))
    ));
    let mut unknown: Value = serde_json::from_slice(&bytes).unwrap();
    unknown["extra"] = json!(1);
    std::fs::write(&file, serde_json::to_vec(&unknown).unwrap()).unwrap();
    assert!(
        matches!(runner.outcome(&work), Err(SfmReadError::Corrupt(_))),
        "unknown field"
    );
}

// ---------------------------------------------------------------------------------------------
// P11, P12.

#[tokio::test(start_paused = true)]
async fn predictor_respects_remaining_budget() {
    // The helper runs past what is left: killed at its wall time.
    let field = field().await;
    field.predictor().script([scored().taking(FOREVER)]);
    let s1 = world(S1);
    field.fly(&s1, capture_plan(DIGEST)).await;
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    let calls = field.predictor().calls();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0].step.limits.wall_time.is_some(),
        "the helper runs under a wall time"
    );
    assert_eq!(*calls[0].exit.lock().unwrap(), Some(StepExit::TimedOut));
    assert_eq!(predictor_notes(&done), [AnalysisNote::PredictorTimedOut]);
    assert_eq!(
        map_stages(&done),
        [AnalysisStage::Geometry, AnalysisStage::PreviewSfm],
        "the previous map is kept"
    );
    assert!(!stage_kinds(&done).contains(&AnalysisStage::Predictor));

    // Its estimate on every rung is above the whole budget: never started.
    let field = field_support::field().await;
    field.predictor().set_levels(ladder(20.0));
    field.predictor().script([scored()]);
    let s1 = world(S1);
    field.fly(&s1, capture_plan(DIGEST)).await;
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    assert_eq!(field.predictor().starts(), 0, "never started");
    assert_eq!(predictor_notes(&done), [AnalysisNote::PredictorOverBudget]);
    assert!(!stage_kinds(&done).contains(&AnalysisStage::Predictor));
    assert!(!map_stages(&done).contains(&AnalysisStage::Predictor));
}

#[tokio::test(start_paused = true)]
async fn predictor_disabled_by_setting() {
    let field = field().await;
    field.settings(|settings| settings.predictor = false);
    field.predictor().script([scored()]);
    let s1 = world(S1);
    field.fly(&s1, capture_plan(DIGEST)).await;
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    assert_eq!(field.predictor().starts(), 0, "never started");
    assert_eq!(predictor_notes(&done), [AnalysisNote::PredictorDisabled]);
    assert!(!stage_kinds(&done).contains(&AnalysisStage::Predictor));
    assert!(done.request.is_some(), "the request is still filed");
}

// ---------------------------------------------------------------------------------------------
// P13.

fn sha_of(path: &std::path::Path) -> String {
    let bytes = std::fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn predictor_scores_map_to_cells() {
    let table = PredictorParams::v1();
    let (e_good, e_bad) = (table.score_map.e_good, table.score_map.e_bad);
    assert!(0.0 <= e_good && e_good < e_bad);
    let errors = [
        Some(e_good * 0.5),
        Some(e_good),
        Some((e_good + e_bad) / 2.0),
        Some(e_bad),
        Some(e_bad * 2.0 + 1.0),
        None,
    ];
    let field = field().await;
    field
        .predictor()
        .script([PredictorEnd::scores(move |n, _| errors[n % errors.len()])]);
    let s1 = world(S1);
    field.fly(&s1, capture_plan(DIGEST)).await;
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    let calls = field.predictor().calls();
    assert_eq!(calls.len(), 1);
    let step = &calls[0].step;
    let request = &step.request;
    let map = done.quality_map.as_ref().unwrap();

    // What the helper was given.
    assert_eq!(request.version, 1);
    assert_eq!(request.models, table.models, "the pins of predictor@1.toml");
    assert_eq!(request.level, PREDICTOR_LEVELS[0]);
    assert_eq!(
        step.dir,
        field
            .kept
            .dir
            .path()
            .join("field-analysis")
            .join(done.id.to_string())
            .join("predictor")
    );
    assert_eq!(step.archive_root, field.kept.archive.root());
    assert_eq!(
        request.images.len(),
        usize::try_from(done.stages[0].photos).unwrap(),
        "the photos Geometry counted"
    );
    for image in &request.images {
        let path = PathBuf::from(&image.path);
        assert!(path.is_relative(), "{}", image.path);
        assert!(!image.path.contains(".."), "{}", image.path);
        assert_eq!(
            sha_of(&step.archive_root.join(&path)),
            image.record.image.sha256,
            "{} names the archived photo of its record",
            image.path
        );
    }
    let grounded: Vec<_> = map
        .cells
        .iter()
        .filter(|cell| cell.ground_h_m.is_some())
        .collect();
    assert_eq!(request.regions.len(), grounded.len(), "cells with ground");
    let mut ids: Vec<u32> = request.regions.iter().map(|region| region.id).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), request.regions.len(), "region ids are distinct");
    let near = |a: f64, b: f64| (a - b).abs() < 1e-9;
    for region in &request.regions {
        let cell = grounded
            .iter()
            .find(|cell| near(cell.at.lat, region.at.lat) && near(cell.at.lon, region.at.lon))
            .unwrap_or_else(|| panic!("region {} is a cell centre", region.id));
        assert!(near(region.ground_h_ellipsoid_m, cell.ground_h_m.unwrap()));
        assert!(near(region.size_m, map.grid.cell_m));
    }

    // What the map made of it.
    let score = |e: f64| ((e_bad - e) / (e_bad - e_good)).clamp(0.0, 1.0);
    for cell in &map.cells {
        let region = request.regions.iter().enumerate().find(|(_, region)| {
            near(cell.at.lat, region.at.lat) && near(cell.at.lon, region.at.lon)
        });
        let expected = region.and_then(|(n, _)| errors[n % errors.len()].map(score));
        match (cell.predicted, expected) {
            (Some(got), Some(want)) => assert!(
                (got - want).abs() < 1e-9,
                "cell ({}, {}): {got} != {want}",
                cell.col,
                cell.row
            ),
            (got, want) => assert_eq!(got, want, "cell ({}, {})", cell.col, cell.row),
        }
    }
    assert!(map.cells.iter().any(|cell| cell.predicted == Some(1.0)));
    assert!(map.cells.iter().any(|cell| cell.predicted == Some(0.0)));
    assert_eq!(map.stages.last(), Some(&AnalysisStage::Predictor));
    assert_eq!(stage_kinds(&done).last(), Some(&AnalysisStage::Predictor));
    let stage = done.stages.last().unwrap();
    assert_eq!(stage.build, None);
    assert_eq!(stage.long_edge_px, Some(PREDICTOR_LEVELS[0].long_edge_px));
    assert_eq!(stage.peak_vram_bytes, Some(PREDICTOR_PEAK_VRAM));
    assert!(predictor_notes(&done).is_empty(), "{:?}", done.notes);
    let requests = field.sink().requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].analysis.last(),
        Some(&AnalysisStage::Predictor),
        "the request names the predictor stage"
    );
}

// ---------------------------------------------------------------------------------------------
// P17, P18.

#[tokio::test(start_paused = true)]
async fn stale_predictor_outcome_is_never_read() {
    // A rung's out-of-memory outcome is left; the next rung dies without writing.
    let field = field().await;
    field.predictor().script([
        PredictorEnd::result(PredictorResult::OutOfMemory),
        PredictorEnd::silent(StepExit::Failed { code: Some(139) }),
    ]);
    let s1 = world(S1);
    field.fly(&s1, capture_plan(DIGEST)).await;
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    let calls = field.predictor().calls();
    assert_eq!(calls.len(), 2, "the stale out-of-memory is not read again");
    assert!(
        calls.iter().all(|call| !call.stale_outcome),
        "outcome.json is gone before each start"
    );
    assert_eq!(predictor_notes(&done), [AnalysisNote::PredictorFailed]);
    assert!(!stage_kinds(&done).contains(&AnalysisStage::Predictor));

    // A killed run left a scoring outcome; the rerun after the clear dies without writing.
    let field = field_support::field().await;
    field.predictor().script([
        scored().held(),
        PredictorEnd::silent(StepExit::Failed { code: Some(139) }),
    ]);
    let s1 = world(S1);
    field.fly(&s1, capture_plan(DIGEST)).await;
    let running = predictor_started(&field, 1).await;
    let request = &running.step.request;
    let left = outcome_for(
        request,
        PredictorResult::Ok {
            level: request.level,
            regions: request
                .regions
                .iter()
                .map(|region| RegionError {
                    id: region.id,
                    error: Some(0.0),
                })
                .collect(),
            peak_vram_bytes: None,
        },
    );
    std::fs::create_dir_all(&running.step.dir).unwrap();
    std::fs::write(
        running.step.dir.join("outcome.json"),
        serde_json::to_vec(&left).unwrap(),
    )
    .unwrap();
    field.fleet().set(5, Seen::Armed);
    field.advance(POLL).await;
    deferred_or_done(&field).await;
    field.fleet().set(5, Seen::Disarmed);
    field.advance(RECHECK).await;
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    let calls = field.predictor().calls();
    assert_eq!(calls.len(), 2);
    assert!(
        !calls[1].stale_outcome,
        "outcome.json is gone before the rerun"
    );
    assert_eq!(predictor_notes(&done), [AnalysisNote::PredictorFailed]);
    assert!(!stage_kinds(&done).contains(&AnalysisStage::Predictor));
    assert!(!map_stages(&done).contains(&AnalysisStage::Predictor));
}

#[tokio::test(start_paused = true)]
async fn all_null_outcome_blends_nothing() {
    let field = field().await;
    field.predictor().script([PredictorEnd::all_null()]);
    let s1 = world(S1);
    field.fly(&s1, capture_plan(DIGEST)).await;
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    assert_eq!(field.predictor().starts(), 1);
    assert_eq!(predictor_notes(&done), [AnalysisNote::PredictorNoScores]);
    assert!(!stage_kinds(&done).contains(&AnalysisStage::Predictor));
    assert_eq!(
        map_stages(&done),
        [AnalysisStage::Geometry, AnalysisStage::PreviewSfm]
    );
    let requests = field.sink().requests();
    assert!(
        requests
            .iter()
            .all(|request| !request.analysis.contains(&AnalysisStage::Predictor))
    );
}

// ---------------------------------------------------------------------------------------------
// P19, P20.

#[tokio::test(start_paused = true)]
async fn predictor_runs_on_geometry_map_without_preview() {
    type Setup = fn(&Field);
    let cases: [(&str, AnalysisNote, Setup); 4] = [
        (
            "over budget",
            AnalysisNote::OverBudgetGeometryOnly,
            |field| {
                field.runner().script(|script| {
                    script.extract_per_photo = Duration::from_millis(29_500);
                });
            },
        ),
        ("colmap missing", AnalysisNote::ColmapMissing, |_| {}),
        ("mapper failed", AnalysisNote::SfmFailed, |field| {
            field.runner().script(|script| {
                for build in [
                    ops_records::field_analysis::ColmapBuild::Cuda,
                    ops_records::field_analysis::ColmapBuild::Cpu,
                ] {
                    script.exits.insert(
                        (SfmSubcommand::GlobalMapper, build),
                        StepExit::Failed { code: Some(1) },
                    );
                }
            });
        }),
        ("no model", AnalysisNote::SfmNoModel, |field| {
            field.runner().script(|script| script.unregistered = None);
        }),
    ];
    for (what, note, setup) in cases {
        let field = if note == AnalysisNote::ColmapMissing {
            field_with_install(Some(rtx(8)), |install| {
                std::fs::remove_file(&install.cuda_executable).unwrap();
            })
            .await
        } else {
            field().await
        };
        setup(&field);
        field.predictor().script([scored()]);
        let s1 = world(S1);
        field.fly(&s1, capture_plan(DIGEST)).await;
        let done = field.until_done(S1).await;
        assert_eq!(done.state, FieldState::Planned, "{what}: {done:?}");
        assert!(done.notes.contains(&note), "{what}: {:?}", done.notes);
        assert_eq!(
            field.predictor().starts(),
            1,
            "{what}: the predictor still runs"
        );
        assert_eq!(
            stage_kinds(&done),
            [AnalysisStage::Geometry, AnalysisStage::Predictor],
            "{what}"
        );
        assert_eq!(
            map_stages(&done),
            [AnalysisStage::Geometry, AnalysisStage::Predictor],
            "{what}"
        );
        assert!(
            done.quality_map.as_ref().unwrap().sfm.is_none(),
            "{what}: blended with no sparse model"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn preview_fit_reserves_predictor_time() {
    // 40 photos; the probe reads 1 s per photo, so the full Preview needs 40 x 1 x 3 = 120 s of
    // the 580 s left. The predictor's estimate, 40 x 11.6 = 464 s, leaves Preview 116 s.
    let site_flight = || Flight::world(S1, 0, survey(SITE_PHOTOS));
    for predictor in [true, false] {
        let field = field().await;
        field.settings(|settings| settings.predictor = predictor);
        field.predictor().set_levels(ladder(11.6));
        field.predictor().script([scored()]);
        field.runner().script(|script| {
            script.extract_per_photo = Duration::from_secs(1);
        });
        let s1 = site_flight();
        field.fly(&s1, capture_plan(DIGEST)).await;
        let done = field.until_done(S1).await;
        assert_eq!(done.state, FieldState::Planned, "{predictor}: {done:?}");
        assert!(
            !done.notes.contains(&AnalysisNote::OverBudgetGeometryOnly),
            "{predictor}: {:?}",
            done.notes
        );
        if predictor {
            assert!(
                done.notes.contains(&AnalysisNote::OverBudgetNarrowed),
                "Preview narrows to keep the predictor's time: {:?}",
                done.notes
            );
            assert_eq!(field.predictor().starts(), 1, "the predictor still runs");
            assert!(predictor_notes(&done).is_empty(), "{:?}", done.notes);
            assert_eq!(
                stage_kinds(&done),
                [
                    AnalysisStage::Geometry,
                    AnalysisStage::PreviewSfm,
                    AnalysisStage::Predictor
                ]
            );
        } else {
            assert!(
                !done.notes.contains(&AnalysisNote::OverBudgetNarrowed),
                "no reserve when the predictor will not run: {:?}",
                done.notes
            );
            assert_eq!(
                stage_kinds(&done),
                [AnalysisStage::Geometry, AnalysisStage::PreviewSfm]
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------
// P21. The guard's ends (`Blocked`, `Released`) are P6, P7 and P8.

#[tokio::test(start_paused = true)]
async fn every_predictor_end_has_one_note() {
    let cases: Vec<(&str, PredictorEnd, Option<AnalysisNote>)> = vec![
        (
            "start failure",
            PredictorEnd::start_failure(),
            Some(AnalysisNote::PredictorUnavailable),
        ),
        (
            "no_cuda",
            PredictorEnd::result(PredictorResult::NoCuda),
            Some(AnalysisNote::PredictorUnavailable),
        ),
        (
            "out_of_memory on the last rung",
            PredictorEnd::result(PredictorResult::OutOfMemory),
            Some(AnalysisNote::PredictorOverMemory),
        ),
        (
            "host memory limit",
            PredictorEnd::silent(StepExit::OverMemory),
            Some(AnalysisNote::PredictorOverMemory),
        ),
        (
            "wall time",
            scored().taking(FOREVER),
            Some(AnalysisNote::PredictorTimedOut),
        ),
        (
            "model_mismatch",
            PredictorEnd::result(PredictorResult::ModelMismatch {
                file: "head.onnx".to_owned(),
            }),
            Some(AnalysisNote::PredictorModelMismatch),
        ),
        (
            "bad_request",
            PredictorEnd::result(PredictorResult::BadRequest {
                detail: "paths".to_owned(),
            }),
            Some(AnalysisNote::PredictorFailed),
        ),
        (
            "failed",
            PredictorEnd::result(PredictorResult::Failed {
                detail: "crash".to_owned(),
            }),
            Some(AnalysisNote::PredictorFailed),
        ),
        (
            "exit without outcome",
            PredictorEnd::silent(StepExit::Failed { code: Some(3) }),
            Some(AnalysisNote::PredictorFailed),
        ),
        (
            "every error null",
            PredictorEnd::all_null(),
            Some(AnalysisNote::PredictorNoScores),
        ),
        ("scores", scored(), None),
    ];
    for (what, end, note) in cases {
        let field = field().await;
        field.predictor().set_levels(vec![PREDICTOR_LEVELS[0]]);
        field.predictor().script([end]);
        let s1 = world(S1);
        field.fly(&s1, capture_plan(DIGEST)).await;
        let done = field.until_done(S1).await;
        assert_eq!(done.state, FieldState::Planned, "{what}: {done:?}");
        assert_eq!(field.predictor().starts(), 1, "{what}");
        assert_eq!(
            predictor_notes(&done),
            note.into_iter().collect::<Vec<_>>(),
            "{what}: {:?}",
            done.notes
        );
        assert!(
            !done.notes.contains(&AnalysisNote::CudaUnavailable),
            "{what}: cuda_unavailable stays COLMAP's"
        );
        assert_eq!(
            stage_kinds(&done).contains(&AnalysisStage::Predictor),
            note.is_none(),
            "{what}: a predictor stage only when it blended"
        );
    }
}
