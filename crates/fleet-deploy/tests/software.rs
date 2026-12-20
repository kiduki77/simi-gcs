//! Drone software library, start and over-the-air update (G5-29). Frozen acceptance tests: one
//! per safety, data-loss and contract row of `designs/G5-29.md` §3, named as the row names it.

mod ai_support;
mod software_support;

use std::cmp::Ordering;
use std::net::IpAddr;
use std::time::{Duration, SystemTime};

use ai_support::{ADMIN, Seen, dxmodel, sha256_hex, yield_once};
use axum::body::Body;
use axum::http::StatusCode;
use fleet_deploy::kinds::ai_model::ModelPackage;
use fleet_deploy::kinds::software::{
    Point, SoftwareObserved, SoftwareVehicle, compare, is_downgrade,
};
use fleet_deploy::{
    CancelResult, HaltReason, Job, JobState, RolloutId, RolloutPolicy, RolloutStatus,
    TransferTarget,
};
use serde_json::{Value, json};
use simi_wire::ai::ApprovalState;
use software_support::{
    DroneCall, HeldBody, MIB, OPERATOR, RESERVE, Signer, Submit, Sw, all_at_once, bundle,
    bundle_of, current_contracts, envelope, manifest, manifest_value, one_by_one, release_file,
    report, report_with, seen, seen_with, tar_xz, upload_request,
};

fn tempdir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn signer() -> Signer {
    Signer::new(0x0a, "dxsky-release-a")
}

fn rollout_id(started: &Value) -> RolloutId {
    serde_json::from_value(started["rollout_id"].clone())
        .unwrap_or_else(|_| panic!("no rollout id in {started}"))
}

/// Every rule at the version this GCS writes, except `rule` at `version`.
fn contracts_with(rule: &str, version: i64) -> Value {
    let mut contracts = current_contracts();
    contracts[rule] = json!(version);
    contracts
}

/// The compat row of `id`.
fn vehicle_row(compat: &Value, id: u8) -> Value {
    compat["vehicles"]
        .as_array()
        .unwrap_or_else(|| panic!("no vehicles in {compat}"))
        .iter()
        .find(|row| row["sysid"] == id)
        .unwrap_or_else(|| panic!("no row for {id} in {compat}"))
        .clone()
}

/// The job states a test waits through while the vehicle works.
fn sent(job: &Job) -> bool {
    job.state == JobState::Running || job.state.is_terminal() || job.hold.is_some()
}

// --- O1: the guard at each vehicle's turn ----------------------------------------------------

#[tokio::test]
async fn b_site_ota() {
    let reasons = [
        (Some(Seen::Armed), "armed"),
        (None, "armed_unknown"),
        (Some(Seen::Stale), "stale"),
        (Some(Seen::LinkLost), "link_lost"),
    ];
    for (turn, word) in reasons {
        let dir = tempdir();
        let sw = Sw::new(dir.path()).await;
        for id in 1..=3 {
            sw.world.fleet.set(id, Seen::Disarmed);
            sw.drone.on_submit(id, Submit::Accept("downloading"));
        }
        let fleet = sw.world.fleet.clone();
        sw.drone.hook(move |call| {
            if call.is_submit() && call.sysid() == 1 {
                match turn {
                    Some(seen) => fleet.set(2, seen),
                    None => fleet.forget(2),
                }
            }
        });
        let release = release_file(dir.path(), "1.1.0", None);
        let rollout = sw.start_direct(one_by_one(), &[1, 2, 3], &release).await;

        sw.drone
            .until(|calls| calls.iter().any(DroneCall::is_submit))
            .await;
        sw.drone.set_state(1, "committed");
        let first = sw.until_ended(&rollout, 1).await;
        assert_eq!(first.state, JobState::Succeeded, "{word}: {first:?}");

        let second = sw.until_ended(&rollout, 2).await;
        assert_eq!(
            second.state,
            JobState::Failed,
            "{word}: a vehicle not fresh-disarmed at its turn fails, never waits: {second:?}"
        );
        assert_eq!(second.reason.as_deref(), Some(word), "{second:?}");
        assert!(
            sw.drone.calls_to(2).is_empty(),
            "{word}: nothing is sent to a refused vehicle: {:?}",
            sw.drone.calls_to(2)
        );

        let view = loop {
            let view = sw.world.view(&rollout).await;
            if view.status != RolloutStatus::Running {
                break view;
            }
            yield_once().await;
        };
        assert_eq!(
            view.status,
            RolloutStatus::Halted {
                reason: HaltReason::FailureCap
            },
            "{word}: the first failure stops the rest"
        );
        let third = sw.world.job_of(&rollout, 3).await;
        assert_eq!(third.state, JobState::Queued, "{word}: {third:?}");
        assert!(
            sw.drone.calls_to(3).is_empty(),
            "{word}: the vehicle after the refused one gets nothing"
        );
        ai_support::assert_no_task_panicked();
    }
}

// --- O2: all or nothing at the start ---------------------------------------------------------

