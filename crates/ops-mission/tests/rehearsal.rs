//! G4-27 rehearsal before the upload, the frozen rows of the design's behaviour table: R2 and R4
//! to R17, R19 to R23. The route runs over the upload's fake vehicle and a fake paired Studio
//! that answers at the wire through the real `sim_api` client. Every order is set by a hook (a
//! held start, progress or HOME_POSITION) or by tokio's stopped clock, never by sleeping. R1, R3
//! and R18 need the real mutual TLS and pairing, and live in `apps/simi-gcs`
//! (`assembly/rehearsal_tests.rs`).

mod rehearsal_support;
mod safety_support;
mod upload_support;

use std::collections::BTreeMap;
use std::sync::Arc;

use ops_mission::rehearsal::{
    DEADLINE, DesignUnavailable, MAX_ZONES, Pairing, UNREACHABLE_GRACE, mark_interrupted,
};
use ops_mission::upload::HomeFault;
use ops_mission::{PlanFence, PlanFences};
use rehearsal_support::{
    Answer, RehearsalRig, body, completed, crashed, envelope, hop, laned, studio_b, upload_request,
};
use safety_support::{Vehicle, fence};
use serde_json::{Value, json};
use simi_geo::{LonLat, ValidPolygon};
use simi_store::StoreError;
use simi_store::rusqlite::params;
use upload_support::{
    HomeAnswer, advisory_over_hop, flat, ground, hill, plan, prohibited_over_hop, refusal, takeoff,
    void_at, waypoint, zone,
};

/// Nothing was written to the vehicle: no PARAM_SET, no rally, fence or mission transaction.
fn vehicle_untouched(rr: &RehearsalRig) {
    assert!(rr.up.param_sets().is_empty(), "no PARAM_SET");
    let vehicle = rr.up.rig.lock();
    assert!(vehicle.rally_uploads.is_empty(), "no rally transaction");
    assert!(vehicle.fence_uploads.is_empty(), "no fence transaction");
    drop(vehicle);
    assert!(rr.up.uploads.logical().is_empty(), "no mission transaction");
}

/// Refused before any row or call: the list is empty and Studio heard nothing.
async fn nothing_started(rr: &RehearsalRig, key: &str) {
    assert!(rr.list(key, "").await.is_empty(), "no row");
    assert!(rr.studio.calls().is_empty(), "Studio was not called");
    assert!(
        rr.up.audits("ops.mission.rehearsal").await.is_empty(),
        "no audit"
    );
}

fn status_of(view: &Value) -> &str {
    view["status"]["state"].as_str().unwrap_or_default()
}

fn error_code(view: &Value) -> &str {
    assert_eq!(status_of(view), "error", "{view}");
    view["status"]["code"].as_str().unwrap_or_default()
}

/// A plan of a takeoff and one point, as the appendix C tests make it.
fn one_point(lat: f64, lon: f64, m: f64, frame: &str) -> Value {
    plan(
        &[takeoff(30.0), waypoint("w0", lat, lon, m, frame)],
        "rtl",
        &rehearsal_support::safety(),
    )
}

/// The upload asks no acknowledgement and carries no rehearsal.
fn not_rehearsed(record: &Value) {
    assert_eq!(record["rehearsal"]["state"], "none", "{record}");
    assert!(record["rehearsal"]["rehearsal_id"].is_null(), "{record}");
    assert_eq!(record["rehearsal"]["acknowledged"], false, "{record}");
}

