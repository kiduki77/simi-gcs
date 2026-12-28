//! Updating drone software over the air (DEP-22). A start asks every target afresh and refuses
//! the whole rollout unless each can receive the release and is fresh-disarmed. Each send passes
//! `ArmedGuard(Ota)` right before it, and a vehicle the guard blocks fails its job
//! ([`Gate::Refuse`]). `GET /software/compat` reads cached reports only (DEP-21).

pub(crate) mod start;

use std::cmp::Ordering;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ops_api::{ArmedGuard, GuardSite, Sysid};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;
use simi_http::{AssistantClass, Audit, Auth, EventKind, Role, RouteSpec, Routes};
use simi_store::Store;
use simi_wire::contract::ReportedContracts;

use crate::engine::Engine;
use crate::kind::{
    BoxFuture, CancelAnswer, Dispatch, DispatchError, Gate, JobKindSpec, ObserveError, Progress,
};
use crate::kinds::ai_model::FactsUnavailable;
use crate::model::{Job, TransferTarget};
use crate::software_library::Library;
use crate::state::Finish;
use crate::transfer::{Transfer, TransferRoute};
use crate::{software_library, trust};

pub use crate::software_library::{
    DroneRelease, FsEvent, FsSeam, Point, PointSeam, Seams, SoftwareLibrary, SoftwareVerdict,
};
pub use crate::trust::{TrustedKey, TrustedKeyAdd, TrustedKeyList};
pub(crate) use start::unknown_kind;
pub use start::{SoftwareCompat, SoftwareRolloutStart, SoftwareUpdateView, VehicleSoftware};

/// The `kind` rollouts and jobs of this kind are stored with.
pub const KIND: &str = "software";

/// The longest agent detail text a job keeps (old GCS).
const MAX_DETAIL_CHARS: usize = 500;

/// What a `software` job carries, fixed when the rollout starts so a resend is the same request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoftwarePayload {
    pub version: String,
    pub build_sha: Option<String>,
    pub bundle_sha256: String,
    pub bundle_size: u64,
}

/// An answer of the vehicle's agent, as it arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentReply {
    pub status: u16,
    pub body: Vec<u8>,
}

/// No answer: no connection, or the exchange failed before an answer. The request may have
/// arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoAnswer;

/// A vehicle's software deploy agent (`dxsky_agent/routes/software_deploy.py`), by the vehicle's
/// sysid, over its signed client.
pub trait SoftwareAgent: Send + Sync + 'static {
    /// `POST /api/v1/software/deploy/jobs` with this JSON body.
    fn submit(&self, sysid: Sysid, body: Vec<u8>) -> BoxFuture<'_, Result<AgentReply, NoAnswer>>;

    /// `GET /api/v1/software/deploy/jobs`.
    fn jobs(&self, sysid: Sysid) -> BoxFuture<'_, Result<AgentReply, NoAnswer>>;

    /// `POST /api/v1/software/deploy/jobs/{job_id}/cancel`, with the agent's own job id.
    fn cancel(&self, sysid: Sysid, job_id: String) -> BoxFuture<'_, Result<AgentReply, NoAnswer>>;
}

/// The agent's software deploy routes, for a [`SoftwareAgent`] that carries the requests over
/// HTTP.
pub mod agent_http {
    const JOBS: &str = "/api/v1/software/deploy/jobs";

    pub fn submit_path() -> &'static str {
        JOBS
    }

    pub fn jobs_path() -> &'static str {
        JOBS
    }

    /// The job id is percent-encoded outside RFC 3986's unreserved set.
    pub fn cancel_path(job_id: &str) -> String {
        let segment: String = job_id
            .bytes()
            .map(|byte| {
                if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                    char::from(byte).to_string()
                } else {
                    format!("%{byte:02X}")
                }
            })
            .collect();
        format!("{JOBS}/{segment}/cancel")
    }
}

/// What a vehicle's `GET /api/v1/capabilities` said about its software.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoftwareReport {
    pub software_version: Option<String>,
    pub build_sha: Option<String>,
    /// `None` when the report had no `contracts` block.
    pub contracts: Option<ReportedContracts>,
    /// The capability words, such as `software_deploy`.
    pub capabilities: Vec<String>,
}