#[tokio::test]
async fn ota_start_all_or_nothing() {
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    let signer = signer();
    sw.stock(&signer, &["1.1.0"]).await;

    let real = |id, observed| SoftwareVehicle {
        observed,
        ..seen(id, "1.0.0")
    };
    let sim = TransferTarget::Sim {
        host: "192.0.2.10".parse::<IpAddr>().unwrap(),
    };
    let mut facts = vec![seen(1, "1.0.0")];
    // 2 is not registered.
    facts.push(SoftwareVehicle {
        paired: false,
        transfer: sim,
        ..seen(3, "1.0.0")
    });
    facts.push(SoftwareVehicle {
        transfer: sim,
        ..seen(4, "1.0.0")
    });
    facts.push(seen(5, "1.0.0"));
    facts.push(real(6, SoftwareObserved::TooOld { at_ms: 1 }));
    let mut no_word = report(Some("1.0.0"));
    no_word
        .capabilities
        .retain(|word| word != "software_deploy");
    facts.push(seen_with(7, no_word));
    facts.push(real(8, SoftwareObserved::Unreadable { at_ms: 1 }));
    facts.push(seen_with(
        9,
        report_with(Some("1.0.0"), &contracts_with("error_envelope", 99)),
    ));
    facts.push(seen(11, "1.0.0"));
    facts.push(seen(12, "1.1.0"));
    facts.push(seen(13, "2.0.0"));
    for id in 14..=17 {
        facts.push(seen(id, "1.0.0"));
    }
    let mut no_block = report(Some("1.0.0"));
    no_block.contracts = None;
    facts.push(seen_with(18, no_block));
    sw.facts.put_all(facts);
    sw.facts.silence(5);

    for id in [1, 3, 4, 6, 7, 8, 9, 11, 12, 13, 18] {
        sw.world.fleet.set(id, Seen::Disarmed);
    }
    sw.world.fleet.set(5, Seen::Armed);
    sw.world.fleet.set(14, Seen::Armed);
    sw.world.fleet.set(16, Seen::Stale);
    sw.world.fleet.set(17, Seen::LinkLost);
    // 15 was never heard: armed unknown.

    // 11 and 13 are in another open rollout, one that sends nothing yet.
    let other = release_file(dir.path(), "0.9.0", None);
    let later = RolloutPolicy {
        scheduled_at: Some(4_102_444_800_000),
        ..one_by_one()
    };
    let blocking = sw.start_direct(later, &[13, 11], &other).await;
    let before = sw.rollouts().await;
    let calls_before = sw.drone.calls().len();

    let targets: Vec<u8> = (1..=18).filter(|id| *id != 10).collect();
    let (status, refused) = sw.start("1.1.0", &targets).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "targets_refused", "{refused}");
    let expected = json!([
        { "sysid": 2, "reason": "not_registered" },
        { "sysid": 3, "reason": "not_paired" },
        { "sysid": 4, "reason": "simulated" },
        { "sysid": 5, "reason": "agent_unreachable" },
        { "sysid": 6, "reason": "agent_too_old" },
        { "sysid": 7, "reason": "agent_too_old" },
        { "sysid": 8, "reason": "capability_unreadable" },
        { "sysid": 9, "reason": "contract_mismatch" },
        { "sysid": 11, "reason": "vehicle_busy" },
        { "sysid": 12, "reason": "already_current" },
        { "sysid": 13, "reason": "vehicle_busy" },
        { "sysid": 14, "reason": "armed" },
        { "sysid": 15, "reason": "armed_unknown" },
        { "sysid": 16, "reason": "stale" },
        { "sysid": 17, "reason": "link_lost" },
    ]);
    assert_eq!(
        refused["params"]["targets"], expected,
        "every refused target with its first reason, in target order"
    );
    assert_eq!(sw.rollouts().await, before, "no rollout row");
    assert_eq!(sw.drone.calls().len(), calls_before, "no vehicle request");
    let asked: Vec<u8> = sw.facts.asks().concat();
    for id in [1, 5, 6, 7, 8, 9, 11, 12, 13, 14, 15, 16, 17, 18] {
        assert!(asked.contains(&id), "{id} is asked afresh: {asked:?}");
    }

    // 13 runs 2.0.0, so 1.1.0 is a downgrade it must confirm; 1 and 18 can receive.
    sw.world.engine.cancel(&blocking).await.unwrap();
    let (status, refused) = sw.start("1.1.0", &[1, 13, 18]).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(
        refused["params"]["targets"],
        json!([{ "sysid": 13, "reason": "downgrade_unconfirmed" }])
    );
    assert_eq!(sw.rollouts().await, before);

    let (status, started) = sw.start("1.1.0", &[1, 18]).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let sysids: Vec<&Value> = started["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|job| &job["sysid"])
        .collect();
    assert_eq!(sysids, [&json!(1), &json!(18)], "{started}");
}

// --- O3, O4: one guard judgement right before every send ---------------------------------------

#[tokio::test]
async fn ota_resend_rechecks_guard() {
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    sw.world.fleet.set(1, Seen::Disarmed);
    sw.drone.once_submit(1, Submit::Lost);
    let fleet = sw.world.fleet.clone();
    sw.drone.hook(move |call| {
        if call.is_submit() {
            fleet.set(1, Seen::Armed);
        }
    });
    let release = release_file(dir.path(), "1.1.0", None);
    let rollout = sw.start_direct(all_at_once(), &[1], &release).await;

    let job = sw.until_ended(&rollout, 1).await;
    assert_eq!(
        job.state,
        JobState::Failed,
        "the resend is judged again and refused: {job:?}"
    );
    assert_eq!(job.reason.as_deref(), Some("armed"), "{job:?}");
    assert_eq!(sw.drone.submits(1).len(), 1, "no second submit");
    let events = sw.world.events(&job.id).await;
    assert!(
        events
            .iter()
            .any(|(from, to)| from.as_deref() == Some("dispatching") && to == "queued"),
        "the lost send went back to the queue first: {events:?}"
    );
}

#[tokio::test]
async fn ota_submit_is_one_request_after_the_guard() {
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    sw.world.fleet.set(1, Seen::Disarmed);
    sw.drone.on_submit(1, Submit::Accept("downloading"));
    let fleet = sw.world.fleet.clone();
    sw.drone.hook(move |_| fleet.set(1, Seen::Armed));
    let release = release_file(dir.path(), "1.1.0", None);
    let rollout = sw.start_direct(all_at_once(), &[1], &release).await;

    let job = sw.until_job(&rollout, 1, sent).await;
    let calls = sw.drone.calls_to(1);
    assert!(
        calls.first().is_some_and(DroneCall::is_submit),
        "the first vehicle request after the guard is the submit: {calls:?}"
    );
    assert_eq!(
        job.state,
        JobState::Running,
        "the vehicle took the one submit: {job:?}"
    );
    assert_eq!(sw.drone.submits(1).len(), 1);
}

// --- O5: the wire request ----------------------------------------------------------------------

#[tokio::test]
async fn software_request_matches_wire() {
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    sw.world.fleet.set(3, Seen::Disarmed);
    sw.world.fleet.set(4, Seen::Disarmed);
    sw.drone.once_submit(3, Submit::Lost);
    let unnamed = release_file(dir.path(), "1.2.0", None);
    let named = release_file(dir.path(), "1.2.1", Some("abc1234"));
    let first = sw.start_direct(all_at_once(), &[3], &unnamed).await;
    let second = sw.start_direct(all_at_once(), &[4], &named).await;

    sw.drone
        .until(|calls| {
            calls
                .iter()
                .filter(|call| call.is_submit() && call.sysid() == 3)
                .count()
                >= 2
                && calls
                    .iter()
                    .any(|call| call.is_submit() && call.sysid() == 4)
        })
        .await;
    let base_url = sw
        .world
        .transfer
        .base_url_for(TransferTarget::Real)
        .unwrap();
    assert!(!base_url.ends_with('/'), "{base_url}");

    let expect = |job: &Job, release: &software_support::Release, ticket: &Value| {
        let sha = &release.payload.bundle_sha256;
        json!({
            "schema": "dx-software-deploy/1",
            "request_id": job.id.request_id(),
            "kind": "software_deploy",
            "vehicle_id": job.sysid.get(),
            "version": release.payload.version,
            "build_sha": release.payload.build_sha,
            "source": {
                "base_url": base_url,
                "ticket": ticket,
                "bundle_path": format!("/api/v1/software/transfer/bundles/{sha}"),
                "bundle_sha256": sha,
                "bundle_size": release.payload.bundle_size,
            },
            "policy": { "download": { "allow_armed": false, "max_kbps": 0 } },
        })
    };
    let ticket_of = |body: &Value| {
        let ticket = body["source"]["ticket"].clone();
        let text = ticket
            .as_str()
            .unwrap_or_else(|| panic!("no ticket in {body}"));
        assert!(
            text.len() == 43
                && text
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'),
            "a ticket is 43 base64url characters: {text}"
        );
        ticket
    };

    let job = sw.world.job_of(&first, 3).await;
    let submits = sw.drone.submits(3);
    for body in &submits {
        assert_eq!(
            body,
            &expect(&job, &unnamed, &ticket_of(body)),
            "key for key, build_sha null kept"
        );
    }
    assert_eq!(submits[0]["request_id"], submits[1]["request_id"]);
    assert_ne!(
        submits[0]["source"]["ticket"], submits[1]["source"]["ticket"],
        "a resend carries a new ticket"
    );

    let job = sw.world.job_of(&second, 4).await;
    let body = &sw.drone.submits(4)[0];
    assert_eq!(body, &expect(&job, &named, &ticket_of(body)));
}