/// R2.
#[tokio::test(start_paused = true)]
async fn rehearsal_sends_upload_items_writes_nothing() {
    let rr = RehearsalRig::ardupilot().await;
    let key = rr.up.save(hop()).await;
    rr.studio.hold_starts();

    rr.accepted(&key, &body(1, None)).await;
    rr.studio.starts_reached(1).await;

    vehicle_untouched(&rr);
    let sent = rr.studio.starts().remove(0);
    assert_eq!(
        sent["home"]["position"],
        json!({ "lat": 37.5, "lon": 127.44 }),
        "the vehicle's HOME_POSITION"
    );
    assert_eq!(sent["home"]["reported_amsl_m"], 100.0);
    assert_eq!(sent["home"]["ground_amsl_m"], 100.0);
    assert_eq!(
        sent["firmware"],
        json!({ "family": "ardupilot", "version": "4.6.3" })
    );
    assert_eq!(
        sent["design_ref"],
        serde_json::to_value(rehearsal_support::design_ref()).unwrap()
    );

    let (status, record) = rr.up.upload(&upload_request(&key, 1, None)).await;
    assert_eq!(status, 200, "{record}");
    assert_eq!(
        sent["wire_items"], record["wire"],
        "the items the upload sends, seq and null parameters included"
    );
    let named = |rows: &Value, value: &dyn Fn(&Value) -> f64| -> BTreeMap<String, f64> {
        rows.as_array()
            .expect("a list of parameters")
            .iter()
            .map(|row| (row["name"].as_str().unwrap().to_owned(), value(row)))
            .collect()
    };
    let rehearsed = named(&sent["safety"]["params"], &|row| {
        row["value"].as_f64().unwrap()
    });
    let pushed = named(&record["safety"]["params"], &|row| {
        row["value"]["value"].as_f64().unwrap()
    });
    assert!(!pushed.is_empty());
    assert_eq!(
        rehearsed, pushed,
        "every value the push leaves, unchanged rows included"
    );
}

/// R4.
#[tokio::test]
async fn no_studio_upload_says_not_rehearsed() {
    let rr = RehearsalRig::ardupilot().await;
    rr.pairing.set(Pairing::None);
    let key = rr.up.save(hop()).await;

    let (status, body_) = rr.rehearse(&key, &body(1, None)).await;

    assert_eq!(status, 409, "{body_}");
    assert_eq!(refusal(&body_).0, "studio_not_paired");
    assert_eq!(body_["params"]["reason"], "none", "{body_}");
    nothing_started(&rr, &key).await;

    let (status, record) = rr.up.upload(&upload_request(&key, 1, None)).await;
    assert_eq!(status, 200, "the upload goes on without Studio: {record}");
    not_rehearsed(&record);
    not_rehearsed(&rr.up.records().await[0]);
}

/// R5, with and without lanes.
#[tokio::test(start_paused = true)]
async fn upload_after_failed_rehearsal_needs_ack() {
    for (plan_, lane) in [(hop(), None), (laned(), Some("a"))] {
        let rr = RehearsalRig::ardupilot().await;
        let (key, view) = rr.rehearsed(plan_, lane, &crashed()).await;
        assert_eq!(status_of(&view), "failed", "{view}");
        let rehearsal_id = view["id"].clone();
        let states = rr.up.uploads.states_read();
        let homes = rr.up.uploads.homes_asked();
        let reads = rr.up.rig.lock().reads.len();

        let (status, refused) = rr.up.upload(&upload_request(&key, 1, lane)).await;

        assert_eq!(status, 409, "{lane:?}: {refused}");
        assert_eq!(refusal(&refused).0, "rehearsal_failed");
        assert_eq!(refused["params"]["rehearsal_id"], rehearsal_id, "{refused}");
        assert!(rr.up.uploads.states_read() > states, "the state is read");
        assert_eq!(rr.up.uploads.homes_asked(), homes, "home not asked");
        assert_eq!(rr.up.rig.lock().reads.len(), reads, "no parameter read");
        vehicle_untouched(&rr);
        assert!(rr.up.records().await.is_empty(), "no upload row");

        let mut acknowledged = upload_request(&key, 1, lane);
        acknowledged["rehearsal_failed_ack"] = json!(true);
        let (status, record) = rr.up.upload(&acknowledged).await;

        assert_eq!(status, 200, "{lane:?}: {record}");
        let carried = json!({
            "state": "failed", "rehearsal_id": rehearsal_id, "acknowledged": true,
        });
        assert_eq!(record["rehearsal"], carried, "{record}");
        assert_eq!(rr.up.records().await[0]["rehearsal"], carried);
        let audits = rr.up.audits("ops.mission.rehearsal_override").await;
        assert_eq!(audits.len(), 1, "{audits:?}");
        assert_eq!(audits[0]["sysid"], 1, "{audits:?}");
        assert_eq!(audits[0]["rehearsal_id"], rehearsal_id, "{audits:?}");
        assert_eq!(audits[0]["upload_id"], record["id"], "{audits:?}");
    }
}

