//! Companion provisioning as a run of one vehicle (spec FLT-26, appendix B
//! `CompanionProvisioning`). The preview asks the agent for a dry run and leaves the vehicle out
//! when appendix B refuses it, when the agent does not offer what the order names, or when the
//! agent cannot be asked. The step asks the agent to run the order as a job and follows the job
//! until it ends. The words of the order are the agent's own: the GCS checks them against what
//! the agent offers before it asks. The one place the GCS reads them itself is the link warning,
//! where it names the one service it knows leaves the link alone (`ntrip`). An unknown word
//! therefore counts as one that may cut the link, so a new agent capability errs toward a
//! reconfirm rather than toward a silent disconnect.

use std::collections::BTreeMap;
use std::time::Duration;

use ops_api::{ArmedGuard, GuardDecision, GuardScope, GuardSite, Sysid, SysidSet};
use serde::{Deserialize, Serialize};
use simi_http::BoxFuture;
use utoipa::ToSchema;

use crate::push::{GuardReason, random_hex};
use crate::run::{Exclusion, Planned, StepOutcome, Target, Verdict};

/// What a provisioning run asks one companion for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ProvisioningOrder {
    /// A profile capability the agent offers (`wifi_profile`, `lte_apn`, `vpn`) to the
    /// reference of one of its profiles. References name profiles; secrets stay on the vehicle.
    #[serde(default)]
    pub profile_refs: BTreeMap<String, String>,
    /// Services the agent offers to restart (`link`, `ntrip`).
    #[serde(default)]
    pub services: Vec<String>,
}

impl ProvisioningOrder {
    /// Any profile brings its connection up with `nmcli connection up`, which can move the route
    /// the GCS link uses, and any restart but `ntrip` may drop the MAVLink link.
    fn may_disconnect(&self) -> bool {
        !self.profile_refs.is_empty() || self.services.iter().any(|s| s != "ntrip")
    }
}

/// Why the agent did not do what was asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProvisioningFailure {
    DeviceNotPaired,
    /// No connection, or no answer in time.
    Unreachable,
    /// The answer did not prove the paired key: a forged or unsigned response.
    Unverified,
    /// The answer was over the size limit, so it was never read or checked against the key.
    AnswerTooLarge,
    /// The agent refused the order with this code.
    Refused {
        code: String,
    },
    /// The agent does not offer this capability or profile reference.
    CapabilityMissing {
        capability: String,
    },
    /// The answer does not read as the agent's.
    Unreadable,
}

impl ProvisioningFailure {
    fn code(&self) -> &str {
        match self {
            Self::DeviceNotPaired => "device_not_paired",
            Self::Unreachable => "companion_unreachable",
            Self::Unverified => "companion_unverified",
            Self::AnswerTooLarge => "companion_answer_too_large",
            Self::Refused { code } => code,
            Self::CapabilityMissing { .. } => "capability_missing",
            Self::Unreadable => "companion_unreadable",
        }
    }

    /// The answer to a start says nothing of whether the agent took the request.
    fn may_have_started(&self) -> bool {
        matches!(
            self,
            Self::Unreachable | Self::Unreadable | Self::Unverified | Self::AnswerTooLarge
        )
    }

    /// An answer the GCS could not check against the paired key.
    fn unproven(&self) -> bool {
        matches!(self, Self::Unverified | Self::AnswerTooLarge)
    }

    fn exclusion(&self) -> Exclusion {
        match self {
            Self::DeviceNotPaired => Exclusion::DeviceNotPaired,
            Self::Unreachable | Self::Unreadable => Exclusion::AgentUnreachable,
            Self::Unverified | Self::AnswerTooLarge => Exclusion::AgentUnverified,
            Self::Refused { .. } => Exclusion::AgentRefused,
            Self::CapabilityMissing { .. } => Exclusion::CapabilityMissing,
        }
    }
}

/// A provisioning job as the agent reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProvisioningJobState {
    Running,
    Succeeded,
    Failed { code: String },
}

/// Each paired companion's provisioning, over its signed channel. The assembly answers from
/// `fleet-agent`.
pub trait Provisioners: Send + Sync + 'static {
    /// The agent's dry run of `order`, as one summary per change it plans. Fails with
    /// `CapabilityMissing` before asking when the agent does not offer what the order names.
    fn preview(
        &self,
        sysid: Sysid,
        order: ProvisioningOrder,
    ) -> BoxFuture<'_, Result<Vec<String>, ProvisioningFailure>>;
    /// Starts the order as a job under `request_id` and answers the job's id.
    fn start(
        &self,
        sysid: Sysid,
        request_id: String,
        order: ProvisioningOrder,
    ) -> BoxFuture<'_, Result<String, ProvisioningFailure>>;
    fn job(
        &self,
        sysid: Sysid,
        job_id: String,
    ) -> BoxFuture<'_, Result<ProvisioningJobState, ProvisioningFailure>>;
}

/// How long a step follows its job, and how often it asks.
#[derive(Debug, Clone, Copy)]
pub struct ProvisioningTiming {
    pub follow_for: Duration,
    pub poll_every: Duration,
}

impl Default for ProvisioningTiming {
    fn default() -> Self {
        ProvisioningTiming {
            follow_for: Duration::from_secs(180),
            poll_every: Duration::from_secs(1),
        }
    }
}