impl SoftwareReport {
    /// The capability word an agent that takes software deploys lists.
    pub const DEPLOY_WORD: &'static str = "software_deploy";

    /// Reads the software fields of a capabilities body. `None` when it is not a JSON object.
    pub fn from_capabilities(body: &[u8]) -> Option<SoftwareReport> {
        let value: Value = serde_json::from_slice(body).ok()?;
        let object = value.as_object()?;
        let text = |key: &str| object.get(key).and_then(Value::as_str).map(str::to_owned);
        Some(SoftwareReport {
            software_version: text("software_version"),
            build_sha: text("build_sha"),
            contracts: ReportedContracts::from_capabilities(&value),
            capabilities: object
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|words| {
                    words
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    pub fn deploys_software(&self) -> bool {
        self.capabilities
            .iter()
            .any(|word| word == Self::DEPLOY_WORD)
    }
}

/// What the GCS learned from a vehicle's agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SoftwareObserved {
    /// No answer: never since the GCS started (a cached read), or not to this ask (a fresh ask).
    Unanswered,
    /// The capabilities route answered 404.
    TooOld {
        at_ms: i64,
    },
    /// Answered with something this build cannot read.
    Unreadable {
        at_ms: i64,
    },
    Seen {
        report: SoftwareReport,
        at_ms: i64,
    },
}

/// A registered vehicle with what is known of its software.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoftwareVehicle {
    pub sysid: Sysid,
    pub name: Option<String>,
    /// From the registry's origin of the vehicle, never from its report.
    pub transfer: TransferTarget,
    /// A companion is paired in the registry.
    pub paired: bool,
    pub observed: SoftwareObserved,
}

/// The registry and the cached capability reports.
pub trait SoftwareFacts: Send + Sync + 'static {
    /// Every registered vehicle with its cached report. No vehicle I/O.
    fn cached(&self) -> BoxFuture<'_, Result<Vec<SoftwareVehicle>, FactsUnavailable>>;

    /// Every registered vehicle, with `sysids` asked afresh first. An asked vehicle that did not
    /// answer is [`SoftwareObserved::Unanswered`].
    fn ask(
        &self,
        sysids: Vec<Sysid>,
    ) -> BoxFuture<'_, Result<Vec<SoftwareVehicle>, FactsUnavailable>>;

    /// The vehicle reported a new version committed; its cached report is out of date.
    fn changed(&self, sysid: Sysid);
}

/// The numeric release at the front of a version, as `_release` in the old GCS's
/// `drone_release_version_order.py`: the leading `\d+(\.\d+)*`, trailing zero parts dropped
/// while more than one remains. Each part is kept as digits without leading zeros, so any length
/// compares exactly.
fn release(version: &str) -> Option<Vec<&str>> {
    let bytes = version.as_bytes();
    let digits_from = |start: usize| {
        bytes[start..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count()
    };
    let first = digits_from(0);
    if first == 0 {
        return None;
    }
    let mut parts = vec![&version[..first]];
    let mut at = first;
    while bytes.get(at) == Some(&b'.') {
        let length = digits_from(at + 1);
        if length == 0 {
            break;
        }
        parts.push(&version[at + 1..at + 1 + length]);
        at += 1 + length;
    }
    let mut parts: Vec<&str> = parts
        .into_iter()
        .map(|part| {
            let trimmed = part.trim_start_matches('0');
            if trimmed.is_empty() { "0" } else { trimmed }
        })
        .collect();
    while parts.len() > 1 && parts.last() == Some(&"0") {
        parts.pop();
    }
    Some(parts)
}

fn compare_parts(a: &[&str], b: &[&str]) -> Ordering {
    fn number<'a>(part: &&'a str) -> (usize, &'a str) {
        (part.len(), part)
    }
    a.iter().map(number).cmp(b.iter().map(number))
}

/// The old GCS's version order (`drone_release_version_order.py`): `None` when the two cannot be
/// compared.
pub fn compare(a: &str, b: &str) -> Option<Ordering> {
    if a == b {
        return Some(Ordering::Equal);
    }
    let (left, right) = (release(a)?, release(b)?);
    if left == right {
        return None;
    }
    Some(compare_parts(&left, &right))
}

/// `target` is older than the known `current`.
pub fn is_downgrade(target: &str, current: Option<&str>) -> bool {
    current.is_some_and(|current| compare(target, current) == Some(Ordering::Less))
}

/// The newest of `releases`, given in upload order (`drone_release_library.py` `newest`): a later
/// entry replaces the best when it compares higher, or when the two do not compare, since it was
/// uploaded later.
pub(crate) fn newest<'a, T>(
    releases: impl IntoIterator<Item = &'a T>,
    version: impl Fn(&T) -> &str,
) -> Option<&'a T> {
    releases.into_iter().fold(None, |best, entry| match best {
        None => Some(entry),
        Some(best) => match compare(version(entry), version(best)) {
            Some(Ordering::Greater) | None => Some(entry),
            Some(Ordering::Less | Ordering::Equal) => Some(best),
        },
    })
}