/// R6.
#[tokio::test(start_paused = true)]
async fn failed_rehearsal_not_hidden_by_later_error() {
    let rr = RehearsalRig::ardupilot().await;
    let (key, failed) = rr.rehearsed(hop(), None, &crashed()).await;
    assert_eq!(status_of(&failed), "failed", "{failed}");
    let needs_ack = |body: &Value| {
        assert_eq!(refusal(body).0, "rehearsal_failed", "{body}");
        assert_eq!(body["params"]["rehearsal_id"], failed["id"], "{body}");
    };

    rr.studio
        .start_answers(Answer::Status(409, envelope(409, "sim_busy")));
    let errored = rr.accepted(&key, &body(1, None)).await;
    assert_eq!(error_code(&rr.settled(&errored).await), "studio_refused");
    let (status, refused) = rr.up.upload(&upload_request(&key, 1, None)).await;
    assert_eq!(status, 409, "after a later error: {refused}");
    needs_ack(&refused);

    rr.studio.start_answers(Answer::Status(202, json!({})));
    rr.studio.hold_starts();
    let started = rr.studio.starts().len();
    rr.accepted(&key, &body(1, None)).await;
    rr.studio.starts_reached(started + 1).await;
    let (status, refused) = rr.up.upload(&upload_request(&key, 1, None)).await;
    assert_eq!(status, 409, "while a later one runs: {refused}");
    needs_ack(&refused);
}

/// A `passed` row of another vehicle, as a rehearsal of sysid 2 leaves it.
async fn passed_for_vehicle_2(rr: &RehearsalRig, key: &str) {
    let key = key.to_owned();
    let result = completed().to_string();
    rr.up
        .rig
        .store
        .write(simi_store::Durability::Normal, move |tx| {
            tx.execute(
                "INSERT INTO rehearsals (id, library_key, revision, lane_id, sysid, studio, \
                 requested_by, requested_at, finished_at, status, airspace_coverage, \
                 request_json, result_json) \
                 VALUES (?1, ?2, 1, NULL, 2, 'studio-a', 'operator', 1, 2, 'passed', \
                 'verified', '{}', ?3)",
                params!["d".repeat(32), key, result],
            )
            .map_err(StoreError::from)
        })
        .await
        .unwrap();
}

/// R7.
#[tokio::test(start_paused = true)]
async fn rehearsal_matches_revision_lane_vehicle() {
    let rr = RehearsalRig::ardupilot().await;

    let (key, passed) = rr.rehearsed(hop(), None, &completed()).await;
    assert_eq!(status_of(&passed), "passed", "{passed}");
    let plan_ = serde_json::from_value(hop()).unwrap();
    let saved = rr
        .up
        .library
        .update(
            ops_mission::library::MissionKey::parse(&key).unwrap(),
            1,
            plan_,
            safety_support::operator(),
        )
        .await
        .unwrap();
    assert_eq!(saved.summary.revision, 2);
    let (status, record) = rr.up.upload(&upload_request(&key, 2, None)).await;
    assert_eq!(status, 200, "{record}");
    not_rehearsed(&record);
    let (status, record) = rr.up.upload(&upload_request(&key, 1, None)).await;
    assert_eq!(status, 200, "{record}");
    assert_eq!(
        record["rehearsal"],
        json!({ "state": "passed", "rehearsal_id": passed["id"], "acknowledged": false }),
        "a pass of a plan without lanes is carried by its upload"
    );

    let (laned_key, lane_a) = rr.rehearsed(laned(), Some("a"), &completed()).await;
    assert_eq!(status_of(&lane_a), "passed", "{lane_a}");
    let (status, record) = rr
        .up
        .upload(&upload_request(&laned_key, 1, Some("b")))
        .await;
    assert_eq!(status, 200, "{record}");
    not_rehearsed(&record);
    let (status, record) = rr
        .up
        .upload(&upload_request(&laned_key, 1, Some("a")))
        .await;
    assert_eq!(status, 200, "{record}");
    assert_eq!(record["rehearsal"]["state"], "passed", "{record}");
    assert_eq!(
        record["rehearsal"]["rehearsal_id"], lane_a["id"],
        "{record}"
    );

    let other = rr.up.save(hop()).await;
    passed_for_vehicle_2(&rr, &other).await;
    let (status, record) = rr.up.upload(&upload_request(&other, 1, None)).await;
    assert_eq!(status, 200, "{record}");
    not_rehearsed(&record);
}

