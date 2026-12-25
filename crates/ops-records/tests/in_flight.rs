//! G4-35 in-flight capture quality (spec MIS-48, appendix B decision 2026-12-24): the frozen
//! safety, data-loss and contract rows of `designs/G4-35.md` that run in `ops-records`.
//!
//! The rig is `in_flight_support`: PX4 vehicle 3 flies the standard capture, whose middle line is
//! cut by its own trigger items, and the analyser hears it through synthetic frames on tokio's
//! paused clock. A test edits the events before it plays them: a lost frame is one the list leaves
//! out. Ground the analyser did not see must never become a target.

mod in_flight_support;

use std::collections::HashSet;
use std::time::Duration;

use in_flight_support::*;
use ops_api::{FixType, IdentityState, MissionState};
use ops_records::in_flight::{
    InFlightAnalysis, InFlightNote, InFlightPlan, InFlightReason, InFlightState, IntakeState,
    LiveMessage, LiveTrigger, SinkAnswer,
};
use record_api::capture::{
    CalibrationBasis, CameraModel, ConfidenceReason, PositionFix, TimeSource, TriggerSource,
};
use serde_json::json;
use world_api::reshoot::{AnalysisStage, RequestSource, ReshootRequest};

const THROTTLE_AUDIT: &str = "records.in_flight_analysis_throttle";
/// Inside the unknown reach of a nadir span, with a cell's margin.
const SURELY_UNKNOWN_M: f64 = 44.0;

/// Plays the flight's own events and waits for its analysis to end.
async fn analysed(rig: &Rig, flight: &Flight) -> InFlightAnalysis {
    analysed_with(rig, flight, &flight.events).await
}

/// Plays `events` as the flight's and waits for its analysis to end.
async fn analysed_with(rig: &Rig, flight: &Flight, events: &[Event]) -> InFlightAnalysis {
    rig.plans.set(flight.config.sysid, flight.plan());
    rig.play(events).await;
    rig.ended(flight.config.sysid).await
}

/// The one request the analysis filed, which proposes the middle band the cut left.
fn proposal(rig: &Rig, analysis: &InFlightAnalysis) -> ReshootRequest {
    assert_eq!(analysis.state, InFlightState::Proposed, "{analysis:?}");
    let submitted = rig.sink.submitted();
    assert!(!submitted.is_empty(), "a request was filed");
    let request = submitted.last().unwrap().clone();
    assert!(
        submitted.iter().all(|r| r.id == request.id),
        "one request id per flight"
    );
    assert_eq!(
        analysis.request.as_ref().map(|r| r.id),
        Some(request.id),
        "the analysis shows the request it filed"
    );
    let centroids = target_centroids(&Site::SEOUL, &request);
    assert!(
        centroids.iter().any(|c| in_cut_band(*c)),
        "a target over the band the cut left: {centroids:?}"
    );
    request
}

/// Nothing was filed, and the analysis ended `not_analysable` for `reason`.
fn never_proposed(rig: &Rig, analysis: &InFlightAnalysis, reason: InFlightReason) {
    assert_eq!(analysis.state, InFlightState::NotAnalysable, "{analysis:?}");
    assert_eq!(analysis.reason, Some(reason), "{analysis:?}");
    assert!(analysis.request.is_none(), "{analysis:?}");
    assert!(rig.sink.submitted().is_empty(), "no request");
}

/// No judged cell lies within the sure unknown reach of the segment, and no target near it.
fn unknown_around(
    rig: &Rig,
    analysis: &InFlightAnalysis,
    a: (f64, f64),
    b: (f64, f64),
    what: &str,
) {
    let site = Site::SEOUL;
    let near: Vec<(f64, f64)> = judged_cells(&site, analysis)
        .into_iter()
        .filter(|cell| to_segment(*cell, a, b) < SURELY_UNKNOWN_M)
        .collect();
    assert!(
        near.is_empty(),
        "{what}: cells the analyser did not see are not judged: {near:?}"
    );
    assert!(analysis.cells.unknown > 0, "{what}: {:?}", analysis.cells);
    for request in rig.sink.submitted() {
        for centroid in target_centroids(&site, &request) {
            assert!(
                to_segment(centroid, a, b) > 30.0,
                "{what}: no target under the unknown span: {centroid:?}"
            );
        }
    }
}

fn seqs(shots: &[Shot]) -> HashSet<u32> {
    shots.iter().map(|s| s.seq).collect()
}

fn at(shot: &Shot) -> (f64, f64) {
    (shot.x, shot.y)
}

/// The counted neighbours either side of `missing` on the same line: the span between them.
fn span_around(flight: &Flight, missing: &[Shot]) -> ((f64, f64), (f64, f64)) {
    let first = missing.iter().map(|s| s.seq).min().unwrap();
    let last = missing.iter().map(|s| s.seq).max().unwrap();
    (at(&flight.shot(first - 1)), at(&flight.shot(last + 1)))
}

