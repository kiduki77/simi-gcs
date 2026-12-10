//! Profile fan-out (spec FLT-20, appendix B `ProfileFanOut`): one site or RTK profile pushed to
//! every vehicle that uses it, as a run. Each step is the vehicle's own config push (FLT-21),
//! with the preview's token, so a vehicle whose document changed since the preview fails its
//! step with `preview_stale` instead of taking a document nobody saw.
//!
//! The guard runs on every vehicle in the preview and again right before its push. A vehicle the
//! GCS cannot see as disarmed now, armed state unknown included, is left out of the preview and
//! fails its step; the old GCS let such a vehicle through.

use std::time::Duration;

use ops_api::{GuardDecision, GuardScope, GuardSite, Sysid, SysidSet};
use simi_http::Actor;

use crate::desired::NoDesired;
use crate::error::{ConfigPushError, RunError};
use crate::job::{JobState, NotApplied, UnknownReason};
use crate::push::{AiSource, ConfigState, GuardReason, PushRequest};
use crate::run::{Exclusion, Planned, StepOutcome, Target, Verdict};
use crate::{ProfileError, Profiles, RtkProfileId, SiteProfileId, VehicleConfigs};

/// How long a step waits for its config job past the push's own limit.
const JOB_WAIT_MARGIN: Duration = Duration::from_secs(60);

/// The vehicles a profile push covers.
#[derive(Debug, Clone, Copy)]
pub(crate) enum PushTarget<'a> {
    Site(&'a SiteProfileId),
    Rtk(&'a RtkProfileId),
}

pub(crate) struct FanOut {
    configs: VehicleConfigs,
    profiles: Profiles,
}

impl FanOut {
    pub(crate) fn new(configs: VehicleConfigs, profiles: Profiles) -> FanOut {
        FanOut { configs, profiles }
    }

    /// Every vehicle using the profile, by sysid, with the config token of each included one.
    pub(crate) async fn survey(
        &self,
        target: PushTarget<'_>,
    ) -> Result<Vec<(Target, Option<String>)>, RunError> {
        let mut sysids = self.vehicles(target).await?;
        sysids.sort_unstable();
        sysids.dedup();
        let mut surveyed = Vec::with_capacity(sysids.len());
        for sysid in sysids.into_iter().filter_map(Sysid::new) {
            surveyed.push(self.target(sysid).await?);
        }
        Ok(surveyed)
    }

    async fn vehicles(&self, target: PushTarget<'_>) -> Result<Vec<u8>, RunError> {
        match target {
            PushTarget::Site(site_profile) => {
                Ok(self.profiles.site_profile(site_profile).await?.vehicles)
            }
            PushTarget::Rtk(rtk_profile) => {
                self.profiles.rtk_profile(rtk_profile).await?;
                Ok(self
                    .profiles
                    .site_profiles()
                    .await?
                    .into_iter()
                    .filter(|site| site.rtk_profile.as_ref() == Some(rtk_profile))
                    .flat_map(|site| site.vehicles)
                    .collect())
            }
        }
    }

    async fn target(&self, sysid: Sysid) -> Result<(Target, Option<String>), RunError> {
        let name = self.configs.vehicle_name(sysid).await;
        let excluded = |reason, changed| {
            Ok((
                Target {
                    sysid: sysid.get(),
                    name: name.clone(),
                    verdict: Verdict::Excluded { reason },
                    changed,
                    delivery: None,
                    needs_plaintext_ack: false,
                    link_change_may_disconnect: false,
                },
                None,
            ))
        };
        if let Some(reason) = self.blocked(sysid) {
            return excluded(guard_exclusion(reason), Vec::new());
        }
        if self.configs.pushing(sysid) {
            return excluded(Exclusion::PushInFlight, Vec::new());
        }
        let candidate = match self.configs.candidate(sysid, AiSource::Assigned).await {
            Ok(candidate) => candidate,
            Err(ConfigPushError::DeviceNotPaired) => {
                return excluded(Exclusion::DeviceNotPaired, Vec::new());
            }
            Err(ConfigPushError::AgentUnreachable | ConfigPushError::AgentInvalidResponse) => {
                return excluded(Exclusion::AgentUnreachable, Vec::new());
            }
            Err(error) => {
                tracing::error!(%error, sysid = sysid.get(), "fan-out preview failed");
                return Err(RunError::Internal);
            }
        };
        let reason = match &candidate.state {
            ConfigState::NeverPushed | ConfigState::Drifted => None,
            ConfigState::Pending => Some(Exclusion::PushInFlight),
            ConfigState::InSync => Some(Exclusion::InSync),
            ConfigState::PushDisabled => Some(Exclusion::PushDisabled),
            ConfigState::LocalSetupRequired { .. } => Some(Exclusion::LocalSetupRequired),
            ConfigState::DigestMismatch { .. } => Some(Exclusion::DigestMismatch),
            ConfigState::NoDesired(NoDesired::DesiredInvalid { .. }) => {
                Some(Exclusion::DesiredInvalid)
            }
            ConfigState::NoDesired(NoDesired::ContainerUnsupported { .. }) => {
                Some(Exclusion::ContainerUnsupported)
            }
            ConfigState::SecretMissing { .. } => Some(Exclusion::SecretMissing),
        };
        match (reason, candidate.token) {
            (None, Some(token)) => Ok((
                Target {
                    sysid: sysid.get(),
                    name,
                    verdict: Verdict::Included,
                    changed: candidate.changed,
                    delivery: None,
                    needs_plaintext_ack: false,
                    link_change_may_disconnect: false,
                },
                Some(token),
            )),
            (reason, _) => excluded(
                reason.unwrap_or(Exclusion::DesiredInvalid),
                candidate.changed,
            ),
        }
    }

    pub(crate) async fn vehicle_name(&self, sysid: Sysid) -> Option<String> {
        self.configs.vehicle_name(sysid).await
    }

    /// Pushes the previewed document to one vehicle and waits for the job to end.
    pub(crate) async fn step(
        &self,
        actor: &Actor,
        planned: &Planned,
    ) -> (StepOutcome, Option<String>) {
        if let Some(reason) = self.blocked(planned.sysid) {
            return (failed(&format!("vehicle_{}", reason_code(reason))), None);
        }
        push_and_wait(&self.configs, actor, planned.sysid, planned.token.clone()).await
    }

    /// Appendix B `ProfileFanOut` for one vehicle.
    fn blocked(&self, sysid: Sysid) -> Option<GuardReason> {
        let scope = GuardScope::Vehicles(SysidSet::one(sysid));
        match self.configs.guard().check(GuardSite::ProfileFanOut, &scope) {
            GuardDecision::Clear => None,
            GuardDecision::Blocked(blockers) => blockers.first().map(|b| b.reason.into()),
        }
    }
}

/// Pushes the document `token` names to the vehicle and waits for the job to end.
pub(crate) async fn push_and_wait(
    configs: &VehicleConfigs,
    actor: &Actor,
    sysid: Sysid,
    token: String,
) -> (StepOutcome, Option<String>) {
    let mut jobs = configs.subscribe_jobs();
    let request = PushRequest {
        token,
        dry_run: false,
        link: None,
        confirm_link_change: false,
    };
    let job = match configs.push(actor, sysid, request).await {
        Ok(job) => job,
        Err(error) => return (failed(simi_http::DomainError::code(&error)), None),
    };
    let limit = configs.job_limit() + JOB_WAIT_MARGIN;
    let ended = tokio::time::timeout(
        limit,
        jobs.wait_for(|jobs| {
            jobs.get(&job.sysid)
                .is_some_and(|latest| latest.job_id == job.job_id && latest.state.finished())
        }),
    )
    .await;
    let state = match ended {
        Ok(Ok(jobs)) => jobs
            .get(&job.sysid)
            .map_or(JobState::Sending, |job| job.state.clone()),
        _ => {
            return (
                StepOutcome::Unknown {
                    code: "job_timeout".to_owned(),
                },
                Some(job.job_id),
            );
        }
    };
    (job_outcome(&state), Some(job.job_id))
}

pub(crate) fn guard_exclusion(reason: GuardReason) -> Exclusion {
    match reason {
        GuardReason::Armed => Exclusion::Armed,
        GuardReason::ArmedUnknown => Exclusion::ArmedUnknown,
        GuardReason::Stale => Exclusion::Stale,
        GuardReason::LinkLost => Exclusion::LinkLost,
    }
}

pub(crate) fn reason_code(reason: GuardReason) -> &'static str {
    match reason {
        GuardReason::Armed => "armed",
        GuardReason::ArmedUnknown => "armed_unknown",
        GuardReason::Stale => "stale",
        GuardReason::LinkLost => "link_lost",
    }
}

