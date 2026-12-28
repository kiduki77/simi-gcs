//! The assistant: one turn at a time, answers whose values are fact cards, the provider
//! each kind of task goes to, and the providers' state on this PC.
//!
//! The assistant reaches nothing on its own. A provider gets the question, the conversation so
//! far, the turn's evidence rows, and for the length of the turn an MCP credential for the `Read`
//! and card tools. Every `Read` call is a request through the server's own router as the
//! operator, and its result becomes evidence rows the answer cites by address. A card tool's call
//! only drafts an approval card; nothing is written until its owner approves it (G7-03).

mod cards;
mod error;
mod evidence;
mod facts;
mod fast_path;
mod mcp;
mod period;
mod prose;
mod provider;
mod report;
mod routes;
mod settings;
pub mod shell;
mod survey;
mod tools;
mod turn;
mod unit;
pub mod voice;

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;
use sha2::{Digest, Sha256};
use simi_http::Role;
use simi_secrets::{Secret, SecretInfo, Secrets};
use simi_store::{Durability, Store, StoreError};
use time::{OffsetDateTime, UtcOffset};
use utoipa::ToSchema;

pub use cards::{
    AssistantCard, CARD_TTL, CardBasis, CardOutcome, CardRequest, CardRole, CardState, CardStep,
    CardStepOutcome, MAX_BASIS_PER_CARD, MAX_CARDS_PER_TURN, MAX_REQUESTS_PER_CARD, StaleReason,
};
pub use error::AssistantError;
pub use evidence::{AnswerPart, DroppedPart, EvidenceGuess, EvidenceProblem, EvidenceRow};
pub use facts::{FactCard, FactFreshness, FactQuantity, FactValue, is_instant_key};
pub use fast_path::Refusal;
pub use provider::{
    BoxFuture, INSTRUCTIONS, ImageMediaType, Message, Provider, ProviderAnswer, ProviderFailure,
    ProviderRequest, ProviderStatus, RawAnswer, RawFact, RawGuess, Speaker, ToolAccess, TurnImage,
    VEHICLE_RULE,
};
pub use report::{
    AreaVerdict, EventSource, FlightReport, FlightReportRequest, JudgedHeader, JudgedReport,
    REPORT_ASK, REPORT_READ_MAX, REPORT_READ_TIMEOUT, ReportArea, ReportCheck, ReportEvent,
    ReportEvents, ReportGrade, ReportJudgment, ReportNotFlown, ReportSortie, ReportSummary,
    ReportUnavailable, ReportVerdict, SortieRefusal, SummaryUnavailable,
};
pub use settings::{
    AssistantSettings, EnabledProviders, ModelName, ProviderId, TaskKind, TaskRoute, TaskRoutes,
};
pub use survey::{
    MissionName, SurveyChange, SurveyDraft, SurveyField, SurveyTurn, SurveyTurnRun,
    SurveyTurnRunStatus,
};
pub use tools::{MAX_CALLS_PER_TURN, Tool, ToolKind, ToolRegistry};
pub use turn::{
    AnsweredBy, MAX_CONVERSATIONS_PER_USER, MAX_IMAGE_BYTES, OpenSortie, ScreenContext,
    ScreenImage, TurnReply, TurnRequest,
};
pub use unit::FactUnit;

pub const MIGRATIONS: simi_store::MigrationSet =
    simi_store::migrations!("assistant", ["0001_settings", "0002_cards"]);

/// A turn that takes longer than this gives up.
pub const TURN_TIMEOUT: Duration = Duration::from_secs(60);
/// A provider that does not report its state within this long is unreachable.
pub const STATUS_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_KEY_CHARS: usize = 4096;
/// The caller's own preferences, read for their image consent.
const PREFERENCES_PATH: &str = "/api/auth/v1/me/preferences";
const PREFERENCES_READ_MAX: usize = 64 * 1024;
/// Where a provider's CLI reaches the tools, under the assistant's prefix.
pub const MCP_PATH: &str = "/api/assistant/v1/mcp";

/// One adapter per provider.
#[derive(Clone)]
pub struct Providers {
    pub claude_code: Arc<dyn Provider>,
    pub codex: Arc<dyn Provider>,
}

impl Providers {
    fn get(&self, provider: ProviderId) -> &Arc<dyn Provider> {
        match provider {
            ProviderId::ClaudeCode => &self.claude_code,
            ProviderId::Codex => &self.codex,
        }
    }
}