/// The fence [`with_fences`] registers for every vehicle.
const FAR: &str = "far";

fn square(west: f64, south: f64, side: f64) -> ValidPolygon {
    ValidPolygon::from_ring(vec![
        LonLat {
            lon: west,
            lat: south,
        },
        LonLat {
            lon: west + side,
            lat: south,
        },
        LonLat {
            lon: west + side,
            lat: south + side,
        },
        LonLat {
            lon: west,
            lat: south + side,
        },
    ])
    .unwrap()
}

fn keep_out_far(name: &str, for_all_vehicles: bool, west: f64) -> PlanFence {
    PlanFence {
        name: fence(name),
        kind: ops_api::FenceKind::KeepOut,
        polygon: square(west, 37.6, 0.01),
        for_all_vehicles,
    }
}

/// R8.
#[tokio::test(start_paused = true)]
async fn completed_with_breach_is_failed() {
    let rr = RehearsalRig::ardupilot().await;
    rr.up
        .fences
        .set(PlanFences::Loaded(vec![keep_out_far(FAR, true, 127.6)]));
    rr.up
        .keep_airspace(&[prohibited_over_hop(), advisory_over_hop()])
        .await;
    let key = rr.up.save(hop()).await;

    rr.studio.finish_with(&completed());
    let first = rr.accepted(&key, &body(1, None)).await;
    assert_eq!(status_of(&rr.settled(&first).await), "passed");
    let sent = rr.studio.starts().remove(0);
    let zones: BTreeMap<&str, bool> = sent["airspace_zones"]
        .as_array()
        .unwrap()
        .iter()
        .map(|zone| (zone["id"].as_str().unwrap(), zone["blocking"] == true))
        .collect();
    assert_eq!(
        zones,
        BTreeMap::from([("alert-1", false), ("p73a", true)]),
        "{sent}"
    );
    assert_eq!(sent["fences"][0]["name"], FAR, "{sent}");

    let at = json!({ "lat": 37.503, "lon": 127.446 });
    let with = |field: &str, value: Value| {
        let mut result = completed();
        result[field] = value;
        result
    };
    let cases = [
        (
            "fence breached",
            with("fence_breaches", json!([{ "fence": FAR, "at": at }])),
            Some(json!(["fence_breach"])),
        ),
        (
            "blocking zone crossed",
            with("airspace_hits", json!([{ "zone": "p73a", "at": at }])),
            Some(json!(["airspace_hit"])),
        ),
        (
            "no terrain clearance",
            with("min_terrain_clearance_m", json!(0.0)),
            Some(json!(["terrain_clearance"])),
        ),
        (
            "into a structure",
            with("min_structure_clearance_m", json!(-1.0)),
            Some(json!(["structure_clearance"])),
        ),
        (
            "did not land",
            with("landing_battery_pct", Value::Null),
            Some(json!(["incomplete"])),
        ),
        (
            "advisory zone only",
            with("airspace_hits", json!([{ "zone": "alert-1", "at": at }])),
            None,
        ),
    ];
    for (case, result, reasons) in cases {
        rr.studio.finish_with(&result);
        let id = rr.accepted(&key, &body(1, None)).await;
        let view = rr.settled(&id).await;
        match reasons {
            Some(reasons) => {
                assert_eq!(status_of(&view), "failed", "{case}: {view}");
                assert_eq!(view["status"]["reasons"], reasons, "{case}: {view}");
            }
            None => {
                assert_eq!(status_of(&view), "passed", "{case}: {view}");
                assert_eq!(
                    view["status"]["result"]["airspace_hits"], result["airspace_hits"],
                    "{case}: the hit stays in the result"
                );
            }
        }
    }
}

/// R9.
#[tokio::test(start_paused = true)]
async fn malformed_result_is_not_a_pass() {
    let rr = RehearsalRig::ardupilot().await;
    let key = rr.up.save(hop()).await;
    let at = json!({ "lat": 37.503, "lon": 127.446 });
    let with = |field: &str, value: Value| {
        let mut result = completed();
        result[field] = value;
        result
    };
    let cases = [
        (
            "NaN clearance",
            with("min_terrain_clearance_m", Value::Null),
        ),
        (
            "a fence never sent",
            with("fence_breaches", json!([{ "fence": "nowhere", "at": at }])),
        ),
        (
            "a zone never sent",
            with("airspace_hits", json!([{ "zone": "zz-9", "at": at }])),
        ),
        (
            "battery above 100",
            with("landing_battery_pct", json!(140.0)),
        ),
        ("battery below 0", with("landing_battery_pct", json!(-1.0))),
        ("an unknown field", with("verdict", json!("pass"))),
    ];
    for (case, result) in cases {
        rr.studio.finish_with(&result);
        let id = rr.accepted(&key, &body(1, None)).await;
        let view = rr.settled(&id).await;
        assert_eq!(error_code(&view), "studio_bad_response", "{case}: {view}");
    }
}