// --- O6, O7, O8: what the agent's words mean ------------------------------------------------------

#[tokio::test]
async fn software_refusals_fail() {
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    let refusals: Vec<(Submit, &str, Option<String>)> = vec![
        (
            Submit::Refuse(409, "vehicle_armed", ""),
            "vehicle_armed",
            None,
        ),
        (
            Submit::Refuse(409, "flight_state_unknown", ""),
            "flight_state_unknown",
            None,
        ),
        (
            Submit::Refuse(409, "flight_state_stale", ""),
            "flight_state_stale",
            None,
        ),
        (
            Submit::Refuse(409, "flight_state_foreign_boot", ""),
            "flight_state_foreign_boot",
            None,
        ),
        (
            Submit::Refuse(409, "software_busy", "sw-9-1 is installing"),
            "software_busy",
            Some("sw-9-1 is installing".to_owned()),
        ),
        (
            Submit::Refuse(422, "software_unsupported", ""),
            "software_unsupported",
            None,
        ),
        (
            Submit::Refuse(507, "storage_insufficient", "need 9000 MB"),
            "storage_insufficient",
            Some("need 9000 MB".to_owned()),
        ),
        (
            Submit::Refuse(422, "invalid_deploy_request", ""),
            "invalid_deploy_request",
            None,
        ),
        (
            Submit::Refuse(409, "request_id_reused_with_different_payload", ""),
            "request_id_reused_with_different_payload",
            None,
        ),
        (
            Submit::Raw(400, String::new()),
            "agent_refused",
            Some(String::new()),
        ),
        (
            Submit::Raw(401, r#"{"detail":"bad signature"}"#.to_owned()),
            "agent_refused",
            Some(r#"{"detail":"bad signature"}"#.to_owned()),
        ),
        (
            Submit::Raw(403, "x".repeat(2000)),
            "agent_refused",
            Some("x".repeat(500)),
        ),
        (
            Submit::Raw(404, "<html>not found</html>".to_owned()),
            "agent_refused",
            Some("<html>not found</html>".to_owned()),
        ),
        (
            Submit::Raw(409, envelope("battery_low", "")),
            "agent_refused",
            None,
        ),
        (
            Submit::Raw(422, "not json".to_owned()),
            "agent_refused",
            Some("not json".to_owned()),
        ),
    ];
    let unanswered: Vec<Submit> = vec![
        Submit::LoseReply("downloading"),
        Submit::TakeThenRaw(500, "oops".to_owned()),
        Submit::TakeThenRaw(502, String::new()),
        Submit::TakeThenRaw(503, String::new()),
        Submit::TakeThenRaw(408, String::new()),
        Submit::TakeThenRaw(425, String::new()),
        Submit::TakeThenRaw(429, String::new()),
    ];
    let refused_ids: Vec<u8> = (1..=15).collect();
    let unanswered_ids: Vec<u8> = (21..=27).collect();
    for (id, (answer, _, _)) in refused_ids.iter().zip(&refusals) {
        sw.world.fleet.set(*id, Seen::Disarmed);
        sw.drone.on_submit(*id, answer.clone());
    }
    for (id, answer) in unanswered_ids.iter().zip(&unanswered) {
        sw.world.fleet.set(*id, Seen::Disarmed);
        sw.drone.on_submit(*id, answer.clone());
    }
    let release = release_file(dir.path(), "1.1.0", None);
    let targets: Vec<u8> = refused_ids.iter().chain(&unanswered_ids).copied().collect();
    let rollout = sw.start_direct(all_at_once(), &targets, &release).await;

    for (id, (answer, reason, detail)) in refused_ids.iter().zip(&refusals) {
        let job = sw.until_ended(&rollout, *id).await;
        assert_eq!(job.state, JobState::Failed, "{answer:?}: {job:?}");
        assert_eq!(job.reason.as_deref(), Some(*reason), "{answer:?}: {job:?}");
        if let Some(detail) = detail {
            assert_eq!(&job.detail, detail, "{answer:?}: the detail verbatim");
        }
        assert!(
            job.detail.chars().count() <= 500,
            "{answer:?}: {}",
            job.detail
        );
        assert_eq!(
            sw.drone.submits(*id).len(),
            1,
            "{answer:?}: never sent again"
        );
        let events = sw.world.events(&job.id).await;
        assert!(
            !events
                .iter()
                .any(|(from, to)| from.is_some() && to == "queued"),
            "{answer:?}: never requeued: {events:?}"
        );
    }
    for (id, answer) in unanswered_ids.iter().zip(&unanswered) {
        let job = sw
            .until_job(&rollout, *id, |job| {
                job.state == JobState::Running || job.state.is_terminal()
            })
            .await;
        assert_eq!(
            job.state,
            JobState::Running,
            "{answer:?}: the request may have arrived, so the job stays sent: {job:?}"
        );
        assert_eq!(job.reason, None, "{answer:?}");
        assert_eq!(sw.drone.submits(*id).len(), 1, "{answer:?}");
    }
}

#[tokio::test]
async fn software_states_map() {
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    for id in 1..=6 {
        sw.world.fleet.set(id, Seen::Disarmed);
        sw.drone.on_submit(id, Submit::Accept("accepted"));
    }
    let release = release_file(dir.path(), "1.1.0", None);
    let rollout = sw
        .start_direct(all_at_once(), &[1, 2, 3, 4, 5, 6], &release)
        .await;
    for id in 1..=6 {
        let job = sw.until_job(&rollout, id, sent).await;
        assert_eq!(job.state, JobState::Running, "{job:?}");
    }

    sw.drone.set_state(1, "committed");
    sw.drone.end(2, "failed", Some("install_failed"), "");
    sw.drone.end(3, "reverted", Some("probation_failed"), "");
    sw.drone.end(4, "canceled", Some("canceled"), "");
    let ends = [
        (1, JobState::Succeeded, None),
        (2, JobState::Failed, Some("install_failed")),
        (3, JobState::Failed, Some("probation_failed")),
        (4, JobState::Canceled, None),
    ];
    for (id, state, reason) in ends {
        let job = sw.until_ended(&rollout, id).await;
        assert_eq!(job.state, state, "{job:?}");
        if let Some(reason) = reason {
            assert_eq!(job.reason.as_deref(), Some(reason), "{job:?}");
        }
    }

    sw.drone.set_state(5, "rebooting");
    let job = sw.after_reads(&rollout, 5, 3).await;
    assert_eq!(
        job.state,
        JobState::Running,
        "an unknown word is never success: {job:?}"
    );

    sw.drone.set_state(6, "installing");
    sw.until_job(&rollout, 6, |job| job.word.as_deref() == Some("installing"))
        .await;
    sw.drone.set_unreachable(6, true);
    let job = sw.after_reads(&rollout, 6, 3).await;
    assert_eq!(job.state, JobState::Running, "{job:?}");
    assert_eq!(
        job.word.as_deref(),
        Some("installing"),
        "an unreachable vehicle keeps its state: {job:?}"
    );
}

#[tokio::test]
async fn software_cancel_results() {
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    for id in 1..=3 {
        sw.world.fleet.set(id, Seen::Disarmed);
        sw.drone.on_submit(id, Submit::Accept("downloading"));
        sw.drone
            .add_other_job(id, "gcs-an-older-request", "committed");
    }
    let release = release_file(dir.path(), "1.1.0", None);
    let rollout = sw.start_direct(all_at_once(), &[1, 2, 3], &release).await;
    for id in 1..=3 {
        let job = sw.until_job(&rollout, id, sent).await;
        assert_eq!(job.state, JobState::Running, "{job:?}");
    }

    // Cancel lowers risk: it goes out whatever the guard says.
    sw.world.fleet.set(1, Seen::Armed);
    let job = sw.world.job_of(&rollout, 1).await;
    sw.world.engine.cancel_job(&job.id).await.unwrap();
    let job = sw
        .until_job(&rollout, 1, |job| job.state.is_terminal())
        .await;
    assert_eq!(job.state, JobState::Canceled, "{job:?}");
    assert_eq!(job.cancel, Some(CancelResult::Confirmed), "{job:?}");
    assert_eq!(
        sw.drone.cancels(1),
        [sw.drone.job_id(1)],
        "the agent's own id of the job with our request id"
    );
    let calls = sw.drone.calls_to(1);
    let at = calls
        .iter()
        .position(|call| matches!(call, DroneCall::Cancel { .. }))
        .unwrap();
    assert!(
        calls[at - 1].is_jobs(),
        "the agent's jobs are listed right before the cancel: {calls:?}"
    );

    sw.drone.set_state(2, "installing");
    sw.until_job(&rollout, 2, |job| job.word.as_deref() == Some("installing"))
        .await;
    let job = sw.world.job_of(&rollout, 2).await;
    sw.world.engine.cancel_job(&job.id).await.unwrap();
    let job = sw
        .until_job(&rollout, 2, |job| job.cancel != Some(CancelResult::Pending))
        .await;
    assert_eq!(job.cancel, Some(CancelResult::TooLate), "{job:?}");
    assert_eq!(sw.drone.cancels(2), [sw.drone.job_id(2)]);
    sw.drone.set_state(2, "committed");
    let job = sw.until_ended(&rollout, 2).await;
    assert_eq!(
        job.state,
        JobState::Succeeded,
        "a job too late to cancel runs to its end: {job:?}"
    );
    assert_eq!(job.cancel, Some(CancelResult::TooLate));

    sw.drone.set_unreachable(3, true);
    let job = sw.world.job_of(&rollout, 3).await;
    let reads = sw.drone.reads(3);
    sw.world.engine.cancel_job(&job.id).await.unwrap();
    sw.drone.until_reads(3, reads + 2).await;
    sw.drone.forget(3);
    sw.drone
        .add_other_job(3, "gcs-an-older-request", "committed");
    sw.drone.set_unreachable(3, false);
    let job = sw
        .until_job(&rollout, 3, |job| job.cancel != Some(CancelResult::Pending))
        .await;
    assert_eq!(
        job.cancel,
        Some(CancelResult::Unsent),
        "a job the agent does not list was never there to cancel: {job:?}"
    );
    assert!(sw.drone.cancels(3).is_empty(), "{:?}", sw.drone.cancels(3));
}

// --- O9: the table follows a commit --------------------------------------------------------------

#[tokio::test]
async fn committed_refreshes_compat() {
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    let signer = signer();
    sw.stock(&signer, &["1.1.0"]).await;
    sw.facts.put(seen(1, "1.0.0"));
    sw.world.fleet.set(1, Seen::Disarmed);
    sw.drone.on_submit(1, Submit::Accept("downloading"));

    let (status, started) = sw.start("1.1.0", &[1]).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let rollout = rollout_id(&started);
    sw.drone
        .until(|calls| calls.iter().any(DroneCall::is_submit))
        .await;
    sw.drone.set_state(1, "committed");
    let job = sw.until_ended(&rollout, 1).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    sw.facts.until_changed(1).await;

    // The vehicle restarted its units and has not answered yet: the table keeps what it knew.
    let compat = sw.compat().await;
    let row = vehicle_row(&compat, 1);
    assert_eq!(row["software_version"], "1.0.0", "{row}");
    assert_eq!(row["update"]["state"], "succeeded", "{row}");
    assert_eq!(row["update"]["version"], "1.1.0", "{row}");
    assert_eq!(row["update"]["rollout_id"], started["rollout_id"], "{row}");
    assert_eq!(
        row["update"]["job_id"], started["jobs"][0]["job_id"],
        "{row}"
    );

    sw.facts.put(seen(1, "1.1.0"));
    let row = vehicle_row(&sw.compat().await, 1);
    assert_eq!(row["software_version"], "1.1.0", "{row}");
    assert_eq!(row["update_available"], false, "{row}");
}

// --- O10 to O16, O24: the library --------------------------------------------------------------

async fn assert_signature_rejected(sw: &Sw, bytes: &[u8], why: &str) {
    let (status, body) = sw.upload(bytes).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{why}: {body}");
    assert_eq!(body["code"], "release_signature_rejected", "{why}: {body}");
    assert!(
        body["params"]["reason"]
            .as_str()
            .is_some_and(|reason| !reason.is_empty()),
        "{why}: {body}"
    );
    assert_eq!(sw.release_rows().await, 0, "{why}: no row");
    assert_eq!(
        sw.files(),
        Vec::<String>::new(),
        "{why}: no file, no partial"
    );
}

#[tokio::test]
async fn upload_verifies_signature() {
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    let trusted = signer();
    let good = bundle(&trusted, "1.0.0");

    assert_signature_rejected(&sw, &good, "no trusted keys").await;
    sw.add_key(&trusted).await;

    let stranger = Signer::new(0x0b, "dxsky-release-b");
    assert_signature_rejected(&sw, &bundle(&stranger, "1.0.0"), "unknown key id").await;

    let signed = manifest("1.0.0", &current_contracts());
    let changed = manifest("1.0.1", &current_contracts());
    let after_signing = tar_xz(&[
        ("manifest.json", &changed),
        ("manifest.sig", &trusted.sign(&signed)),
        ("payload/app.bin", b"app"),
    ]);
    assert_signature_rejected(&sw, &after_signing, "manifest changed after signing").await;

    let impostor = Signer::new(0x0b, "dxsky-release-a");
    assert_signature_rejected(&sw, &bundle(&impostor, "1.0.0"), "another key, same id").await;

    for document in [
        br#"{"key_id":"dxsky-release-a","alg":"rsa","sig":"AA=="}"#.as_slice(),
        b"not json",
    ] {
        let bad = tar_xz(&[
            ("manifest.json", &signed),
            ("manifest.sig", document),
            ("payload/app.bin", b"app"),
        ]);
        assert_signature_rejected(&sw, &bad, "bad signature document").await;
    }

    let (status, body) = sw.upload(&good).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn upload_refuses_non_bundle() {
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    let signer = signer();
    sw.add_key(&signer).await;
    let valid = manifest("1.0.0", &current_contracts());
    let signed = |manifest: &[u8]| bundle_of(&signer, manifest, b"app");

    let mut sim_image = vec![0x1f, 0x8b, 0x08, 0, 0, 0, 0, 0, 0, 3];
    sim_image.extend_from_slice(b"docker image layers");
    let base = |overrides: Value| {
        let mut document = json!({
            "kind": "dx-sky-drone-release",
            "schema": 1,
            "version": "1.0.0",
            "build_sha": null,
            "contracts": current_contracts(),
        });
        for (key, value) in overrides.as_object().unwrap() {
            document[key] = value.clone();
        }
        manifest_value(&document)
    };
    let mut bom = b"\xef\xbb\xbf".to_vec();
    bom.extend_from_slice(&valid);
    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        ("a sim companion image", sim_image, "not_tar_xz"),
        ("an empty body", Vec::new(), "empty"),
        (
            "another member first",
            tar_xz(&[
                ("README", b"hello"),
                ("manifest.json", &valid),
                ("manifest.sig", &signer.sign(&valid)),
            ]),
            "bad_members",
        ),
        (
            "the signature first",
            tar_xz(&[
                ("manifest.sig", &signer.sign(&valid)),
                ("manifest.json", &valid),
            ]),
            "bad_members",
        ),
        ("a manifest that is not JSON", signed(b"not json\n"), "bad_manifest"),
        ("a manifest with a BOM", signed(&bom), "bad_manifest"),
        (
            "a repeated key",
            signed(
                br#"{"kind":"dx-sky-drone-release","kind":"dx-sky-drone-release","schema":1,"version":"1.0.0","build_sha":null,"contracts":{}}"#,
            ),
            "bad_manifest",
        ),
        (
            "a NaN",
            signed(
                br#"{"kind":"dx-sky-drone-release","schema":1,"version":"1.0.0","build_sha":null,"contracts":{"config_schema":NaN}}"#,
            ),
            "bad_manifest",
        ),
        ("another kind", signed(&base(json!({ "kind": "dx-sky-model" }))), "bad_manifest"),
        ("schema 2", signed(&base(json!({ "schema": 2 }))), "bad_manifest"),
        ("version legacy", signed(&base(json!({ "version": "legacy" }))), "bad_manifest"),
        ("a version with a space", signed(&base(json!({ "version": "1.0 beta" }))), "bad_manifest"),
        ("a build sha that is not hex", signed(&base(json!({ "build_sha": "XYZ" }))), "bad_manifest"),
        (
            "a contract version that is text",
            signed(&base(json!({ "contracts": { "config_schema": "6" } }))),
            "bad_manifest",
        ),
    ];
    for (why, bytes, problem) in cases {
        let mut request = upload_request(Some(bytes.len() as u64), Body::from(bytes));
        request.headers_mut().insert(
            "x-release-filename",
            "dx-sky-companion-sim.tar.gz".parse().unwrap(),
        );
        let (status, body) = sw.send(ADMIN, request).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{why}: {body}");
        assert_eq!(body["code"], "invalid_release_bundle", "{why}: {body}");
        assert_eq!(body["params"]["problem"], problem, "{why}: {body}");
        assert_eq!(sw.release_rows().await, 0, "{why}");
        assert_eq!(sw.files(), Vec::<String>::new(), "{why}: nothing stored");
    }
}

#[tokio::test]
async fn upload_bounds_leave_nothing() {
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    let signer = signer();
    sw.add_key(&signer).await;
    let bytes = bundle(&signer, "1.0.0");
    let length = bytes.len() as u64;

    let mut body = HeldBody::new(bytes.clone());
    let (status, refused) = sw.send(ADMIN, upload_request(None, body.take_body())).await;
    assert_eq!(status, StatusCode::LENGTH_REQUIRED, "{refused}");
    assert_eq!(refused["code"], "release_length_required");
    assert!(!body.polled(), "refused before any byte is read");

    let mut body = HeldBody::new(bytes.clone());
    let over = 8 * 1024 * MIB + 1;
    let (status, refused) = sw
        .send(ADMIN, upload_request(Some(over), body.take_body()))
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{refused}");
    assert_eq!(refused["code"], "release_too_large");
    assert_eq!(refused["params"]["limit_mib"], 8192);
    assert!(!body.polled(), "refused before any byte is read");

    sw.hooks.set_free(Some(length + RESERVE - 1));
    let mut body = HeldBody::new(bytes.clone());
    let (status, refused) = sw
        .send(ADMIN, upload_request(Some(length), body.take_body()))
        .await;
    assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE, "{refused}");
    assert_eq!(refused["code"], "gcs_storage_insufficient");
    assert!(refused["params"]["needed_mib"].is_u64(), "{refused}");
    assert!(refused["params"]["free_mib"].is_u64(), "{refused}");
    assert!(!body.polled(), "refused before any byte is read");
    assert_eq!(sw.files(), Vec::<String>::new());

    sw.hooks.set_free(None);
    let half = bytes.len() / 2;
    let mut body = HeldBody::new(bytes[..half].to_vec());
    let send = sw.send(ADMIN, upload_request(Some(length), body.take_body()));
    tokio::pin!(send);
    tokio::select! {
        answer = &mut send => panic!("answered before the body ended: {answer:?}"),
        () = body.until_waiting() => {}
    }
    body.cut();
    let (status, answer) = send.await;
    assert!(
        !status.is_success(),
        "a cut body stores nothing: {status} {answer}"
    );
    assert_eq!(sw.release_rows().await, 0);
    assert_eq!(sw.files(), Vec::<String>::new(), "no .partial is left");

    sw.hooks.set_free(Some(length + RESERVE));
    let (status, stored) = sw.upload(&bytes).await;
    assert_eq!(status, StatusCode::CREATED, "exactly enough room: {stored}");
}

#[tokio::test]
async fn upload_same_version() {
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    let signer = signer();
    sw.add_key(&signer).await;
    let first = bundle(&signer, "1.0.0");
    let path = sw.bundle_path(&first);
    let (status, entry) = sw.upload(&first).await;
    assert_eq!(status, StatusCode::CREATED, "{entry}");
    assert_eq!(entry["bundle_sha256"], sha256_hex(&first));

    let other = bundle_of(
        &signer,
        &manifest("1.0.0", &current_contracts()),
        b"rebuilt",
    );
    let (status, refused) = sw.upload(&other).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "release_version_exists");
    assert!(!sw.bundle_path(&other).exists());
    assert_eq!(
        std::fs::read(&path).unwrap(),
        first,
        "the stored bundle is untouched"
    );
    assert_eq!(sw.release_rows().await, 1);
    assert_eq!(sw.leftovers(), Vec::<String>::new());

    let stamp = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    let (status, again) = sw.upload(&first).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    for field in ["version", "bundle_sha256", "uploaded_at", "key_id"] {
        assert_eq!(again[field], entry[field], "the same entry: {field}");
    }
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        stamp,
        "the stored file is never renamed over"
    );
    assert_eq!(
        sw.leftovers(),
        Vec::<String>::new(),
        "the temp file is removed"
    );
    assert_eq!(sw.release_rows().await, 1);

    std::fs::remove_file(&path).unwrap();
    let (status, back) = sw.upload(&first).await;
    assert_eq!(status, StatusCode::OK, "{back}");
    assert_eq!(std::fs::read(&path).unwrap(), first, "the file is back");
    assert_eq!(sw.entry("1.0.0").await.unwrap()["file_missing"], false);
    assert_eq!(sw.leftovers(), Vec::<String>::new());
}