fn failed(code: &str) -> StepOutcome {
    StepOutcome::Failed {
        code: code.to_owned(),
    }
}

fn job_outcome(state: &JobState) -> StepOutcome {
    match state {
        JobState::Applied { .. } => StepOutcome::Succeeded,
        JobState::NotApplied { reason } => failed(match reason {
            NotApplied::VehicleArmed { .. } => "vehicle_armed",
            NotApplied::NotSent => "not_sent",
            NotApplied::NotReceived => "not_received",
            NotApplied::Refused { .. } => "agent_refused",
            NotApplied::Failed { .. } => "agent_failed",
        }),
        JobState::Unknown { reason } => StepOutcome::Unknown {
            code: match reason {
                UnknownReason::AgentUnreachable => "agent_unreachable",
                UnknownReason::Timeout => "job_timeout",
                UnknownReason::DigestDisagrees => "digest_disagrees",
                UnknownReason::DryRunMismatch => "dry_run_mismatch",
                UnknownReason::RecordLost => "record_lost",
                UnknownReason::ChangedAfterFailure => "changed_after_failure",
            }
            .to_owned(),
        },
        JobState::Sending | JobState::Applying | JobState::Rehearsed => StepOutcome::Unknown {
            code: "job_timeout".to_owned(),
        },
    }
}

impl From<ProfileError> for RunError {
    fn from(error: ProfileError) -> Self {
        match error {
            ProfileError::SiteProfileNotFound => RunError::SiteProfileNotFound,
            ProfileError::RtkProfileNotFound => RunError::RtkProfileNotFound,
            other => {
                tracing::error!(error = %other, "profiles failed during a run");
                RunError::Internal
            }
        }
    }
}