/// R10, a Studio that never answers its start.
#[tokio::test(start_paused = true)]
async fn silent_studio_ends_in_error() {
    let rr = RehearsalRig::ardupilot().await;
    let key = rr.up.save(hop()).await;
    rr.studio.start_answers(Answer::Silent);

    let id = rr.accepted(&key, &body(1, None)).await;
    let view = rr.settled(&id).await;

    assert_eq!(error_code(&view), "studio_unreachable", "{view}");
    let starts = rr.studio.starts();
    assert_eq!(
        starts.len(),
        UNREACHABLE_GRACE as usize,
        "each unanswered start counts"
    );
    assert!(
        starts.iter().all(|start| start["id"] == id.as_str()),
        "every start carries the one id"
    );

    // Started, then silent.
    let rr = RehearsalRig::ardupilot().await;
    let key = rr.up.save(hop()).await;
    rr.studio.progress_answers(Answer::Silent);
    let id = rr.accepted(&key, &body(1, None)).await;
    let view = rr.settled(&id).await;
    assert_eq!(error_code(&view), "studio_unreachable", "{view}");
    assert_eq!(rr.studio.starts().len(), 1);
    assert_eq!(rr.studio.progress_reads(), UNREACHABLE_GRACE as usize);

    // Answers, but never finishes.
    let rr = RehearsalRig::ardupilot().await;
    let key = rr.up.save(hop()).await;
    let asked = tokio::time::Instant::now();
    let id = rr.accepted(&key, &body(1, None)).await;
    let view = rr.settled(&id).await;
    assert_eq!(error_code(&view), "rehearsal_timeout", "{view}");
    assert!(asked.elapsed() >= DEADLINE, "ended by the deadline");
}

/// R11.
#[tokio::test(start_paused = true)]
async fn studio_refusal_recorded() {
    let rr = RehearsalRig::ardupilot().await;
    let key = rr.up.save(hop()).await;

    rr.studio
        .start_answers(Answer::Status(409, envelope(409, "sim_busy")));
    let id = rr.accepted(&key, &body(1, None)).await;
    let view = rr.settled(&id).await;
    assert_eq!(error_code(&view), "studio_refused", "{view}");
    assert_eq!(view["status"]["studio_code"], "sim_busy", "{view}");
    assert_eq!(view["status"]["status"], 409, "{view}");

    rr.studio.start_answers(Answer::Status(202, json!({})));
    rr.studio
        .progress_answers(Answer::Status(404, envelope(404, "rehearsal_not_found")));
    let id = rr.accepted(&key, &body(1, None)).await;
    let view = rr.settled(&id).await;
    assert_eq!(error_code(&view), "studio_refused", "{view}");
    assert_eq!(
        view["status"]["studio_code"], "rehearsal_not_found",
        "{view}"
    );
    assert_eq!(view["status"]["status"], 404, "Studio lost the run: {view}");
}

/// R12. The first run dies with its runtime while Studio holds the start; the next start marks
/// what it left behind.
#[test]
fn running_rehearsal_marked_interrupted_on_start() {
    let runtime = || {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    };
    let first = runtime();
    let (rr, key, id) = first.block_on(async {
        let rr = RehearsalRig::ardupilot().await;
        let key = rr.up.save(hop()).await;
        rr.studio.hold_starts();
        let id = rr.accepted(&key, &body(1, None)).await;
        rr.studio.starts_reached(1).await;
        (rr, key, id)
    });
    drop(first);

    let next = runtime();
    next.block_on(async {
        mark_interrupted(&rr.up.rig.store)
            .await
            .expect("the start cleans up");
        let listed = rr.list(&key, "").await;
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0]["id"], id.as_str());
        assert_eq!(status_of(&listed[0]), "interrupted", "{listed:?}");
    });
}