#[tokio::test]
async fn prune_keeps_in_use() {
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    let signer = signer();
    sw.stock(&signer, &["0.1.0", "0.2.0", "0.3.0"]).await;
    sw.facts.put(seen(1, "0.0.9"));
    sw.world.fleet.set(1, Seen::Disarmed);
    sw.drone.on_submit(1, Submit::Accept("downloading"));
    let (status, started) = sw.start("0.1.0", &[1]).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");

    let (status, body) = sw.upload(&bundle(&signer, "0.4.0")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(sw.versions().await, ["0.1.0", "0.3.0", "0.4.0"]);
    assert_eq!(sw.entry("0.1.0").await.unwrap()["in_use"], true);
    assert!(sw.bundle_path(&bundle(&signer, "0.1.0")).exists());
    assert!(!sw.bundle_path(&bundle(&signer, "0.2.0")).exists());
    let audits = sw.world.audits("fleet.software.upload").await;
    let pruned = audits.last().unwrap().0["pruned"].to_string();
    assert!(
        pruned.contains("0.2.0") && !pruned.contains("0.1.0"),
        "the audit names what was pruned: {audits:?}"
    );

    let stuck = sw.bundle_path(&bundle(&signer, "0.3.0"));
    sw.hooks.refuse_remove(&stuck);
    let (status, body) = sw.upload(&bundle(&signer, "0.5.0")).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "a file that cannot be deleted never fails the upload: {body}"
    );
    assert_eq!(sw.versions().await, ["0.1.0", "0.4.0", "0.5.0"]);
    assert!(sw.hooks.removes().contains(&stuck), "the delete was tried");
    assert!(stuck.exists(), "left for the open-time sweep");
    let audits = sw.world.audits("fleet.software.upload").await;
    let pruned = audits.last().unwrap().0["pruned"].to_string();
    assert!(
        pruned.contains("0.3.0") && !pruned.contains("0.1.0"),
        "the audit names what was pruned: {audits:?}"
    );
}

