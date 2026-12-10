//! Companion provisioning as a run of one vehicle (spec FLT-26, appendix B
//! `CompanionProvisioning`).

mod support;

use support::*;

async fn one_vehicle() -> Gcs {
    let agents = Arc::new(Agents::default());
    let vehicles = Vehicles::new();
    agents.pair(1);
    vehicles.set(1, Armed::Disarmed);
    Gcs::open(TempDir::new().unwrap(), agents, vehicles).await
}

fn order(services: &[&str]) -> Value {
    json!({
        "kind": "companion_provisioning",
        "sysid": 1,
        "order": { "services": services },
    })
}

fn profile(kind: &str, reference: &str) -> Value {
    json!({
        "kind": "companion_provisioning",
        "sysid": 1,
        "order": { "profile_refs": { kind: reference }, "services": [] },
    })
}

async fn run_preview(gcs: &Gcs, kind: Value) -> Value {
    let (status, preview) = gcs
        .call(OPERATOR, "POST", "/runs/preview", Some(kind))
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    preview
}

/// Appendix B `CompanionProvisioning`: armed or armed unknown leaves the vehicle out of the
/// preview, and a vehicle armed after the preview stops the start before any job does.
#[tokio::test]
async fn b_site_companion_provisioning() {
    let gcs = one_vehicle().await;
    for (armed, reason) in [(Some(Armed::Armed), "armed"), (None, "armed_unknown")] {
        match armed {
            Some(armed) => gcs.vehicles.set(1, armed),
            None => gcs.vehicles.forget(1),
        }
        let preview = run_preview(&gcs, order(&["link"])).await;
        assert_eq!(verdicts(&preview), [(1, reason.to_owned())], "{preview}");
    }

    gcs.vehicles.set(1, Armed::Disarmed);
    let preview = run_preview(&gcs, order(&["link"])).await;
    assert_eq!(verdicts(&preview), [(1, "included".to_owned())]);
    gcs.vehicles.set(1, Armed::Armed);
    let (status, refused) = gcs.start(&preview).await;
    assert_eq!(
        (status, refused["code"].as_str()),
        (StatusCode::CONFLICT, Some("plan_stale")),
        "{refused}"
    );
    assert!(gcs.provisioning.started.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_provisioning_run_starts_the_job_and_follows_it() {
    let gcs = one_vehicle().await;
    let mut wifi_and_link = profile("wifi_profile", "field-wifi");
    wifi_and_link["order"]["services"] = json!(["link"]);
    let preview = run_preview(&gcs, wifi_and_link).await;
    assert_eq!(
        preview["targets"][0]["changed"],
        json!(["wifi_profile:field-wifi", "link:"])
    );
    let (status, run) = gcs.start_confirming_link_change(&preview).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    let run = gcs.ended(&run).await;
    assert_eq!(run["state"], "succeeded", "{run}");
    assert_eq!(run["kind"], "companion_provisioning");
    assert_eq!(outcomes(&run), [(1, "succeeded".to_owned())]);
    assert_eq!(run["steps"][0]["job_id"], "job1");
    let started = gcs.provisioning.started.lock().unwrap().clone();
    assert_eq!(started.len(), 1);
    assert!(started[0].1.starts_with("simi-"), "{started:?}");
    assert_eq!(started[0].2.services, ["link"]);

    let audits = gcs.audit_params("fleet.run.start").await;
    assert_eq!(
        audits[0]["sysids"],
        json!([1]),
        "the audit row names the vehicle"
    );
}

#[tokio::test]
async fn a_failed_job_fails_the_run_with_the_agents_code() {
    let gcs = one_vehicle().await;
    *gcs.provisioning.fail_with.lock().unwrap() = Some("nmcli_failed".to_owned());
    let preview = run_preview(&gcs, order(&["ntrip"])).await;
    let (_, run) = gcs.start(&preview).await;
    let run = gcs.ended(&run).await;
    assert_eq!(run["state"], "failed");
    assert_eq!(outcomes(&run), [(1, "failed:nmcli_failed".to_owned())]);
}

#[tokio::test]
async fn what_the_agent_does_not_offer_is_left_out() {
    let gcs = one_vehicle().await;
    let preview = run_preview(&gcs, order(&["mavros"])).await;
    assert_eq!(verdicts(&preview), [(1, "capability_missing".to_owned())]);
    let (status, refused) = gcs.start(&preview).await;
    assert_eq!(
        (status, refused["code"].as_str()),
        (StatusCode::CONFLICT, Some("nothing_to_run"))
    );

    gcs.agents.unpair(1);
    let preview = run_preview(&gcs, order(&["link"])).await;
    assert_eq!(verdicts(&preview), [(1, "device_not_paired".to_owned())]);

    let (status, refused) = gcs
        .call(
            OPERATOR,
            "POST",
            "/runs/preview",
            Some(json!({ "kind": "companion_provisioning", "sysid": 0, "order": {} })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["code"], "invalid_sysid");
}

/// A forged answer to the start may come after the agent took the request. The step asks again
/// under the same `request_id`, which the agent answers with the job it already runs, so the
/// job runs once.
#[tokio::test]
async fn a_forged_start_answer_is_followed_up_under_the_same_request() {
    let gcs = one_vehicle().await;
    gcs.provisioning
        .start_faults
        .lock()
        .unwrap()
        .push_back(ProvisioningFailure::Unverified);
    let preview = run_preview(&gcs, order(&["ntrip"])).await;
    let (_, run) = gcs.start(&preview).await;
    let run = gcs.ended(&run).await;
    assert_eq!(outcomes(&run), [(1, "succeeded".to_owned())], "{run}");
    assert_eq!(run["steps"][0]["job_id"], "job1");
    let asked = gcs.provisioning.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert_eq!(asked[0], asked[1]);
    assert_eq!(gcs.provisioning.started.lock().unwrap().len(), 1);
}

/// Forged answers that keep coming leave the job's fate unknown, never failed: it may be
/// running, and a failed step reads as safe to start again.
#[tokio::test]
async fn forged_start_answers_leave_the_step_unknown() {
    let gcs = one_vehicle().await;
    gcs.provisioning.start_faults.lock().unwrap().extend([
        ProvisioningFailure::Unverified,
        ProvisioningFailure::Unverified,
    ]);
    let preview = run_preview(&gcs, order(&["ntrip"])).await;
    let (_, run) = gcs.start(&preview).await;
    let run = gcs.ended(&run).await;
    assert_eq!(
        outcomes(&run),
        [(1, "unknown:companion_unverified".to_owned())],
        "{run}"
    );
    assert_eq!(gcs.provisioning.started.lock().unwrap().len(), 1);
}

/// A forged job status is not an unreachable agent: the step stops at the first one.
#[tokio::test]
async fn a_forged_job_status_stops_the_step_at_once() {
    let gcs = one_vehicle().await;
    gcs.provisioning
        .job_faults
        .lock()
        .unwrap()
        .push_back(ProvisioningFailure::Unverified);
    let preview = run_preview(&gcs, order(&["ntrip"])).await;
    let (_, run) = gcs.start(&preview).await;
    let run = gcs.ended(&run).await;
    assert_eq!(
        outcomes(&run),
        [(1, "unknown:companion_unverified".to_owned())],
        "{run}"
    );
    assert_eq!(run["steps"][0]["job_id"], "job1");
    assert_eq!(*gcs.provisioning.job_asks.lock().unwrap(), 1);
}

/// A forged start answer means someone answers in the agent's place. Asks that then only time
/// out do not make it an unreachable agent.
#[tokio::test]
async fn a_forged_start_answer_stays_the_recorded_reason() {
    let gcs = one_vehicle().await;
    let faults = std::iter::once(ProvisioningFailure::Unverified)
        .chain(std::iter::repeat_n(ProvisioningFailure::Unreachable, 1_000));
    gcs.provisioning.start_faults.lock().unwrap().extend(faults);
    let preview = run_preview(&gcs, order(&["ntrip"])).await;
    let (_, run) = gcs.start(&preview).await;
    let run = gcs.ended(&run).await;
    assert_eq!(
        outcomes(&run),
        [(1, "unknown:companion_unverified".to_owned())],
        "{run}"
    );
}

/// An answer too large to read cannot be checked against the paired key, so the step treats it
/// as a forgery and stops at once instead of polling until the deadline.
#[tokio::test]
async fn an_oversized_job_status_stops_the_step_at_once() {
    let gcs = one_vehicle().await;
    gcs.provisioning
        .job_faults
        .lock()
        .unwrap()
        .push_back(ProvisioningFailure::AnswerTooLarge);
    let preview = run_preview(&gcs, order(&["ntrip"])).await;
    let (_, run) = gcs.start(&preview).await;
    let run = gcs.ended(&run).await;
    assert_eq!(
        outcomes(&run),
        [(1, "unknown:companion_answer_too_large".to_owned())],
        "{run}"
    );
    assert_eq!(*gcs.provisioning.job_asks.lock().unwrap(), 1);
}

/// A vpn profile or a link restart can cut the link the GCS reaches the vehicle over, and then
/// only an on-site fix brings it back. The preview warns, and the start must confirm it.
#[tokio::test]
async fn a_link_cutting_order_requires_reconfirm() {
    let gcs = one_vehicle().await;
    let quiet = run_preview(&gcs, order(&["ntrip"])).await;
    assert!(
        quiet["targets"][0]
            .get("link_change_may_disconnect")
            .is_none(),
        "{quiet}"
    );
    let (status, run) = gcs.start(&quiet).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    gcs.ended(&run).await;

    // `nmcli connection up` on any profile can move the route the GCS link uses.
    for kind in [
        order(&["link"]),
        order(&["ntrip", "link"]),
        profile("vpn", "field-vpn"),
        profile("wifi_profile", "field-wifi"),
        profile("lte_apn", "field-lte"),
    ] {
        let preview = run_preview(&gcs, kind).await;
        assert_eq!(
            preview["targets"][0]["link_change_may_disconnect"], true,
            "{preview}"
        );
        let jobs = gcs.provisioning.started.lock().unwrap().len();
        let (status, refused) = gcs.start(&preview).await;
        assert_eq!(
            (status, refused["code"].as_str()),
            (StatusCode::CONFLICT, Some("link_change_unconfirmed")),
            "{refused}"
        );
        assert_eq!(gcs.provisioning.started.lock().unwrap().len(), jobs);

        let (status, run) = gcs.start_confirming_link_change(&preview).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{run}");
        let run = gcs.ended(&run).await;
        assert_eq!(outcomes(&run), [(1, "succeeded".to_owned())], "{run}");
    }
    let confirmed: Vec<Value> = gcs
        .audit_params("fleet.run.start")
        .await
        .iter()
        .map(|params| params["confirm_link_change"].clone())
        .collect();
    assert_eq!(
        confirmed,
        [json!(false), json!(true), json!(true), json!(true), json!(true), json!(true)],
        "the audit row records the reconfirm"
    );
}