/// `vehicle_software.py` `_update_available`: a release newer than the vehicle's, or one that
/// does not compare with it.
pub(crate) fn update_available(current: Option<&str>, latest: Option<&str>) -> bool {
    match (current, latest) {
        (Some(current), Some(latest)) => {
            current != latest && compare(current, latest) != Some(Ordering::Greater)
        }
        _ => false,
    }
}

pub struct SoftwareKind {
    agent: Arc<dyn SoftwareAgent>,
    facts: Arc<dyn SoftwareFacts>,
    poll_every: Duration,
}

impl SoftwareKind {
    pub fn new(
        agent: Arc<dyn SoftwareAgent>,
        facts: Arc<dyn SoftwareFacts>,
        poll_every: Duration,
    ) -> SoftwareKind {
        SoftwareKind {
            agent,
            facts,
            poll_every,
        }
    }

    /// A commit changes what the vehicle reports, so its cached report is asked again.
    fn noted(&self, job: &Job, progress: Progress) -> Progress {
        if let Progress::Done {
            finish: Finish::Succeeded,
            ..
        } = &progress
        {
            self.facts.changed(job.sysid);
        }
        progress
    }
}

/// `false`, always: the agent must never download while the vehicle is armed (I7).
#[derive(Debug, Clone, Copy)]
struct NeverWhileArmed;

impl Serialize for NeverWhileArmed {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(false)
    }
}

/// `dx-software-deploy/1` (`software_deploy/models.py`).
#[derive(Debug, Serialize)]
struct DeployRequest<'a> {
    schema: &'static str,
    request_id: String,
    kind: &'static str,
    vehicle_id: u8,
    version: &'a str,
    build_sha: Option<&'a str>,
    source: DeploySource<'a>,
    policy: DeployPolicy,
}

#[derive(Debug, Serialize)]
struct DeploySource<'a> {
    base_url: &'a str,
    ticket: &'a str,
    bundle_path: String,
    bundle_sha256: &'a str,
    bundle_size: u64,
}

#[derive(Debug, Serialize)]
struct DeployPolicy {
    download: DownloadPolicy,
}

#[derive(Debug, Serialize)]
struct DownloadPolicy {
    allow_armed: NeverWhileArmed,
    /// 0 is unlimited.
    max_kbps: u64,
}

fn payload_of(job: &Job) -> Result<SoftwarePayload, DispatchError> {
    serde_json::from_value(job.payload.clone()).map_err(|_| DispatchError::Rejected {
        reason: "payload_invalid".to_owned(),
        detail: String::new(),
    })
}

