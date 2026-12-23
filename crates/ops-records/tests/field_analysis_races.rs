//! G6-20 races the frozen rows do not reach. A vehicle that arms in the last moments of a COLMAP
//! step, after that step's last guard poll, stops the next step from starting unguarded (I1, I2).
//! Requests for one set that arrive together make one analysis (F19).

mod field_support;
mod support;

use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::http::StatusCode;
use field_support::*;
use ops_records::field_analysis::{
    ColmapBuild, FieldAnalysis, FieldMode, FieldState, FieldTrigger, Priority, SfmSubcommand,
};
use serde_json::{Value, json};
use simi_store::{Durability, StoreError};

const S1: &str = "3-20261208T101500Z";
const DIGEST: &str = "intent-a";
const START_AUDIT: &str = "records.field_analysis_start";
const THROTTLE_AUDIT: &str = "records.field_analysis_throttle";
const RECHECK: Duration = Duration::from_secs(30);
/// The probe of 20 photos then takes 1 s and ends before its first guard poll at 2 s.
const QUICK_PER_PHOTO: Duration = Duration::from_millis(50);

fn world(sortie: &str) -> Flight {
    Flight::world(sortie, 0, survey(PHOTOS))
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

fn terminal(analysis: &FieldAnalysis) -> bool {
    matches!(
        analysis.state,
        FieldState::Planned
            | FieldState::NotAnalysable
            | FieldState::Abandoned
            | FieldState::Interrupted
    )
}

fn subcommands(calls: &[StepCall]) -> Vec<(SfmSubcommand, ColmapBuild)> {
    calls
        .iter()
        .map(|call| (call.step.subcommand, call.step.build))
        .collect()
}

/// The probe is held until the test lets it end; it is the run's first step.
fn quick_held_probe(field: &Field) {
    field.runner().script(|script| {
        script.extract_per_photo = QUICK_PER_PHOTO;
        script.hold.insert(SfmSubcommand::FeatureExtractor);
    });
}

#[tokio::test(start_paused = true)]
async fn auto_run_asks_the_guard_before_the_next_step() {
    let field = field().await;
    quick_held_probe(&field);
    let s1 = world(S1);
    field.fly(&s1, capture_plan(DIGEST)).await;
    let probe = field.runner().until_started(1).await;
    assert_eq!(probe.step.images.len(), PROBE_PHOTOS);

    // The vehicle arms after the probe's last poll, and the probe ends before its next one.
    field.fleet().set(5, Seen::Armed);
    field.runner().release_held();
    let deferred = field.until_state(S1, FieldState::Deferred).await;
    assert!(
        !probe.killed.load(Ordering::SeqCst),
        "the probe ended by itself"
    );
    assert_eq!(deferred.blockers, [5]);
    let calls = field.runner().calls();
    assert_eq!(
        calls.len(),
        1,
        "no step starts while a vehicle is armed: {:?}",
        subcommands(&calls)
    );

    field.fleet().set(5, Seen::Disarmed);
    field.advance(RECHECK).await;
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    let next = &field.runner().calls()[1];
    assert_eq!(next.step.subcommand, SfmSubcommand::FeatureExtractor);
    assert_eq!(
        next.step.images.len(),
        PHOTOS,
        "the run goes on from the probe after the clear"
    );
}

#[tokio::test(start_paused = true)]
async fn manual_run_throttles_before_the_next_step() {
    let field = field().await;
    let s1 = world(S1);
    field.fly(&s1, capture_plan(DIGEST)).await;
    assert_eq!(field.until_done(S1).await.state, FieldState::Planned);
    let before = field.runner().calls().len();
    quick_held_probe(&field);
    let (status, started) = field.post(&s1, json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let started: FieldAnalysis = serde_json::from_value(started).unwrap();
    assert_eq!(started.mode, FieldMode::Full);
    let probe = field.runner().until_started(before + 1).await;
    assert_eq!(probe.step.build, ColmapBuild::Cuda);

    field.fleet().set(5, Seen::Armed);
    field.runner().release_held();
    let done = until_id(&field, started.id, terminal).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    assert_eq!(done.mode, FieldMode::Throttled);
    assert!(
        !probe.killed.load(Ordering::SeqCst),
        "the probe ended by itself"
    );
    let after: Vec<StepCall> = field
        .runner()
        .calls()
        .into_iter()
        .skip(before + 1)
        .collect();
    assert!(!after.is_empty(), "the throttled run goes on");
    for call in &after {
        let step = &call.step;
        assert_eq!(
            step.build,
            ColmapBuild::Cpu,
            "every step after the arm is throttled: {:?}",
            subcommands(&after)
        );
        assert_eq!(step.executable, field.colmap().cpu_executable);
        assert_eq!(step.threads, (CORES / 2).max(1));
        assert_eq!(step.priority, Priority::BelowNormal);
        assert!(!step.use_gpu);
    }
    let audits = field.audits(THROTTLE_AUDIT).await;
    let ours: Vec<&Value> = audits
        .iter()
        .filter(|params| params["analysis_id"] == json!(started.id))
        .collect();
    assert_eq!(ours.len(), 1, "one audit row at the switch: {audits:?}");
    assert_eq!(ours[0]["sysids"], json!([3, 5]));
}

#[tokio::test(start_paused = true)]
async fn concurrent_posts_for_one_set_make_one_analysis() {
    let field = field().await;
    let s1 = world(S1);
    field.fly(&s1, capture_plan(DIGEST)).await;
    assert_eq!(field.until_done(S1).await.state, FieldState::Planned);
    field.runner().script(|script| {
        script.hold.insert(SfmSubcommand::FeatureExtractor);
    });

    // The store's one writer waits until every request has passed its reads, so a request that
    // creates its analysis is still writing it when the others look for a running one.
    let (open, opened) = std::sync::mpsc::channel::<()>();
    let held = field.kept.store.write(Durability::Normal, move |_| {
        let _ = opened.recv();
        Ok::<_, StoreError>(())
    });
    let posts = async {
        tokio::join!(
            field.post(&s1, json!({})),
            field.post(&s1, json!({})),
            field.post(&s1, json!({ "also": [] })),
            field.post(&s1, json!({})),
        )
    };
    let writer = async {
        for _ in 0..10 {
            settle().await;
        }
        drop(open);
        held.await.unwrap();
    };
    let ((a, b, c, d), ()) = tokio::join!(posts, writer);
    let answers = [a, b, c, d];

    let created: Vec<&(StatusCode, Value)> = answers
        .iter()
        .filter(|(status, _)| *status == StatusCode::ACCEPTED)
        .collect();
    assert_eq!(created.len(), 1, "one request creates: {answers:?}");
    let id = created[0].1["id"].clone();
    for (status, answer) in &answers {
        assert!(
            *status == StatusCode::ACCEPTED || *status == StatusCode::OK,
            "{status} {answer}"
        );
        assert_eq!(answer["id"], id, "every request answers the one analysis");
    }
    settle().await;
    let manual = field
        .book()
        .values()
        .filter(|analysis| analysis.trigger == FieldTrigger::Manual)
        .count();
    assert_eq!(manual, 1, "one analysis for the set");
    assert_eq!(field.audits(START_AUDIT).await.len(), 1, "one start audit");

    field.runner().release_held();
    let id = id.as_i64().unwrap();
    assert_eq!(
        until_id(&field, id, terminal).await.state,
        FieldState::Planned
    );
}