/// Polls `upload` while the runtime runs a few more steps, then lets `held` go and finishes it.
async fn race<F: std::future::Future<Output = (StatusCode, Value)>>(
    held: &mut software_support::Held,
    upload: F,
) -> (StatusCode, Value) {
    tokio::pin!(upload);
    for _ in 0..16 {
        tokio::select! {
            biased;
            answer = &mut upload => {
                held.release();
                return answer;
            }
            () = yield_once() => {}
        }
    }
    held.release();
    upload.await
}

#[tokio::test]
async fn prune_races_start() {
    let signer = signer();
    let stocked = |sw: &Sw| {
        sw.facts.put(seen(1, "0.0.9"));
        sw.world.fleet.set(1, Seen::Disarmed);
        sw.drone.on_submit(1, Submit::Accept("downloading"));
    };

    // The start holds the library first: the release stays, in use.
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    sw.stock(&signer, &["0.1.0", "0.2.0", "0.3.0"]).await;
    stocked(&sw);
    let oldest = sw.bundle_path(&bundle(&signer, "0.1.0"));
    let mut held = sw.hooks.hold(Point::StartChecked {
        version: "0.1.0".to_owned(),
    });
    let fourth = bundle(&signer, "0.4.0");
    let driver = async {
        held.arrived().await;
        race(&mut held, sw.upload(&fourth)).await
    };
    let ((started, body), (uploaded, upload)) = tokio::join!(sw.start("0.1.0", &[1]), driver);
    assert_eq!(started, StatusCode::CREATED, "{body}");
    assert_eq!(uploaded, StatusCode::CREATED, "{upload}");
    assert_eq!(sw.entry("0.1.0").await.unwrap()["in_use"], true);
    assert!(oldest.exists(), "a started job's file is never deleted");
    assert_eq!(sw.versions().await, ["0.1.0", "0.3.0", "0.4.0"]);

    // The prune holds the library first: the start finds no release.
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    sw.stock(&signer, &["0.1.0", "0.2.0", "0.3.0"]).await;
    stocked(&sw);
    let mut held = sw.hooks.hold(Point::PruneChecked {
        version: "0.1.0".to_owned(),
    });
    let driver = async {
        held.arrived().await;
        race(&mut held, sw.start("0.1.0", &[1])).await
    };
    let ((uploaded, upload), (started, body)) = tokio::join!(sw.upload(&fourth), driver);
    assert_eq!(uploaded, StatusCode::CREATED, "{upload}");
    assert_eq!(started, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "unknown_release", "{body}");
    assert_eq!(sw.rollouts().await, 0, "never a job whose file is gone");
    assert!(sw.drone.submits(1).is_empty());
    assert_eq!(sw.versions().await, ["0.2.0", "0.3.0", "0.4.0"]);
}

