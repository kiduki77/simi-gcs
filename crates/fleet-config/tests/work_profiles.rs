//! Detection work profiles and their apply to a vehicle (spec DEP-07, DEP-09, appendix B
//! `AiProfileApply`, appendix C-3), against fake agents that apply and report as the drone does.

mod support;

use fleet_config::{
    Applied, ApplyRefusal, ApplyVerdict, AssignRequest, JobState, RunningProfile, TargetRevision,
    WorkProfileId, judge,
};
use simi_wire::ai::AiCapability;
use support::*;

fn admin() -> Actor {
    Actor::User {
        id: 1,
        username: ADMIN.to_owned(),
        role: Role::Admin,
    }
}

fn body() -> Value {
    json!({
        "classes": ["person", "car"],
        "score_threshold": 0.4,
        "top_k": 100,
        "nms_iou": 0.5,
        "max_hz": 5.0,
        "roi": null,
        "regions": [],
        "outputs": { "overlay": true, "record": false, "tracking": false }
    })
}

async fn gcs() -> Gcs {
    let agents = Arc::new(Agents::default());
    let vehicles = Vehicles::new();
    for sysid in [1, 2] {
        agents.pair(sysid);
        // In sync with the GCS, so a profile is the only change.
        agents.edit_document(sysid, |document| {
            document["vehicle"]["name"] = json!(format!("drone-{sysid}"));
        });
        vehicles.set(sysid, Armed::Disarmed);
    }
    Gcs::open(TempDir::new().unwrap(), agents, vehicles).await
}

