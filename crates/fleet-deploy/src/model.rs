//! What the engine stores: rollouts, the jobs they hold, and the words both
//! are recorded with.

use std::fmt;
use std::net::IpAddr;
use std::num::NonZeroU32;

use ops_api::{BlockReason, Sysid};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

use crate::transfer::Artifact;

fn random_bytes() -> [u8; 16] {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the OS has randomness");
    bytes
}

fn random_hex() -> String {
    hex::encode(random_bytes())
}

/// A random UUID (version 4) in its hyphenated form. The drone's deploy contract reads a
/// rollout id only in this shape (`dxsky_common/ai_store.py` `_ROLLOUT_ID_RE`).
fn random_uuid() -> String {
    let mut bytes = random_bytes();
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = hex::encode(bytes);
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

macro_rules! id {
    ($(#[$meta:meta])* $name:ident, $random:path) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub(crate) fn random() -> Self {
                Self($random())
            }

            pub(crate) fn from_db(text: String) -> Self {
                Self(text)
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

id!(RolloutId, random_uuid);
id!(JobId, random_hex);

impl JobId {
    /// The idempotency key a kind sends with the job. The same job always
    /// sends the same one, so a resend is the same job on the vehicle.
    pub fn request_id(&self) -> String {
        format!("gcs-{}", self.0)
    }
}

macro_rules! words {
    ($(#[$meta:meta])* $vis:vis enum $name:ident {
        $($(#[$vmeta:meta])* $variant:ident = $word:literal,)+
    }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
        $(#[$meta])*
        $vis enum $name {
            $($(#[$vmeta])* #[serde(rename = $word)] $variant,)+
        }

        impl $name {
            pub const ALL: &[Self] = &[$(Self::$variant,)+];

            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $word,)+
                }
            }

            pub fn parse(word: &str) -> Option<Self> {
                match word {
                    $($word => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }
    };
}

words! {
    /// Where a job stands in the engine. The kind's own vocabulary rides
    /// alongside as [`Job::word`].
    #[schema(as = DeployJobState)]
    pub enum JobState {
        /// Waiting for its wave, a free slot, or the vehicle to be safe.
        Queued = "queued",
        /// Being sent to the vehicle.
        Dispatching = "dispatching",
        /// The vehicle took it and works on it.
        Running = "running",
        Succeeded = "succeeded",
        Failed = "failed",
        Canceled = "canceled",
        /// Closed by the GCS without waiting for the vehicle.
        Abandoned = "abandoned",
        /// The vehicle no longer knows the job.
        Lost = "lost",
    }
}

impl JobState {
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Queued | Self::Dispatching | Self::Running)
    }

    /// Counts toward a rollout's failure cap. A job a person closed
    /// (canceled, abandoned) says nothing about what was deployed.
    pub const fn is_failure(self) -> bool {
        matches!(self, Self::Failed | Self::Lost)
    }
}

words! {
    /// Why a queued job is not being sent.
    #[schema(as = DeployHoldReason)]
    pub enum HoldReason {
        Armed = "armed",
        ArmedUnknown = "armed_unknown",
        Stale = "stale",
        LinkLost = "link_lost",
        /// The job needs a download and the listener cannot serve this
        /// vehicle.
        TransferUnavailable = "transfer_unavailable",
    }
}

impl From<BlockReason> for HoldReason {
    fn from(reason: BlockReason) -> Self {
        match reason {
            BlockReason::Armed => Self::Armed,
            BlockReason::ArmedUnknown => Self::ArmedUnknown,
            BlockReason::Stale => Self::Stale,
            BlockReason::LinkLost => Self::LinkLost,
        }
    }
}

words! {
    /// Why a running job's prepared change is not being switched to. Only a
    /// running job carries one.
    pub enum ActivationHold {
        Armed = "armed",
        ArmedUnknown = "armed_unknown",
        Stale = "stale",
        LinkLost = "link_lost",
        /// The vehicle itself refused for heat. Never from the GCS guard.
        ThermalHigh = "thermal_high",
    }
}

impl From<BlockReason> for ActivationHold {
    fn from(reason: BlockReason) -> Self {
        match reason {
            BlockReason::Armed => Self::Armed,
            BlockReason::ArmedUnknown => Self::ArmedUnknown,
            BlockReason::Stale => Self::Stale,
            BlockReason::LinkLost => Self::LinkLost,
        }
    }
}

words! {
    /// What became of a cancel the GCS asked for (DEP-13).
    pub enum CancelResult {
        /// Asked for and not yet answered by the vehicle.
        Pending = "pending",
        /// The vehicle canceled the job.
        Confirmed = "confirmed",
        /// The vehicle had already switched; the job runs to its own end.
        TooLate = "too_late",
        /// The vehicle never had the job.
        Unsent = "unsent",
    }
}

words! {
    pub enum HaltReason {
        /// More vehicles failed than the rollout allows.
        FailureCap = "failure_cap",
        /// A canary did not succeed. An admin decides whether the rest go.
        CanaryFailed = "canary_failed",
    }
}

/// How a rollout splits its vehicles into waves. A wave is sent only once
/// every job of the waves before it has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "strategy", rename_all = "snake_case")]
pub enum Strategy {
    /// One wave.
    AllAtOnce,
    /// The first `size` vehicles, then the rest once the canaries have
    /// succeeded and `hold_s` has passed since the last of them finished.
    Canary { size: NonZeroU32, hold_s: u32 },
    /// Waves of `batch_size`. Each wave after the first waits for an admin
    /// to resume.
    ManualBatches { batch_size: NonZeroU32 },
    /// One vehicle per wave, each after the one before. Drone software
    /// updates use this by default.
    OneByOne,
}

impl Strategy {
    /// The wave of each of `targets` vehicles, in order.
    pub fn waves(self, targets: usize) -> Vec<u32> {
        let wave = |index: usize| -> usize {
            match self {
                Strategy::AllAtOnce => 0,
                Strategy::Canary { size, .. } => usize::from(index >= size.get() as usize),
                Strategy::ManualBatches { batch_size } => index / batch_size.get() as usize,
                Strategy::OneByOne => index,
            }
        };
        (0..targets)
            .map(|index| u32::try_from(wave(index)).unwrap_or(u32::MAX))
            .collect()
    }

    /// Whether the engine releases the next wave by itself.
    pub const fn advances_itself(self) -> bool {
        !matches!(self, Strategy::ManualBatches { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutPolicy {
    pub strategy: Strategy,
    /// Jobs being sent or downloading at once.
    pub max_concurrent: NonZeroU32,
    /// Failures the rollout tolerates. One more halts it.
    pub max_failures: u32,
    /// Nothing is sent before this, Unix milliseconds.
    pub scheduled_at: Option<i64>,
}

pub const DEFAULT_MAX_CONCURRENT: NonZeroU32 = NonZeroU32::new(4).expect("4 is not zero");

/// How a vehicle reaches the transfer listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "via", rename_all = "snake_case")]
pub enum TransferTarget {
    /// A real vehicle on the operations network.
    Real,
    /// A simulated vehicle whose companion runs on the sim PC at `host`, as
    /// the sim attachment request named it.
    Sim { host: IpAddr },
}

/// One vehicle of a new rollout and what its job carries.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub sysid: Sysid,
    pub transfer: TransferTarget,
    /// The kind's request body for this vehicle. The kind reads it back.
    pub payload: Value,
    /// Files the vehicle may download with this job's ticket.
    pub artifacts: Vec<Artifact>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewRollout {
    pub kind: String,
    pub policy: RolloutPolicy,
    /// In the order the strategy assigns waves.
    pub targets: Vec<Target>,
    pub created_by: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rollout {
    pub id: RolloutId,
    pub kind: String,
    pub policy: RolloutPolicy,
    pub released_wave: u32,
    pub failures_acknowledged: u32,
    pub halted: Option<(i64, HaltReason)>,
    /// Nothing new is sent or switched while set, Unix milliseconds.
    pub paused_at: Option<i64>,
    pub canceled_at: Option<i64>,
    pub created_by: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub id: JobId,
    pub rollout: RolloutId,
    pub kind: String,
    pub sysid: Sysid,
    pub wave: u32,
    pub transfer: TransferTarget,
    pub payload: Value,
    pub artifacts: Vec<Artifact>,
    pub base_url: Option<String>,
    pub state: JobState,
    pub hold: Option<HoldReason>,
    pub activation_hold: Option<ActivationHold>,
    /// The job uses one of the rollout's concurrent slots while running.
    pub holds_slot: bool,
    pub word: Option<String>,
    pub reason: Option<String>,
    pub detail: String,
    /// Set once an admin canceled the job, or its rollout.
    pub cancel: Option<CancelResult>,
    /// Why an admin abandoned the job.
    pub abandon_note: Option<String>,
    /// The attempt of the same vehicle in the same rollout this job retries.
    pub retry_of: Option<JobId>,
    /// The vehicle prepared the change and waits for the switch. Only a running job is staged.
    pub staged: bool,
    /// An admin asked to switch this job although its rollout is paused, Unix milliseconds. Every
    /// pause of the rollout clears it.
    pub activate_requested_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    pub finished_at: Option<i64>,
}

impl Job {
    /// Counts against the rollout's `max_concurrent`.
    pub fn busy(&self) -> bool {
        self.state == JobState::Dispatching || (self.state == JobState::Running && self.holds_slot)
    }

    /// The vehicle must not switch to what this job prepared: a person canceled or abandoned
    /// it.
    pub fn withdrawn(&self) -> bool {
        self.cancel.is_some() || self.state == JobState::Abandoned
    }
}

impl Rollout {
    /// Nothing new of it is sent or switched.
    pub fn stopped(&self) -> bool {
        self.paused_at.is_some() || self.canceled_at.is_some()
    }
}

/// A rollout's standing, derived from its jobs every time it is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RolloutStatus {
    Scheduled,
    Running,
    /// A manual wave waits for an admin.
    AwaitingResume,
    Halted {
        reason: HaltReason,
    },
    /// An admin paused it: nothing new is sent or switched.
    Paused,
    /// Canceled, with cancels still unanswered.
    Canceling,
    Canceled,
    Finished,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RolloutView {
    pub rollout: Rollout,
    pub status: RolloutStatus,
    /// In target order.
    pub jobs: Vec<Job>,
}

#[cfg(test)]
mod tests {
    use super::RolloutId;

    #[test]
    fn rollout_ids_are_hyphenated_uuids() {
        let id = RolloutId::random();
        let groups: Vec<&str> = id.as_str().split('-').collect();
        let lengths: Vec<usize> = groups.iter().map(|group| group.len()).collect();
        assert_eq!(lengths, [8, 4, 4, 4, 12], "{id}");
        assert!(groups.iter().all(|group| {
            group
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        }));
        assert!(groups[2].starts_with('4'), "version 4: {id}");
        assert!(
            matches!(groups[3].as_bytes()[0], b'8' | b'9' | b'a' | b'b'),
            "variant: {id}"
        );
        assert_ne!(RolloutId::random(), id);
    }
}