pub type Clock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// Every vehicle this GCS knows now, registered or on a link, with its registered name (`None`
/// for a vehicle only on a link).
pub type Fleet = BTreeMap<u8, Option<String>>;

/// The vehicles this GCS knows now. Asked once at turn start: a `{{vehicle:N}}` token renders,
/// and a card names a vehicle, only for one of them, and their names are withheld in prose.
pub type KnownVehicles = Arc<dyn Fn() -> Fleet + Send + Sync>;

/// How a survey plan call waits for its run: called once per wait with the time the wait may
/// take, and the wait ends when the returned future does. Without one the wait sleeps for that
/// time; tests end it by hook instead.
pub type SurveyWait = Arc<dyn Fn(Duration) -> BoxFuture<'static, ()> + Send + Sync>;

/// A provider as the settings screen shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ProviderEntry {
    pub provider: ProviderId,
    pub enabled: bool,
    pub status: ProviderStatus,
    /// The stored API key, if any. Its value never leaves the server.
    pub key: Option<SecretInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ProviderList {
    pub providers: Vec<ProviderEntry>,
}

#[derive(Clone)]
pub struct Assistant {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    secrets: Secrets,
    providers: Providers,
    clock: Clock,
    conversations: Mutex<turn::Conversations>,
    /// Set once the whole router exists, since the tools are called through it.
    toolbox: OnceLock<tools::Toolbox>,
    /// Set once the fleet exists. Until then no vehicle token renders.
    vehicles: OnceLock<KnownVehicles>,
    /// Running turns that may call tools, by the SHA-256 of their MCP credential, so looking one
    /// up compares no secret byte by byte.
    grants: Mutex<HashMap<CredentialKey, Arc<tools::Grant>>>,
    /// Set once at serve. Until then the speech routes answer 503.
    voice: OnceLock<voice::Voice>,
    /// Set once this process recovered cut-off cards and pruned old ones.
    cards_ready: tokio::sync::OnceCell<()>,
    survey_wait: OnceLock<SurveyWait>,
}

type CredentialKey = [u8; 32];

fn credential_key(credential: &str) -> CredentialKey {
    Sha256::digest(credential.as_bytes()).into()
}

/// Who asks for a turn.
#[derive(Debug, Clone)]
pub struct Caller {
    pub user_id: i64,
    pub role: Role,
    /// The session cookie the gate authenticated this request by. Tool calls carry it.
    pub session: Option<Secret>,
}

/// Removes a turn's grant when the turn ends, however it ends.
struct GrantGuard<'a> {
    assistant: &'a Assistant,
    key: CredentialKey,
}

impl Drop for GrantGuard<'_> {
    fn drop(&mut self) {
        self.assistant
            .inner
            .grants
            .lock()
            .expect("grants lock")
            .remove(&self.key);
    }
}

/// "자동 측량" and the operator's local date and time, for a survey card with no name.
fn default_mission_name(now: OffsetDateTime) -> String {
    format!(
        "자동 측량 {:04}-{:02}-{:02} {:02}:{:02}",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute()
    )
}

