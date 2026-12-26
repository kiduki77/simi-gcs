//! G6-20 field analysis (spec REC-29, appendix B `FieldAnalysis`): the frozen safety, data-loss
//! and contract rows F1-F20 and F23-F25 of `designs/G6-20.md`.
//!
//! The rig is `field_support`: vehicle 3 flies world captures over a site near Seoul, the real
//! auto watcher takes the judgment files after each landing, and the analyser runs over fakes
//! that record what they were given. The clock is tokio's, paused, and moves only when a test or
//! a fake COLMAP step moves it.

mod field_support;
mod support;

use std::collections::HashSet;
use std::time::Duration;

use axum::http::StatusCode;
use field_support::*;
use ops_records::auto::JUDGMENT_ROLES;
use ops_records::field_analysis::{
    AnalysedSortie, AnalysisNote, ColmapBuild, ColmapCheck, FieldAnalysis, FieldMode, FieldPlan,
    FieldReason, FieldState, FieldTrigger, IntakeState, MachineKind, PhotoLoss, Priority,
    SfmSubcommand, SinkAnswer, SortiePart, StepExit,
};
use ops_records::retrieval::RetrievalReason;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use simi_store::{Durability, Store, StoreError};
use support::DEVICE;
use world_api::reshoot::{AnalysisStage, RequestSource};

const S1: &str = "3-20261208T101500Z";
const S2: &str = "3-20261208T111500Z";
const S3: &str = "3-20261208T121500Z";
const S4: &str = "3-20261208T131500Z";
const S5: &str = "3-20261208T141500Z";
const S6: &str = "3-20261208T151500Z";
const DIGEST: &str = "intent-a";
const THROTTLE_AUDIT: &str = "records.field_analysis_throttle";
/// One guard poll during a step.
const POLL: Duration = Duration::from_secs(2);
/// How often a deferred analysis asks the guard again.
const RECHECK: Duration = Duration::from_secs(30);
/// Past the 12 h after the landing, whether it is read from the sortie or the GCS.
const PAST_12H: Duration = Duration::from_secs(12 * 3600 + 120);

fn world(sortie: &str, shift_h: i64) -> Flight {
    Flight::world(sortie, shift_h, survey(PHOTOS))
}

fn plan_with(
    digest: &str,
    change: impl FnOnce(&mut ops_records::field_analysis::CapturePlan),
) -> FieldPlan {
    let FieldPlan::Capture(mut plan) = capture_plan(digest) else {
        unreachable!()
    };
    change(&mut plan);
    FieldPlan::Capture(plan)
}

fn analysed(flight: &Flight) -> AnalysedSortie {
    AnalysedSortie {
        device_id: DEVICE.to_owned(),
        sortie_id: flight.sortie.clone(),
        generation: flight.generation,
    }
}

fn stage_kinds(analysis: &FieldAnalysis) -> Vec<AnalysisStage> {
    analysis.stages.iter().map(|stage| stage.stage).collect()
}

fn photos_unavailable(analysis: &FieldAnalysis) -> (Option<i64>, PhotoLoss) {
    match &analysis.reason {
        Some(FieldReason::PhotosUnavailable {
            device_id,
            sortie_id,
            job_id,
            reason,
        }) => {
            assert_eq!(device_id, DEVICE);
            assert!(analysis.sorties.iter().any(|s| &s.sortie_id == sortie_id));
            (*job_id, *reason)
        }
        other => panic!("not photos_unavailable: {other:?}"),
    }
}

fn error(answer: &(StatusCode, Value), status: StatusCode, code: &str) {
    assert_eq!(answer.0, status, "{}", answer.1);
    assert_eq!(answer.1["code"], code, "{}", answer.1);
}

/// The analysis `POST` started, by its id in the answer.
async fn posted(field: &Field, flight: &Flight, body: Value) -> FieldAnalysis {
    let (status, answer) = field.post(flight, body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    serde_json::from_value(answer).unwrap()
}

/// Waits for the analysis `id` to satisfy `done`.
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

/// A fresh field that flew `S1` and analysed it to the end.
async fn analysed_field() -> (Field, Flight) {
    let field = field().await;
    let s1 = world(S1, 0);
    field.fly(&s1, capture_plan(DIGEST)).await;
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    (field, s1)
}

/// Every step call after the first `from`.
fn calls_since(field: &Field, from: usize) -> Vec<StepCall> {
    field.runner().calls().into_iter().skip(from).collect()
}

fn image_set(names: &[String]) -> HashSet<String> {
    names.iter().cloned().collect()
}

// ---------------------------------------------------------------------------------------------
// F1, F2.

#[tokio::test(start_paused = true)]
async fn auto_retrieves_photos_only_for_world_capture() {
    let field = field().await;
    let s1 = world(S1, 0);
    field.fly(&s1, capture_plan(DIGEST)).await;
    let analysis = field
        .until(S1, |analysis| {
            analysis.state != FieldState::RetrievingPhotos
        })
        .await;
    assert_eq!(analysis.trigger, FieldTrigger::Auto);
    assert_eq!(analysis.sorties, [analysed(&s1)]);

    let jobs = field.jobs().await;
    let landing: Vec<&JobRow> = jobs.iter().filter(|job| job.trigger == "landing").collect();
    let photo: Vec<&JobRow> = jobs
        .iter()
        .filter(|job| job.trigger == "field_analysis")
        .collect();
    assert_eq!((landing.len(), photo.len()), (1, 1), "{jobs:#?}");
    let judgment = s1.paths_of(JUDGMENT_ROLES);
    let captures = s1.capture_paths();
    assert_eq!(landing[0].state, "verified");
    assert!(
        landing[0].paths.iter().all(|path| judgment.contains(path)),
        "the landing job holds no capture file: {:?}",
        landing[0].paths
    );
    assert_eq!(photo[0].state, "verified");
    for path in &captures {
        assert!(photo[0].paths.contains(path), "the photo job takes {path}");
    }
    assert!(
        photo[0]
            .paths
            .iter()
            .all(|path| captures.contains(path) || judgment.contains(path)),
        "the photo job holds capture files and the judgment files already held: {:?}",
        photo[0].paths
    );
    for path in judgment.iter().chain(&captures) {
        assert_eq!(
            field.companion().fetches_of(S1, path),
            1,
            "{path} is fetched once: the photo job fetches only capture files"
        );
    }

    // F2: no manifest, and no upload record. A later world capture is the barrier.
    for plan in [FieldPlan::NoCapture, FieldPlan::Unknown] {
        let field = field_support::field().await;
        let s1 = world(S1, 0);
        field.fly(&s1, plan.clone()).await;
        assert!(field.plans().asked_for(&s1), "{plan:?}: the plan was asked");
        let s2 = world(S2, 1);
        field.fly(&s2, capture_plan(DIGEST)).await;
        field.until_done(S2).await;
        assert!(
            newest_of(&field.book(), S1).is_none(),
            "{plan:?}: no analysis of S1"
        );
        error(
            &field.get(&s1).await,
            StatusCode::NOT_FOUND,
            "field_analysis_not_found",
        );
        assert!(
            !field
                .jobs()
                .await
                .iter()
                .any(|job| job.sortie == S1 && job.trigger == "field_analysis"),
            "{plan:?}: no photo job of S1"
        );
    }

    // F2: the listing has no capture file.
    let field = field_support::field().await;
    let bare = world(S1, 0).without_photos();
    field.fly(&bare, capture_plan(DIGEST)).await;
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::NotAnalysable);
    assert_eq!(done.reason, Some(FieldReason::NoPhotos));
    assert!(
        !field
            .jobs()
            .await
            .iter()
            .any(|job| job.trigger == "field_analysis"),
        "no photo job when the vehicle lists no photo"
    );
    assert!(field.runner().calls().is_empty());
}