/// GPS_RAW_INT frames between the times report `fix` instead.
fn with_fix(events: &mut [Event], from_us: u64, to_us: u64, fix: FixType) {
    for event in events.iter_mut() {
        if let What::Frame(LiveMessage::GpsRaw { fix: f, .. }) = &mut event.what
            && (from_us..=to_us).contains(&event.t_us)
        {
            *f = fix;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// R3.

#[tokio::test(start_paused = true)]
async fn lost_shutters_are_unknown_not_gaps() {
    let rig = Rig::new().await;
    let flight = Flight::standard();
    let lost = flight.shots_on(100.0, 35.0, 75.0);
    assert_eq!(lost.len(), 4, "four shutters of the east line");
    let events = flight.without_shutters(&seqs(&lost));

    let analysis = analysed_with(&rig, &flight, &events).await;

    assert!(
        analysis
            .notes
            .contains(&InFlightNote::ShuttersLost { count: 4 }),
        "{:?}",
        analysis.notes
    );
    assert_eq!(analysis.shutters.lost, 4);
    assert_eq!(analysis.shutters.received as usize, flight.shots.len() - 4);
    proposal(&rig, &analysis);
    let (a, b) = span_around(&flight, &lost);
    unknown_around(&rig, &analysis, a, b, "lost shutters");
}

// ---------------------------------------------------------------------------------------------
// R4.

#[tokio::test(start_paused = true)]
async fn no_shutter_feed_never_proposes() {
    let rig = Rig::new().await;
    let flight = Flight::fly(FlightConfig {
        shutters: false,
        ..FlightConfig::default()
    });

    let analysis = analysed(&rig, &flight).await;

    never_proposed(&rig, &analysis, InFlightReason::NoShutterFeed);
    assert_eq!(analysis.shutters.received, 0);
}

// ---------------------------------------------------------------------------------------------
// R5.

#[tokio::test(start_paused = true)]
async fn unflown_cells_are_not_gaps() {
    let rig = Rig::new().await;
    let flight = Flight::standard();
    rig.plans.set(SYSID, flight.plan());
    let line_one_ends = flight
        .shots
        .iter()
        .find(|shot| shot.x > 1.0)
        .expect("a shot past the west line")
        .event;

    rig.play(&flight.events[..line_one_ends]).await;
    let analysis = rig.until(SYSID, |a| a.quality_map.is_some()).await;

    assert_eq!(analysis.state, InFlightState::Capturing, "{analysis:?}");
    assert!(analysis.cells.not_flown > 0, "{:?}", analysis.cells);
    let judged = judged_cells(&Site::SEOUL, &analysis);
    assert!(
        !judged.is_empty(),
        "the ground under the west line is judged"
    );
    let far: Vec<&(f64, f64)> = judged
        .iter()
        .filter(|cell| cell.0 > NADIR_REACH_M + 2.0)
        .collect();
    assert!(
        far.is_empty(),
        "ground not flown yet is not judged: {far:?}"
    );
    assert!(
        rig.sink.submitted().is_empty(),
        "no request before capture end"
    );
    assert!(analysis.request.is_none());
}

// ---------------------------------------------------------------------------------------------
// R6.

#[tokio::test(start_paused = true)]
async fn low_confidence_spans_are_unknown() {
    let rig = Rig::new().await;
    let flight = Flight::standard();
    let weak = flight.shots_on(100.0, 35.0, 75.0);
    assert_eq!(weak.len(), 4);
    let mut events = flight.events.clone();
    // Two on a 3D fix, one with no position within 500 ms, one with no attitude.
    with_fix(
        &mut events,
        weak[0].t_us - 1_000_000,
        weak[1].t_us + 900_000,
        FixType::Fix3d,
    );
    let (gap, no_attitude) = (weak[2].t_us, weak[3].t_us);
    events.retain(|e| {
        let near = |t: u64| e.t_us + 800_000 > t && e.t_us < t + 800_000;
        !(e.is_position() && near(gap)) && !(e.is_attitude() && near(no_attitude))
    });

    let analysis = analysed_with(&rig, &flight, &events).await;

    assert_eq!(
        analysis.shutters.received as usize,
        flight.shots.len(),
        "every shutter heard"
    );
    assert_eq!(
        analysis.shutters.counted as usize,
        flight.shots.len() - 4,
        "{:?}",
        analysis.shutters
    );
    assert!(
        analysis
            .notes
            .contains(&InFlightNote::PoseConfidenceLow { skipped: 4 }),
        "{:?}",
        analysis.notes
    );
    proposal(&rig, &analysis);
    let (a, b) = span_around(&flight, &weak);
    unknown_around(&rig, &analysis, a, b, "low confidence records");
}

// ---------------------------------------------------------------------------------------------
// R7.

#[tokio::test(start_paused = true)]
async fn restart_midflight_never_proposes() {
    let rig = Rig::new().await;
    let flight = Flight::fly(FlightConfig {
        arm_seen: false,
        ..FlightConfig::default()
    });
    // The GCS starts while the vehicle flies the west line.
    let from = flight.shot(10).event - 1;
    let mut events = vec![flight.events[flight.tagged("arm")].clone()];
    events[0].t_us = flight.events[from].t_us;
    events.extend_from_slice(&flight.events[from..]);

    let analysis = analysed_with(&rig, &flight, &events).await;

    never_proposed(&rig, &analysis, InFlightReason::ArmNotSeen);
}

// ---------------------------------------------------------------------------------------------
// R8.

#[tokio::test(start_paused = true)]
async fn only_world_capture_flights_are_analysed() {
    let flight = Flight::standard();
    let capture = flight.capture();
    let reshoot = {
        let mut capture = capture.clone();
        capture.plan.reshoot = true;
        capture
    };
    let timed = {
        let mut capture = capture.clone();
        capture.trigger = LiveTrigger::Time { s: 2.0 };
        capture
    };
    let cases = [
        (InFlightPlan::Unknown, InFlightReason::MissionUnknown),
        (InFlightPlan::NoCapture, InFlightReason::NoCapture),
        (
            InFlightPlan::Capture(Box::new(reshoot)),
            InFlightReason::ReshootMission,
        ),
        (
            InFlightPlan::Capture(Box::new(timed)),
            InFlightReason::TriggerNotDistance,
        ),
    ];
    for (plan, reason) in cases {
        let rig = Rig::new().await;
        rig.plans.set(SYSID, plan);
        rig.play(&flight.events).await;
        let analysis = rig.ended(SYSID).await;
        never_proposed(&rig, &analysis, reason);
    }

    // Two world captures in one upload: the first is the analysed one.
    let rig = Rig::new().await;
    let first = nadir_pass(true);
    let second = line_pass(-90.0, (-300.0, -60.0), (-300.0, 160.0));
    let first_len = first.len() as u32;
    let mut mission = Mission::of(vec![first, second]);
    mission.span = 1..=first_len;
    let flight = Flight::fly(FlightConfig {
        mission,
        ..FlightConfig::default()
    });
    rig.plans.set(SYSID, flight.plan());
    let second_starts = flight
        .shots
        .iter()
        .find(|shot| shot.x < -250.0)
        .expect("the second capture's first shot")
        .event;
    rig.play(&flight.events[..second_starts]).await;
    let analysis = rig.ended(SYSID).await;
    let request = proposal(&rig, &analysis);

    rig.play(&flight.events[second_starts..]).await;
    settle().await;
    assert_eq!(
        rig.sink.submitted().len(),
        1,
        "the second capture files nothing"
    );
    let after = rig.analyses.newest(sysid(SYSID)).unwrap();
    assert_eq!(after.request.as_ref().map(|r| r.id), Some(request.id));
}

// ---------------------------------------------------------------------------------------------
// R9.

#[tokio::test(start_paused = true)]
async fn untrusted_shutters_ignored() {
    let rig = Rig::new().await;
    let flight = Flight::standard();
    // While the middle line flies with its trigger off, shutters from the camera component and
    // from an identity that is not trusted say the band was photographed.
    let before = flight
        .shots_on(50.0, 79.0, 100.0)
        .into_iter()
        .min_by(|a, b| a.y.total_cmp(&b.y))
        .expect("the last shot before the cut");
    let after = flight
        .shots_on(50.0, 0.0, 21.0)
        .into_iter()
        .max_by(|a, b| a.y.total_cmp(&b.y))
        .expect("the first shot after the cut");
    let mut events = flight.events.clone();
    let mut fakes = Vec::new();
    let mut t = before.t_us + 1_000_000;
    let mut n = 0;
    while t + 1_000_000 < after.t_us {
        let (component, identity, link) = match n % 3 {
            0 => (100, IdentityState::Ok, TRUSTED),
            1 => (
                AUTOPILOT,
                IdentityState::Conflict {
                    links: vec![TRUSTED, OTHER_LINK],
                },
                TRUSTED,
            ),
            _ => (
                AUTOPILOT,
                IdentityState::Restricted {
                    kept: ops_api::BoardId::Uid(7),
                    routable: vec![TRUSTED],
                },
                OTHER_LINK,
            ),
        };
        fakes.push(Event {
            t_us: t,
            sysid: SYSID,
            link,
            component,
            identity,
            what: What::Frame(LiveMessage::CameraTrigger {
                time_usec: t,
                seq: 5000 + n,
            }),
            tag: None,
        });
        t += 1_000_000;
        n += 1;
    }
    assert!(fakes.len() >= 6, "{}", fakes.len());
    events.extend(fakes);
    events.sort_by_key(|e| e.t_us);

    let analysis = analysed_with(&rig, &flight, &events).await;

    assert_eq!(analysis.shutters.received as usize, flight.shots.len());
    assert_eq!(analysis.shutters.counted as usize, flight.shots.len());
    assert_eq!(analysis.shutters.lost, 0);
    let live = rig.analyses.live_captures(sysid(SYSID)).expect("records");
    assert_eq!(live.records.len(), flight.shots.len());
    proposal(&rig, &analysis);
}

// ---------------------------------------------------------------------------------------------
// R10.

#[tokio::test(start_paused = true)]
async fn fc_reboot_ends_analysis() {
    let flight = Flight::standard();
    let thirty = flight.shot(30);
    for (case, time_usec, seq) in [
        ("time backwards", 5_000_000, 31),
        ("seq backwards", thirty.t_us + 500_000, 1),
    ] {
        let rig = Rig::new().await;
        let mut events = flight.events.clone();
        events.insert(
            thirty.event + 1,
            Event {
                t_us: thirty.t_us + 500_000,
                what: What::Frame(LiveMessage::CameraTrigger { time_usec, seq }),
                tag: None,
                ..flight.events[thirty.event].clone()
            },
        );
        events.sort_by_key(|e| e.t_us);

        let analysis = analysed_with(&rig, &flight, &events).await;

        assert_eq!(analysis.reason, Some(InFlightReason::FcRebooted), "{case}");
        never_proposed(&rig, &analysis, InFlightReason::FcRebooted);
    }
}

// ---------------------------------------------------------------------------------------------
// R11.

#[tokio::test(start_paused = true)]
async fn capture_end_must_be_seen() {
    let rig = Rig::new().await;
    let flight = Flight::standard();
    let span_end = *flight.config.mission.span.end();
    // MISSION_CURRENT never passes the capture's last trigger off before the disarm.
    let events: Vec<Event> = flight
        .events
        .iter()
        .filter(|e| match &e.what {
            What::Frame(LiveMessage::MissionCurrent { seq, state }) => {
                u32::from(*seq) <= span_end && *state != MissionState::Complete
            }
            _ => true,
        })
        .cloned()
        .collect();

    let analysis = analysed_with(&rig, &flight, &events).await;

    never_proposed(&rig, &analysis, InFlightReason::CaptureEndNotSeen);
}

// ---------------------------------------------------------------------------------------------
// R12.

#[tokio::test(start_paused = true)]
async fn one_request_per_flight() {
    let rig = Rig::new().await;
    let flight = Flight::standard();
    let mut events = Vec::new();
    for event in &flight.events {
        events.push(event.clone());
        if event.trigger_seq().is_some() {
            events.push(Event {
                link: OTHER_LINK,
                ..event.clone()
            });
        }
        if event.tag == Some("capture_end") {
            events.push(Event {
                tag: None,
                ..event.clone()
            });
        }
    }
    rig.sink.answer([SinkAnswer::Unavailable]);

    let analysis = analysed_with(&rig, &flight, &events).await;

    assert_eq!(analysis.shutters.received as usize, flight.shots.len());
    assert_eq!(analysis.shutters.counted as usize, flight.shots.len());
    assert_eq!(analysis.state, InFlightState::Proposed);
    assert_eq!(
        analysis.request.as_ref().map(|r| r.intake),
        Some(IntakeState::Pending),
        "intake's store failed: pending"
    );
    let mut waited = 0;
    while rig.sink.calls() < 2 {
        assert!(waited < 3600, "the frozen request is sent again");
        tokio::time::advance(Duration::from_secs(1)).await;
        settle().await;
        waited += 1;
    }
    let received = rig
        .until(SYSID, |a| {
            a.request
                .as_ref()
                .is_some_and(|r| r.intake == IntakeState::Received)
        })
        .await;
    assert_eq!(received.state, InFlightState::Proposed);
    let submitted = rig.sink.submitted();
    let first = serde_json::to_vec(&submitted[0]).unwrap();
    for again in &submitted[1..] {
        assert_eq!(
            serde_json::to_vec(again).unwrap(),
            first,
            "the body frozen at capture end, byte for byte"
        );
    }
    let calls = rig.sink.calls();
    tokio::time::advance(Duration::from_secs(600)).await;
    settle().await;
    assert_eq!(rig.sink.calls(), calls, "nothing more once intake has it");
}

// ---------------------------------------------------------------------------------------------
// R13.

#[tokio::test(start_paused = true)]
async fn inflight_request_contract() {
    let flight = Flight::standard();
    let rig = Rig::new().await;
    rig.plans.set(SYSID, flight.plan());
    let tags = rig.play(&flight.events).await;
    let analysis = rig.ended(SYSID).await;
    let request = proposal(&rig, &analysis);

    world_api::reshoot::check(&request).expect("intake's own checks pass");
    let armed_ms = wall_ms(&tags["arm"]);
    assert_eq!(analysis.armed_at_ms, armed_ms);
    assert_eq!(analysis.upload_id, Some(UPLOAD_ID));
    assert_eq!(request.source, RequestSource::InFlight { sysid: SYSID });
    assert_eq!(request.world, None);
    assert_eq!(request.round, 1);
    assert_eq!(request.analysis, vec![AnalysisStage::Geometry]);
    assert_eq!(request.capture.as_str(), format!("live-{SYSID}-{armed_ms}"));
    assert_eq!(request.created_at, wall_ms(&tags["capture_end"]));
    assert_eq!(
        request.budget,
        ops_records::in_flight::FieldAnalysisSettings::default().reshoot
    );
    assert_eq!(request.basis, basis());
    assert_eq!(request.id.as_uuid().get_version_num(), 8);
    assert_eq!(
        analysis.request.as_ref().map(|r| r.targets as usize),
        Some(request.targets.len())
    );

    let id_of = |rig: Rig, flight: Flight| async move {
        rig.plans.set(SYSID, flight.plan());
        rig.play(&flight.events).await;
        rig.ended(SYSID).await;
        rig.sink.submitted()[0].id
    };
    assert_eq!(
        id_of(Rig::new().await, flight.clone()).await,
        request.id,
        "the same flight names the same request"
    );
    let later = Flight::fly(FlightConfig {
        preamble_ticks: 40,
        ..FlightConfig::default()
    });
    assert_ne!(
        id_of(Rig::new().await, later).await,
        request.id,
        "another arm is another flight"
    );
    let other_gcs = Rig::with(RigConfig {
        gcs_id: "gcs-field-2",
        ..RigConfig::default()
    })
    .await;
    assert_ne!(id_of(other_gcs, flight).await, request.id, "another GCS");
}

// ---------------------------------------------------------------------------------------------
// R14.

/// The GLOBAL_POSITION_INT either side of `t_us`: `(t_ms, lat, lon)` before and after.
fn bracket(events: &[Event], t_us: u64) -> ((f64, f64, f64), (f64, f64, f64)) {
    let positions: Vec<(f64, f64, f64)> = events
        .iter()
        .filter_map(|e| match &e.what {
            What::Frame(LiveMessage::GlobalPosition {
                time_boot_ms,
                lat_e7,
                lon_e7,
                ..
            }) => Some((
                f64::from(*time_boot_ms),
                f64::from(*lat_e7) / 1e7,
                f64::from(*lon_e7) / 1e7,
            )),
            _ => None,
        })
        .collect();
    let t_ms = t_us as f64 / 1000.0;
    let after = positions.iter().position(|p| p.0 > t_ms).unwrap();
    (positions[after - 1], positions[after])
}

#[tokio::test(start_paused = true)]
async fn live_record_pose_on_fc_clock() {
    // Level yaw keeps the gimbal's frames equal: the test reads the status as it came.
    let (roll, pitch, yaw) = (0.05_f32, -0.1_f32, 0.0_f32);
    let flight = Flight::fly(FlightConfig {
        attitude: [roll, pitch, yaw],
        ..FlightConfig::default()
    });
    let shot = flight.shots_on(0.0, 45.0, 55.0)[0];
    let unmeasured = flight.shots_on(0.0, 95.0, 105.0)[0];
    let mut events = flight.events.clone();
    events.retain(|e| {
        !(e.is_gimbal()
            && e.t_us + 2_000_000 > unmeasured.t_us
            && e.t_us < unmeasured.t_us + 500_000)
    });
    let rig = Rig::new().await;
    let analysis = analysed_with(&rig, &flight, &events).await;
    assert_eq!(analysis.shutters.counted as usize, flight.shots.len());

    let live = rig.analyses.live_captures(sysid(SYSID)).expect("records");
    assert_eq!(
        live.calibrations.len(),
        1,
        "one calibration, the manifest camera's"
    );
    let calibration = &live.calibrations[0];
    assert_eq!(calibration.basis, CalibrationBasis::CatalogNominal);
    assert_eq!(calibration.model, CameraModel::Pinhole);
    assert_eq!(
        (calibration.image_width_px, calibration.image_height_px),
        (5472, 3648)
    );
    assert!((calibration.fx_px - 3648.0).abs() < 1e-6, "f·W/sensor_w");
    assert!((calibration.fy_px - 3648.0).abs() < 1e-6, "f·H/sensor_h");
    assert!((calibration.cx_px - 2736.0).abs() <= 0.5);
    assert!((calibration.cy_px - 1824.0).abs() <= 0.5);
    assert_eq!(calibration.k, [0.0; 3]);
    assert_eq!(calibration.p, [0.0; 2]);
    let record_of = |seq: u32| {
        live.records
            .iter()
            .find(|r| r.trigger == TriggerSource::CameraFeedback { fc_seq: seq })
            .unwrap_or_else(|| panic!("the record of shutter {seq}"))
            .clone()
    };

    let record = record_of(shot.seq);
    assert_eq!(
        record.camera.as_ref().map(|c| c.calibration.as_str()),
        Some(calibration.name.as_str())
    );
    let position = record.position.expect("a position");
    let (before, after) = bracket(&events, shot.t_us);
    let k = (shot.t_us as f64 / 1000.0 - before.0) / (after.0 - before.0);
    assert!(k > 0.0 && k < 1.0, "the shutter falls between two samples");
    let lat = before.1 + (after.1 - before.1) * k;
    let lon = before.2 + (after.2 - before.2) * k;
    assert!(
        (position.lat_deg - lat).abs() < 2e-7,
        "interpolated on the FC clock"
    );
    assert!(
        (position.lon_deg - lon).abs() < 2e-7,
        "interpolated on the FC clock"
    );
    assert!(
        (position.h_ellipsoid_m - (GROUND_AMSL_M + N_M + AGL_M)).abs() < 0.01,
        "from alt_ellipsoid: {}",
        position.h_ellipsoid_m
    );
    assert!((position.alt_amsl_m - (GROUND_AMSL_M + AGL_M)).abs() < 0.01);
    assert_eq!(position.fix, PositionFix::RtkFixed);
    assert!((f64::from(position.sigma_h_m) - 0.02).abs() < 1e-3);
    let time = record.time.expect("a time");
    assert_eq!(time.source, TimeSource::SystemTimeAnchor);
    let utc_ns = WALL_START_MS * 1_000_000 + ((shot.t_us - BOOT_US) * 1000) as i64;
    assert!(
        (time.utc_ns - utc_ns).abs() < 1_000_000,
        "the shutter's FC time through the anchors: {} vs {utc_ns}",
        time.utc_ns
    );
    let attitude = record.attitude.expect("an attitude");
    assert!(
        same_rotation(
            attitude.vehicle_q,
            euler_q(f64::from(roll), f64::from(pitch), f64::from(yaw)),
            1e-6
        ),
        "{:?}",
        attitude.vehicle_q
    );
    let gimbal = attitude.gimbal.expect("the measured gimbal");
    assert!(same_rotation(gimbal.q, gimbal_q(-90.0, 0.0), 1e-6));
    let confidence = &record.confidence;
    assert_eq!(confidence.table, 1);
    assert!((confidence.pose - 1.0).abs() < 1e-6, "{confidence:?}");
    assert!(
        (confidence.time - 0.6).abs() < 1e-6,
        "system_time_anchor: {confidence:?}"
    );
    assert!(
        (confidence.image - 0.5).abs() < 1e-6,
        "blur_unknown_cap: {confidence:?}"
    );
    assert!(
        (confidence.overall - 0.5).abs() < 1e-6,
        "exactly min_overall: {confidence:?}"
    );
    assert!(confidence.reasons.contains(&ConfidenceReason::BlurUnknown));
    assert!(
        !confidence
            .reasons
            .contains(&ConfidenceReason::ExifUnreadable)
    );
    assert!(
        !confidence
            .reasons
            .contains(&ConfidenceReason::GimbalMissing)
    );

    let commanded = record_of(unmeasured.seq);
    let gimbal = commanded
        .attitude
        .expect("an attitude")
        .gimbal
        .expect("the commanded gimbal");
    assert!(same_rotation(gimbal.q, gimbal_q(-90.0, 0.0), 1e-6));
    assert!(
        commanded
            .confidence
            .reasons
            .contains(&ConfidenceReason::GimbalMissing),
        "a status older than 500 ms is no measurement"
    );
    assert!((commanded.confidence.overall - 0.5).abs() < 1e-6);

    // Without alt_ellipsoid or a gimbal status.
    let plain = Flight::fly(FlightConfig {
        alt_ellipsoid: false,
        gimbal_status: false,
        ..FlightConfig::default()
    });
    let rig = Rig::new().await;
    let analysis = analysed(&rig, &plain).await;
    assert_eq!(analysis.shutters.counted as usize, plain.shots.len());
    let live = rig.analyses.live_captures(sysid(SYSID)).expect("records");
    let shot = plain.shots_on(0.0, 45.0, 55.0)[0];
    let record = live
        .records
        .iter()
        .find(|r| r.trigger == TriggerSource::CameraFeedback { fc_seq: shot.seq })
        .expect("the record");
    let position = record.position.expect("a position");
    let n = ops_records::capture_join::geoid_undulation_m(position.lat_deg, position.lon_deg)
        .expect("inside the geoid grid");
    assert!(
        (position.h_ellipsoid_m - (GROUND_AMSL_M + AGL_M + n)).abs() < 0.05,
        "AMSL plus the geoid: {}",
        position.h_ellipsoid_m
    );
    let gimbal = record
        .attitude
        .expect("an attitude")
        .gimbal
        .expect("commanded");
    assert!(same_rotation(gimbal.q, gimbal_q(-90.0, 0.0), 1e-6));
    assert!(
        record
            .confidence
            .reasons
            .contains(&ConfidenceReason::GimbalMissing)
    );
}

// ---------------------------------------------------------------------------------------------
// R16.

#[tokio::test(start_paused = true)]
async fn in_flight_analysis_errors() {
    let rig = Rig::new().await;
    let path = format!("/vehicles/{SYSID}/in-flight-analysis");

    let (status, body) = rig.get(&path).await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["code"], "in_flight_analysis_not_found");
    for bad in ["0", "251", "abc"] {
        let (status, body) = rig
            .get(&format!("/vehicles/{bad}/in-flight-analysis"))
            .await;
        assert_eq!(status, 400, "{bad}: {body}");
        assert_eq!(body["code"], "invalid_sysid", "{bad}");
    }

    let flight = Flight::standard();
    analysed(&rig, &flight).await;
    let analysis = rig
        .until(SYSID, |a| {
            a.request
                .as_ref()
                .is_some_and(|r| r.intake == IntakeState::Received)
        })
        .await;
    let (status, body) = rig.get(&path).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, serde_json::to_value(&analysis).unwrap());
    assert_eq!(body["state"], "proposed");
    assert_eq!(body["sysid"], SYSID);

    let (status, _) = rig.get_anonymous(&path).await;
    assert_eq!(status, 401, "an operator session only");
}

// ---------------------------------------------------------------------------------------------
// R17.

#[tokio::test(start_paused = true)]
async fn tail_after_last_counted_shutter_is_unknown() {
    let flight = Flight::standard();
    let tail = flight.shots_on(100.0, 65.0, 200.0);
    assert!(tail.len() >= 9, "{}", tail.len());
    let last_counted = flight.shot(tail[0].seq - 1);
    let end = (100.0, 160.0);

    let rig = Rig::new().await;
    let lost = flight.without_shutters(&seqs(&tail));
    let analysis = analysed_with(&rig, &flight, &lost).await;
    proposal(&rig, &analysis);
    unknown_around(&rig, &analysis, at(&last_counted), end, "lost tail");

    let rig = Rig::new().await;
    let mut weak = flight.events.clone();
    with_fix(
        &mut weak,
        tail[0].t_us - 1_000_000,
        u64::MAX,
        FixType::Fix3d,
    );
    let analysis = analysed_with(&rig, &flight, &weak).await;
    assert_eq!(
        analysis.shutters.counted as usize,
        flight.shots.len() - tail.len()
    );
    proposal(&rig, &analysis);
    unknown_around(&rig, &analysis, at(&last_counted), end, "uncounted tail");
}

// ---------------------------------------------------------------------------------------------
// R18.

#[tokio::test(start_paused = true)]
async fn unknown_reach_follows_commanded_gimbal() {
    // A second pass west of the site loses three frames. Reach: 50 m * tan(off-nadir + 42.03°):
    // 45 m nadir, 964 m at 45° off nadir, every site cell at the horizon.
    let cases = [
        ("oblique 300 m west", -45.0, -300.0, false),
        ("nadir 300 m west", -90.0, -300.0, true),
        ("horizon 2 km west", 0.0, -2000.0, false),
        ("oblique 2 km west", -45.0, -2000.0, true),
    ];
    for (case, pitch_deg, x, band_judged) in cases {
        let second = vec![
            Item::Gimbal {
                pitch_deg,
                yaw_deg: 90.0,
            },
            Item::Fast { x, y: -60.0 },
            Item::TriggerDistance { m: TRIGGER_M },
            Item::Waypoint { x, y: 160.0 },
            Item::TriggerDistance { m: 0.0 },
        ];
        let mission = Mission::with_tail(
            vec![nadir_pass(true), second],
            vec![
                Item::Fast { x: 220.0, y: 200.0 },
                Item::Fast {
                    x: 220.0,
                    y: -150.0,
                },
                Item::Rtl,
            ],
        );
        let flight = Flight::fly(FlightConfig {
            mission,
            ..FlightConfig::default()
        });
        let lost = flight.shots_on(x, 35.0, 65.0);
        assert_eq!(lost.len(), 3, "{case}");
        let events = flight.without_shutters(&seqs(&lost));
        let rig = Rig::new().await;

        let analysis = analysed_with(&rig, &flight, &events).await;

        assert_eq!(analysis.shutters.lost, 3, "{case}: {:?}", analysis.shutters);
        let band: Vec<(f64, f64)> = judged_cells(&Site::SEOUL, &analysis)
            .into_iter()
            .filter(|cell| in_cut_band(*cell))
            .collect();
        if band_judged {
            assert!(
                !band.is_empty(),
                "{case}: the lost view could not see the band"
            );
            proposal(&rig, &analysis);
        } else {
            assert!(
                band.is_empty(),
                "{case}: the lost view may have seen the band"
            );
            for request in rig.sink.submitted() {
                let centroids = target_centroids(&Site::SEOUL, &request);
                assert!(
                    !centroids.iter().any(|c| in_cut_band(*c)),
                    "{case}: no target the lost view may have covered: {centroids:?}"
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// R19.

#[tokio::test(start_paused = true)]
async fn capture_end_at_last_item() {
    let mission = Mission::with_tail(vec![nadir_pass(true)], Vec::new());
    assert_eq!(
        *mission.span.end() as usize,
        mission.items.len() - 1,
        "the trigger off is the last wire item"
    );

    let complete = Flight::fly(FlightConfig {
        mission: mission.clone(),
        ..FlightConfig::default()
    });
    let rig = Rig::new().await;
    let analysis = analysed(&rig, &complete).await;
    proposal(&rig, &analysis);

    let silent = Flight::fly(FlightConfig {
        mission,
        complete_state: false,
        ..FlightConfig::default()
    });
    let rig = Rig::new().await;
    let analysis = analysed(&rig, &silent).await;
    never_proposed(&rig, &analysis, InFlightReason::CaptureEndNotSeen);
}

// ---------------------------------------------------------------------------------------------
// R20.

#[tokio::test(start_paused = true)]
async fn nothing_judged_is_not_analysable() {
    let rig = Rig::new().await;
    let flight = Flight::fly(FlightConfig {
        fix: FixType::Fix3d,
        ..FlightConfig::default()
    });

    let analysis = analysed(&rig, &flight).await;

    never_proposed(&rig, &analysis, InFlightReason::NothingJudged);
    assert_eq!(analysis.shutters.counted, 0);
    assert_ne!(analysis.state, InFlightState::NoReshootNeeded);
}

// ---------------------------------------------------------------------------------------------
// R21.

#[tokio::test(start_paused = true)]
async fn auto_off_stops_in_flight_analysis() {
    let flight = Flight::standard();

    let rig = Rig::new().await;
    rig.set_auto(false);
    let analysis = analysed(&rig, &flight).await;
    never_proposed(&rig, &analysis, InFlightReason::AutoOff);

    let rig = Rig::new().await;
    rig.plans.set(SYSID, flight.plan());
    let end = flight.tagged("capture_end");
    rig.play(&flight.events[..end]).await;
    rig.set_auto(false);
    rig.play(&flight.events[end..]).await;
    let analysis = rig.ended(SYSID).await;
    never_proposed(&rig, &analysis, InFlightReason::AutoOff);
}

// ---------------------------------------------------------------------------------------------
// R22.

#[tokio::test(start_paused = true)]
async fn frame_lag_is_unknown() {
    let rig = Rig::new().await;
    let flight = Flight::standard();
    let shot = flight.shots_on(100.0, 45.0, 55.0)[0];
    let tick = shot.t_us - SHUTTER_AFTER_US;
    // The feed drops every frame of the three ticks before the shutter: its positions either side
    // are 400 ms apart, across the lag.
    let mut events: Vec<Event> = flight
        .events
        .iter()
        .filter(|e| !(e.t_us + 200_000 >= tick && e.t_us <= tick))
        .cloned()
        .collect();
    let at = events
        .iter()
        .position(|e| e.trigger_seq() == Some(shot.seq))
        .unwrap();
    events.insert(
        at,
        Event {
            what: What::Lagged(37),
            tag: None,
            ..events[at].clone()
        },
    );

    let analysis = analysed_with(&rig, &flight, &events).await;

    assert!(
        analysis
            .notes
            .contains(&InFlightNote::FeedLagged { frames: 37 }),
        "{:?}",
        analysis.notes
    );
    assert_eq!(analysis.shutters.received as usize, flight.shots.len());
    assert_eq!(
        analysis.shutters.counted as usize,
        flight.shots.len() - 1,
        "the record whose samples straddle the lag"
    );
    proposal(&rig, &analysis);
    unknown_around(
        &rig,
        &analysis,
        at_shot(&shot),
        at_shot(&shot),
        "lag window",
    );
}

fn at_shot(shot: &Shot) -> (f64, f64) {
    (shot.x, shot.y)
}

// ---------------------------------------------------------------------------------------------
// R23.

#[tokio::test(start_paused = true)]
async fn track_cap_thins() {
    // The west line, then 42 km of fast laps far west with the trigger off, then the rest.
    let mut pass = vec![
        Item::Gimbal {
            pitch_deg: -90.0,
            yaw_deg: 0.0,
        },
        Item::Waypoint { x: 0.0, y: -60.0 },
        Item::TriggerDistance { m: TRIGGER_M },
        Item::Waypoint { x: 0.0, y: 160.0 },
        Item::TriggerDistance { m: 0.0 },
        Item::Fast {
            x: -200.0,
            y: 160.0,
        },
    ];
    for _ in 0..14 {
        pass.push(Item::Fast {
            x: -1700.0,
            y: 160.0,
        });
        pass.push(Item::Fast {
            x: -200.0,
            y: 160.0,
        });
    }
    let rest = nadir_pass(true);
    pass.push(Item::Waypoint { x: 50.0, y: 160.0 });
    pass.push(Item::TriggerDistance { m: TRIGGER_M });
    pass.extend_from_slice(&rest[5..]);
    let flight = Flight::fly(FlightConfig {
        mission: Mission::of(vec![pass]),
        ..FlightConfig::default()
    });
    let rig = Rig::new().await;

    let analysis = analysed(&rig, &flight).await;

    let points = rig.analyses.track_points(sysid(SYSID)).expect("a track");
    assert!(points <= 20_000, "{points}");
    assert!(points > 1_000, "the track is kept, thinned: {points}");
    proposal(&rig, &analysis);
}

// ---------------------------------------------------------------------------------------------
// R24.

#[tokio::test(start_paused = true)]
async fn in_flight_runs_throttled_and_audited() {
    let three = Flight::standard();
    let four = Flight::fly(FlightConfig {
        sysid: 4,
        ..FlightConfig::default()
    });

    for (cores, workers) in [(2, 1), (8, 2)] {
        let rig = Rig::with(RigConfig {
            cores,
            ..RigConfig::default()
        })
        .await;
        rig.plans.set(3, three.plan());
        rig.plans.set(4, four.plan());
        rig.gate.hold(3);
        let mut entries = rig.gate.entries();

        rig.play(&three.merged(&four)).await;
        while entries.recv().await != Some(3) {}
        if workers == 1 {
            settle().await;
            let log = rig.gate.log();
            let held_at = log.iter().position(|s| *s == 3).unwrap();
            assert_eq!(
                &log[held_at + 1..],
                &[] as &[u8],
                "{cores} cores: one run at a time while 3's is held"
            );
        } else {
            while entries.recv().await != Some(4) {}
        }
        rig.gate.release(3);

        for sysid in [3, 4] {
            let analysis = rig.ended(sysid).await;
            assert_eq!(analysis.state, InFlightState::Proposed, "{analysis:?}");
            let audits = rig.audits(THROTTLE_AUDIT).await;
            let ours: Vec<_> = audits.iter().filter(|a| a["sysid"] == sysid).collect();
            assert_eq!(
                ours.len(),
                1,
                "{cores} cores, {sysid}: one row a flight: {audits:?}"
            );
            assert_eq!(ours[0]["upload_id"], json!(UPLOAD_ID));
            assert_eq!(ours[0]["workers"], json!(workers));
        }
    }
}