#[test]
fn library_restart_sweeps() {
    let dir = tempdir();
    let fleet = ai_support::Fleet::new();
    let drone = software_support::FakeDrone::new();
    let facts = software_support::FakeSoftwareFacts::new();
    let hooks = software_support::Hooks::new();
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    };
    let signer = signer();
    let kept = bundle(&signer, "1.0.0");
    let lost = bundle(&signer, "1.1.0");

    let before = runtime();
    let (kept_path, lost_path, releases) = before.block_on(async {
        let sw = Sw::open(
            dir.path(),
            fleet.clone(),
            drone.clone(),
            facts.clone(),
            hooks.clone(),
        )
        .await;
        sw.add_key(&signer).await;
        for bytes in [&kept, &lost] {
            let (status, body) = sw.upload(bytes).await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
        }
        let paths = (
            sw.bundle_path(&kept),
            sw.bundle_path(&lost),
            sw.releases.clone(),
        );
        sw.world.store.clone().close().await.unwrap();
        paths
    });
    drop(before);

    // A crash between rename and insert, and one in the middle of a write.
    std::fs::remove_file(&lost_path).unwrap();
    let orphan = releases.join(format!("{}.tar.xz", sha256_hex(b"renamed, never inserted")));
    std::fs::write(&orphan, b"renamed, never inserted").unwrap();
    std::fs::create_dir_all(releases.join("tmp")).unwrap();
    let partial = releases.join("tmp").join("upload-1.partial");
    std::fs::write(&partial, b"half a bundle").unwrap();

    let after = runtime();
    after.block_on(async {
        let sw = Sw::open(
            dir.path(),
            fleet.clone(),
            drone.clone(),
            facts.clone(),
            hooks.clone(),
        )
        .await;
        assert!(!orphan.exists(), "a file with no row is swept at open");
        assert!(!partial.exists(), "tmp/ is swept at open");
        assert!(kept_path.exists());
        assert_eq!(
            sw.files(),
            [kept_path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()]
        );
        assert_eq!(sw.entry("1.0.0").await.unwrap()["file_missing"], false);
        assert_eq!(sw.entry("1.1.0").await.unwrap()["file_missing"], true);

        sw.facts.put(seen(1, "1.0.0"));
        sw.world.fleet.set(1, Seen::Disarmed);
        let (status, refused) = sw.start("1.1.0", &[1]).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(refused["code"], "bundle_missing");
        assert_eq!(sw.rollouts().await, 0);
    });
}