// ---------------------------------------------------------------------------------------------
// F3.

#[tokio::test(start_paused = true)]
async fn person_job_is_never_taken_over() {
    let field = field().await;
    let s1 = world(S1, 0);
    let held = field.holds().hold(FieldState::RetrievingPhotos);
    let gate = field.companion().pace_photos();
    field.fly(&s1, capture_plan(DIGEST)).await;
    held.reached().await;
    let chosen = s1.capture_paths()[..3].to_vec();
    let (status, job) = field
        .call(
            "POST",
            "/vehicles/3/retrievals",
            Some(json!({ "sortie_id": S1, "files": chosen })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    let person = job["id"].as_i64().unwrap();
    held.release();
    settle().await;
    let waiting = field.until_state(S1, FieldState::RetrievingPhotos).await;
    assert!(waiting.reason.is_none());
    gate.add_permits(1 << 20);
    let queued = field
        .until(S1, |analysis| {
            analysis.state != FieldState::RetrievingPhotos
        })
        .await;
    assert_ne!(queued.state, FieldState::NotAnalysable, "{queued:?}");
    let jobs = field.jobs().await;
    assert!(
        !jobs.iter().any(|job| job.trigger == "field_analysis"),
        "the analyser started no job of a person's sortie: {jobs:#?}"
    );
    let theirs = jobs.iter().find(|job| job.id == person).unwrap();
    assert_eq!(
        (theirs.trigger.as_str(), theirs.state.as_str()),
        ("manual", "verified"),
        "the person's job stays theirs"
    );
    for path in &s1.capture_paths()[3..] {
        assert_eq!(
            field.companion().fetches_of(S1, path),
            0,
            "{path} the person did not choose is not fetched"
        );
    }

    // A deletion of the sortie while the analysis waits on it.
    let field = field_support::field().await;
    let s1 = world(S1, 0);
    let held = field.holds().hold(FieldState::RetrievingPhotos);
    field.fly(&s1, capture_plan(DIGEST)).await;
    held.reached().await;
    let (status, body) = field.delete(&s1).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    held.release();
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::Abandoned, "{done:?}");
    assert!(
        !field
            .jobs()
            .await
            .iter()
            .any(|job| job.trigger == "field_analysis")
    );
}

// ---------------------------------------------------------------------------------------------
// F4.

#[tokio::test(start_paused = true)]
async fn auto_run_deferred_while_armed() {
    // Another vehicle armed; cleared at a recheck.
    let field = field().await;
    field.fleet().set(5, Seen::Armed);
    let s1 = world(S1, 0);
    field.fly(&s1, capture_plan(DIGEST)).await;
    let deferred = field.until_state(S1, FieldState::Deferred).await;
    assert_eq!(deferred.blockers, [5]);
    assert!(deferred.stages.is_empty() && deferred.quality_map.is_none());
    assert!(
        field.runner().calls().is_empty(),
        "no COLMAP while deferred"
    );
    field.fleet().set(5, Seen::Disarmed);
    field.advance(RECHECK).await;
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::Planned);
    assert_eq!(stage_kinds(&done)[0], AnalysisStage::Geometry);

    // Registered but never heard.
    let field = field_support::field().await;
    field.register(&[SYSID, 6]);
    let s1 = world(S1, 0);
    field.fly(&s1, capture_plan(DIGEST)).await;
    let deferred = field.until_state(S1, FieldState::Deferred).await;
    assert_eq!(deferred.blockers, [6]);
    assert!(field.runner().calls().is_empty());
    field.fleet().set(6, Seen::Disarmed);
    field.advance(RECHECK).await;
    assert_eq!(field.until_done(S1).await.state, FieldState::Planned);

    // The analysed vehicle itself powered off for a battery swap.
    let field = field_support::field().await;
    let s1 = world(S1, 0);
    let held = field.holds().hold(FieldState::Queued);
    field.fly(&s1, capture_plan(DIGEST)).await;
    held.reached().await;
    field.fleet().set(SYSID, Seen::LinkLost);
    held.release();
    let deferred = field.until_state(S1, FieldState::Deferred).await;
    assert_eq!(deferred.blockers, [SYSID]);
    assert!(deferred.stages.is_empty());

    // Still blocked 12 h after the landing.
    let field = field_support::field().await;
    field.fleet().set(5, Seen::Armed);
    let s1 = world(S1, 0);
    field.fly(&s1, capture_plan(DIGEST)).await;
    field.until_state(S1, FieldState::Deferred).await;
    field
        .advance(Duration::from_secs(11 * 3600 + 50 * 60))
        .await;
    let still = field.until_state(S1, FieldState::Deferred).await;
    assert!(still.stages.is_empty());
    field
        .advance(PAST_12H - Duration::from_secs(11 * 3600 + 50 * 60))
        .await;
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::NotAnalysable);
    assert_eq!(done.reason, Some(FieldReason::DeferredExpired));
    assert!(done.stages.is_empty());
    assert!(field.runner().calls().is_empty());
}

// ---------------------------------------------------------------------------------------------
// F5.

#[tokio::test(start_paused = true)]
async fn auto_run_stops_sfm_when_a_vehicle_arms() {
    // During PreviewSfm.
    let field = field().await;
    field.runner().script(|script| {
        script.hold.insert(SfmSubcommand::FeatureExtractor);
    });
    let s1 = world(S1, 0);
    field.fly(&s1, capture_plan(DIGEST)).await;
    let running = field.runner().until_started(1).await;
    field.runner().script(|script| script.hold.clear());
    field.fleet().set(5, Seen::Armed);
    field.advance(POLL).await;
    let deferred = field.until_state(S1, FieldState::Deferred).await;
    assert!(
        running.killed.load(std::sync::atomic::Ordering::SeqCst),
        "the child is killed within one guard poll"
    );
    assert_eq!(deferred.blockers, [5]);
    assert_eq!(stage_kinds(&deferred), [AnalysisStage::Geometry]);
    assert_eq!(
        deferred.quality_map.as_ref().map(|map| map.stages.clone()),
        Some(vec![AnalysisStage::Geometry]),
        "the Geometry map is kept"
    );
    let killed_at = field.runner().calls().len();
    field.fleet().set(5, Seen::Disarmed);
    field.advance(RECHECK).await;
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::Planned);
    let rerun = calls_since(&field, killed_at);
    assert_eq!(
        rerun.first().map(|call| call.step.subcommand),
        Some(running.step.subcommand),
        "the stopped step runs again after the clear"
    );

    // During Geometry: it finishes and is stored, then the run defers.
    let field = field_support::field().await;
    let s1 = world(S1, 0);
    let held = field.holds().hold(FieldState::Geometry);
    field.fly(&s1, capture_plan(DIGEST)).await;
    held.reached().await;
    field.fleet().set(5, Seen::Armed);
    held.release();
    let deferred = field.until_state(S1, FieldState::Deferred).await;
    assert_eq!(stage_kinds(&deferred), [AnalysisStage::Geometry]);
    assert!(deferred.quality_map.is_some());
    assert!(field.runner().calls().is_empty(), "no COLMAP step starts");

    // During the photo job, which keeps running under its own guard.
    let field = field_support::field().await;
    let s1 = world(S1, 0);
    let gate = field.companion().pace_photos();
    field.fly(&s1, capture_plan(DIGEST)).await;
    field.until_state(S1, FieldState::RetrievingPhotos).await;
    let job = field
        .until_job(|job| job.trigger == "field_analysis" && job.state == "running")
        .await;
    field.fleet().set(5, Seen::Armed);
    field.advance(POLL).await;
    gate.add_permits(1 << 20);
    let deferred = field.until_state(S1, FieldState::Deferred).await;
    assert_eq!(deferred.blockers, [5]);
    assert!(deferred.stages.is_empty());
    let jobs = field.jobs().await;
    let photo = jobs.iter().find(|row| row.id == job.id).unwrap();
    assert_eq!(photo.state, "verified", "the photo job was not paused");
}

