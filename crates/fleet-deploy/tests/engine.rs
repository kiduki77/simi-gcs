mod support;

use std::num::NonZeroU32;

use fleet_deploy::{
    HaltReason, HoldReason, JobState, NewRollout, RolloutPolicy, RolloutStatus, StartError,
    Strategy, Target, TransferRoute, TransferTarget,
};
use ops_api::Armed;
use serde_json::json;
use support::{Behavior, World, contains, read_all, sysid};

fn policy(strategy: Strategy, max_failures: u32) -> RolloutPolicy {
    RolloutPolicy {
        strategy,
        max_concurrent: NonZeroU32::new(4).unwrap(),
        max_failures,
        scheduled_at: None,
    }
}

fn target(id: u8, artifacts: Vec<fleet_deploy::Artifact>) -> Target {
    Target {
        sysid: sysid(id),
        transfer: TransferTarget::Real,
        payload: json!({ "vehicle": id }),
        artifacts,
    }
}

fn rollout(policy: RolloutPolicy, targets: Vec<Target>) -> NewRollout {
    NewRollout {
        kind: "fake".into(),
        policy,
        targets,
        created_by: "user:admin".into(),
    }
}

#[tokio::test]
async fn a_fake_kind_drives_a_job_to_the_end_through_the_listener() {
    let world = World::new(&[7]).await;
    let file = world.artifact(
        TransferRoute::SoftwareBundle,
        "bundle",
        b"new drone software",
    );
    let id = world
        .engine
        .start(rollout(
            policy(Strategy::AllAtOnce, 0),
            vec![target(7, vec![file.clone()])],
        ))
        .await
        .unwrap();

    let view = world.finished(&id).await;
    let job = &view.jobs[0];
    assert_eq!(job.state, JobState::Succeeded);
    assert_eq!(job.word.as_deref(), Some("committed"));
    assert_eq!(
        world.kind.downloaded.lock().unwrap()[&(7, "bundle".to_owned())],
        b"new drone software"
    );
    let sent = world.kind.sent.lock().unwrap()[0].clone();
    assert_eq!(sent.base_url.as_deref(), Some(world.base_url.as_str()));

    let again = support::download(
        &world.pin,
        &world.base_url,
        &file.url_path(),
        sent.ticket.as_deref().unwrap(),
        &[],
    )
    .await
    .unwrap();
    assert_eq!(
        again.status, 401,
        "a finished job's ticket downloads nothing"
    );
}

#[tokio::test]
async fn failure_cap_halts_rollout() {
    let world = World::new(&[1, 2, 3]).await;
    world.kind.behave(1, Behavior::Fail);
    let targets = (1..=3).map(|id| target(id, Vec::new())).collect();
    let id = world
        .engine
        .start(rollout(policy(Strategy::OneByOne, 0), targets))
        .await
        .unwrap();

    let view = world
        .until(&id, |view| {
            matches!(view.status, RolloutStatus::Halted { .. })
        })
        .await;
    assert_eq!(
        view.status,
        RolloutStatus::Halted {
            reason: HaltReason::FailureCap
        }
    );
    let states: Vec<_> = view.jobs.iter().map(|job| job.state).collect();
    assert_eq!(
        states,
        [JobState::Failed, JobState::Queued, JobState::Queued]
    );
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        world.kind.sent_to(),
        [1],
        "a halted rollout sends nothing more"
    );

    world.engine.resume(&id).await.unwrap();
    let view = world.finished(&id).await;
    let states: Vec<_> = view.jobs.iter().map(|job| job.state).collect();
    assert_eq!(
        states,
        [JobState::Failed, JobState::Succeeded, JobState::Succeeded]
    );
}

#[tokio::test]
async fn a_failure_within_the_cap_lets_the_rollout_go_on() {
    let world = World::new(&[1, 2]).await;
    world.kind.behave(1, Behavior::Fail);
    let targets = (1..=2).map(|id| target(id, Vec::new())).collect();
    let id = world
        .engine
        .start(rollout(policy(Strategy::OneByOne, 1), targets))
        .await
        .unwrap();
    let view = world.finished(&id).await;
    assert_eq!(view.jobs[1].state, JobState::Succeeded);
}

#[tokio::test]
async fn ticket_secret_never_stored() {
    let world = World::new(&[5]).await;
    world.kind.behave(5, Behavior::Hang);
    let file = world.artifact(TransferRoute::AiBlob, "blob", b"model bytes");
    let id = world
        .engine
        .start(rollout(
            policy(Strategy::AllAtOnce, 0),
            vec![target(5, vec![file])],
        ))
        .await
        .unwrap();
    world
        .until(&id, |view| view.jobs[0].state == JobState::Running)
        .await;
    let ticket = world.kind.sent.lock().unwrap()[0].ticket.clone().unwrap();

    let stored: Vec<String> = world
        .store
        .read(|conn| {
            let mut statement = conn.prepare("SELECT sha256 FROM tickets")?;
            let rows = statement
                .query_map([], |row| row.get(0))?
                .collect::<Result<Vec<String>, _>>()?;
            Ok::<_, simi_store::StoreError>(rows)
        })
        .await
        .unwrap();
    let parsed = simi_wire::ai::Ticket::try_from(ticket.clone()).unwrap();
    assert_eq!(stored, [fleet_deploy::ticket_stored_form(&parsed)]);
    let bytes = read_all(&world.db_files());
    assert!(!bytes.is_empty());
    assert!(
        !contains(&bytes, ticket.as_bytes()),
        "the ticket itself is in gcs.db"
    );
}