#[tokio::test]
async fn uploads_race_one_wins() {
    let signer = signer();

    // Different versions: each passes the free-space check only with the other's length reserved.
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    sw.add_key(&signer).await;
    let a = bundle(&signer, "1.0.0");
    let b = bundle(&signer, "1.1.0");
    let both = (a.len() + b.len()) as u64 + RESERVE;
    sw.hooks.set_free(Some(both - 1));
    let half = a.len() / 2;
    let mut body = HeldBody::new(a[..half].to_vec());
    let first = sw.send(
        ADMIN,
        upload_request(Some(a.len() as u64), body.take_body()),
    );
    tokio::pin!(first);
    tokio::select! {
        answer = &mut first => panic!("answered before the body ended: {answer:?}"),
        () = body.until_waiting() => {}
    }
    let (status, refused) = sw.upload(&b).await;
    assert_eq!(
        status,
        StatusCode::INSUFFICIENT_STORAGE,
        "the upload in flight keeps its length reserved: {refused}"
    );
    sw.hooks.set_free(Some(both));
    let (status, second) = sw.upload(&b).await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    body.finish(a[half..].to_vec());
    let (status, stored) = first.await;
    assert_eq!(status, StatusCode::CREATED, "{stored}");
    assert_eq!(sw.versions().await, ["1.0.0", "1.1.0"]);
    assert_eq!(sw.leftovers(), Vec::<String>::new());

    // The same bytes twice: one 201, one 200, one file.
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    sw.add_key(&signer).await;
    let same = bundle(&signer, "1.2.0");
    let mut held = sw.hooks.hold(Point::UploadVerified {
        version: "1.2.0".to_owned(),
    });
    let driver = async {
        held.arrived().await;
        let answer = sw.upload(&same).await;
        held.release();
        answer
    };
    let ((late, late_body), (early, early_body)) = tokio::join!(sw.upload(&same), driver);
    assert_eq!(early, StatusCode::CREATED, "{early_body}");
    assert_eq!(late, StatusCode::OK, "{late_body}");
    assert_eq!(sw.files(), [format!("{}.tar.xz", sha256_hex(&same))]);
    assert_eq!(sw.release_rows().await, 1);

    // The same version, other bytes: one 201, one 409, the loser's temp file removed.
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    sw.add_key(&signer).await;
    let mine = bundle_of(&signer, &manifest("1.3.0", &current_contracts()), b"mine");
    let theirs = bundle_of(&signer, &manifest("1.3.0", &current_contracts()), b"theirs");
    let mut held = sw.hooks.hold(Point::UploadVerified {
        version: "1.3.0".to_owned(),
    });
    let driver = async {
        held.arrived().await;
        let answer = sw.upload(&theirs).await;
        held.release();
        answer
    };
    let ((late, late_body), (early, early_body)) = tokio::join!(sw.upload(&mine), driver);
    assert_eq!(early, StatusCode::CREATED, "{early_body}");
    assert_eq!(late, StatusCode::CONFLICT, "{late_body}");
    assert_eq!(late_body["code"], "release_version_exists");
    assert_eq!(sw.files(), [format!("{}.tar.xz", sha256_hex(&theirs))]);
    assert_eq!(sw.release_rows().await, 1);
}

// --- O17: trusted keys -----------------------------------------------------------------------------

