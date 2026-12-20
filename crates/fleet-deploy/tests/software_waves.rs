//! Inside a wave of a software rollout, one vehicle at a time (G5-29 row O25).

mod ai_support;
mod software_support;

use ai_support::{Seen, yield_once};
use axum::http::StatusCode;
use fleet_deploy::{HaltReason, JobState, RolloutId, RolloutStatus};
use serde_json::{Value, json};
use software_support::{Release, Signer, Submit, Sw, one_by_one, release_file, seen};

fn signer() -> Signer {
    Signer::new(0x0c, "dxsky-release-c")
}

fn rollout_id(started: &Value) -> RolloutId {
    serde_json::from_value(started["rollout_id"].clone())
        .unwrap_or_else(|_| panic!("no rollout id in {started}"))
}

/// Vehicles that only ever take a probe rollout.
const PROBES: std::ops::RangeInclusive<u8> = 50..=59;

struct Waves {
    sw: Sw,
    probe: Release,
    next_probe: std::cell::Cell<u8>,
    _dir: tempfile::TempDir,
}

impl Waves {
    async fn new(targets: &[u8]) -> Waves {
        let dir = tempfile::tempdir().unwrap();
        let sw = Sw::new(dir.path()).await;
        sw.stock(&signer(), &["1.0.0"]).await;
        for id in targets.iter().copied().chain(PROBES) {
            sw.facts.put(seen(id, "0.9.0"));
            sw.world.fleet.set(id, Seen::Disarmed);
            sw.drone.on_submit(id, Submit::Accept("installing"));
        }
        let probe = release_file(dir.path(), "1.1.0", None);
        Waves {
            sw,
            probe,
            next_probe: std::cell::Cell::new(*PROBES.start()),
            _dir: dir,
        }
    }

    async fn start(&self, strategy: Value, targets: &[u8]) -> RolloutId {
        let (status, started) = self
            .sw
            .start_body(json!({
                "kind": "software",
                "version": "1.0.0",
                "targets": targets,
                "strategy": strategy,
            }))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{started}");
        rollout_id(&started)
    }

    /// Returns once a scheduler pass that began after this call has finished. A probe rollout
    /// is claimed only by a pass that read it, so the pass that claims the second probe began
    /// after the pass that claimed the first had looked at every open rollout.
    async fn full_pass(&self) {
        for _ in 0..2 {
            let id = self.next_probe.get();
            self.next_probe.set(id + 1);
            let probe = self.sw.start_direct(one_by_one(), &[id], &self.probe).await;
            self.sw
                .until_job(&probe, id, |job| job.state != JobState::Queued)
                .await;
        }
    }

    async fn installing(&self, rollout: &RolloutId, id: u8) {
        self.sw
            .until_job(rollout, id, |job| {
                job.state == JobState::Running && job.word.as_deref() == Some("installing")
            })
            .await;
    }

    /// While `id` installs, a full scheduler pass sends nothing to `waiting`.
    async fn only_one_sent(&self, rollout: &RolloutId, id: u8, waiting: &[u8]) {
        self.installing(rollout, id).await;
        self.full_pass().await;
        for &other in waiting {
            let job = self.sw.world.job_of(rollout, other).await;
            assert_eq!(
                job.state,
                JobState::Queued,
                "vehicle {other} is sent while vehicle {id} still installs: {job:?}"
            );
            assert!(
                self.sw.drone.submits(other).is_empty(),
                "vehicle {other} got a submit while vehicle {id} still installs"
            );
        }
    }

    async fn committed(&self, rollout: &RolloutId, id: u8) {
        self.sw.drone.set_state(id, "committed");
        let job = self.sw.until_ended(rollout, id).await;
        assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    }

    /// `id` fails installing; the rollout halts and `rest` never hear from the GCS.
    async fn failure_halts(&self, rollout: &RolloutId, id: u8, rest: &[u8]) {
        self.sw.drone.end(id, "failed", Some("install_failed"), "");
        let job = self.sw.until_ended(rollout, id).await;
        assert_eq!(job.state, JobState::Failed, "{job:?}");
        while self.sw.world.view(rollout).await.status == RolloutStatus::Running {
            yield_once().await;
        }
        assert_eq!(
            self.sw.world.view(rollout).await.status,
            RolloutStatus::Halted {
                reason: HaltReason::FailureCap
            }
        );
        self.full_pass().await;
        for &other in rest {
            let job = self.sw.world.job_of(rollout, other).await;
            assert_eq!(job.state, JobState::Queued, "{job:?}");
            assert!(
                self.sw.drone.calls_to(other).is_empty(),
                "the first failure stops vehicle {other}"
            );
        }
    }
}

#[tokio::test]
async fn manual_batch_sends_one_vehicle_at_a_time() {
    let waves = Waves::new(&[1, 2, 3]).await;
    let rollout = waves
        .start(
            json!({ "strategy": "manual_batches", "batch_size": 3 }),
            &[1, 2, 3],
        )
        .await;

    waves.only_one_sent(&rollout, 1, &[2, 3]).await;
    waves.committed(&rollout, 1).await;
    waves.only_one_sent(&rollout, 2, &[3]).await;
    waves.failure_halts(&rollout, 2, &[3]).await;
    ai_support::assert_no_task_panicked();
}

#[tokio::test]
async fn canary_remainder_sends_one_vehicle_at_a_time() {
    let waves = Waves::new(&[1, 2, 3, 4]).await;
    let rollout = waves
        .start(
            json!({ "strategy": "canary", "size": 1, "hold_s": 0 }),
            &[1, 2, 3, 4],
        )
        .await;

    waves.only_one_sent(&rollout, 1, &[2, 3, 4]).await;
    waves.committed(&rollout, 1).await;
    waves.only_one_sent(&rollout, 2, &[3, 4]).await;
    waves.committed(&rollout, 2).await;
    waves.only_one_sent(&rollout, 3, &[4]).await;
    waves.failure_halts(&rollout, 3, &[4]).await;
    ai_support::assert_no_task_panicked();
}
