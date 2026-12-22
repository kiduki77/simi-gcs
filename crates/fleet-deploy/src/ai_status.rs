//! A vehicle's AI status, judged from facts the vehicle reports and the GCS records (DEP-16).
//! The vehicle only measures; the GCS judges. Every input is a value, the time included.
//!
//! The first rule that matches wins, in this order: `no_response`, an unfinished job, `runtime_error`,
//! `deploy_failed`, `cannot_install`, `ai_off`, `config_mismatch`, `degraded`, `normal`. The rules and
//! their limits are the old GCS's (`backend/fleet/ai_fleet_status/fleet_ai_status_rules.py`), checked
//! against its output in `parity/fixtures/fleet/ai_status.json`.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};
use simi_wire::ai::{DisabledBySource, RuntimeState, WorkloadRuntime};
use utoipa::ToSchema;

/// The workload the status pages judge.
pub const DEFAULT_WORKLOAD: &str = "camera.detection";
/// A report older than this is `no_response`.
pub const NO_RESPONSE_AFTER_MS: i64 = 30_000;
/// A runtime `starting` for longer than this is a `runtime_error`.
pub const LOADING_TIMEOUT_MS: i64 = 600_000;
/// A metric out of bounds this long, without a break, is `degraded`.
pub const SUSTAINED_MS: i64 = 60_000;
/// Runtime points kept: the 10-minute drop window and one poll more.
const HISTORY_MS: i64 = 660_000;
const DROP_WINDOW_MS: i64 = 600_000;

/// In priority order: the first is judged first, and lists sort this way.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "snake_case")]
#[schema(as = FleetAiStatus)]
pub enum AiStatus {
    NoResponse,
    Queued,
    Installing,
    Testing,
    AwaitingLanding,
    RuntimeError,
    DeployFailed,
    CannotInstall,
    AiOff,
    ConfigMismatch,
    Degraded,
    Normal,
}

/// The tabs and sidebar counts group statuses this way.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "snake_case")]
#[schema(as = FleetAiGroup)]
pub enum AiGroup {
    NeedsAttention,
    Deploying,
    OfflineOrOff,
    Normal,
}

impl AiStatus {
    pub const fn group(self) -> AiGroup {
        match self {
            Self::RuntimeError
            | Self::DeployFailed
            | Self::CannotInstall
            | Self::Degraded
            | Self::ConfigMismatch => AiGroup::NeedsAttention,
            Self::Queued | Self::Installing | Self::Testing | Self::AwaitingLanding => {
                AiGroup::Deploying
            }
            Self::NoResponse | Self::AiOff => AiGroup::OfflineOrOff,
            Self::Normal => AiGroup::Normal,
        }
    }
}

/// The performance bounds `degraded` uses (spec PLT AI settings).
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct Thresholds {
    /// p95 latency above this is high.
    pub latency_ms: f64,
    /// fps below this share of the profile's `max_hz` is low.
    pub fps_ratio: f64,
    /// A 10-minute drop rate above this percentage is high.
    pub drop_pct: f64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            latency_ms: 80.0,
            fps_ratio: 0.8,
            drop_pct: 5.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = AiJobKind)]
pub enum JobKind {
    ModelDeploy,
    ModelRollback,
    ProfileApply,
}

/// One deploy job of the vehicle and workload. `state` is the vehicle's own deploy word, which a
/// newer vehicle may extend.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct JobFact {
    pub job_id: String,
    pub rollout_id: Option<String>,
    pub kind: JobKind,
    pub state: String,
    pub created_at: i64,
    /// `None` while the job is open.
    pub finished_at: Option<i64>,
    pub stage: Option<String>,
    pub reason: Option<String>,
    /// `install_only` keeps a prepared model staged until asked.
    pub activation: Option<String>,
    /// `waiting_landing` while the GCS holds the job for an armed vehicle.
    pub hold_reason: Option<String>,
    pub scheduled_at: Option<i64>,
    pub test: Option<serde_json::Map<String, serde_json::Value>>,
    pub download: Option<DownloadFacts>,
    /// From 1, in the order the transfer gate sends. Only for a queued job.
    pub queue_position: Option<u32>,
    pub queue_size: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct DownloadFacts {
    pub bytes_total: Option<u64>,
    pub bytes_done: Option<u64>,
    pub rate_kbps: Option<f64>,
    /// The blob was already on the vehicle.
    pub skipped: bool,
}

