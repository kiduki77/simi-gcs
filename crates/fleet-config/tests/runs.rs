//! Runs over HTTP: profile fan-out to the vehicles at a site, one at a time, stopping at the
//! first failure (spec FLT-20, appendix B `ProfileFanOut`).

mod support;

use support::*;

/// Appendix B `ProfileFanOut`: a vehicle that is armed, or whose armed state the GCS does not
/// know, is left out of the preview and never pushed. One that stops being clear after the
/// preview fails its step before anything is sent.
#[tokio::test]
async fn b_site_profile_fan_out() {
    let (gcs, site) = Gcs::with_site().await;
    gcs.vehicles.set(2, Armed::Armed);
    gcs.vehicles.forget(3);
    let preview = gcs.preview(&site).await;
    assert_eq!(
        verdicts(&preview),
        [
            (1, "included".to_owned()),
            (2, "armed".to_owned()),
            (3, "armed_unknown".to_owned())
        ],
        "unknown blocks, as armed does: {preview}"
    );
    assert_eq!(preview["targets"][0]["changed"], json!(["vehicle.name"]));
    let (status, run) = gcs.start(&preview).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    let run = gcs.ended(&run).await;
    assert_eq!(run["state"], "succeeded", "{run}");
    assert_eq!(outcomes(&run), [(1, "succeeded".to_owned())]);
    assert_eq!(gcs.agents.name(1), "drone-1", "the push landed");
    assert_eq!((gcs.agents.received(2), gcs.agents.received(3)), (0, 0));

    for sysid in [1, 2, 3] {
        gcs.agents.pair(sysid);
        gcs.vehicles.set(sysid, Armed::Disarmed);
    }
    let preview = gcs.preview(&site).await;
    assert_eq!(verdicts(&preview).len(), 3);
    gcs.vehicles.forget(1);
    let (status, refused) = gcs.start(&preview).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "plan_stale");
    assert_eq!(refused["params"]["removed"], json!([1]));

    gcs.vehicles.set(1, Armed::Disarmed);
    let (status, run) = gcs.start(&preview).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "the plan survives a stale start: {run}"
    );
    gcs.vehicles.set(2, Armed::Armed);
    let run = gcs.ended(&run).await;
    let steps = outcomes(&run);
    assert_eq!(steps[0], (1, "succeeded".to_owned()), "{run}");
    assert_eq!(steps[1], (2, "failed:vehicle_armed".to_owned()), "{run}");
    assert_eq!(
        gcs.agents.received(2),
        0,
        "re-checked right before the push"
    );
    let rows = gcs.audit_params("fleet.run.start").await;
    assert_eq!(rows.len(), 2, "one row per started run");
    for row in rows {
        assert!(
            row["sysids"].is_array(),
            "the run's audit row names its vehicles: {row}"
        );
    }
}

/// A run goes one vehicle at a time and stops at the first step that fails. The vehicles after
/// it are never pushed, and the run with every step stays in `gcs.db` across a restart.
#[tokio::test]
async fn run_stops_on_first_failure() {
    let (gcs, site) = Gcs::with_site().await;
    gcs.agents.refuse(2);
    let preview = gcs.preview(&site).await;
    assert_eq!(
        verdicts(&preview),
        [1, 2, 3].map(|sysid| (sysid, "included".to_owned()))
    );
    let (status, refused) = gcs
        .call(
            OPERATOR,
            "POST",
            "/runs",
            Some(json!({ "plan_id": preview["plan_id"] })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "admins apply: {refused}");
    let (status, run) = gcs.start(&preview).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    let (status, again) = gcs.start(&preview).await;
    assert_eq!(
        (status, again["code"].as_str()),
        (StatusCode::CONFLICT, Some("plan_expired")),
        "a plan starts once"
    );
    let ended = gcs.ended(&run).await;
    assert_eq!(ended["state"], "failed");
    assert_eq!(
        outcomes(&ended),
        [
            (1, "succeeded".to_owned()),
            (2, "failed:agent_refused".to_owned()),
            (3, "not_started".to_owned())
        ]
    );
    assert_eq!(
        gcs.agents.received(3),
        0,
        "nothing after the failure is sent"
    );
    assert!(
        ended["steps"][1]["job_id"].is_string(),
        "the step names its config job"
    );
    let (status, stop) = gcs
        .call(
            ADMIN,
            "POST",
            &format!("/runs/{}/stop", run["run_id"].as_str().unwrap()),
            None,
        )
        .await;
    assert_eq!(
        (status, stop["code"].as_str()),
        (StatusCode::CONFLICT, Some("run_finished"))
    );

    let reopened = gcs.restart().await;
    let (status, list) = reopened.call(OPERATOR, "GET", "/runs", None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["runs"][0], ended, "the run is kept as it ended");
}

/// A run the GCS stopped in the middle of is `interrupted` after a restart, and the step under
/// way is `unknown`. Nothing is pushed again.
#[tokio::test]
async fn an_interrupted_run_is_not_resumed() {
    let (gcs, site) = Gcs::with_site().await;
    let kind = json!({ "kind": "site_profile_push", "site_profile": site }).to_string();
    gcs.store
        .write(simi_store::Durability::Normal, move |tx| {
            tx.execute(
                "INSERT INTO runs (run_id, kind_json, by_user, started_at, updated_at, state) \
                 VALUES ('cut', ?1, 'admin', 1, 1, 'running')",
                [kind],
            )?;
            for (seq, sysid, outcome) in [(0, 1, "succeeded"), (1, 2, "running"), (2, 3, "pending")]
            {
                tx.execute(
                    "INSERT INTO run_steps (run_id, seq, sysid, outcome_json, updated_at) \
                     VALUES ('cut', ?1, ?2, ?3, 1)",
                    simi_store::rusqlite::params![
                        seq,
                        sysid,
                        json!({ "outcome": outcome }).to_string()
                    ],
                )?;
            }
            Ok::<_, simi_store::StoreError>(())
        })
        .await
        .unwrap();
    let reopened = gcs.restart().await;
    let (status, run) = reopened.call(OPERATOR, "GET", "/runs/cut", None).await;
    assert_eq!(status, StatusCode::OK, "{run}");
    assert_eq!(run["state"], "interrupted");
    assert_eq!(
        outcomes(&run),
        [
            (1, "succeeded".to_owned()),
            (2, "unknown:interrupted".to_owned()),
            (3, "not_started".to_owned())
        ]
    );
    assert_eq!(
        [1, 2, 3].map(|sysid| reopened.agents.received(sysid)),
        [0, 0, 0]
    );
}
