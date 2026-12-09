//! The assistant: one turn at a time, answers checked against the turn's evidence, the provider
//! each kind of task goes to, and the providers' state on this PC.
//!
//! The assistant reaches nothing on its own. In this unit it has no tools at all: a provider gets
//! only the question, the conversation so far, and the evidence rows. Read tools over the HTTP
//! routes arrive with G7-02 and approval cards with G7-03.

mod error;
mod evidence;
mod period;
mod provider;
mod routes;
mod settings;
mod turn;
mod unit;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;
use simi_secrets::{Secret, SecretInfo, Secrets};
use simi_store::{Durability, Store, StoreError};
use time::{OffsetDateTime, UtcOffset};
use utoipa::ToSchema;

pub use error::AssistantError;
pub use evidence::{
    AnswerPart, DroppedPart, EvidenceFact, EvidenceGuess, EvidenceProblem, EvidenceRow,
};
pub use provider::{
    BoxFuture, Message, Provider, ProviderAnswer, ProviderFailure, ProviderRequest, ProviderStatus,
    RawAnswer, RawFact, RawGuess, Speaker,
};
pub use settings::{
    AssistantSettings, EnabledProviders, ModelName, ProviderId, TaskKind, TaskRoute, TaskRoutes,
};
pub use turn::{
    AnsweredBy, MAX_CONVERSATIONS_PER_USER, OpenSortie, ScreenContext, TurnReply, TurnRequest,
};

pub const MIGRATIONS: simi_store::MigrationSet =
    simi_store::migrations!("assistant", ["0001_settings"]);

/// A turn that takes longer than this gives up.
pub const TURN_TIMEOUT: Duration = Duration::from_secs(60);
/// A provider that does not report its state within this long is unreachable.
pub const STATUS_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_KEY_CHARS: usize = 4096;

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
            }),
        }
    }

    pub fn routes(&self) -> simi_http::Routes {
        routes::routes(self.clone())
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

    pub async fn turn(
        &self,
        user_id: i64,
        request: TurnRequest,
    ) -> Result<TurnReply, AssistantError> {
        let task = turn::classify(request.utterance());
        let settings = self.settings().await?;
        let mut statuses = BTreeMap::new();
        for provider in ProviderId::ALL {
            statuses.insert(provider, self.status(provider).await);
        }
        let (provider, model, tools) =
            turn::route_for(task, &settings, |provider| statuses[&provider])
                .ok_or(AssistantError::NoProvider)?;
        let history = match request.conversation_id.as_deref() {
            Some(id) => self
                .inner
                .conversations
                .lock()
                .expect("conversations lock")
                .history(user_id, id, Instant::now())
                .ok_or(AssistantError::ConversationNotFound)?,
            None => Vec::new(),
        };
        let offset =
            UtcOffset::from_whole_seconds(i32::from(request.utc_offset_minutes.get()) * 60)
                .expect("offsets are bounded to ±14 h");
        let now = OffsetDateTime::from((self.inner.clock)()).to_offset(offset);
        let evidence = evidence::Evidence::new(
            period::turn_rows(now, request.utterance(), &request.context),
            now,
        );
        let provider_request = ProviderRequest {
            task,
            model,
            tools,
            history,
            utterance: request.utterance().to_owned(),
            evidence: evidence.rows().to_vec(),
        };
        let key = self.key(provider).await;
        let answer = tokio::time::timeout(
            TURN_TIMEOUT,
            self.inner
                .providers
                .get(provider)
                .answer(provider_request, key),
        )
        .await
        .map_err(|_| AssistantError::TurnTimeout(provider))?
        .map_err(|failure| match failure {
            ProviderFailure::Unreachable => AssistantError::Unreachable(provider),
            ProviderFailure::RateLimited => AssistantError::RateLimited(provider),
            ProviderFailure::BadAnswer => AssistantError::OutputRejected(provider),
        })?;
        let checked = evidence.check(answer.answer);
        let conversation_id = self
            .inner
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
                turn::remembered(checked.reply.as_deref(), &checked.facts),
                Instant::now(),
            );
        Ok(TurnReply {
            conversation_id,
            task,
            answered_by: AnsweredBy {
                provider,
                model: answer.model,
            },
            reply: checked.reply,
            withheld: checked.withheld,
            facts: checked.facts,
            guesses: checked.guesses,
            next_checks: checked.next_checks,
            dropped: checked.dropped,
            evidence: evidence.into_rows(),
        })
    }
}