#[tokio::test]
async fn an_armed_or_unknown_vehicle_is_held_and_sent_once_safe() {
    let world = World::new(&[]).await;
    world.vehicles.set(4, Armed::Armed);
    let id = world
        .engine
        .start(rollout(
            policy(Strategy::AllAtOnce, 0),
            vec![target(4, Vec::new()), target(9, Vec::new())],
        ))
        .await
        .unwrap();
    let view = world
        .until(&id, |view| view.jobs.iter().all(|job| job.hold.is_some()))
        .await;
    assert_eq!(view.jobs[0].hold, Some(HoldReason::Armed));
    assert_eq!(
        view.jobs[1].hold,
        Some(HoldReason::ArmedUnknown),
        "unknown is never a pass"
    );
    assert!(world.kind.sent_to().is_empty());

    world.vehicles.set(4, Armed::Disarmed);
    world.vehicles.set(9, Armed::Disarmed);
    let view = world.finished(&id).await;
    assert!(view.jobs.iter().all(|job| job.state == JobState::Succeeded));
}

#[tokio::test]
async fn a_vehicle_runs_one_unfinished_job_and_a_rollout_names_it_once() {
    let world = World::new(&[2]).await;
    world.kind.behave(2, Behavior::Hang);
    assert_eq!(world.engine.busy(sysid(2)).await, Ok(false));
    world
        .engine
        .start(rollout(
            policy(Strategy::AllAtOnce, 0),
            vec![target(2, Vec::new())],
        ))
        .await
        .unwrap();
    let busy = world
        .engine
        .start(rollout(
            policy(Strategy::AllAtOnce, 0),
            vec![target(2, Vec::new())],
        ))
        .await;
    assert_eq!(busy, Err(StartError::VehicleBusy(vec![sysid(2)])));
    assert_eq!(world.engine.busy(sysid(2)).await, Ok(true));
    assert_eq!(world.engine.busy(sysid(3)).await, Ok(false));
    let twice = world
        .engine
        .start(rollout(
            policy(Strategy::AllAtOnce, 0),
            vec![target(3, Vec::new()), target(3, Vec::new())],
        ))
        .await;
    assert_eq!(twice, Err(StartError::DuplicateVehicle(sysid(3))));
}

#[tokio::test]
async fn a_file_that_does_not_match_its_sha256_starts_nothing() {
    let world = World::new(&[1]).await;
    let mut file = world.artifact(TransferRoute::AiBlob, "blob", b"model bytes");
    std::fs::write(&file.path, b"model bytez").unwrap();
    let refused = world
        .engine
        .start(rollout(
            policy(Strategy::AllAtOnce, 0),
            vec![target(1, vec![file.clone()])],
        ))
        .await;
    assert!(matches!(refused, Err(StartError::Artifact { .. })));
    file.path = world.dir.path().join("missing");
    let missing = world
        .engine
        .start(rollout(
            policy(Strategy::AllAtOnce, 0),
            vec![target(1, vec![file])],
        ))
        .await;
    assert!(matches!(missing, Err(StartError::Artifact { .. })));
}

#[tokio::test]
async fn max_concurrent_caps_the_jobs_downloading_at_once() {
    let world = World::new(&[1, 2, 3]).await;
    for id in 1..=3 {
        world.kind.behave(id, Behavior::Hang);
    }
    let mut capped = policy(Strategy::AllAtOnce, 0);
    capped.max_concurrent = NonZeroU32::new(2).unwrap();
    let targets = (1..=3).map(|id| target(id, Vec::new())).collect();
    let id = world.engine.start(rollout(capped, targets)).await.unwrap();
    let view = world
        .until(&id, |view| {
            view.jobs
                .iter()
                .filter(|job| job.state == JobState::Running)
                .count()
                == 2
        })
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(world.kind.sent_to().len(), 2);
    assert_eq!(view.jobs[2].state, JobState::Queued);
}

#[tokio::test]
async fn a_lost_reply_to_a_send_does_not_fail_the_job() {
    let world = World::new(&[6]).await;
    world.kind.behave(6, Behavior::LoseReply);
    let file = world.artifact(TransferRoute::AiBlob, "blob", b"model bytes");
    let id = world
        .engine
        .start(rollout(
            policy(Strategy::AllAtOnce, 0),
            vec![target(6, vec![file])],
        ))
        .await
        .unwrap();
    let view = world.finished(&id).await;
    assert_eq!(view.jobs[0].state, JobState::Succeeded);
    assert_eq!(
        world.kind.sent_to(),
        [6],
        "watching settled it without a resend"
    );
    assert!(
        world
            .kind
            .downloaded
            .lock()
            .unwrap()
            .contains_key(&(6, "blob".to_owned()))
    );
}