/// R13.
#[tokio::test]
async fn rehearsal_row_written_before_studio_call() {
    let rr = RehearsalRig::ardupilot().await;
    let key = rr.up.save(hop()).await;
    rr.up
        .execute(
            "CREATE TRIGGER trap BEFORE INSERT ON rehearsals \
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .await;

    let (status, refused) = rr.rehearse(&key, &body(1, None)).await;

    assert_eq!(status, 503, "{refused}");
    assert_eq!(refusal(&refused).0, "storage_unavailable");
    nothing_started(&rr, &key).await;

    rr.up.execute("DROP TRIGGER trap;").await;
    rr.studio.hold_starts();
    rr.accepted(&key, &body(1, None)).await;
    assert_eq!(rr.list(&key, "").await.len(), 1);
    let audits = rr.up.audits("ops.mission.rehearsal").await;
    assert_eq!(audits.len(), 1, "{audits:?}");
    assert_eq!(audits[0]["sysid"], 1, "{audits:?}");
}

/// R14, with and without lanes.
#[tokio::test(start_paused = true)]
async fn second_rehearsal_refused_while_running() {
    for (plan_, lane) in [(hop(), None), (laned(), Some("a"))] {
        let rr = RehearsalRig::ardupilot().await;
        let key = rr.up.save(plan_).await;
        rr.studio.hold_starts();
        let first = rr.accepted(&key, &body(1, lane)).await;
        rr.studio.starts_reached(1).await;

        let (status, refused) = rr.rehearse(&key, &body(1, lane)).await;

        assert_eq!(status, 409, "{lane:?}: {refused}");
        assert_eq!(refusal(&refused).0, "rehearsal_running");
        assert_eq!(refused["params"]["rehearsal_id"], first.as_str());
        assert_eq!(rr.studio.starts().len(), 1, "one start");
        assert_eq!(rr.list(&key, "").await.len(), 1, "one row");
    }
}

/// R15. The first request is held in its HOME_POSITION wait, before any row exists.
#[tokio::test(start_paused = true)]
async fn concurrent_rehearsals_same_key_start_once() {
    let rr = Arc::new(RehearsalRig::ardupilot().await);
    let key = rr.up.save(hop()).await;
    rr.up.uploads.hold_homes();
    let first = tokio::spawn({
        let rr = Arc::clone(&rr);
        let key = key.clone();
        async move { rr.rehearse(&key, &body(1, None)).await }
    });
    let mut first = first;
    tokio::select! {
        () = rr.up.uploads.homes_reached(1) => {}
        ended = &mut first => panic!("the first ended before its home wait: {ended:?}"),
    }

    let (status, refused) = rr.rehearse(&key, &body(1, None)).await;
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refusal(&refused).0, "rehearsal_running");

    rr.up.uploads.release_homes();
    let (status, view) = first.await.unwrap();
    assert_eq!(status, 202, "the first goes on: {view}");
    assert_eq!(refused["params"]["rehearsal_id"], view["id"], "{refused}");
    rr.studio.starts_reached(1).await;
    assert_eq!(rr.studio.starts().len(), 1, "one start");
    assert_eq!(rr.list(&key, "").await.len(), 1, "one row");
    assert_eq!(rr.up.uploads.homes_asked(), 1, "the second never read home");
}

/// R16.
#[tokio::test]
async fn rehearsal_needs_linked_design() {
    let rr = RehearsalRig::ardupilot().await;
    let key = rr.up.save(hop()).await;

    rr.designs.set(Ok(None));
    let (status, refused) = rr.rehearse(&key, &body(1, None)).await;
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refusal(&refused).0, "vehicle_design_unlinked");
    nothing_started(&rr, &key).await;

    rr.designs.set(Err(DesignUnavailable));
    let (status, refused) = rr.rehearse(&key, &body(1, None)).await;
    assert_eq!(status, 503, "{refused}");
    assert_eq!(refusal(&refused).0, "design_unavailable");
    nothing_started(&rr, &key).await;
}