fn now_ms(at: SystemTime) -> i64 {
    at.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

impl Assistant {
    /// `store` must have [`MIGRATIONS`] applied. Provider keys live in `secrets` under
    /// `secret://assistant/<provider>`.
    pub fn new(store: Store, secrets: Secrets, providers: Providers, clock: Clock) -> Assistant {
        Assistant {
            inner: Arc::new(Inner {
                store,
                secrets,
                providers,
                clock,
                conversations: Mutex::new(turn::Conversations::default()),
                toolbox: OnceLock::new(),
                vehicles: OnceLock::new(),
                grants: Mutex::new(HashMap::new()),
                voice: OnceLock::new(),
                cards_ready: tokio::sync::OnceCell::new(),
                survey_wait: OnceLock::new(),
            }),
        }
    }

    pub fn routes(&self) -> simi_http::Routes {
        routes::routes(self.clone())
    }

    /// Gives the assistant its tools: `registry`, called through `router`, which must be the
    /// router the server serves (Host check and gate included). Until this is called a turn has
    /// no tools.
    ///
    /// # Panics
    ///
    /// When called twice.
    pub fn connect_tools(&self, registry: ToolRegistry, router: axum::Router) {
        assert!(
            self.inner
                .toolbox
                .set(tools::Toolbox::new(registry, router))
                .is_ok(),
            "the assistant's tools are connected once"
        );
    }

    /// Tells the assistant which vehicles this GCS knows, from the registry and the live fleet,
    /// not from anything a tool answered.
    ///
    /// # Panics
    ///
    /// When called twice.
    pub fn connect_vehicles(&self, vehicles: KnownVehicles) {
        assert!(
            self.inner.vehicles.set(vehicles).is_ok(),
            "the assistant's vehicles are connected once"
        );
    }

    /// Gives the assistant its speech routes. Until this is called, transcribe answers
    /// `speech_model_missing` and synthesize answers `speech_voice_missing`.
    ///
    /// # Panics
    ///
    /// When called twice.
    pub fn connect_voice(&self, voice: voice::Voice) {
        assert!(
            self.inner.voice.set(voice).is_ok(),
            "the assistant's voice is connected once"
        );
    }

    pub(crate) fn voice(&self) -> Option<&voice::Voice> {
        self.inner.voice.get()
    }

    /// Replaces how a survey plan call waits for its run.
    ///
    /// # Panics
    ///
    /// When called twice.
    pub fn set_survey_wait(&self, wait: SurveyWait) {
        assert!(
            self.inner.survey_wait.set(wait).is_ok(),
            "the survey wait is set once"
        );
    }

    fn known_vehicles(&self) -> Fleet {
        self.inner
            .vehicles
            .get()
            .map(|known| known())
            .unwrap_or_default()
    }

    /// The grant a running turn's MCP credential names.
    pub(crate) fn grant(&self, credential: &str) -> Option<Arc<tools::Grant>> {
        self.inner
            .grants
            .lock()
            .expect("grants lock")
            .get(&credential_key(credential))
            .cloned()
    }

    fn open_grant(
        &self,
        session: Secret,
        role: Role,
        survey: Option<survey::TurnSurvey>,
    ) -> (GrantGuard<'_>, Arc<tools::Grant>, ToolAccess) {
        let credential = turn::new_id();
        let key = credential_key(&credential);
        let grant = Arc::new(tools::Grant::new(session, role, survey));
        self.inner
            .grants
            .lock()
            .expect("grants lock")
            .insert(key, Arc::clone(&grant));
        let tool_names = self
            .inner
            .toolbox
            .get()
            .map(|toolbox| {
                toolbox
                    .registry
                    .iter()
                    .filter(|tool| tool.reached_by(role))
                    .map(|tool| tool.name.clone())
                    .collect()
            })
            .unwrap_or_default();
        let access = ToolAccess {
            credential: Secret::new(credential),
            tool_names,
        };
        (
            GrantGuard {
                assistant: self,
                key,
            },
            grant,
            access,
        )
    }

    pub async fn settings(&self) -> Result<AssistantSettings, AssistantError> {
        Ok(self
            .inner
            .store
            .read(|conn| settings::load(conn).map_err(StoreError::from))
            .await?)
    }

    pub async fn replace_settings(
        &self,
        settings: AssistantSettings,
    ) -> Result<AssistantSettings, AssistantError> {
        let saved = settings.clone();
        self.inner
            .store
            .write(Durability::Critical, move |tx| {
                settings::save(tx, &saved).map_err(StoreError::from)
            })
            .await?;
        Ok(settings)
    }

    async fn key(&self, provider: ProviderId) -> Option<Secret> {
        self.inner.secrets.lock().await.get(&provider.secret_key())
    }

    async fn status(&self, provider: ProviderId) -> ProviderStatus {
        let key = self.key(provider).await;
        let status = self.inner.providers.get(provider).status(key.as_ref());
        tokio::time::timeout(STATUS_TIMEOUT, status)
            .await
            .unwrap_or(ProviderStatus::Unreachable)
    }

    /// Every provider's state now, as a route is chosen by.
    async fn statuses(&self) -> BTreeMap<ProviderId, ProviderStatus> {
        let mut statuses = BTreeMap::new();
        for provider in ProviderId::ALL {
            statuses.insert(provider, self.status(provider).await);
        }
        statuses
    }

    pub async fn providers(&self) -> Result<ProviderList, AssistantError> {
        let settings = self.settings().await?;
        let mut providers = Vec::new();
        for provider in ProviderId::ALL {
            let key = self.inner.secrets.lock().await.info(&provider.secret_key());
            providers.push(ProviderEntry {
                provider,
                enabled: settings.enabled.get(provider),
                status: self.status(provider).await,
                key,
            });
        }
        Ok(ProviderList { providers })
    }

    pub async fn set_key(
        &self,
        provider: ProviderId,
        key: &Secret,
    ) -> Result<SecretInfo, AssistantError> {
        let chars = key.expose().chars().count();
        if key.expose().trim().is_empty() || chars > MAX_KEY_CHARS {
            return Err(AssistantError::InvalidProviderKey);
        }
        let now = now_ms((self.inner.clock)());
        self.inner
            .secrets
            .lock()
            .await
            .set(&provider.secret_key(), key, now)
            .map_err(|error| {
                tracing::error!(%error, "assistant provider key not saved");
                AssistantError::Storage
            })
    }

    pub async fn clear_key(&self, provider: ProviderId) -> Result<(), AssistantError> {
        self.inner
            .secrets
            .lock()
            .await
            .remove(&[provider.secret_key()])
            .map_err(|error| {
                tracing::error!(%error, "assistant provider key not removed");
                AssistantError::Storage
            })
    }

    /// Closes a conversation of `user_id`'s.
    pub fn close_conversation(&self, user_id: i64, id: &str) -> Result<(), AssistantError> {
        let closed = self
            .inner
            .conversations
            .lock()
            .expect("conversations lock")
            .close(user_id, id);
        if closed {
            Ok(())
        } else {
            Err(AssistantError::ConversationNotFound)
        }
    }

    /// Whether the caller's own preferences, read now through the router with their session,
    /// say `external_image_consent: true`. Anything else, a failed read included, is no.
    async fn image_consented(&self, session: Option<&Secret>) -> bool {
        let (Some(toolbox), Some(session)) = (self.inner.toolbox.get(), session) else {
            return false;
        };
        let read = toolbox
            .exchange(
                &axum::http::Method::GET,
                PREFERENCES_PATH,
                None,
                session,
                PREFERENCES_READ_MAX,
            )
            .await;
        read.status == Some(200)
            && read
                .body
                .is_some_and(|body| body["external_image_consent"] == true)
    }

    /// One turn for `caller`. When a tool call finds the caller's session ended, the
    /// conversation is closed and the turn answers [`AssistantError::SessionEnded`]. The cards
    /// the turn drafted are stored only when it answers. A turn with an image reaches a provider
    /// only when the caller's own consent reads true, once, just before the provider call.
    pub async fn turn(
        &self,
        caller: Caller,
        request: TurnRequest,
    ) -> Result<TurnReply, AssistantError> {
        let started = Instant::now();
        let user_id = caller.user_id;
        let task = if request.image.is_some() {
            TaskKind::Image
        } else {
            turn::classify(request.utterance())
        };
        let (history, survey_run) = match request.conversation_id.as_deref() {
            Some(id) => {
                let mut conversations =
                    self.inner.conversations.lock().expect("conversations lock");
                let history = conversations
                    .history(user_id, id, started)
                    .ok_or(AssistantError::ConversationNotFound)?;
                (history, conversations.survey_run(user_id, id))
            }
            None => (Vec::new(), None),
        };
        let offset =
            UtcOffset::from_whole_seconds(i32::from(request.utc_offset_minutes.get()) * 60)
                .expect("offsets are bounded to ±14 h");
        let now = OffsetDateTime::from((self.inner.clock)()).to_offset(offset);
        let turn_rows = period::turn_rows(now, request.utterance(), &request.context);
        let fleet = self.known_vehicles();
        if let Some(refusal) = fast_path::vehicle_command(request.utterance()) {
            let conversation_id = self.remember(user_id, &request, None, &[], None);
            return Ok(TurnReply {
                conversation_id,
                task,
                answered_by: AnsweredBy::FastPath,
                refusal: Some(refusal),
                reply: None,
                withheld: None,
                facts: Vec::new(),
                guesses: Vec::new(),
                next_checks: Vec::new(),
                dropped: Vec::new(),
                evidence: turn_rows,
                cards: Vec::new(),
                survey: request.survey.as_ref().map(SurveyTurn::echo),
            });
        }
        let settings = self.settings().await?;
        let statuses = self.statuses().await;
        let (provider, model, tools) =
            turn::route_for(task, &settings, |provider| statuses[&provider])
                .ok_or(AssistantError::NoProvider)?;
        let image = match request.image.clone() {
            Some(image) if self.image_consented(caller.session.as_ref()).await => {
                Some(image.into_inner())
            }
            Some(_) => return Err(AssistantError::ImageConsentRequired),
            None => None,
        };
        let turn_survey = request.survey.as_ref().map(|draft| {
            survey::TurnSurvey::new(
                draft,
                request.utterance(),
                survey_run,
                default_mission_name(now),
                started + TURN_TIMEOUT,
            )
        });
        let grant = caller
            .session
            .filter(|_| tools && self.inner.toolbox.get().is_some())
            .map(|session| self.open_grant(session, caller.role, turn_survey));
        let provider_request = ProviderRequest {
            instructions: INSTRUCTIONS,
            task,
            model,
            tools: grant.as_ref().map(|(_, _, access)| access.clone()),
            history,
            utterance: request.utterance().to_owned(),
            evidence: turn_rows.clone(),
            image,
        };
        let key = self.key(provider).await;
        let answer = tokio::time::timeout(
            TURN_TIMEOUT,
            self.inner
                .providers
                .get(provider)
                .answer(provider_request, key),
        )
        .await;
        let (results, drafts, surveyed) = match grant {
            Some((guard, grant, _)) => {
                drop(guard);
                let answered = matches!(answer, Ok(Ok(_))) && !grant.session_ended();
                let surveyed = survey::finish(self, &grant, answered).await;
                if grant.session_ended() {
                    if let Some(id) = request.conversation_id.as_deref() {
                        let _ = self.close_conversation(user_id, id);
                    }
                    return Err(AssistantError::SessionEnded);
                }
                (grant.results(), grant.take_drafts(), surveyed)
            }
            None => (Vec::new(), Vec::new(), None),
        };
        let answer = answer
            .map_err(|_| AssistantError::TurnTimeout(provider))?
            .map_err(|failure| match failure {
                ProviderFailure::Unreachable => AssistantError::Unreachable(provider),
                ProviderFailure::RateLimited => AssistantError::RateLimited(provider),
                ProviderFailure::BadAnswer => AssistantError::OutputRejected(provider),
            })?;
        let cards = self.store_drafts(user_id, drafts).await?;
        let checked = evidence::check(
            answer.answer,
            &facts::FactSource {
                turn_rows: &turn_rows,
                turn_at_ms: now_ms(now.into()),
                calls: &results,
                fleet: &fleet,
            },
        );
        let mut evidence = turn_rows;
        for result in results {
            evidence.extend(result.rows);
        }
        let (survey, survey_run) = match surveyed {
            Some(finished) => (Some(finished.turn), finished.remember),
            None => (request.survey.as_ref().map(SurveyTurn::echo), None),
        };
        let conversation_id = self.remember(
            user_id,
            &request,
            checked.reply.as_deref(),
            &checked.facts,
            survey_run,
        );
        Ok(TurnReply {
            conversation_id,
            task,
            answered_by: AnsweredBy::Provider {
                provider,
                model: answer.model,
            },
            refusal: None,
            reply: checked.reply,
            withheld: checked.withheld,
            facts: checked.facts,
            guesses: checked.guesses,
            next_checks: checked.next_checks,
            dropped: checked.dropped,
            evidence,
            cards,
            survey,
        })
    }

    fn remember(
        &self,
        user_id: i64,
        request: &TurnRequest,
        reply: Option<&str>,
        facts: &[FactCard],
        survey_run: Option<survey::RememberedRun>,
    ) -> String {
        self.inner
            .conversations
            .lock()
            .expect("conversations lock")
            .remember(
                user_id,
                request.conversation_id.as_deref(),
                Message {
                    speaker: Speaker::Operator,
                    text: request.utterance().to_owned(),
                },
                turn::remembered(reply, facts),
                survey_run,
                Instant::now(),
            )
    }
}

/// Every error type of this crate with its `parity/error_semantics/table.tsv` claims.
pub fn error_situations() -> Vec<simi_http::ErrorSituations> {
    vec![simi_http::situations_of::<crate::error::AssistantError>()]
}