#[tokio::test]
async fn trusted_keys_gate_upload_and_start() {
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    let a = signer();
    let b = Signer::new(0x0b, "dxsky-release-b");
    let keys = "/software/trusted-keys";

    let pem = json!({ "key_id": a.key_id, "public_key": a.public_pem() });
    let (status, body) = sw.call(ADMIN, "POST", keys, Some(pem)).await;
    assert_eq!(status, StatusCode::CREATED, "PEM: {body}");
    let (status, body) = sw.call(ADMIN, "POST", keys, Some(b.key_body())).await;
    assert_eq!(status, StatusCode::CREATED, "base64: {body}");

    let duplicate = json!({ "key_id": a.key_id, "public_key": b.public_base64() });
    let (status, body) = sw.call(ADMIN, "POST", keys, Some(duplicate)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "trusted_key_exists");
    for bad in [
        "not a key".to_owned(),
        base64_of(&[7; 31]),
        "-----BEGIN PUBLIC KEY-----\nAAAA\n-----END PUBLIC KEY-----\n".to_owned(),
    ] {
        let body = json!({ "key_id": "dxsky-release-c", "public_key": bad });
        let (status, refused) = sw.call(ADMIN, "POST", keys, Some(body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {refused}");
        assert_eq!(refused["code"], "invalid_public_key", "{bad}");
    }
    let (status, body) = sw
        .call(ADMIN, "DELETE", &format!("{keys}/dxsky-release-none"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "unknown_trusted_key");

    let c = Signer::new(0x0c, "dxsky-release-c");
    let (status, _) = sw.call(OPERATOR, "POST", keys, Some(c.key_body())).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "an operator adds no key");
    let (status, _) = sw
        .call(OPERATOR, "DELETE", &format!("{keys}/{}", a.key_id), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "an operator removes no key");
    let (status, listed) = sw.call(OPERATOR, "GET", keys, None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["keys"].as_array().unwrap().len(), 2, "{listed}");

    let (status, body) = sw.upload(&bundle(&a, "1.0.0")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    for id in [1, 2] {
        sw.facts.put(seen(id, "0.9.0"));
        sw.world.fleet.set(id, Seen::Disarmed);
        sw.drone.on_submit(id, Submit::Accept("downloading"));
    }
    let (status, started) = sw.start("1.0.0", &[1]).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    sw.drone
        .until(|calls| calls.iter().any(DroneCall::is_submit))
        .await;

    let (status, body) = sw
        .call(ADMIN, "DELETE", &format!("{keys}/{}", a.key_id), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, refused) = sw.upload(&bundle(&a, "1.1.0")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["code"], "release_signature_rejected");
    let (status, refused) = sw.start("1.0.0", &[2]).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "release_signer_untrusted");
    assert_eq!(sw.entry("1.0.0").await.unwrap()["signer_trusted"], false);

    // The same id with another key is not the key that signed.
    let swapped = json!({ "key_id": a.key_id, "public_key": b.public_base64() });
    let (status, body) = sw.call(ADMIN, "POST", keys, Some(swapped)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, refused) = sw.start("1.0.0", &[2]).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "release_signer_untrusted");
    assert!(sw.drone.submits(2).is_empty());

    // The job started before the removal goes on; the drone judges its own keys.
    let rollout = rollout_id(&started);
    sw.drone.set_state(1, "committed");
    let job = sw.until_ended(&rollout, 1).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
}

fn base64_of(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

// --- O18, O19: versions and contracts -------------------------------------------------------------

#[tokio::test]
async fn compat_reads_cache_only() {
    assert_eq!(compare("0.9.4", "0.10.0"), Some(Ordering::Less));
    assert_eq!(compare("1.0", "1.0.0"), None);
    assert_eq!(compare("1.0.0+gpu09x", "0.9.9"), Some(Ordering::Greater));
    assert_eq!(compare("dev", "0.9.0"), None);
    assert_eq!(compare("1.2.0", "1.2.0"), Some(Ordering::Equal));
    assert!(is_downgrade("0.9.0", Some("0.9.4")));
    assert!(!is_downgrade("0.9.4", Some("0.9.0")));
    assert!(!is_downgrade("0.9.0", None));
    assert!(!is_downgrade("dev", Some("0.9.0")));

    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    let signer = signer();
    sw.add_key(&signer).await;
    let sim = TransferTarget::Sim {
        host: "192.0.2.10".parse::<IpAddr>().unwrap(),
    };
    sw.facts.put_all([
        seen(1, "0.9.0"),
        seen(2, "1.0.0"),
        SoftwareVehicle {
            observed: SoftwareObserved::Unanswered,
            ..seen(3, "1.0.0")
        },
        seen_with(
            4,
            report_with(Some("0.8.0"), &contracts_with("config_schema", 99)),
        ),
        seen(5, "1.2.0"),
        SoftwareVehicle {
            transfer: sim,
            ..seen(6, "0.9.0")
        },
        seen(7, "1.0"),
        seen(8, "rc-1"),
    ]);
    let update = |compat: &Value, id: u8| vehicle_row(compat, id)["update_available"].clone();

    let compat = sw.compat().await;
    assert_eq!(compat["latest"], Value::Null, "an empty library: {compat}");
    assert_eq!(update(&compat, 1), false);

    let mismatched = manifest("2.0.0", &contracts_with("config_schema", 99));
    let (status, body) = sw.upload(&bundle_of(&signer, &mismatched, b"2.0.0")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let compat = sw.compat().await;
    assert_eq!(
        compat["latest"],
        Value::Null,
        "only a mismatched release: {compat}"
    );
    assert_eq!(update(&compat, 1), false);

    let (status, body) = sw.upload(&bundle(&signer, "1.0.0")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let compat = sw.compat().await;
    assert_eq!(compat["latest"]["version"], "1.0.0", "{compat}");
    for (id, available) in [
        (1, true),
        (2, false),
        (3, false),
        (4, true),
        (5, false),
        (6, true),
        (7, true),
        (8, true),
    ] {
        assert_eq!(
            update(&compat, id),
            available,
            "{}",
            vehicle_row(&compat, id)
        );
    }
    let never = vehicle_row(&compat, 3);
    assert_eq!(never["software_version"], Value::Null, "{never}");

    // Two compatible releases that do not compare: the later upload is the newest.
    let (status, body) = sw.upload(&bundle(&signer, "1.0")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let compat = sw.compat().await;
    assert_eq!(compat["latest"]["version"], "1.0", "{compat}");
    assert_eq!(update(&compat, 2), true, "{}", vehicle_row(&compat, 2));
    assert_eq!(update(&compat, 7), false, "{}", vehicle_row(&compat, 7));

    assert!(sw.facts.asks().is_empty(), "no vehicle is asked");
    assert!(sw.drone.calls().is_empty(), "no vehicle request");

    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    sw.stock(&signer, &["0.10.0"]).await;
    sw.facts.put_all([seen(1, "0.9.4"), seen(2, "0.10.1")]);
    let compat = sw.compat().await;
    assert_eq!(update(&compat, 1), true, "0.9.4 is older than 0.10.0");
    assert_eq!(update(&compat, 2), false, "0.10.1 is newer than 0.10.0");
    assert!(sw.facts.asks().is_empty());
}

#[tokio::test]
async fn start_rechecks_release() {
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    let signer = signer();
    sw.stock(&signer, &["1.0.0"]).await;
    let mismatched = manifest("2.0.0", &contracts_with("config_schema", 99));
    let unknown = manifest("3.0.0", &json!({ "config_schema": 6 }));
    for document in [&mismatched, &unknown] {
        let (status, body) = sw.upload(&bundle_of(&signer, document, b"payload")).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    sw.facts.put(seen(1, "0.9.0"));
    sw.world.fleet.set(1, Seen::Disarmed);

    let (status, refused) = sw.start("9.9.9", &[1]).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
    assert_eq!(refused["code"], "unknown_release");
    for version in ["2.0.0", "3.0.0"] {
        let (status, refused) = sw.start(version, &[1]).await;
        assert_eq!(status, StatusCode::CONFLICT, "{version}: {refused}");
        assert_eq!(refused["code"], "bundle_incompatible", "{version}");
        assert!(!refused["params"]["verdict"].is_null(), "{refused}");
    }
    assert_eq!(sw.rollouts().await, 0);
    assert!(sw.drone.calls().is_empty());

    let (status, started) = sw.start("1.0.0", &[1]).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
}

// --- O21, O22: the start request ------------------------------------------------------------------

#[tokio::test]
async fn rollout_start_dispatches_kind() {
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    let package = dxmodel(b"onnx weights", None, None);
    let model = sha256_hex(&package);
    let path = dir.path().join(format!("{model}.dxmodel"));
    std::fs::write(&path, &package).unwrap();
    sw.world.gate.register(
        &model,
        ModelPackage {
            format: "dxmodel".to_owned(),
            path,
            size: package.len() as u64,
        },
    );
    sw.world.gate.set(&model, Ok(ApprovalState::Approved));
    *sw.ai_facts.vehicles.lock().unwrap() = vec![
        ai_support::vehicle(1, TransferTarget::Real),
        ai_support::vehicle(2, TransferTarget::Real),
    ];
    let signer = signer();
    sw.stock(&signer, &["1.1.0"]).await;
    sw.facts.put(seen(3, "1.0.0"));
    for id in 1..=3 {
        sw.world.fleet.set(id, Seen::Disarmed);
    }
    let world = &sw.world;
    let kind_of = |started: &Value| {
        let id = rollout_id(started);
        async move { world.view(&id).await.rollout.kind }
    };

    let ai = json!({ "request": ai_support::request(&model, &[1]), "expected": [1] });
    let (status, started) = sw.start_body(ai).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "no kind is an AI start: {started}"
    );
    assert_eq!(kind_of(&started).await, "ai_model");

    let ai = json!({ "kind": "ai_model", "request": ai_support::request(&model, &[2]),
                     "expected": [2] });
    let (status, started) = sw.start_body(ai).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    assert_eq!(kind_of(&started).await, "ai_model");

    let (status, started) = sw.start("1.1.0", &[3]).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    assert_eq!(kind_of(&started).await, "software");

    let other = json!({ "kind": "firmware", "version": "1.1.0", "targets": [3] });
    let (status, refused) = sw.start_body(other).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["code"], "unknown_rollout_kind");
    assert_eq!(sw.rollouts().await, 3);
}

#[tokio::test]
async fn software_start_has_no_schedule() {
    let dir = tempdir();
    let sw = Sw::new(dir.path()).await;
    let signer = signer();
    sw.stock(&signer, &["1.1.0"]).await;
    sw.facts.put(seen(1, "1.0.0"));
    sw.world.fleet.set(1, Seen::Disarmed);
    let tomorrow = 4_102_444_800_000_i64;
    let base = || json!({ "kind": "software", "version": "1.1.0", "targets": [1] });

    for (field, value) in [
        ("scheduled_at", json!(tomorrow)),
        ("scheduled_at", Value::Null),
        ("max_concurrent", json!(1)),
        ("expected", json!([1])),
        ("note", json!("later")),
    ] {
        let mut body = base();
        body[field] = value.clone();
        let (status, refused) = sw.start_body(body).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{field} = {value}: {refused}"
        );
        assert_eq!(refused["code"], "invalid_rollout_request", "{field}");
        assert_eq!(sw.rollouts().await, 0, "{field}: no rollout");
        assert!(sw.facts.asks().is_empty(), "{field}: nothing is judged");
        assert!(sw.drone.calls().is_empty(), "{field}: no vehicle request");
    }

    let (status, started) = sw.start_body(base()).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    assert_eq!(started["jobs"][0]["sysid"], 1, "{started}");
}