/// The rehearsal refuses `plan_` as the upload does, with `code`, and leaves nothing.
async fn refused_like_upload(rr: &RehearsalRig, plan_: Value, code: &str) {
    let key = rr.up.save(plan_).await;
    let (status, refused) = rr.rehearse(&key, &body(1, None)).await;
    assert_eq!(status, 409, "{code}: {refused}");
    assert_eq!(refusal(&refused).0, code, "{refused}");
    nothing_started(rr, &key).await;
    vehicle_untouched(rr);
    let (status, uploaded) = rr.up.upload(&upload_request(&key, 1, None)).await;
    assert_eq!(
        (status, refusal(&uploaded).0),
        (409, code),
        "the upload's own refusal: {uploaded}"
    );
}

/// R17. With the clock stopped, a home that never comes ends the wait when it runs out.
#[test]
fn rehearsal_refuses_like_upload() {
    let paused = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    paused.block_on(async {
        let rr = RehearsalRig::ardupilot().await;
        rr.up.uploads.answer_home(HomeAnswer::Never);
        refused_like_upload(&rr, hop(), "home_unknown").await;
        rr.up
            .uploads
            .answer_home(HomeAnswer::Fault(HomeFault::EpochChanged));
        refused_like_upload(&rr, hop(), "home_unknown").await;
    });

    let running = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    running.block_on(async {
        let rr = RehearsalRig::new(Vehicle::ardupilot(), ground(void_at(37.52, 127.46))).await;
        refused_like_upload(
            &rr,
            one_point(37.52, 127.46, 40.0, "terrain"),
            "terrain_unknown",
        )
        .await;

        let rr =
            RehearsalRig::new(Vehicle::ardupilot(), ground(hill(37.5, 127.5, 400.0, 0.02))).await;
        refused_like_upload(
            &rr,
            one_point(37.5, 127.56, 50.0, "relative"),
            "terrain_clearance",
        )
        .await;
    });
}

/// R19.
#[tokio::test]
async fn upload_rehearsal_read_failure_refuses() {
    let rr = RehearsalRig::ardupilot().await;
    let key = rr.up.save(hop()).await;
    rr.up.execute("DROP TABLE rehearsals;").await;

    let (status, refused) = rr.up.upload(&upload_request(&key, 1, None)).await;

    assert_eq!(status, 503, "{refused}");
    assert_eq!(refusal(&refused).0, "storage_unavailable");
    assert_eq!(rr.up.uploads.homes_asked(), 0, "home not asked");
    assert!(rr.up.rig.lock().reads.is_empty(), "no parameter read");
    vehicle_untouched(&rr);
    assert!(rr.up.records().await.is_empty(), "no upload row");
}