pub(crate) struct Provisioning {
    pub(crate) agents: std::sync::Arc<dyn Provisioners>,
    pub(crate) guard: ArmedGuard,
    pub(crate) timing: ProvisioningTiming,
}

impl Provisioning {
    /// The one vehicle, with the agent's planned changes as its token when it is included.
    pub(crate) async fn survey(
        &self,
        id: Sysid,
        order: &ProvisioningOrder,
        name: Option<String>,
    ) -> Vec<(Target, Option<String>)> {
        let target = |verdict, changed| Target {
            sysid: id.get(),
            name: name.clone(),
            verdict,
            changed,
            delivery: None,
            needs_plaintext_ack: false,
            link_change_may_disconnect: false,
        };
        if let Some(reason) = self.blocked(id) {
            let excluded = Verdict::Excluded {
                reason: crate::fan_out::guard_exclusion(reason),
            };
            return vec![(target(excluded, Vec::new()), None)];
        }
        match self.agents.preview(id, order.clone()).await {
            Ok(changes) => {
                let cuts_link = order.may_disconnect();
                // The plan carries the warning, so a start can only confirm what was shown.
                let token = format!(
                    "{}\nlink_change_may_disconnect={cuts_link}",
                    changes.join("\n")
                );
                let included = Target {
                    link_change_may_disconnect: cuts_link,
                    ..target(Verdict::Included, changes)
                };
                vec![(included, Some(token))]
            }
            Err(failure) => {
                let excluded = Verdict::Excluded {
                    reason: failure.exclusion(),
                };
                vec![(target(excluded, Vec::new()), None)]
            }
        }
    }

    /// Runs the order on the vehicle and follows the job to its end. A start whose answer is
    /// lost or unproven may still have started the job, so the step asks again under the same
    /// `request_id`, which the agent answers with the job it already runs. An unproven answer to
    /// any later ask stops the step: the agent is not who it should be. Once one is seen, it is
    /// the reason the step records, whatever the later asks answer.
    pub(crate) async fn step(
        &self,
        planned: &Planned,
        order: &ProvisioningOrder,
    ) -> (StepOutcome, Option<String>) {
        let sysid = planned.sysid;
        if let Some(reason) = self.blocked(sysid) {
            let code = format!("vehicle_{}", crate::fan_out::reason_code(reason));
            return (StepOutcome::Failed { code }, None);
        }
        let request_id = format!("simi-{}", random_hex());
        let deadline = tokio::time::Instant::now() + self.timing.follow_for;
        let mut asked_again = false;
        let mut unproven: Option<ProvisioningFailure> = None;
        let job_id = loop {
            let failure = match self
                .agents
                .start(sysid, request_id.clone(), order.clone())
                .await
            {
                Ok(job_id) => break job_id,
                Err(failure) => failure,
            };
            if !asked_again && !failure.may_have_started() {
                let code = failure.code().to_owned();
                return (StepOutcome::Failed { code }, None);
            }
            let unproven_again = asked_again && failure.unproven();
            if failure.unproven() && unproven.is_none() {
                unproven = Some(failure.clone());
            }
            let recorded = unproven.as_ref().unwrap_or(&failure);
            if !failure.may_have_started()
                || unproven_again
                || tokio::time::Instant::now() >= deadline
            {
                return (unknown(recorded), None);
            }
            asked_again = true;
            tokio::time::sleep(self.timing.poll_every).await;
            // Asking again starts the job if the first ask never arrived.
            if self.blocked(sysid).is_some() {
                return (unknown(recorded), None);
            }
        };
        loop {
            let failure = match self.agents.job(sysid, job_id.clone()).await {
                Ok(ProvisioningJobState::Succeeded) => {
                    return (StepOutcome::Succeeded, Some(job_id));
                }
                Ok(ProvisioningJobState::Failed { code }) => {
                    return (StepOutcome::Failed { code }, Some(job_id));
                }
                Ok(ProvisioningJobState::Running) => None,
                Err(failure) if failure.unproven() => {
                    let recorded = unproven.as_ref().unwrap_or(&failure);
                    return (unknown(recorded), Some(job_id));
                }
                Err(failure) => Some(failure),
            };
            if tokio::time::Instant::now() >= deadline {
                let code = unproven
                    .as_ref()
                    .or(failure.as_ref())
                    .map_or("job_timeout", ProvisioningFailure::code);
                let outcome = StepOutcome::Unknown {
                    code: code.to_owned(),
                };
                return (outcome, Some(job_id));
            }
            tokio::time::sleep(self.timing.poll_every).await;
        }
    }

    /// Appendix B `CompanionProvisioning` for the vehicle.
    fn blocked(&self, sysid: Sysid) -> Option<GuardReason> {
        let scope = GuardScope::Vehicles(SysidSet::one(sysid));
        match self.guard.check(GuardSite::CompanionProvisioning, &scope) {
            GuardDecision::Clear => None,
            GuardDecision::Blocked(blockers) => blockers.first().map(|b| b.reason.into()),
        }
    }
}

fn unknown(failure: &ProvisioningFailure) -> StepOutcome {
    StepOutcome::Unknown {
        code: failure.code().to_owned(),
    }
}