// ---------------------------------------------------------------------------------------------
// F6, F7, F8.

fn assert_throttled(call: &StepCall, field: &Field) {
    let step = &call.step;
    assert_eq!(step.build, ColmapBuild::Cpu, "{:?}", step.subcommand);
    assert_eq!(step.executable, field.colmap().cpu_executable);
    assert_eq!(step.threads, (CORES / 2).max(1));
    assert_eq!(step.priority, Priority::BelowNormal);
    assert!(!step.use_gpu);
    assert_eq!(step.limits.memory_bytes, Some((RAM / 4).min(8 << 30)));
    assert!(
        call.ini.contains("use_gpu=0") && !call.ini.contains("use_gpu=1"),
        "{:?} ini: {}",
        step.subcommand,
        call.ini
    );
}

#[tokio::test(start_paused = true)]
async fn manual_run_while_armed_is_throttled_and_audited() {
    let (field, s1) = analysed_field().await;
    let before = field.runner().calls().len();
    let predicted = *field.kept.predictor.calls.lock().unwrap();
    field.fleet().set(5, Seen::Armed);
    let started = posted(&field, &s1, json!({})).await;
    assert_eq!(
        (started.trigger, started.mode),
        (FieldTrigger::Manual, FieldMode::Throttled)
    );
    let done = until_id(&field, started.id, terminal).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    assert_eq!(done.mode, FieldMode::Throttled);
    let calls = calls_since(&field, before);
    assert!(!calls.is_empty(), "the throttled run still registers");
    for call in &calls {
        assert_throttled(call, &field);
    }
    assert_eq!(
        *field.kept.predictor.calls.lock().unwrap(),
        predicted,
        "no predictor while throttled"
    );
    assert!(
        done.notes
            .contains(&AnalysisNote::PredictorSkippedThrottled)
    );
    assert!(!stage_kinds(&done).contains(&AnalysisStage::Predictor));
    let audits = field.audits(THROTTLE_AUDIT).await;
    let ours: Vec<&Value> = audits
        .iter()
        .filter(|params| params["analysis_id"] == json!(started.id))
        .collect();
    assert_eq!(ours.len(), 1, "{audits:?}");
    assert_eq!(ours[0]["sysids"], json!([3, 5]));
}