/// What the GCS wants the vehicle to run.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TargetFact {
    pub release_digest: Option<String>,
    pub profile_id: Option<String>,
    pub profile_revision: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct MetricPoint {
    pub at: i64,
    pub fps: Option<f64>,
    pub latency_p95_ms: Option<f64>,
}

/// Everything one verdict reads. Times are Unix milliseconds.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct StatusInputs {
    pub paired: bool,
    /// When the last report arrived, a stale one included.
    pub observed_at: Option<i64>,
    pub runtime: Option<WorkloadRuntime>,
    /// The release in the `active` slot. `None` is no model installed.
    pub active_digest: Option<String>,
    pub target: Option<TargetFact>,
    /// This vehicle and workload's jobs, newest first.
    pub jobs: Vec<JobFact>,
    /// Why the target cannot be installed.
    pub blockers: Vec<String>,
    /// The operator's switch as the GCS recorded it. `None` is never switched (on).
    pub control_enabled: Option<bool>,
    pub armed: Option<bool>,
    pub runtime_state_since: Option<i64>,
    /// Recent points, oldest first.
    pub recent: Vec<MetricPoint>,
    pub drop_pct_10m: Option<f64>,
    /// The running profile's `max_hz`. Unknown skips the fps rule.
    pub effective_max_hz: Option<f64>,
}