fn request_body(send: &Dispatch<'_>, payload: &SoftwarePayload) -> Result<Vec<u8>, DispatchError> {
    let (Some(ticket), Some(base_url)) = (send.ticket.as_ref(), send.base_url) else {
        return Err(DispatchError::Rejected {
            reason: "transfer_unavailable".to_owned(),
            detail: String::new(),
        });
    };
    let request = DeployRequest {
        schema: "dx-software-deploy/1",
        request_id: send.job.id.request_id(),
        kind: "software_deploy",
        vehicle_id: send.job.sysid.get(),
        version: &payload.version,
        build_sha: payload.build_sha.as_deref(),
        source: DeploySource {
            base_url: base_url.trim_end_matches('/'),
            ticket: ticket.expose(),
            bundle_path: TransferRoute::SoftwareBundle.path(&payload.bundle_sha256),
            bundle_sha256: &payload.bundle_sha256,
            bundle_size: payload.bundle_size,
        },
        policy: DeployPolicy {
            download: DownloadPolicy {
                allow_armed: NeverWhileArmed,
                max_kbps: 0,
            },
        },
    };
    Ok(serde_json::to_vec(&request).expect("a deploy request serializes"))
}

/// The submit refusals the agent names (`DeployRefusal`), each failing the job with its word.
const REFUSALS: &[&str] = &[
    "vehicle_armed",
    "flight_state_unknown",
    "flight_state_stale",
    "flight_state_foreign_boot",
    "software_busy",
    "software_unsupported",
    "storage_insufficient",
    "invalid_deploy_request",
    "request_id_reused_with_different_payload",
];

/// Any 4xx without a known word, or one this build cannot read.
const AGENT_REFUSED: &str = "agent_refused";

fn clipped(text: &str) -> String {
    text.chars().take(MAX_DETAIL_CHARS).collect()
}

fn success(status: u16) -> bool {
    (200..300).contains(&status)
}

/// The agent's refusal envelope, FastAPI's `{"detail": {"code", "error", "detail"}}`: its code
/// and detail text.
fn envelope(body: &[u8]) -> Option<(String, String)> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let detail = value.get("detail")?.as_object()?;
    let code = detail.get("code")?.as_str()?.to_owned();
    let text = detail
        .get("detail")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Some((code, text))
}

/// What an agent job state means for the GCS job. Only `committed` succeeds (I5). A job holds
/// its slot until it ends, so the next vehicle of a wave waits for it (DEP-22, O25).
fn progress(word: &str, reason: Option<String>, detail: &str) -> Progress {
    let done = |finish, reason| Progress::Done {
        finish,
        word: word.to_owned(),
        reason,
        detail: clipped(detail),
    };
    match word {
        "committed" => done(Finish::Succeeded, None),
        "failed" | "reverted" => done(Finish::Failed, reason.or_else(|| Some(word.to_owned()))),
        "canceled" => done(Finish::Canceled, reason),
        _ => Progress::Working {
            word: word.to_owned(),
            holds_slot: true,
        },
    }
}

/// The answer to a submit. A known refusal word fails the job whatever the status; any other
/// 4xx fails it as `agent_refused`; anything else may have arrived, so the job stays sent.
fn submitted(reply: &AgentReply) -> Result<Progress, DispatchError> {
    if success(reply.status) {
        let value: Value =
            serde_json::from_slice(&reply.body).map_err(|_| DispatchError::Unreachable)?;
        let word = value
            .get("state")
            .and_then(Value::as_str)
            .ok_or(DispatchError::Unreachable)?;
        return Ok(progress(word, None, ""));
    }
    if let Some((code, detail)) = envelope(&reply.body)
        && REFUSALS.contains(&code.as_str())
    {
        return Err(DispatchError::Rejected {
            reason: code,
            detail: clipped(&detail),
        });
    }
    match reply.status {
        408 | 425 | 429 => Err(DispatchError::Unreachable),
        400..=499 => Err(DispatchError::Rejected {
            reason: AGENT_REFUSED.to_owned(),
            detail: clipped(&String::from_utf8_lossy(&reply.body)),
        }),
        _ => Err(DispatchError::Unreachable),
    }
}

/// One job of the agent's listing, as this kind reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AgentJob {
    job_id: String,
    state: String,
    reason: Option<String>,
    detail: String,
}

