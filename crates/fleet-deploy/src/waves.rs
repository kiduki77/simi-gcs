//! When a rollout releases its next wave or halts, and how it stands. Pure
//! functions over a rollout and its jobs. Each vehicle counts by its current attempt: a job a
//! retry replaced says nothing about the rollout any more.

use std::collections::HashSet;

use crate::model::{
    CancelResult, HaltReason, Job, JobId, JobState, Rollout, RolloutStatus, Strategy,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaveDecision {
    Wait,
    Release(u32),
    Halt(HaltReason),
}

/// The jobs no retry replaced, in the order given: each vehicle's current attempt.
pub fn current(jobs: &[Job]) -> Vec<&Job> {
    let replaced: HashSet<&JobId> = jobs
        .iter()
        .filter_map(|job| job.retry_of.as_ref())
        .collect();
    jobs.iter()
        .filter(|job| !replaced.contains(&job.id))
        .collect()
}

pub fn failures(jobs: &[Job]) -> u32 {
    failed(&current(jobs))
}

fn failed(jobs: &[&Job]) -> u32 {
    let failed = jobs.iter().filter(|job| job.state.is_failure()).count();
    u32::try_from(failed).unwrap_or(u32::MAX)
}

fn over_cap(rollout: &Rollout, jobs: &[&Job]) -> bool {
    failed(jobs).saturating_sub(rollout.failures_acknowledged) > rollout.policy.max_failures
}

/// The next wave once every released job has ended, if any job waits in a
/// later one.
fn next_wave(rollout: &Rollout, jobs: &[&Job]) -> Option<u32> {
    let released_done = jobs
        .iter()
        .filter(|job| job.wave <= rollout.released_wave)
        .all(|job| job.state.is_terminal());
    if !released_done {
        return None;
    }
    jobs.iter()
        .filter(|job| job.state == JobState::Queued && job.wave > rollout.released_wave)
        .map(|job| job.wave)
        .min()
}

fn in_canary_wave(rollout: &Rollout) -> bool {
    matches!(rollout.policy.strategy, Strategy::Canary { .. }) && rollout.released_wave == 0
}

/// Every canary ended and one of them did not succeed.
fn canary_failed(rollout: &Rollout, jobs: &[&Job]) -> bool {
    let mut canaries = jobs.iter().filter(|job| job.wave == 0);
    in_canary_wave(rollout)
        && canaries.clone().all(|job| job.state.is_terminal())
        && canaries.any(|job| job.state != JobState::Succeeded)
}

/// A canary wave holds the rest until all of it succeeded and `hold_s`
/// passed since the last canary finished.
fn canary_open(rollout: &Rollout, jobs: &[&Job], now: i64) -> bool {
    let Strategy::Canary { hold_s, .. } = rollout.policy.strategy else {
        return true;
    };
    if !in_canary_wave(rollout) {
        return true;
    }
    let canaries: Vec<&&Job> = jobs.iter().filter(|job| job.wave == 0).collect();
    if canaries.iter().any(|job| job.state != JobState::Succeeded) {
        return false;
    }
    let last = canaries.iter().filter_map(|job| job.finished_at).max();
    last.is_some_and(|last| now >= last.saturating_add(i64::from(hold_s) * 1000))
}

pub fn decide(rollout: &Rollout, jobs: &[Job], now: i64) -> WaveDecision {
    let jobs = &current(jobs);
    if rollout.halted.is_some()
        || rollout.stopped()
        || !jobs.iter().any(|job| job.state == JobState::Queued)
    {
        return WaveDecision::Wait;
    }
    if over_cap(rollout, jobs) {
        return WaveDecision::Halt(HaltReason::FailureCap);
    }
    if canary_failed(rollout, jobs) {
        return WaveDecision::Halt(HaltReason::CanaryFailed);
    }
    match next_wave(rollout, jobs) {
        Some(wave)
            if rollout.policy.strategy.advances_itself() && canary_open(rollout, jobs, now) =>
        {
            WaveDecision::Release(wave)
        }
        _ => WaveDecision::Wait,
    }
}

/// The wave an admin's resume releases, if the released ones have ended.
pub fn resume_wave(rollout: &Rollout, jobs: &[Job]) -> Option<u32> {
    next_wave(rollout, &current(jobs))
}

/// The first that holds of: finished or canceled, canceling, paused, halted, scheduled,
/// awaiting resume, running.
pub fn status(rollout: &Rollout, jobs: &[Job], now: i64) -> RolloutStatus {
    let jobs = &current(jobs);
    let ended = jobs.iter().all(|job| job.state.is_terminal());
    if rollout.canceled_at.is_some() {
        let answered = jobs
            .iter()
            .all(|job| job.cancel != Some(CancelResult::Pending));
        return if ended && answered {
            RolloutStatus::Canceled
        } else {
            RolloutStatus::Canceling
        };
    }
    if ended {
        return RolloutStatus::Finished;
    }
    if rollout.paused_at.is_some() {
        return RolloutStatus::Paused;
    }
    if let Some((_, reason)) = rollout.halted {
        return RolloutStatus::Halted { reason };
    }
    if rollout.policy.scheduled_at.is_some_and(|at| at > now) {
        return RolloutStatus::Scheduled;
    }
    if !rollout.policy.strategy.advances_itself() && next_wave(rollout, jobs).is_some() {
        return RolloutStatus::AwaitingResume;
    }
    RolloutStatus::Running
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use ops_api::Sysid;
    use serde_json::Value;

    use super::*;
    use crate::model::{JobId, RolloutId, RolloutPolicy, TransferTarget};

    fn rollout(strategy: Strategy, max_failures: u32) -> Rollout {
        Rollout {
            id: RolloutId::random(),
            kind: "fake".into(),
            policy: RolloutPolicy {
                strategy,
                max_concurrent: NonZeroU32::new(4).unwrap(),
                max_failures,
                scheduled_at: None,
            },
            released_wave: 0,
            failures_acknowledged: 0,
            halted: None,
            paused_at: None,
            canceled_at: None,
            created_by: "user:admin".into(),
            created_at: 0,
        }
    }

    fn jobs(rollout: &Rollout, states: &[JobState]) -> Vec<Job> {
        let waves = rollout.policy.strategy.waves(states.len());
        states
            .iter()
            .zip(waves)
            .enumerate()
            .map(|(index, (&state, wave))| Job {
                id: JobId::random(),
                rollout: rollout.id.clone(),
                kind: "fake".into(),
                sysid: Sysid::new(u8::try_from(index + 1).unwrap()).unwrap(),
                wave,
                transfer: TransferTarget::Real,
                payload: Value::Null,
                artifacts: Vec::new(),
                base_url: None,
                state,
                hold: None,
                activation_hold: None,
                holds_slot: false,
                word: None,
                reason: None,
                detail: String::new(),
                cancel: None,
                abandon_note: None,
                retry_of: None,
                staged: false,
                activate_requested_at: None,
                created_at: 0,
                updated_at: 0,
                finished_at: state.is_terminal().then_some(1_000),
            })
            .collect()
    }

    #[test]
    fn strategies_split_waves() {
        let two = NonZeroU32::new(2).unwrap();
        assert_eq!(Strategy::AllAtOnce.waves(3), [0, 0, 0]);
        assert_eq!(Strategy::OneByOne.waves(3), [0, 1, 2]);
        assert_eq!(
            Strategy::ManualBatches { batch_size: two }.waves(5),
            [0, 0, 1, 1, 2]
        );
        assert_eq!(
            Strategy::Canary {
                size: two,
                hold_s: 0
            }
            .waves(4),
            [0, 0, 1, 1]
        );
    }

    #[test]
    fn one_failure_over_the_cap_halts_and_one_under_does_not() {
        use JobState::{Failed, Queued, Succeeded};
        let strict = rollout(Strategy::OneByOne, 0);
        let one_failed = jobs(&strict, &[Failed, Queued, Queued]);
        assert_eq!(
            decide(&strict, &one_failed, 0),
            WaveDecision::Halt(HaltReason::FailureCap)
        );

        let tolerant = rollout(Strategy::OneByOne, 1);
        assert_eq!(decide(&tolerant, &one_failed, 0), WaveDecision::Release(1));

        let mut acknowledged = rollout(Strategy::OneByOne, 0);
        acknowledged.failures_acknowledged = 1;
        assert_eq!(
            decide(&acknowledged, &one_failed, 0),
            WaveDecision::Release(1)
        );

        let fine = jobs(&strict, &[Succeeded, Queued, Queued]);
        assert_eq!(decide(&strict, &fine, 0), WaveDecision::Release(1));
    }

    #[test]
    fn a_wave_waits_for_every_released_job_to_end() {
        let rollout = rollout(Strategy::OneByOne, 0);
        let running = jobs(&rollout, &[JobState::Running, JobState::Queued]);
        assert_eq!(decide(&rollout, &running, 0), WaveDecision::Wait);
    }

    #[test]
    fn canaries_hold_the_rest_for_the_hold_time() {
        use JobState::{Failed, Queued, Succeeded};
        let size = NonZeroU32::new(1).unwrap();
        let rollout = rollout(Strategy::Canary { size, hold_s: 60 }, 5);
        let done = jobs(&rollout, &[Succeeded, Queued]);
        assert_eq!(decide(&rollout, &done, 1_000 + 59_999), WaveDecision::Wait);
        assert_eq!(
            decide(&rollout, &done, 1_000 + 60_000),
            WaveDecision::Release(1)
        );
        let failed = jobs(&rollout, &[Failed, Queued]);
        assert_eq!(
            decide(&rollout, &failed, i64::MAX),
            WaveDecision::Halt(HaltReason::CanaryFailed),
            "a failed canary within the cap still stops the rest"
        );
        let mut resumed = rollout.clone();
        resumed.released_wave = resume_wave(&rollout, &failed).unwrap();
        assert_eq!(decide(&resumed, &failed, i64::MAX), WaveDecision::Wait);
    }

    #[test]
    fn manual_batches_wait_for_a_resume() {
        let batch_size = NonZeroU32::new(1).unwrap();
        let rollout = rollout(Strategy::ManualBatches { batch_size }, 0);
        let first_done = jobs(&rollout, &[JobState::Succeeded, JobState::Queued]);
        assert_eq!(decide(&rollout, &first_done, 0), WaveDecision::Wait);
        assert_eq!(
            status(&rollout, &first_done, 0),
            RolloutStatus::AwaitingResume
        );
        assert_eq!(resume_wave(&rollout, &first_done), Some(1));
    }
}