#[tokio::test(start_paused = true)]
async fn manual_run_throttles_when_a_vehicle_arms_midway() {
    let (field, s1) = analysed_field().await;
    let before = field.runner().calls().len();
    field.runner().script(|script| {
        script.hold.insert(SfmSubcommand::FeatureExtractor);
        script.hold.insert(SfmSubcommand::SpatialMatcher);
    });
    let started = posted(&field, &s1, json!({})).await;
    assert_eq!(started.mode, FieldMode::Full);
    let first = field.runner().until_started(before + 1).await;
    assert_eq!(first.step.build, ColmapBuild::Cuda);
    field.runner().script(|script| {
        script.hold.remove(&SfmSubcommand::FeatureExtractor);
    });
    // Counted before the arm: the throttled rerun may reach its held matcher inside the advance.
    let matchers = field.runner().of(SfmSubcommand::SpatialMatcher).len();
    field.fleet().set(5, Seen::Armed);
    field.advance(POLL).await;
    let rerun = field.runner().until_started(before + 2).await;
    assert!(first.killed.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(rerun.step.subcommand, first.step.subcommand);
    assert_throttled(&rerun, &field);

    let matcher = field
        .runner()
        .until_step(SfmSubcommand::SpatialMatcher, matchers + 1)
        .await;
    field.fleet().set(5, Seen::Disarmed);
    field.advance(POLL).await;
    field.runner().release_held();
    let done = until_id(&field, started.id, terminal).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    assert_eq!(done.mode, FieldMode::Throttled, "throttled to its end");
    assert_throttled(&matcher, &field);
    for call in calls_since(&field, before + 1) {
        assert_throttled(&call, &field);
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
async fn b_site_field_analysis() {
    let (field, s1) = analysed_field().await;
    let cases = [
        (Seen::Armed, "armed"),
        (Seen::Unknown, "armed_unknown"),
        (Seen::Stale, "stale"),
        (Seen::LinkLost, "link_lost"),
    ];
    for (seen, reason) in cases {
        field.fleet().set(5, seen);
        let (status, answer) = field.post(&s1, json!({})).await;
        assert_eq!(
            status,
            StatusCode::ACCEPTED,
            "{reason}: never refused: {answer}"
        );
        assert_eq!(answer["mode"], "throttled", "{reason}");
        let id = answer["id"].as_i64().unwrap();
        until_id(&field, id, terminal).await;
        let audits = field.audits(THROTTLE_AUDIT).await;
        let row = audits
            .iter()
            .find(|params| params["analysis_id"] == json!(id))
            .unwrap_or_else(|| panic!("{reason}: audited"));
        assert_eq!(row["sysids"], json!([3, 5]), "{reason}");
        assert_eq!(
            row["blockers"],
            json!([{ "sysid": 5, "reason": reason }]),
            "{reason}"
        );
    }
    field.fleet().forget(5);
    let before = field.runner().calls().len();
    let (status, answer) = field.post(&s1, json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(answer["mode"], "full");
    let id = answer["id"].as_i64().unwrap();
    until_id(&field, id, terminal).await;
    let calls = calls_since(&field, before);
    assert!(!calls.is_empty());
    for call in &calls {
        assert_eq!(call.step.build, ColmapBuild::Cuda);
        assert_eq!(call.step.executable, field.colmap().cuda_executable);
        assert_eq!(call.step.priority, Priority::Normal);
    }
}

// ---------------------------------------------------------------------------------------------
// F9 to F14.

#[tokio::test(start_paused = true)]
async fn geometry_result_available_before_sfm() {
    let field = field().await;
    field.runner().script(|script| {
        script.hold.insert(SfmSubcommand::FeatureExtractor);
    });
    let s1 = world(S1, 0);
    field.fly(&s1, capture_plan(DIGEST)).await;
    field.runner().until_started(1).await;
    let (status, analysis) = field.get(&s1).await;
    assert_eq!(status, StatusCode::OK, "{analysis}");
    assert_eq!(analysis["state"], "preview_sfm");
    assert_eq!(analysis["quality_map"]["stages"], json!(["geometry"]));
    assert!(
        !analysis["quality_map"]["cells"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(stages(&analysis), ["geometry"]);
    assert!(analysis["request"].is_null());
}

#[tokio::test(start_paused = true)]
async fn falls_back_to_geometry_when_over_budget() {
    for (count, per_photo) in [(PHOTOS, 29_500), (12, 45_000)] {
        let field = field().await;
        field.runner().script(|script| {
            script.extract_per_photo = Duration::from_millis(per_photo);
        });
        let s1 = Flight::world(S1, 0, survey(count));
        field.fly(&s1, capture_plan(DIGEST)).await;
        let done = field.until_done(S1).await;
        assert_eq!(done.state, FieldState::Planned, "{count}: {done:?}");
        assert_eq!(stage_kinds(&done), [AnalysisStage::Geometry], "{count}");
        assert!(
            done.notes.contains(&AnalysisNote::OverBudgetGeometryOnly),
            "{count}: {:?}",
            done.notes
        );
        assert_eq!(done.budget_s, 600);
        assert!(field.runner().of(SfmSubcommand::SpatialMatcher).is_empty());
        assert!(field.runner().of(SfmSubcommand::GlobalMapper).is_empty());
        let probe = &field.runner().of(SfmSubcommand::FeatureExtractor)[0];
        let images = s1.images();
        assert_eq!(
            probe.step.images,
            images[..count.min(PROBE_PHOTOS)].to_vec(),
            "{count}: the probe takes the first photos by shutter number"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn narrows_to_weak_cells_when_over_budget() {
    let field = field().await;
    let s1 = world(S1, 0);
    let photos = survey(PHOTOS);
    let weak_photo = s1.image(&photos[35].path);
    assert_eq!((photos[35].x, photos[35].y), (100.0, 30.0));
    let unregistered = HashSet::from([weak_photo.clone()]);
    field.runner().script(|script| {
        script.extract_per_photo = sec(2);
        script.unregistered = Some(unregistered);
    });
    field.fly(&s1, capture_plan(DIGEST)).await;
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    assert!(
        done.notes.contains(&AnalysisNote::OverBudgetNarrowed),
        "{:?}",
        done.notes
    );
    let matcher = field.runner().of(SfmSubcommand::SpatialMatcher);
    let mapper = field.runner().of(SfmSubcommand::GlobalMapper);
    let narrowed = image_set(&matcher.last().unwrap().step.images);
    assert_eq!(image_set(&mapper.last().unwrap().step.images), narrowed);
    assert!(narrowed.contains(&weak_photo), "a photo of the weak cells");
    assert!(narrowed.len() < PHOTOS);
    for (i, photo) in photos.iter().enumerate() {
        let far_from_weak = photo.x == 0.0 || photo.y >= 1000.0;
        if far_from_weak {
            assert!(
                !narrowed.contains(&s1.image(&photo.path)),
                "photo {i} at ({}, {}) sees no weak cell or neighbour",
                photo.x,
                photo.y
            );
        }
    }
    let sfm = &done.quality_map.as_ref().unwrap().sfm;
    assert_eq!(
        sfm.as_ref().map(|sfm| sfm.unregistered.clone()),
        Some(vec![weak_photo]),
        "registration was given the narrowed set only"
    );
}

#[tokio::test(start_paused = true)]
async fn sfm_failure_keeps_geometry() {
    let cases = [
        (Some(StepExit::TimedOut), AnalysisNote::SfmTimedOut),
        (Some(StepExit::OverMemory), AnalysisNote::SfmOverMemory),
        (
            Some(StepExit::Failed { code: Some(1) }),
            AnalysisNote::SfmFailed,
        ),
        (None, AnalysisNote::SfmNoModel),
    ];
    for (exit, note) in cases {
        let field = field().await;
        field.runner().script(|script| match exit {
            Some(exit) => {
                for build in [ColmapBuild::Cuda, ColmapBuild::Cpu] {
                    script
                        .exits
                        .insert((SfmSubcommand::GlobalMapper, build), exit);
                }
            }
            None => script.unregistered = None,
        });
        let s1 = world(S1, 0);
        field.fly(&s1, capture_plan(DIGEST)).await;
        let done = field.until_done(S1).await;
        assert_eq!(done.state, FieldState::Planned, "{note:?}: {done:?}");
        assert_eq!(stage_kinds(&done), [AnalysisStage::Geometry], "{note:?}");
        assert!(done.notes.contains(&note), "{note:?}: {:?}", done.notes);
        let map = done.quality_map.as_ref().unwrap();
        assert_eq!(map.stages, [AnalysisStage::Geometry], "{note:?}");
        assert!(
            map.sfm.is_none(),
            "{note:?}: no cell scored from unregistration"
        );
        assert!(!field.runner().of(SfmSubcommand::GlobalMapper).is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn unpinned_colmap_never_runs() {
    type Change = fn(&mut ops_records::field_analysis::ColmapInstall);
    let cases: [(Change, AnalysisNote, ColmapCheck); 4] = [
        (
            |install| std::fs::remove_file(&install.cuda_executable).unwrap(),
            AnalysisNote::ColmapMissing,
            ColmapCheck::Missing,
        ),
        (
            |install| std::fs::remove_file(&install.cpu_executable).unwrap(),
            AnalysisNote::ColmapMissing,
            ColmapCheck::Missing,
        ),
        (
            |install| std::fs::write(&install.cuda_executable, b"another colmap").unwrap(),
            AnalysisNote::ColmapMismatch,
            ColmapCheck::Mismatch,
        ),
        (
            |install| install.pin.version = "9.9.9".to_owned(),
            AnalysisNote::ColmapSchemaUnknown,
            ColmapCheck::SchemaUnknown,
        ),
    ];
    for (change, note, check) in cases {
        let field = field_with_install(Some(rtx(8)), change).await;
        assert_eq!(field.analyses.check(), check, "{note:?}");
        let s1 = world(S1, 0);
        field.fly(&s1, capture_plan(DIGEST)).await;
        let done = field.until_done(S1).await;
        assert_eq!(done.state, FieldState::Planned, "{note:?}");
        assert_eq!(stage_kinds(&done), [AnalysisStage::Geometry], "{note:?}");
        assert!(done.notes.contains(&note), "{note:?}: {:?}", done.notes);
        assert!(
            field.runner().calls().is_empty(),
            "{note:?}: COLMAP never spawned"
        );
    }
    let field = field().await;
    assert_eq!(
        field.analyses.check(),
        ColmapCheck::Ready { gpu: Some(rtx(8)) }
    );
}

#[tokio::test(start_paused = true)]
async fn machine_picks_build_and_preview_params() {
    // A GPU of 8 GiB: the CUDA build at 1600 px and 30 neighbours. Samples read VRAM.
    // No GPU, and a GPU under 4 GiB: the CPU build at 1000 px and 15, no predictor.
    for (gpu, wddm) in [
        (Some(rtx(8)), false),
        (Some(rtx(8)), true),
        (None, false),
        (Some(rtx(2)), false),
    ] {
        let cuda = gpu.as_ref().is_some_and(|gpu| gpu.vram_bytes >= 4 << 30);
        let what = format!("{gpu:?} wddm {wddm}");
        let field = field_with(gpu.clone()).await;
        field
            .machine()
            .wddm
            .store(wddm, std::sync::atomic::Ordering::SeqCst);
        field.runner().script(|script| {
            script.hold.insert(SfmSubcommand::GlobalMapper);
        });
        let s1 = world(S1, 0);
        field.fly(&s1, capture_plan(DIGEST)).await;
        field
            .runner()
            .until_step(SfmSubcommand::GlobalMapper, 1)
            .await;
        field.advance(POLL * 2).await;
        field.runner().release_held();
        let done = field.until_done(S1).await;
        assert_eq!(done.state, FieldState::Planned, "{what}: {done:?}");
        let (build, executable, edge, neighbours) = if cuda {
            (ColmapBuild::Cuda, &field.colmap().cuda_executable, 1600, 30)
        } else {
            (ColmapBuild::Cpu, &field.colmap().cpu_executable, 1000, 15)
        };
        assert_eq!(
            done.machine,
            if cuda {
                MachineKind::Gpu
            } else {
                MachineKind::Cpu
            },
            "{what}"
        );
        for call in field.runner().calls() {
            assert_eq!(call.step.build, build, "{what}");
            assert_eq!(&call.step.executable, executable, "{what}");
            assert_eq!(call.step.use_gpu, cuda, "{what}");
            assert_eq!(call.step.priority, Priority::Normal, "{what}");
        }
        for call in field.runner().of(SfmSubcommand::FeatureExtractor) {
            assert_eq!(call.step.long_edge_px, edge, "{what}");
        }
        for call in field.runner().of(SfmSubcommand::SpatialMatcher) {
            assert_eq!(call.step.match_neighbors, neighbours, "{what}");
        }
        let sfm = done
            .stages
            .iter()
            .find(|stage| stage.stage == AnalysisStage::PreviewSfm)
            .unwrap_or_else(|| panic!("{what}: {:?}", done.stages));
        assert_eq!(sfm.build, Some(build), "{what}");
        assert_eq!(sfm.long_edge_px, Some(edge), "{what}");
        assert_eq!(sfm.peak_ram_bytes, Some(SAMPLE_RSS), "{what}");
        let vram = serde_json::to_value(sfm).unwrap()["peak_vram_bytes"].clone();
        if cuda && !wddm {
            assert_eq!(vram, json!(SAMPLE_VRAM), "{what}");
        } else {
            assert!(
                vram.is_null(),
                "{what}: unknown VRAM is null, never 0: {vram}"
            );
        }
        if cuda {
            assert!(!done.notes.contains(&AnalysisNote::PredictorUnavailable));
        } else {
            assert_eq!(*field.kept.predictor.calls.lock().unwrap(), 0, "{what}");
            assert!(
                done.notes.contains(&AnalysisNote::PredictorUnavailable),
                "{what}: {:?}",
                done.notes
            );
            assert!(!stage_kinds(&done).contains(&AnalysisStage::Predictor));
        }
    }

    // The CUDA build exits non-zero having extracted nothing: the step runs again on the CPU build.
    let field = field().await;
    field.runner().script(|script| {
        script.exits.insert(
            (SfmSubcommand::FeatureExtractor, ColmapBuild::Cuda),
            StepExit::Failed { code: Some(3) },
        );
    });
    let s1 = world(S1, 0);
    field.fly(&s1, capture_plan(DIGEST)).await;
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    let extractions = field.runner().of(SfmSubcommand::FeatureExtractor);
    assert_eq!(extractions[0].step.build, ColmapBuild::Cuda);
    assert_eq!(extractions[1].step.build, ColmapBuild::Cpu);
    assert_eq!(extractions[1].step.images, extractions[0].step.images);
    assert!(
        done.notes.contains(&AnalysisNote::CudaUnavailable),
        "{:?}",
        done.notes
    );
    assert!(!done.notes.contains(&AnalysisNote::SfmFailed));
}

// ---------------------------------------------------------------------------------------------
// F15, F16, F17.

#[tokio::test(start_paused = true)]
async fn split_capture_waits_for_last_sortie() {
    let part = |index, count| {
        plan_with(DIGEST, |plan| {
            plan.sortie_of = Some(SortiePart { index, count });
        })
    };
    let field = field().await;
    let s1 = world(S1, 0);
    field.fly(&s1, part(0, 2)).await;
    assert!(field.plans().asked_for(&s1));
    settle().await;
    assert!(
        field.runner().calls().is_empty(),
        "no run after the first part"
    );
    let s2 = world(S2, 1);
    field.advance(Duration::from_secs(3600)).await;
    field.fly(&s2, part(1, 2)).await;
    let done = field.until_done(S2).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    let sorties: HashSet<String> = done.sorties.iter().map(|s| s.sortie_id.clone()).collect();
    assert_eq!(sorties, HashSet::from([S1.to_owned(), S2.to_owned()]));
    for analysis in field.book().values() {
        let alone = analysis.sorties.len() == 1 && analysis.sorties[0].sortie_id == S1;
        assert!(
            !(alone && !analysis.stages.is_empty()),
            "no analysis of the first part alone: {analysis:?}"
        );
    }
    let mapper = field.runner().of(SfmSubcommand::GlobalMapper);
    let names = &mapper.last().unwrap().step.images;
    assert!(
        names.iter().any(|name| name.contains(S1)) && names.iter().any(|name| name.contains(S2))
    );

    // The last part never lands: no auto run ever; a POST analyses the held parts.
    let field = field_support::field().await;
    let s1 = world(S1, 0);
    let s2 = world(S2, 1);
    field.fly(&s1, part(0, 3)).await;
    field.advance(Duration::from_secs(3600)).await;
    field.fly(&s2, part(1, 3)).await;
    field.advance(PAST_12H).await;
    assert!(field.runner().calls().is_empty(), "no auto run ever");
    assert!(
        field
            .book()
            .values()
            .all(|analysis| analysis.stages.is_empty())
    );
    for flight in [&s1, &s2] {
        let (status, job) = field
            .call(
                "POST",
                "/vehicles/3/retrievals",
                Some(json!({ "sortie_id": flight.sortie })),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{job}");
        field
            .until_job(|row| row.id == job["id"].as_i64().unwrap() && row.state == "verified")
            .await;
    }
    let started = posted(
        &field,
        &s2,
        json!({ "also": [{ "device_id": DEVICE, "sortie_id": S1 }] }),
    )
    .await;
    let done = until_id(&field, started.id, terminal).await;
    assert_eq!(done.state, FieldState::Planned, "{done:?}");
    let sorties: HashSet<String> = done.sorties.iter().map(|s| s.sortie_id.clone()).collect();
    assert_eq!(sorties, HashSet::from([S1.to_owned(), S2.to_owned()]));
}

#[tokio::test(start_paused = true)]
async fn reshoot_sortie_is_not_auto_analysed() {
    let field = field().await;
    let s1 = world(S1, 0);
    field
        .fly(
            &s1,
            plan_with("intent-b", |plan| {
                plan.reshoot = true;
                plan.reshoot_round = Some(1);
            }),
        )
        .await;
    let s2 = world(S2, 1);
    field.advance(Duration::from_secs(3600)).await;
    field.fly(&s2, capture_plan(DIGEST)).await;
    field.until_done(S2).await;
    assert!(newest_of(&field.book(), S1).is_none());
    error(
        &field.get(&s1).await,
        StatusCode::NOT_FOUND,
        "field_analysis_not_found",
    );
    assert!(
        !field
            .jobs()
            .await
            .iter()
            .any(|job| job.sortie == S1 && job.trigger == "field_analysis")
    );
    assert!(
        field.runner().calls().iter().all(|call| call
            .step
            .images
            .iter()
            .all(|name| !name.contains(S1)))
    );
}

#[tokio::test(start_paused = true)]
async fn request_only_from_sorties_still_held() {
    // Deleted before the submit.
    let field = field().await;
    let s1 = world(S1, 0);
    let held = field.holds().hold(FieldState::Predictor);
    field.fly(&s1, capture_plan(DIGEST)).await;
    held.reached().await;
    let (status, body) = field.delete(&s1).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    held.release();
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::Abandoned, "{done:?}");
    assert!(done.request.is_none());
    assert!(field.sink().requests().is_empty(), "no request");

    // A new generation is held before the submit.
    let field = field_support::field().await;
    let s1 = world(S1, 0);
    let held = field.holds().hold(FieldState::Predictor);
    field.fly(&s1, capture_plan(DIGEST)).await;
    held.reached().await;
    let mut newer = s1.clone();
    newer.generation = 2;
    field.companion().offer(&newer);
    let (status, job) = field
        .call(
            "POST",
            "/vehicles/3/retrievals",
            Some(json!({ "sortie_id": S1 })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    field
        .until_job(|row| row.id == job["id"].as_i64().unwrap() && row.state == "verified")
        .await;
    held.release();
    let done = field
        .until(S1, |analysis| {
            analysis.sorties[0].generation == 1 && terminal(analysis)
        })
        .await;
    assert_eq!(done.state, FieldState::Abandoned, "{done:?}");
    assert!(field.sink().requests().is_empty(), "no request");
}

// ---------------------------------------------------------------------------------------------
// F18, F19, F20.

fn label_of(key: &str) -> String {
    if key.chars().count() <= 64 {
        return key.to_owned();
    }
    let hash: String = Sha256::digest(key.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let head: String = key.chars().take(47).collect();
    format!("{head}~{}", &hash[..16])
}

#[tokio::test(start_paused = true)]
async fn rerun_resubmits_the_same_request() {
    // A restart after the request row, before intake answered.
    let field = field().await;
    let gate = field.sink().hold();
    let s1 = world(S1, 0);
    field.fly(&s1, capture_plan(DIGEST)).await;
    field.sink().until_submitted(1).await;
    *field.sink().held.lock().unwrap() = None;
    let field = field.restart().await;
    drop(gate);
    field.sink().until_submitted(2).await;
    let requests = field.sink().requests();
    assert_eq!(requests[0].id, requests[1].id, "the same id");
    assert_eq!(
        serde_json::to_value(&requests[0]).unwrap(),
        serde_json::to_value(&requests[1]).unwrap(),
        "the same body"
    );
    let done = field
        .until(S1, |analysis| {
            analysis
                .request
                .as_ref()
                .is_some_and(|request| request.intake == IntakeState::Received)
        })
        .await;
    let request = done.request.clone().unwrap();
    assert_eq!(request.id, requests[0].id);
    assert_eq!(request.round, 1);
    assert_eq!(requests[0].round, 1);
    assert!(requests[0].world.is_none());
    assert_eq!(
        requests[0].source,
        RequestSource::GcsField {
            gcs: "gcs-field-1".to_owned(),
            sorties: vec![format!("{DEVICE}/{S1}")],
        }
    );
    let capture = requests[0].capture.as_str();
    assert!(
        capture.len() == 22
            && capture.starts_with("field-")
            && capture[6..].chars().all(|c| c.is_ascii_hexdigit()),
        "{capture}"
    );
    assert_eq!(requests[0].analysis, stage_kinds(&done));

    // A POST with the same inputs submits the same request again.
    let before = field.sink().requests().len();
    let again = posted(&field, &s1, json!({})).await;
    until_id(&field, again.id, terminal).await;
    let requests = field.sink().requests();
    assert_eq!(requests.len(), before + 1);
    assert_eq!(requests[before].id, request.id);
    assert_eq!(
        serde_json::to_value(&requests[before]).unwrap(),
        serde_json::to_value(&requests[0]).unwrap()
    );

    // What intake answers.
    for (answer, intake, refusal) in [
        (SinkAnswer::Approved, IntakeState::Approved, None),
        (SinkAnswer::Rejected, IntakeState::Rejected, None),
        (
            SinkAnswer::Refused("conflict".to_owned()),
            IntakeState::Refused,
            Some("conflict".to_owned()),
        ),
        (SinkAnswer::Unavailable, IntakeState::Pending, None),
    ] {
        let field = field_support::field().await;
        field.sink().answers.lock().unwrap().push(answer.clone());
        let s1 = world(S1, 0);
        field.fly(&s1, capture_plan(DIGEST)).await;
        let done = field.until_done(S1).await;
        let request = done.request.clone().unwrap_or_else(|| panic!("{answer:?}"));
        assert_eq!(request.intake, intake, "{answer:?}");
        assert_eq!(request.refusal, refusal, "{answer:?}");
        if answer == SinkAnswer::Unavailable {
            let again = posted(&field, &s1, json!({})).await;
            until_id(&field, again.id, terminal).await;
            let requests = field.sink().requests();
            assert!(requests.len() >= 2);
            assert!(requests.iter().all(|r| r.id == request.id), "resubmitted");
            let latest = field.until_done(S1).await;
            assert_eq!(
                latest.request.map(|request| request.intake),
                Some(IntakeState::Received)
            );
        }
    }

    // Running rows at a restart: an auto run is queued again, a manual one stays interrupted.
    let field = field_support::field().await;
    let s1 = world(S1, 0);
    let held = field.holds().hold(FieldState::Geometry);
    field.fly(&s1, capture_plan(DIGEST)).await;
    held.reached().await;
    let auto = field.until_state(S1, FieldState::Geometry).await;
    let field = field.restart().await;
    held.release();
    let requeued = until_id(&field, auto.id, terminal).await;
    assert_eq!(requeued.state, FieldState::Planned, "{requeued:?}");
    let held = field.holds().hold(FieldState::Geometry);
    let manual = posted(&field, &s1, json!({})).await;
    held.reached().await;
    let field = field.restart().await;
    held.release();
    let stopped = until_id(&field, manual.id, |analysis| {
        analysis.state != FieldState::Geometry
    })
    .await;
    assert_eq!(stopped.state, FieldState::Interrupted);
    settle().await;
    assert_eq!(
        field.book().get(&manual.id).map(|analysis| analysis.state),
        Some(FieldState::Interrupted),
        "a manual run is not requeued"
    );

    // A sortie key over 64 characters.
    let field = field_support::field().await;
    let long = format!("3-20261208T101500Z-{}", "a".repeat(45));
    assert_eq!(long.len(), 64);
    let flight = world(&long, 0);
    field.fly(&flight, capture_plan(DIGEST)).await;
    field.until_done(&long).await;
    let key = format!("{DEVICE}/{long}");
    let label = label_of(&key);
    assert_eq!(label.chars().count(), 64);
    assert_eq!(
        field.sink().requests()[0].source,
        RequestSource::GcsField {
            gcs: "gcs-field-1".to_owned(),
            sorties: vec![label],
        }
    );
}

#[tokio::test(start_paused = true)]
async fn double_post_returns_the_running_analysis() {
    let (field, s1) = analysed_field().await;
    let s2 = world(S2, 1);
    field.advance(Duration::from_secs(3600)).await;
    field.fly(&s2, capture_plan("intent-b")).await;
    field.until_done(S2).await;
    let before = field.runner().calls().len();
    field.runner().script(|script| {
        script.hold.insert(SfmSubcommand::FeatureExtractor);
    });
    let first = posted(&field, &s1, json!({})).await;
    field.runner().until_started(before + 1).await;
    for body in [json!({}), json!({ "also": [] })] {
        let (status, again) = field.post(&s1, body).await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["id"], json!(first.id), "the running analysis");
    }
    let other = posted(&field, &s2, json!({})).await;
    assert_ne!(other.id, first.id);
    settle().await;
    assert_eq!(
        field.book().get(&other.id).map(|analysis| analysis.state),
        Some(FieldState::Queued),
        "one runs at a time"
    );
    for call in calls_since(&field, before) {
        assert!(call.step.images.iter().all(|name| !name.contains(S2)));
    }
    field.runner().release_held();
    let done = until_id(&field, first.id, terminal).await;
    assert_eq!(done.state, FieldState::Planned);
    let analyses = field
        .book()
        .values()
        .filter(|analysis| analysis.trigger == FieldTrigger::Manual)
        .filter(|analysis| analysis.sorties == [analysed(&s1)])
        .count();
    assert_eq!(analyses, 1, "one analysis for the same set");
    assert_eq!(
        until_id(&field, other.id, terminal).await.state,
        FieldState::Planned
    );
}

#[tokio::test(start_paused = true)]
async fn field_analysis_errors() {
    let field = field().await;
    let s1 = world(S1, 0);
    field.fly(&s1, FieldPlan::NoCapture).await;
    error(
        &field.post(&s1, json!({})).await,
        StatusCode::CONFLICT,
        "not_world_capture",
    );
    error(
        &field.get(&s1).await,
        StatusCode::NOT_FOUND,
        "field_analysis_not_found",
    );
    let unknown = world("3-29991231T000000Z", 0);
    error(
        &field.get(&unknown).await,
        StatusCode::NOT_FOUND,
        "sortie_not_held",
    );
    error(
        &field.post(&unknown, json!({})).await,
        StatusCode::NOT_FOUND,
        "sortie_not_held",
    );

    let s2 = world(S2, 1);
    field.advance(Duration::from_secs(3600)).await;
    field.fly(&s2, FieldPlan::Unknown).await;
    error(
        &field.post(&s2, json!({})).await,
        StatusCode::CONFLICT,
        "plan_unknown",
    );

    field.settings(|settings| settings.auto = false);
    let s3 = world(S3, 2);
    field.advance(Duration::from_secs(3600)).await;
    field.fly(&s3, capture_plan(DIGEST)).await;
    let answer = field.post(&s3, json!({})).await;
    error(&answer, StatusCode::CONFLICT, "photos_not_held");
    assert_eq!(answer.1["params"]["missing"], json!(PHOTOS));
    field.settings(|settings| settings.auto = true);

    let s4 = world(S4, 3);
    let s5 = world(S5, 4);
    field.advance(Duration::from_secs(3600)).await;
    field.fly(&s4, capture_plan("intent-d")).await;
    field.until_done(S4).await;
    field.advance(Duration::from_secs(3600)).await;
    field.fly(&s5, capture_plan("intent-e")).await;
    field.until_done(S5).await;
    error(
        &field
            .post(
                &s4,
                json!({ "also": [{ "device_id": DEVICE, "sortie_id": S5 }] }),
            )
            .await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "different_captures",
    );
    let missing = field
        .post(
            &s4,
            json!({ "also": [{ "device_id": DEVICE, "sortie_id": "3-29991231T000000Z" }] }),
        )
        .await;
    error(&missing, StatusCode::NOT_FOUND, "sortie_not_held");
    assert_eq!(
        (
            &missing.1["params"]["device_id"],
            &missing.1["params"]["sortie_id"]
        ),
        (&json!(DEVICE), &json!("3-29991231T000000Z")),
        "the sortie of `also` is named"
    );
    let many: Vec<Value> = (0..20)
        .map(|n| json!({ "device_id": DEVICE, "sortie_id": format!("3-2026120{}T0000{n:02}Z", n % 10) }))
        .collect();
    let answer = field.post(&s4, json!({ "also": many })).await;
    error(&answer, StatusCode::BAD_REQUEST, "too_many_sorties");
    assert_eq!(answer.1["params"], json!({ "max": 20 }));
    error(
        &field.post(&s4, json!({ "bogus": 1 })).await,
        StatusCode::BAD_REQUEST,
        "bad_request",
    );

    let s6 = world(S6, 5);
    field.advance(Duration::from_secs(3600)).await;
    field
        .fly(
            &s6,
            plan_with("intent-f", |plan| {
                plan.reshoot = true;
                plan.reshoot_round = Some(1);
            }),
        )
        .await;
    let (status, job) = field
        .call(
            "POST",
            "/vehicles/3/retrievals",
            Some(json!({ "sortie_id": S6 })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    field
        .until_job(|row| row.id == job["id"].as_i64().unwrap() && row.state == "verified")
        .await;
    error(
        &field.post(&s6, json!({})).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "no_original_capture",
    );
}

// ---------------------------------------------------------------------------------------------
// F23, F24, F25.

#[tokio::test(start_paused = true)]
async fn photo_wait_always_ends() {
    // A person's job that chose no photo verifies.
    let field = field().await;
    let s1 = world(S1, 0);
    let held = field.holds().hold(FieldState::RetrievingPhotos);
    field.fly(&s1, capture_plan(DIGEST)).await;
    held.reached().await;
    let (status, job) = field
        .call(
            "POST",
            "/vehicles/3/retrievals",
            Some(json!({ "sortie_id": S1, "files": ["events.jsonl"] })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    let person = job["id"].as_i64().unwrap();
    field
        .until_job(|row| row.id == person && row.state == "verified")
        .await;
    held.release();
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::NotAnalysable);
    assert_eq!(
        photos_unavailable(&done),
        (Some(person), PhotoLoss::NotChosen)
    );

    // The photo job fails for a reason a retry does not cure.
    let field = field_support::field().await;
    *field.companion().fault.lock().unwrap() =
        Some(ops_records::retrieval::ChunkError::ResponseForged);
    let s1 = world(S1, 0);
    field.fly(&s1, capture_plan(DIGEST)).await;
    let done = field.until_done(S1).await;
    let job = field.until_job(|row| row.trigger == "field_analysis").await;
    assert_eq!(done.state, FieldState::NotAnalysable);
    assert_eq!(
        photos_unavailable(&done),
        (
            Some(job.id),
            PhotoLoss::Retrieval(RetrievalReason::ResponseForged)
        )
    );

    // The archive has no room for the photos.
    let field = field_support::field().await;
    field
        .companion()
        .huge
        .lock()
        .unwrap()
        .insert("photos/0001.jpg".to_owned());
    let s1 = world(S1, 0);
    field.fly(&s1, capture_plan(DIGEST)).await;
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::NotAnalysable);
    assert_eq!(
        photos_unavailable(&done),
        (None, PhotoLoss::StorageInsufficient)
    );

    // A person cancels the photo job.
    let field = field_support::field().await;
    let _gate = field.companion().pace_photos();
    let s1 = world(S1, 0);
    field.fly(&s1, capture_plan(DIGEST)).await;
    field.until_state(S1, FieldState::RetrievingPhotos).await;
    let job = field
        .until_job(|row| row.trigger == "field_analysis" && row.state == "running")
        .await;
    let (status, body) = field
        .call("POST", &format!("/retrievals/{}/cancel", job.id), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let done = field.until_done(S1).await;
    assert_eq!(
        photos_unavailable(&done),
        (Some(job.id), PhotoLoss::Cancelled)
    );

    // The photo job is interrupted and waits; the sortie is then deleted.
    let field = field_support::field().await;
    *field.companion().fault.lock().unwrap() =
        Some(ops_records::retrieval::ChunkError::Unreachable);
    let s1 = world(S1, 0);
    field.fly(&s1, capture_plan(DIGEST)).await;
    field.until_state(S1, FieldState::RetrievingPhotos).await;
    field
        .until_job(|row| row.trigger == "field_analysis" && row.state == "interrupted")
        .await;
    let waiting = field.until_state(S1, FieldState::RetrievingPhotos).await;
    assert!(waiting.reason.is_none(), "an interrupted job is waited on");
    let (status, body) = field.delete(&s1).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::Abandoned, "{done:?}");

    // The photo job never ends: 12 h after the landing the wait does.
    let field = field_support::field().await;
    let _gate = field.companion().pace_photos();
    let s1 = world(S1, 0);
    field.fly(&s1, capture_plan(DIGEST)).await;
    field.until_state(S1, FieldState::RetrievingPhotos).await;
    let job = field
        .until_job(|row| row.trigger == "field_analysis" && row.state == "running")
        .await;
    field.advance(PAST_12H).await;
    let done = field.until_done(S1).await;
    assert_eq!(done.state, FieldState::NotAnalysable);
    assert_eq!(
        photos_unavailable(&done),
        (Some(job.id), PhotoLoss::WaitExpired)
    );
}

const MIGRATIONS_0010: simi_store::MigrationSet = simi_store::migrations!(
    "ops_records",
    [
        "0001_gcs_events",
        "0002_message_log",
        "0003_event_origin",
        "0004_sortie_index",
        "0005_retrieval_jobs",
        "0006_auto_release",
        "0007_retrieval_job_ids",
        "0008_sortie_deletions",
        "0009_sortie_context",
        "0010_sortie_context_captures"
    ]
);

async fn insert_job(store: &Store, sortie: &str, state: &str, trigger: &str) -> i64 {
    let (sortie, state, trigger) = (sortie.to_owned(), state.to_owned(), trigger.to_owned());
    store
        .write(Durability::Normal, move |tx| {
            tx.execute(
                "INSERT INTO retrieval_jobs (device_id, sortie_id, sysid, generation, origin,
                     end_reason, holding, files_json, total_bytes, state, trigger,
                     created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, 3, 1, 'real', 'disarm', 'some', '[]', 0, ?3, ?4, 1, 1)",
                simi_store::rusqlite::params![DEVICE, sortie, state, trigger],
            )?;
            Ok::<_, StoreError>(tx.last_insert_rowid())
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn migration_keeps_job_ids_and_accepts_field_trigger() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, MIGRATIONS_0010])
        .await
        .unwrap();
    let kept = insert_job(&store, S1, "verified", "landing").await;
    let open = insert_job(&store, S2, "running", "manual").await;
    let pruned = insert_job(&store, S3, "verified", "landing").await;
    store
        .write(Durability::Normal, move |tx| {
            tx.execute("DELETE FROM retrieval_jobs WHERE id = ?1", [pruned])?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, ops_records::MIGRATIONS])
        .await
        .unwrap();

    let rows: Vec<(i64, String, String)> = store
        .read(|conn| {
            let mut statement =
                conn.prepare("SELECT id, sortie_id, trigger FROM retrieval_jobs ORDER BY id")?;
            let rows = statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok::<_, StoreError>(rows)
        })
        .await
        .unwrap();
    assert_eq!(
        rows,
        [
            (kept, S1.to_owned(), "landing".to_owned()),
            (open, S2.to_owned(), "manual".to_owned())
        ]
    );
    let field = store
        .write(Durability::Normal, |tx| {
            tx.execute(
                "INSERT INTO retrieval_jobs (device_id, sortie_id, sysid, generation, origin,
                     end_reason, holding, files_json, total_bytes, state, trigger,
                     created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, 3, 1, 'real', 'disarm', 'some', '[]', 0, 'running',
                     'field_analysis', 1, 1)",
                simi_store::rusqlite::params![DEVICE, S4],
            )?;
            Ok::<_, StoreError>(tx.last_insert_rowid())
        })
        .await
        .expect("the field_analysis trigger is accepted");
    assert!(
        field > pruned,
        "no id is given twice: {field} after {pruned}"
    );
    let duplicate = store
        .write(Durability::Normal, |tx| {
            tx.execute(
                "INSERT INTO retrieval_jobs (device_id, sortie_id, sysid, generation, origin,
                     end_reason, holding, files_json, total_bytes, state, trigger,
                     created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, 3, 1, 'real', 'disarm', 'some', '[]', 0, 'running',
                     'manual', 1, 1)",
                simi_store::rusqlite::params![DEVICE, S2],
            )?;
            Ok::<_, StoreError>(())
        })
        .await;
    assert!(duplicate.is_err(), "one open job per sortie, as before");
    let indexes: Vec<String> = store
        .read(|conn| {
            let mut statement = conn.prepare(
                "SELECT name FROM sqlite_master WHERE type = 'index'
                     AND tbl_name = 'retrieval_jobs' AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )?;
            let rows = statement
                .query_map([], |row| row.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok::<_, StoreError>(rows)
        })
        .await
        .unwrap();
    assert_eq!(indexes, ["retrieval_jobs_by_sysid", "retrieval_jobs_open"]);
}

#[tokio::test(start_paused = true)]
async fn delete_during_sfm_kills_the_child_first() {
    let field = field().await;
    field.runner().script(|script| {
        script.hold.insert(SfmSubcommand::GlobalMapper);
    });
    let s1 = world(S1, 0);
    field.fly(&s1, capture_plan(DIGEST)).await;
    let mapper = field
        .runner()
        .until_step(SfmSubcommand::GlobalMapper, 1)
        .await;
    let generation_dir = field
        .kept
        .archive
        .generation_dir(&s1.key(), std::num::NonZeroU64::new(1).unwrap());
    assert!(generation_dir.exists());
    let (status, body) = field.delete(&s1).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["outcome"], "deleted", "the delete succeeds whole");
    assert!(mapper.killed.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(
        *mapper.dir_at_kill.lock().unwrap(),
        Some(true),
        "the child was killed before the sortie moved"
    );
    let done = field.until_done(S1).await;
    // The delete answers before its cleanup moves the generation (delete.rs:500-501).
    while generation_dir.exists() {
        settle().await;
    }
    assert_eq!(done.state, FieldState::Abandoned, "{done:?}");
    assert!(field.sink().requests().is_empty());
}