/// The agent's job holding `request_id`, from a `GET .../jobs` answer. `Err` when the answer is
/// not a listing this build reads.
fn listed(reply: &AgentReply, request_id: &str) -> Result<Option<AgentJob>, ()> {
    if !success(reply.status) {
        return Err(());
    }
    let value: Value = serde_json::from_slice(&reply.body).map_err(|_| ())?;
    let jobs = value.get("jobs").and_then(Value::as_array).ok_or(())?;
    let text = |job: &Value, key: &str| job.get(key).and_then(Value::as_str).map(str::to_owned);
    Ok(jobs
        .iter()
        .filter(|job| job.get("request_id").and_then(Value::as_str) == Some(request_id))
        .find_map(|job| {
            Some(AgentJob {
                job_id: text(job, "job_id")?,
                state: text(job, "state")?,
                reason: text(job, "reason"),
                detail: text(job, "detail").unwrap_or_default(),
            })
        }))
}

impl JobKindSpec for SoftwareKind {
    fn name(&self) -> &'static str {
        KIND
    }

    fn gate(&self, _job: &Job) -> Gate {
        Gate::Refuse(GuardSite::Ota)
    }

    fn dispatch<'a>(
        &'a self,
        send: Dispatch<'a>,
    ) -> BoxFuture<'a, Result<Progress, DispatchError>> {
        Box::pin(async move {
            let payload = payload_of(send.job)?;
            let body = request_body(&send, &payload)?;
            let reply = self
                .agent
                .submit(send.job.sysid, body)
                .await
                .map_err(|NoAnswer| DispatchError::Unreachable)?;
            submitted(&reply).map(|progress| self.noted(send.job, progress))
        })
    }

    fn observe<'a>(&'a self, job: &'a Job) -> BoxFuture<'a, Result<Progress, ObserveError>> {
        Box::pin(async move {
            let reply = self
                .agent
                .jobs(job.sysid)
                .await
                .map_err(|NoAnswer| ObserveError::Unreachable)?;
            let found = listed(&reply, &job.id.request_id())
                .map_err(|()| ObserveError::Unreachable)?
                .ok_or(ObserveError::NotFound)?;
            let progress = progress(&found.state, found.reason, &found.detail);
            Ok(self.noted(job, progress))
        })
    }

    /// The drone cancels by its own job id, so the listing is read first. A cancel lowers risk
    /// and passes no guard.
    fn cancel<'a>(&'a self, job: &'a Job) -> BoxFuture<'a, CancelAnswer> {
        Box::pin(async move {
            let Ok(reply) = self.agent.jobs(job.sysid).await else {
                return CancelAnswer::Unreachable;
            };
            let found = match listed(&reply, &job.id.request_id()) {
                Ok(Some(found)) => found,
                Ok(None) => return CancelAnswer::NotFound,
                Err(()) => return CancelAnswer::Unreachable,
            };
            let Ok(reply) = self.agent.cancel(job.sysid, found.job_id).await else {
                return CancelAnswer::Unreachable;
            };
            if success(reply.status) {
                return CancelAnswer::Sent;
            }
            match envelope(&reply.body).map(|(code, _)| code).as_deref() {
                Some("already_switched") => CancelAnswer::TooLate,
                Some("job_not_found") => CancelAnswer::NotFound,
                _ => CancelAnswer::Unreachable,
            }
        })
    }

    fn poll_interval(&self) -> Duration {
        self.poll_every
    }
}

pub struct SoftwareParts {
    /// With [`crate::MIGRATIONS`] applied.
    pub store: Store,
    pub engine: Engine,
    pub guard: ArmedGuard,
    pub transfer: Transfer,
    pub facts: Arc<dyn SoftwareFacts>,
    /// `var/drone-releases`.
    pub dir: PathBuf,
    pub seams: Seams,
}

/// The release library, the trusted keys, the compatibility table and the software start.
#[derive(Clone)]
pub struct SoftwareUpdates {
    pub(crate) parts: Arc<SoftwareParts>,
    pub(crate) library: Arc<Library>,
}

impl SoftwareUpdates {
    /// Opens the library at `parts.dir`, sweeping what a crash left: `tmp/`, and bundle files no
    /// row names.
    pub async fn open(parts: SoftwareParts) -> Result<SoftwareUpdates, std::io::Error> {
        let library = Library::open(&parts).await?;
        Ok(SoftwareUpdates {
            parts: Arc::new(parts),
            library: Arc::new(library),
        })
    }