/// R20.
#[tokio::test(start_paused = true)]
async fn final_write_failure_frees_key() {
    let rr = RehearsalRig::ardupilot().await;
    let key = rr.up.save(hop()).await;
    rr.studio.hold_progress();
    let id = rr.accepted(&key, &body(1, None)).await;
    rr.studio.progress_reached(1).await;
    rr.up
        .execute(
            "CREATE TRIGGER trap BEFORE UPDATE OF status ON rehearsals \
             WHEN NEW.status <> 'running' BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .await;
    rr.studio.finish_with(&completed());
    rr.studio.release_progress();

    let view = rr
        .until(&id, |view| view["status"]["state"] == "error")
        .await;
    assert_eq!(error_code(&view), "storage_unavailable", "{view}");

    rr.studio.hold_starts();
    let next = rr.accepted(&key, &body(1, None)).await;
    assert_ne!(next, id, "a new rehearsal of the same key");

    rr.up.execute("DROP TRIGGER trap;").await;
    mark_interrupted(&rr.up.rig.store)
        .await
        .expect("the next start cleans up");
    let listed = rr.list(&key, "").await;
    let row = listed
        .iter()
        .find(|row| row["id"] == id.as_str())
        .expect("the row stays");
    assert_eq!(status_of(row), "interrupted", "{row}");
}

/// [`MAX_ZONES`] and one more, each a few metres wide, inside the box of [`hop`].
fn crowded_airspace() -> Vec<(&'static str, ops_mission::vworld::client::Feature)> {
    (0..=MAX_ZONES)
        .map(|n| {
            let west = 127.441 + (n % 40) as f64 * 0.0002;
            let south = 37.5005 + (n / 40) as f64 * 0.00015;
            (
                "LT_C_AISPRHC",
                zone(&format!("z{n}"), west, south, 0.00005, &json!({})),
            )
        })
        .collect()
}

/// R21.
#[tokio::test(start_paused = true)]
async fn rehearsal_airspace_never_silently_partial() {
    let rr = RehearsalRig::ardupilot().await;
    rr.up.keep_airspace(&crowded_airspace()).await;
    let key = rr.up.save(hop()).await;
    let (status, refused) = rr.rehearse(&key, &body(1, None)).await;
    assert_eq!(status, 422, "{refused}");
    assert_eq!(refusal(&refused).0, "rehearsal_too_large");
    assert_eq!(refused["params"]["max"], MAX_ZONES, "{refused}");
    nothing_started(&rr, &key).await;

    for (kept, coverage) in [(false, "unverified"), (true, "verified")] {
        let rr = RehearsalRig::ardupilot().await;
        if kept {
            rr.up.keep_airspace(&[]).await;
        }
        let key = rr.up.save(hop()).await;
        rr.studio.hold_starts();
        let (status, view) = rr.rehearse(&key, &body(1, None)).await;
        assert_eq!(status, 202, "{view}");
        assert_eq!(view["airspace_coverage"], coverage, "{view}");
        let id = view["id"].as_str().unwrap();
        assert_eq!(
            rr.request_json(id).await["airspace_coverage"],
            coverage,
            "the kept request says it too"
        );
        rr.studio.starts_reached(1).await;
        assert_eq!(
            rr.studio.starts()[0]["airspace_zones"],
            json!([]),
            "{coverage}"
        );
    }
}

/// R22.
#[tokio::test(start_paused = true)]
async fn rehearsal_fences_mark_onboard() {
    let around_hop = PlanFence {
        name: fence("north"),
        kind: ops_api::FenceKind::KeepIn,
        polygon: square(127.43, 37.49, 0.03),
        for_all_vehicles: false,
    };
    for (vehicle, firmware) in [
        (Vehicle::ardupilot as fn() -> Vehicle, "ardupilot"),
        (Vehicle::px4, "px4"),
    ] {
        for action in [Some("rtl"), None] {
            let case = format!("{firmware}, fence action {action:?}");
            let rr = RehearsalRig::new(vehicle(), ground(flat)).await;
            rr.up.fences.set(PlanFences::Loaded(vec![
                around_hop.clone(),
                keep_out_far("all", true, 127.6),
                keep_out_far("unnamed", false, 127.62),
            ]));
            let mut plan_ = hop();
            plan_["fences"] = json!(["north"]);
            plan_["safety"]["fence_action"] = json!(action);
            let key = rr.up.save(plan_).await;
            rr.studio.hold_starts();

            rr.accepted(&key, &body(1, None)).await;
            rr.studio.starts_reached(1).await;

            let sent = rr.studio.starts().remove(0);
            assert_eq!(sent["firmware"]["family"], firmware, "{case}");
            let fences: BTreeMap<&str, (&str, bool)> = sent["fences"]
                .as_array()
                .unwrap()
                .iter()
                .map(|fence| {
                    assert!(
                        fence["polygon"]
                            .as_array()
                            .is_some_and(|ring| ring.len() >= 3),
                        "{case}: {fence}"
                    );
                    (
                        fence["name"].as_str().unwrap(),
                        (fence["kind"].as_str().unwrap(), fence["onboard"] == true),
                    )
                })
                .collect();
            let staged = action.is_some();
            assert_eq!(
                fences,
                BTreeMap::from([("all", ("keep_out", false)), ("north", ("keep_in", staged))]),
                "{case}"
            );
            vehicle_untouched(&rr);
        }
    }
}

/// R23. Studio holds a progress read while the pairing goes away or changes.
#[tokio::test(start_paused = true)]
async fn unpaired_studio_ends_rehearsal() {
    for after in [Pairing::None, Pairing::Paired(studio_b())] {
        let rr = RehearsalRig::ardupilot().await;
        let key = rr.up.save(hop()).await;
        rr.studio.hold_progress();
        let id = rr.accepted(&key, &body(1, None)).await;
        rr.studio.progress_reached(1).await;

        rr.pairing.set(after.clone());
        let calls = rr.studio.calls().len();
        rr.studio.release_progress();
        let view = rr.settled(&id).await;

        assert_eq!(error_code(&view), "studio_not_paired", "{after:?}: {view}");
        assert_eq!(
            rr.studio.calls().len(),
            calls,
            "{after:?}: no call after the pairing changed"
        );
    }
}