async fn create(gcs: &Gcs, body: Value) -> Value {
    let (status, profile) = gcs
        .call(
            ADMIN,
            "POST",
            "/work-profiles",
            Some(json!({ "name": "Patrol", "body": body, "note": "first" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{profile}");
    profile
}

fn id_of(profile: &Value) -> WorkProfileId {
    WorkProfileId::parse(profile["id"].as_str().unwrap()).unwrap()
}

async fn assign(gcs: &Gcs, sysid: u8, profile: Option<&Value>) -> Option<TargetRevision> {
    let request = AssignRequest {
        profile_id: profile.map(id_of),
        revision: profile.map(|p| u32::try_from(p["revision"].as_u64().unwrap()).unwrap()),
    };
    let (assigned, _) = gcs
        .work_profiles
        .assign(&admin(), Sysid::new(sysid).unwrap(), request)
        .await
        .unwrap();
    assigned.target()
}

/// Waits for the config job a profile apply started and returns its state.
async fn settled(gcs: &Gcs, sysid: u8, job_id: &str) -> String {
    let mut jobs = gcs.configs.subscribe_jobs();
    let jobs = tokio::time::timeout(
        Duration::from_secs(10),
        jobs.wait_for(|jobs| {
            jobs.get(&sysid).is_some_and(|job| {
                job.job_id == job_id && !matches!(job.state, JobState::Sending | JobState::Applying)
            })
        }),
    )
    .await
    .expect("the config job ends")
    .unwrap();
    serde_json::to_value(&jobs[&sysid].state).unwrap()["state"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn profiles_have_typed_bodies_and_revisions() {
    let gcs = gcs().await;
    let (status, refused) = gcs
        .call(
            OPERATOR,
            "POST",
            "/work-profiles",
            Some(json!({ "name": "Patrol", "body": body() })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");

    for (edit, field) in [
        (json!({ "top_k": 0 }), "body.top_k"),
        (json!({ "score_threshold": 1.5 }), "body.score_threshold"),
        (
            json!({ "outputs": { "overlay": true, "record": false, "tracking": true } }),
            "body.outputs.tracking",
        ),
        (
            json!({ "roi": { "x": 0.0, "y": 0.0, "w": 0.5, "h": 0.5 },
                    "regions": [{ "mode": "include", "points": [[0.1, 0.1], [0.9, 0.1], [0.5, 0.9]] }] }),
            "body.regions",
        ),
        (json!({ "classes": [] }), "body.classes"),
    ] {
        let mut bad = body();
        for (key, value) in edit.as_object().unwrap() {
            bad[key] = value.clone();
        }
        let (status, refused) = gcs
            .call(
                ADMIN,
                "POST",
                "/work-profiles",
                Some(json!({ "name": "Bad", "body": bad })),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
        assert_eq!(refused["code"], "invalid_work_profile");
        assert_eq!(refused["params"]["field"], field, "{edit}");
    }

    let profile = create(&gcs, body()).await;
    assert_eq!(profile["revision"], 1);
    let path = format!("/work-profiles/{}", profile["id"].as_str().unwrap());
    let (status, list) = gcs.call(OPERATOR, "GET", "/work-profiles", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["can_edit"], false);
    assert_eq!(list["profiles"][0]["body"], body());

    let update = |body: Value, expected: u32| json!({ "name": "Patrol", "body": body, "expected_revision": expected, "note": "tuned" });
    let (status, same) = gcs.call(ADMIN, "PUT", &path, Some(update(body(), 1))).await;
    assert_eq!(status, StatusCode::OK, "{same}");
    assert_eq!(same["revision"], 1, "an unchanged body makes no revision");

    let mut tuned = body();
    tuned["score_threshold"] = json!(0.6);
    let (status, edited) = gcs
        .call(ADMIN, "PUT", &path, Some(update(tuned.clone(), 1)))
        .await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    assert_eq!(edited["revision"], 2);

    let (status, conflict) = gcs.call(ADMIN, "PUT", &path, Some(update(body(), 1))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
    assert_eq!(conflict["code"], "revision_conflict");
    assert_eq!(conflict["params"], json!({ "expected": 1, "latest": 2 }));

    let (status, history) = gcs
        .call(OPERATOR, "GET", &format!("{path}/revisions"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let revisions: Vec<(u64, f64)> = history["revisions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["revision"].as_u64().unwrap(),
                r["body"]["score_threshold"].as_f64().unwrap(),
            )
        })
        .collect();
    assert_eq!(revisions, [(2, 0.6), (1, 0.4)]);
    assert_eq!(history["revisions"][0]["note"], "tuned");
    assert_eq!(history["revisions"][0]["created_by"], ADMIN);
}

#[tokio::test]
async fn classes_must_come_from_the_model_labels() {
    let gcs = gcs().await;
    gcs.models.0.lock().unwrap().insert(
        "a".repeat(64),
        vec!["person".to_owned(), "truck".to_owned()],
    );
    let draft = |model: &str| json!({ "name": "Patrol", "model_sha256": model, "body": body() });

    let (status, refused) = gcs
        .call(
            ADMIN,
            "POST",
            "/work-profiles",
            Some(draft(&"b".repeat(64))),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["code"], "unknown_model");

    let (status, refused) = gcs
        .call(
            ADMIN,
            "POST",
            "/work-profiles",
            Some(draft(&"a".repeat(64))),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["code"], "unknown_classes");
    assert_eq!(
        refused["params"],
        json!({ "model": "a".repeat(64), "classes": ["car"] })
    );

    let mut every_class = body();
    every_class["classes"] = Value::Null;
    let (status, created) = gcs
        .call(
            ADMIN,
            "POST",
            "/work-profiles",
            Some(json!({ "name": "All", "model_sha256": "a".repeat(64), "body": every_class })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
}

#[tokio::test]
async fn an_assigned_profile_is_not_deleted() {
    let gcs = gcs().await;
    let profile = create(&gcs, body()).await;
    let path = format!("/work-profiles/{}", profile["id"].as_str().unwrap());
    assign(&gcs, 2, Some(&profile)).await;

    let (status, refused) = gcs.call(ADMIN, "DELETE", &path, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["params"]["vehicles"], json!([2]));
    let (_, shown) = gcs.call(OPERATOR, "GET", &path, None).await;
    assert_eq!(shown["assigned"], json!([2]));

    assign(&gcs, 2, None).await;
    let (status, _) = gcs.call(ADMIN, "DELETE", &path, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = gcs.call(OPERATOR, "GET", &path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, list) = gcs.call(OPERATOR, "GET", "/work-profiles", None).await;
    assert_eq!(list["profiles"], json!([]));

    let stale = AssignRequest {
        profile_id: Some(id_of(&profile)),
        revision: Some(1),
    };
    let refused = gcs
        .work_profiles
        .assign(&admin(), Sysid::new(2).unwrap(), stale)
        .await
        .unwrap_err();
    assert_eq!(refused, fleet_config::WorkProfileError::WorkProfileNotFound);
}

#[tokio::test]
async fn b_site_ai_profile_apply() {
    let gcs = gcs().await;
    let profile = create(&gcs, body()).await;
    let one = Sysid::new(1).unwrap();

    // Armed, or armed state unknown: a change confined to `ai.` still goes.
    for armed in [Some(Armed::Armed), None] {
        match armed {
            Some(armed) => gcs.vehicles.set(1, armed),
            None => gcs.vehicles.forget(1),
        }
        assign(&gcs, 1, None).await;
        let cleared = gcs.work_profiles.apply(&admin(), one, None).await.unwrap();
        if let Applied::Pushed { config_job } = cleared {
            settled(&gcs, 1, &config_job).await;
        }
        let target = assign(&gcs, 1, Some(&profile)).await;
        let Applied::Pushed { config_job } = gcs
            .work_profiles
            .apply(&admin(), one, target.as_ref())
            .await
            .unwrap()
        else {
            panic!("the profile is pushed");
        };
        assert_eq!(settled(&gcs, 1, &config_job).await, "applied");
        let document = gcs.agents.document_of(1);
        assert_eq!(document["ai"]["task_profile"]["revision"], 1);
        assert_eq!(
            document["ai"]["task_profile"]["body"]["classes"],
            json!(["person", "car"])
        );
        assert_eq!(
            gcs.work_profiles.running(one).await,
            RunningProfile::Running {
                profile_id: Some(profile["id"].as_str().unwrap().to_owned()),
                revision: 1
            }
        );
    }

    // A change outside `ai.` waiting on the vehicle is not pushed along with the profile.
    gcs.vehicles.set(1, Armed::Armed);
    let mut tuned = body();
    tuned["top_k"] = json!(50);
    let (status, edited) = gcs
        .call(
            ADMIN,
            "PUT",
            &format!("/work-profiles/{}", profile["id"].as_str().unwrap()),
            Some(json!({ "name": "Patrol", "body": tuned, "expected_revision": 1 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    let target = assign(&gcs, 1, Some(&edited)).await;
    gcs.agents.edit_document(1, |document| {
        document["vehicle"]["name"] = json!("renamed-onboard");
    });
    let received = gcs.agents.received(1);
    let refused = gcs
        .work_profiles
        .apply(&admin(), one, target.as_ref())
        .await
        .unwrap_err();
    assert_eq!(
        refused,
        ApplyRefusal::ConfigPending {
            paths: vec!["vehicle.name".to_owned()]
        }
    );
    assert_eq!(
        gcs.agents.received(1),
        received,
        "nothing reached the vehicle"
    );
}

#[tokio::test]
async fn an_agent_must_say_it_takes_profiles() {
    let gcs = gcs().await;
    let mut with_regions = body();
    with_regions["regions"] =
        json!([{ "mode": "exclude", "points": [[0.0, 0.0], [0.2, 0.0], [0.0, 0.2]] }]);
    let profile = create(&gcs, with_regions).await;
    let one = Sysid::new(1).unwrap();
    let target = assign(&gcs, 1, Some(&profile)).await;

    gcs.agents
        .with(1, |agent| agent.capabilities = vec!["ai_task_profile"]);
    assert_eq!(
        gcs.work_profiles
            .apply(&admin(), one, target.as_ref())
            .await,
        Err(ApplyRefusal::AgentTooOld {
            capability: AiCapability::AiTaskRegions
        })
    );
    gcs.agents.with(1, |agent| agent.capabilities = Vec::new());
    assert_eq!(
        gcs.work_profiles
            .apply(&admin(), one, target.as_ref())
            .await,
        Err(ApplyRefusal::AgentTooOld {
            capability: AiCapability::AiTaskProfile
        })
    );
    let (status, preview) = gcs
        .call(ADMIN, "POST", "/vehicles/1/config/preview", Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["warnings"], json!(["ai_task_profile_unsupported"]));
    assert_eq!(
        preview["state"], "in_sync",
        "the profile is left as the vehicle has it"
    );
    assert_eq!(gcs.agents.received(1), 0);
}

#[tokio::test]
async fn an_apply_follows_the_current_assignment_only() {
    let gcs = gcs().await;
    let profile = create(&gcs, body()).await;
    let one = Sysid::new(1).unwrap();
    let old = assign(&gcs, 1, Some(&profile)).await;
    assign(&gcs, 1, None).await;
    assert_eq!(
        gcs.work_profiles.apply(&admin(), one, old.as_ref()).await,
        Err(ApplyRefusal::AssignmentChanged)
    );
    assert_eq!(gcs.agents.received(1), 0);
}

#[test]
fn the_vehicle_report_decides_whether_a_profile_applied() {
    let target = TargetRevision {
        id: WorkProfileId::parse("6f1c2d3e-4b5a-4c6d-8e7f-0a1b2c3d4e5f").unwrap(),
        revision: 3,
    };
    let running = |revision, id: Option<&str>| RunningProfile::Running {
        profile_id: id.map(str::to_owned),
        revision,
    };
    let early = Duration::from_secs(59);
    let late = Duration::from_secs(60);
    for (report, verdict) in [
        (running(3, None), ApplyVerdict::Applied),
        (running(3, Some(target.id.as_str())), ApplyVerdict::Applied),
        (
            running(3, Some("00000000-0000-4000-8000-000000000000")),
            ApplyVerdict::Waiting,
        ),
        (running(2, None), ApplyVerdict::Waiting),
        (RunningProfile::Unknown, ApplyVerdict::Waiting),
        (RunningProfile::NoProfile, ApplyVerdict::Waiting),
    ] {
        assert_eq!(judge(Some(&target), &report, early), verdict, "{report:?}");
    }
    assert_eq!(
        judge(Some(&target), &running(2, None), late),
        ApplyVerdict::NotApplied
    );
    assert_eq!(
        judge(Some(&target), &RunningProfile::Unknown, late),
        ApplyVerdict::NotApplied
    );
    assert_eq!(
        judge(None, &RunningProfile::NoProfile, late),
        ApplyVerdict::Applied
    );
    assert_eq!(
        judge(None, &RunningProfile::Unknown, early),
        ApplyVerdict::Waiting
    );
}