    pub fn routes(&self) -> Routes {
        let spec = |role, audit, assistant| RouteSpec {
            auth: Auth::Session(role),
            audit,
            assistant,
        };
        let read = || Audit::NotAudited("read only");
        Routes::new()
            .route(
                simi_http::handler!(software_library::upload_release),
                spec(
                    Role::Admin,
                    Audit::NotAudited(
                        "the upload writes its own row with what it stored and pruned",
                    ),
                    AssistantClass::Forbidden,
                ),
            )
            .route(
                simi_http::handler!(software_library::list_releases),
                spec(Role::Operator, read(), AssistantClass::Read),
            )
            .route(
                simi_http::handler!(software_library::delete_release),
                spec(
                    Role::Admin,
                    Audit::NotAudited("the delete writes its own row with the bundle it removed"),
                    AssistantClass::Forbidden,
                ),
            )
            .route(
                simi_http::handler!(start::software_compat),
                spec(Role::Operator, read(), AssistantClass::Read),
            )
            .route(
                simi_http::handler!(trust::list_trusted_keys),
                spec(Role::Operator, read(), AssistantClass::Read),
            )
            .route(
                simi_http::handler!(trust::add_trusted_key),
                spec(
                    Role::Admin,
                    Audit::Audited(EventKind::setting("fleet.software.key.add")),
                    AssistantClass::Forbidden,
                ),
            )
            .route(
                simi_http::handler!(trust::remove_trusted_key),
                spec(
                    Role::Admin,
                    Audit::Audited(EventKind::setting("fleet.software.key.remove")),
                    AssistantClass::Forbidden,
                ),
            )
            .with_state(self.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_their_leading_numbers() {
        assert_eq!(compare("1.10", "1.9"), Some(Ordering::Greater));
        assert_eq!(compare("01.2", "1.2.0"), None, "equal releases, other text");
        assert_eq!(compare("1.2.", "1.3"), Some(Ordering::Less));
        assert_eq!(
            compare("99999999999999999999999.1", "99999999999999999999999.0.5"),
            Some(Ordering::Greater),
            "parts longer than 64 bits compare exactly"
        );
        assert_eq!(release("0.0.0"), Some(vec!["0"]));
        assert_eq!(release("v1"), None);
    }

    #[test]
    fn the_newest_of_uncomparable_releases_is_the_later_upload() {
        let uploads = ["1.0.0", "dev", "0.9"];
        assert_eq!(newest(&uploads, |v| v), Some(&"0.9"));
        let uploads = ["0.9", "1.0.0", "0.9.5"];
        assert_eq!(newest(&uploads, |v| v), Some(&"1.0.0"));
        assert_eq!(newest(&[] as &[&str], |v| v), None);
    }

    fn reply(status: u16, body: &str) -> AgentReply {
        AgentReply {
            status,
            body: body.as_bytes().to_vec(),
        }
    }

    #[test]
    fn a_submit_answer_says_whether_the_job_was_taken() {
        let taken = submitted(&reply(202, r#"{"job_id":"sw-1","state":"accepted"}"#));
        assert!(matches!(taken, Ok(Progress::Working { word, .. }) if word == "accepted"));
        assert_eq!(
            submitted(&reply(200, "not json")),
            Err(DispatchError::Unreachable),
            "a 2xx this build cannot read may still be a job the agent took"
        );
        assert_eq!(submitted(&reply(302, "")), Err(DispatchError::Unreachable));
    }

    #[test]
    fn a_listing_finds_the_job_by_request_id_only() {
        let body = r#"{"jobs":[
            {"job_id":"sw-1","request_id":"gcs-a","state":"committed"},
            {"job_id":"sw-2","request_id":"gcs-b","state":"installing","detail":null}
        ]}"#;
        let found = listed(&reply(200, body), "gcs-b").unwrap().unwrap();
        assert_eq!(found.job_id, "sw-2");
        assert_eq!(found.detail, "");
        assert_eq!(listed(&reply(200, body), "gcs-c"), Ok(None));
        assert_eq!(listed(&reply(500, body), "gcs-b"), Err(()));
    }
}