/// Why a status was judged, shaped per status.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(untagged)]
#[schema(as = FleetAiStatusDetail)]
pub enum StatusDetail {
    NoResponse {
        cause: NoResponseCause,
        last_report_at: Option<i64>,
    },
    Job(JobDetail),
    RuntimeError {
        cause: RuntimeErrorCause,
        last_error: Option<String>,
        loading_phase: Option<String>,
        /// Since when the runtime reports this state, as far as the GCS has watched.
        since: Option<i64>,
    },
    DeployFailed {
        job_id: String,
        rollout_id: Option<String>,
        kind: JobKind,
        state: String,
        stage: Option<String>,
        reason: Option<String>,
        finished_at: Option<i64>,
    },
    CannotInstall {
        blockers: Vec<String>,
    },
    AiOff(AiOffDetail),
    Degraded(DegradedDetail),
    Empty {},
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum NoResponseCause {
    NotPaired,
    NeverObserved,
    Stale,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeErrorCause {
    Failed,
    /// Stopped with a model installed and AI on.
    Stopped,
    LoadingTimeout,
}

/// The unfinished job a deploying status shows.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[schema(as = AiJobDetail)]
pub struct JobDetail {
    pub job_id: String,
    pub rollout_id: Option<String>,
    pub kind: JobKind,
    pub state: String,
    pub stage: Option<String>,
    pub hold_reason: Option<String>,
    pub scheduled_at: Option<i64>,
    #[schema(value_type = Option<Object>)]
    pub test: Option<serde_json::Map<String, serde_json::Value>>,
    /// `None` when the size is not known.
    pub download: Option<DownloadProgress>,
    pub queue: Option<QueuePlace>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct DownloadProgress {
    pub bytes_done: Option<u64>,
    pub bytes_total: Option<u64>,
    /// 0 to 100, one decimal.
    pub percent: f64,
    pub rate_kbps: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct QueuePlace {
    pub position: u32,
    pub size: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct AiOffDetail {
    pub cause: AiOffCause,
    /// Who turned it off, when the vehicle says.
    #[serde(flatten)]
    pub by: Option<OffBy>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AiOffCause {
    /// `DXSKY_AI_ENABLED=0` on the vehicle.
    Env,
    Operator,
    NoModelInstalled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct OffBy {
    pub actor: Option<OffActor>,
    /// As the vehicle wrote it.
    pub changed_at: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct OffActor {
    pub id: String,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct DegradedDetail {
    pub causes: Vec<DegradedCause>,
    pub fps: Option<f64>,
    pub fps_floor: Option<f64>,
    pub latency_p95_ms: Option<f64>,
    pub latency_threshold_ms: f64,
    pub drop_pct_10m: Option<f64>,
    pub drop_threshold_pct: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DegradedCause {
    RuntimeDegraded,
    FpsLow,
    LatencyHigh,
    DropHigh,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Verdict {
    pub status: AiStatus,
    pub detail: StatusDetail,
}

/// Job end states that count as a failed deploy. An abandoned job closes as `failed`.
const FAILED_END_STATES: [&str; 4] = ["failed", "reverted", "revert_failed", "lost"];

/// The status a job shows while it is unfinished.
pub fn job_status(job: &JobFact, armed: Option<bool>) -> AiStatus {
    let state = job.state.as_str();
    if job.kind == JobKind::ProfileApply {
        return if matches!(state, "queued" | "dispatching") {
            AiStatus::Queued
        } else {
            AiStatus::Installing
        };
    }
    if state == "queued"
        && job.hold_reason.as_deref() == Some("waiting_landing")
        && job.kind == JobKind::ModelRollback
    {
        return AiStatus::AwaitingLanding;
    }
    match state {
        "queued" | "dispatching" => AiStatus::Queued,
        "accepted" | "preflight" | "downloading" | "verifying" => AiStatus::Installing,
        "testing" | "starting" | "probation" => AiStatus::Testing,
        "staged" if job.activation.as_deref() == Some("install_only") => AiStatus::Queued,
        // Tested; only the switch is left, and it comes as soon as the vehicle is disarmed.
        "staged" if armed == Some(false) => AiStatus::Testing,
        "staged" | "switching" | "pending_commit" | "waiting_ground" => AiStatus::AwaitingLanding,
        "reverting" | "revert_pending" => AiStatus::DeployFailed,
        // A word this build does not know: all that is certain is an unfinished job.
        _ => AiStatus::Installing,
    }
}

/// Whether the vehicle runs something other than its target.
pub fn target_differs(inputs: &StatusInputs) -> bool {
    let Some(target) = &inputs.target else {
        return false;
    };
    if target.release_digest != inputs.active_digest {
        return true;
    }
    let Some(revision) = target.profile_revision else {
        return false;
    };
    let runtime = inputs.runtime.as_ref();
    if runtime.and_then(|runtime| runtime.profile_revision) != Some(revision) {
        return true;
    }
    // An old agent reports no profile id; then the revision alone is compared.
    let running_id = runtime.and_then(|runtime| runtime.profile_id.as_ref());
    matches!((running_id, &target.profile_id), (Some(running), Some(wanted)) if running != wanted)
}

/// Whether the newest points, back without a break, stayed out of bounds for `SUSTAINED_MS`.
fn sustained(points: &[MetricPoint], breach: impl Fn(&MetricPoint) -> bool, now: i64) -> bool {
    let oldest = points
        .iter()
        .rev()
        .take_while(|point| breach(point))
        .last()
        .map(|point| point.at);
    oldest.is_some_and(|oldest| now - oldest >= SUSTAINED_MS)
}

/// Whether AI is switched on: neither the operator's recorded switch nor the vehicle says off.
pub fn runtime_enabled(inputs: &StatusInputs) -> bool {
    if inputs.control_enabled == Some(false) {
        return false;
    }
    inputs.runtime.as_ref().is_none_or(|runtime| {
        runtime.enabled != Some(false) && runtime.state != Some(RuntimeState::Disabled)
    })
}

fn off_detail(inputs: &StatusInputs) -> AiOffDetail {
    let by = inputs
        .runtime
        .as_ref()
        .and_then(|runtime| runtime.disabled_by.as_ref());
    if by.is_some_and(|by| by.source == Some(DisabledBySource::Env)) {
        return AiOffDetail {
            cause: AiOffCause::Env,
            by: None,
        };
    }
    AiOffDetail {
        cause: AiOffCause::Operator,
        by: by.map(|by| {
            let actor = by.actor.as_ref();
            OffBy {
                actor: actor.and_then(|actor| actor.id.clone()).map(|id| OffActor {
                    id,
                    name: actor.and_then(|actor| actor.name.clone()),
                }),
                changed_at: by.at.clone(),
                reason: by.reason.clone(),
            }
        }),
    }
}

/// One decimal, ties to even on the exact value, as Python's `round(x, 1)`.
fn one_decimal(value: f64) -> f64 {
    format!("{value:.1}").parse().unwrap_or(value)
}

/// `None` when the size is not known; a skipped download (the blob was there) is 100 %.
pub fn download_progress(download: &DownloadFacts) -> Option<DownloadProgress> {
    let total = download.bytes_total.filter(|total| *total > 0);
    if total.is_none() && !download.skipped {
        return None;
    }
    let percent = match total {
        None => 100.0,
        Some(total) => (100.0 * download.bytes_done.unwrap_or(0) as f64 / total as f64).min(100.0),
    };
    Some(DownloadProgress {
        bytes_done: download.bytes_done,
        bytes_total: download.bytes_total,
        percent: one_decimal(percent),
        rate_kbps: download.rate_kbps,
    })
}

fn job_detail(job: &JobFact) -> JobDetail {
    JobDetail {
        job_id: job.job_id.clone(),
        rollout_id: job.rollout_id.clone(),
        kind: job.kind,
        state: job.state.clone(),
        stage: job.stage.clone(),
        hold_reason: job.hold_reason.clone(),
        scheduled_at: job.scheduled_at,
        test: job.test.clone(),
        download: job.download.as_ref().and_then(download_progress),
        queue: job
            .queue_position
            .zip(job.queue_size)
            .map(|(position, size)| QueuePlace { position, size }),
    }
}

fn degraded(inputs: &StatusInputs, thresholds: &Thresholds, now: i64) -> Option<DegradedDetail> {
    let runtime = inputs.runtime.as_ref();
    let mut causes = Vec::new();
    if runtime.is_some_and(|runtime| runtime.state == Some(RuntimeState::Degraded)) {
        causes.push(DegradedCause::RuntimeDegraded);
    }
    let fps_floor = inputs
        .effective_max_hz
        .filter(|max_hz| *max_hz > 0.0)
        .map(|max_hz| thresholds.fps_ratio * max_hz);
    if let Some(floor) = fps_floor
        && sustained(
            &inputs.recent,
            |point| point.fps.is_some_and(|fps| fps < floor),
            now,
        )
    {
        causes.push(DegradedCause::FpsLow);
    }
    if sustained(
        &inputs.recent,
        |point| {
            point
                .latency_p95_ms
                .is_some_and(|latency| latency > thresholds.latency_ms)
        },
        now,
    ) {
        causes.push(DegradedCause::LatencyHigh);
    }
    if inputs
        .drop_pct_10m
        .is_some_and(|drop| drop > thresholds.drop_pct)
    {
        causes.push(DegradedCause::DropHigh);
    }
    (!causes.is_empty()).then(|| DegradedDetail {
        causes,
        fps: runtime.and_then(|runtime| runtime.fps),
        fps_floor,
        latency_p95_ms: runtime.and_then(|runtime| runtime.latency_ms_p95),
        latency_threshold_ms: thresholds.latency_ms,
        drop_pct_10m: inputs.drop_pct_10m,
        drop_threshold_pct: thresholds.drop_pct,
    })
}

pub fn derive(inputs: &StatusInputs, thresholds: &Thresholds, now: i64) -> Verdict {
    let verdict = |status, detail| Verdict { status, detail };
    let no_response = |cause, last_report_at| {
        verdict(
            AiStatus::NoResponse,
            StatusDetail::NoResponse {
                cause,
                last_report_at,
            },
        )
    };
    if !inputs.paired {
        return no_response(NoResponseCause::NotPaired, inputs.observed_at);
    }
    let Some(observed_at) = inputs.observed_at else {
        return no_response(NoResponseCause::NeverObserved, None);
    };
    if now - observed_at > NO_RESPONSE_AFTER_MS {
        return no_response(NoResponseCause::Stale, Some(observed_at));
    }

    if let Some(open) = inputs.jobs.iter().find(|job| job.finished_at.is_none()) {
        return verdict(
            job_status(open, inputs.armed),
            StatusDetail::Job(job_detail(open)),
        );
    }

    let enabled = runtime_enabled(inputs);
    if let Some(runtime) = &inputs.runtime {
        let error = |cause| {
            verdict(
                AiStatus::RuntimeError,
                StatusDetail::RuntimeError {
                    cause,
                    last_error: runtime.last_error.clone(),
                    loading_phase: runtime.loading_phase.map(|phase| phase.as_str().to_owned()),
                    since: inputs.runtime_state_since,
                },
            )
        };
        match runtime.state {
            Some(RuntimeState::Failed) => return error(RuntimeErrorCause::Failed),
            Some(RuntimeState::Stopped) if inputs.active_digest.is_some() && enabled => {
                return error(RuntimeErrorCause::Stopped);
            }
            Some(RuntimeState::Starting)
                if inputs
                    .runtime_state_since
                    .is_some_and(|since| now - since > LOADING_TIMEOUT_MS) =>
            {
                return error(RuntimeErrorCause::LoadingTimeout);
            }
            _ => {}
        }
    }

    let differs = target_differs(inputs);
    // The newest job ended in failure and nothing newer came after it.
    if let Some(latest) = inputs.jobs.first()
        && FAILED_END_STATES.contains(&latest.state.as_str())
        && differs
    {
        return verdict(
            AiStatus::DeployFailed,
            StatusDetail::DeployFailed {
                job_id: latest.job_id.clone(),
                rollout_id: latest.rollout_id.clone(),
                kind: latest.kind,
                state: latest.state.clone(),
                stage: latest.stage.clone(),
                reason: latest.reason.clone(),
                finished_at: latest.finished_at,
            },
        );
    }
    if differs && !inputs.blockers.is_empty() {
        return verdict(
            AiStatus::CannotInstall,
            StatusDetail::CannotInstall {
                blockers: inputs.blockers.clone(),
            },
        );
    }
    if !enabled {
        return verdict(AiStatus::AiOff, StatusDetail::AiOff(off_detail(inputs)));
    }
    let target_digest = inputs
        .target
        .as_ref()
        .and_then(|target| target.release_digest.as_ref());
    if inputs.active_digest.is_none() && target_digest.is_none() {
        return verdict(
            AiStatus::AiOff,
            StatusDetail::AiOff(AiOffDetail {
                cause: AiOffCause::NoModelInstalled,
                by: None,
            }),
        );
    }
    if differs {
        return verdict(AiStatus::ConfigMismatch, StatusDetail::Empty {});
    }
    if let Some(detail) = degraded(inputs, thresholds, now) {
        return verdict(AiStatus::Degraded, StatusDetail::Degraded(detail));
    }
    verdict(AiStatus::Normal, StatusDetail::Empty {})
}

/// The fleet's vehicles per group, as the sidebar counts them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[schema(as = FleetAiCounts)]
pub struct FleetCounts {
    pub needs_attention: usize,
    pub deploying: usize,
    pub offline_or_off: usize,
    pub normal: usize,
    pub total: usize,
}

pub fn summarize(statuses: impl IntoIterator<Item = AiStatus>) -> FleetCounts {
    statuses
        .into_iter()
        .fold(FleetCounts::default(), |mut counts, status| {
            *match status.group() {
                AiGroup::NeedsAttention => &mut counts.needs_attention,
                AiGroup::Deploying => &mut counts.deploying,
                AiGroup::OfflineOrOff => &mut counts.offline_or_off,
                AiGroup::Normal => &mut counts.normal,
            } += 1;
            counts.total += 1;
            counts
        })
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct RuntimePoint {
    at: i64,
    fps: Option<f64>,
    latency_p95_ms: Option<f64>,
    dropped_frames: Option<u64>,
    published_total: Option<u64>,
}

/// One vehicle and workload's recent runtime reports, in memory: the last 11 minutes, and since
/// when the runtime has reported its state.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RuntimeHistory {
    points: VecDeque<RuntimePoint>,
    state: Option<RuntimeState>,
    state_since: Option<i64>,
}

impl RuntimeHistory {
    pub fn add(&mut self, at: i64, runtime: Option<&WorkloadRuntime>) {
        let state = runtime.and_then(|runtime| runtime.state);
        if state != self.state || self.state_since.is_none() {
            self.state = state;
            self.state_since = Some(at);
        }
        // The same report twice keeps the last.
        if self.points.back().is_some_and(|last| last.at >= at) {
            self.points.pop_back();
        }
        self.points.push_back(RuntimePoint {
            at,
            fps: runtime.and_then(|runtime| runtime.fps),
            latency_p95_ms: runtime.and_then(|runtime| runtime.latency_ms_p95),
            dropped_frames: runtime.and_then(|runtime| runtime.dropped_frames),
            published_total: runtime.and_then(|runtime| runtime.published_total),
        });
        while self
            .points
            .front()
            .is_some_and(|first| at - first.at > HISTORY_MS)
        {
            self.points.pop_front();
        }
    }

    pub fn state_since(&self) -> Option<i64> {
        self.state_since
    }

    pub fn metric_points(&self) -> Vec<MetricPoint> {
        self.points
            .iter()
            .map(|point| MetricPoint {
                at: point.at,
                fps: point.fps,
                latency_p95_ms: point.latency_p95_ms,
            })
            .collect()
    }

    /// The drop rate over the last 10 minutes from the running counts. A step where a count fell
    /// (the runtime restarted) is skipped rather than compared across the restart.
    fn drop_pct(&self, now: i64) -> Option<f64> {
        let usable: Vec<(u64, u64)> = self
            .points
            .iter()
            .filter(|point| now - point.at <= DROP_WINDOW_MS)
            .filter_map(|point| point.dropped_frames.zip(point.published_total))
            .collect();
        let (dropped, published) = usable.windows(2).fold((0u64, 0u64), |sum, pair| {
            let [
                (dropped_before, published_before),
                (dropped_after, published_after),
            ] = pair
            else {
                return sum;
            };
            match (
                dropped_after.checked_sub(*dropped_before),
                published_after.checked_sub(*published_before),
            ) {
                (Some(dropped), Some(published)) => (sum.0 + dropped, sum.1 + published),
                _ => sum,
            }
        });
        let all = dropped + published;
        (all > 0).then(|| 100.0 * dropped as f64 / all as f64)
    }
}

/// The 10-minute drop rate in percent: the vehicle's own ratio, or for an old agent one counted from
/// the history.
pub fn drop_pct_10m(
    runtime: Option<&WorkloadRuntime>,
    history: &RuntimeHistory,
    now: i64,
) -> Option<f64> {
    match runtime.and_then(|runtime| runtime.dropped_ratio_10m) {
        Some(ratio) => Some(100.0 * ratio.get()),
        None => history.drop_pct(now),
    }
}
