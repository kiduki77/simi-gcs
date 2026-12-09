//! One assistant turn: pick the task kind and provider, ask the provider with the turn's
//! evidence, and keep only what the evidence confirms.

use std::collections::{HashMap, VecDeque};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::evidence::{DroppedPart, EvidenceFact, EvidenceGuess, EvidenceProblem, EvidenceRow};
use crate::provider::{Message, ProviderStatus, Speaker};
use crate::settings::{AssistantSettings, ModelName, ProviderId, TaskKind};

pub const MAX_UTTERANCE_CHARS: usize = 500;
const MAX_ROUTE_CHARS: usize = 300;
const MAX_REF_CHARS: usize = 128;
/// UTC-12:00 to UTC+14:00, the offsets in use.
const OFFSET_MINUTES: std::ops::RangeInclusive<i16> = -720..=840;
const HISTORY_MESSAGES: usize = 10;
const CONVERSATION_IDLE: std::time::Duration = std::time::Duration::from_secs(8 * 60 * 60);

/// What the operator said: 1 to 500 characters, not blank.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(try_from = "String")]
#[schema(value_type = String)]
pub struct Utterance(String);

impl TryFrom<String> for Utterance {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let text = text.trim().to_owned();
        if text.is_empty() || text.chars().count() > MAX_UTTERANCE_CHARS {
            return Err("an utterance is 1 to 500 characters");
        }
        Ok(Utterance(text))
    }
}

/// A short reference from the screen, 1 to 128 characters.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(try_from = "String")]
#[schema(value_type = String)]
pub struct ScreenRef(String);

impl TryFrom<String> for ScreenRef {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        if text.is_empty() || text.chars().count() > MAX_REF_CHARS {
            return Err("a reference is 1 to 128 characters");
        }
        Ok(ScreenRef(text))
    }
}

/// The screen path, at most 300 characters.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(try_from = "String")]
#[schema(value_type = String)]
pub struct ScreenRoute(String);

impl TryFrom<String> for ScreenRoute {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        if text.chars().count() > MAX_ROUTE_CHARS {
            return Err("a route is at most 300 characters");
        }
        Ok(ScreenRoute(text))
    }
}

/// Minutes east of UTC on the operator's clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(try_from = "i16")]
#[schema(value_type = i16, minimum = -720, maximum = 840)]
pub struct UtcOffsetMinutes(i16);

impl UtcOffsetMinutes {
    pub fn get(self) -> i16 {
        self.0
    }
}

impl TryFrom<i16> for UtcOffsetMinutes {
    type Error = &'static str;

    fn try_from(minutes: i16) -> Result<Self, Self::Error> {
        if OFFSET_MINUTES.contains(&minutes) {
            Ok(UtcOffsetMinutes(minutes))
        } else {
            Err("an offset is -720 to 840 minutes")
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct OpenSortie {
    #[schema(value_type = String)]
    pub device_id: ScreenRef,
    #[schema(value_type = String)]
    pub sortie_id: ScreenRef,
}

/// Where the operator was when they asked.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ScreenContext {
    #[schema(value_type = String)]
    pub route: ScreenRoute,
    /// The selected vehicle.
    pub sysid: Option<u8>,
    pub sortie: Option<OpenSortie>,
}

impl ScreenContext {
    pub(crate) fn route(&self) -> &str {
        &self.route.0
    }

    pub(crate) fn sortie_refs(&self) -> Option<(&str, &str)> {
        self.sortie
            .as_ref()
            .map(|sortie| (sortie.device_id.0.as_str(), sortie.sortie_id.0.as_str()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TurnRequest {
    #[schema(value_type = String)]
    pub utterance: Utterance,
    /// Absent: start a new conversation.
    pub conversation_id: Option<String>,
    /// So "지난주" means the operator's week.
    #[schema(value_type = i16)]
    pub utc_offset_minutes: UtcOffsetMinutes,
    pub context: ScreenContext,
}

impl TurnRequest {
    pub(crate) fn utterance(&self) -> &str {
        &self.utterance.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AnsweredBy {
    pub provider: ProviderId,
    /// As the provider names it.
    pub model: String,
}

/// A checked answer and the rows it was checked against.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct TurnReply {
    pub conversation_id: String,
    pub task: TaskKind,
    pub answered_by: AnsweredBy,
    /// Absent when the model wrote none or the check hid it.
    pub reply: Option<String>,
    /// Why the check hid the reply. The screen says so and offers to ask again.
    pub withheld: Option<EvidenceProblem>,
    pub facts: Vec<EvidenceFact>,
    pub guesses: Vec<EvidenceGuess>,
    pub next_checks: Vec<String>,
    /// Facts, guesses, and next checks the check removed, and why.
    pub dropped: Vec<DroppedPart>,
    /// Every row of this turn.
    pub evidence: Vec<EvidenceRow>,
}

const EXPLAIN_WORDS: &[&str] = &[
    "왜", "이유", "원인", "안 돼", "안돼", "안 되", "안되", "실패", "거부", "why", "reason",
    "cause", "fail", "won't", "can't", "cannot", "doesn't",
];
const SUMMARY_WORDS: &[&str] = &[
    "요약",
    "정리",
    "비효율",
    "낭비",
    "보고서",
    "리포트",
    "분석",
    "재점검",
    "재촬영",
    "report",
    "summar",
    "analy",
    "inefficien",
];

/// The kind of task a question is. Images arrive with the survey assistant (G7-07).
pub fn classify(utterance: &str) -> TaskKind {
    let text = utterance.to_lowercase();
    if SUMMARY_WORDS.iter().any(|word| text.contains(word)) {
        TaskKind::Summary
    } else if EXPLAIN_WORDS.iter().any(|word| text.contains(word)) {
        TaskKind::Explain
    } else {
        TaskKind::Lookup
    }
}

/// Where a task goes: its own provider when that is on and ready, else the other one with its
/// default model, since a model name does not carry across providers.
pub fn route_for(
    task: TaskKind,
    settings: &AssistantSettings,
    status: impl Fn(ProviderId) -> ProviderStatus,
) -> Option<(ProviderId, Option<ModelName>, bool)> {
    let wanted = settings.routes.get(task);
    let usable =
        |provider| settings.enabled.get(provider) && status(provider) == ProviderStatus::Ready;
    if usable(wanted.provider) {
        return Some((wanted.provider, wanted.model.clone(), wanted.tools));
    }
    ProviderId::ALL
        .into_iter()
        .filter(|&provider| provider != wanted.provider)
        .find(|&provider| usable(provider))
        .map(|provider| (provider, None, wanted.tools))
}

struct Conversation {
    owner: i64,
    history: VecDeque<Message>,
    used: Instant,
}

/// Open conversations, in memory. Only the owner may continue or close one.
#[derive(Default)]
pub(crate) struct Conversations {
    open: HashMap<String, Conversation>,
}

impl Conversations {
    /// The conversation's history, or a new conversation when `id` is `None`. `None` back means
    /// no conversation by that id belongs to `owner`.
    pub(crate) fn begin(
        &mut self,
        owner: i64,
        id: Option<&str>,
        now: Instant,
    ) -> Option<(String, Vec<Message>)> {
        self.open
            .retain(|_, conversation| now.duration_since(conversation.used) < CONVERSATION_IDLE);
        match id {
            Some(id) => {
                let conversation = self.open.get_mut(id).filter(|c| c.owner == owner)?;
                conversation.used = now;
                Some((
                    id.to_owned(),
                    conversation.history.iter().cloned().collect(),
                ))
            }
            None => {
                let id = new_id();
                self.open.insert(
                    id.clone(),
                    Conversation {
                        owner,
                        history: VecDeque::new(),
                        used: now,
                    },
                );
                Some((id, Vec::new()))
            }
        }
    }

    pub(crate) fn remember(&mut self, id: &str, said: Message, answered: Option<Message>) {
        let Some(conversation) = self.open.get_mut(id) else {
            return;
        };
        conversation.history.push_back(said);
        conversation.history.extend(answered);
        while conversation.history.len() > HISTORY_MESSAGES {
            conversation.history.pop_front();
        }
    }

    /// Whether a conversation of `owner`'s was closed.
    pub(crate) fn close(&mut self, owner: i64, id: &str) -> bool {
        if self.open.get(id).is_some_and(|c| c.owner == owner) {
            self.open.remove(id);
            true
        } else {
            false
        }
    }
}

/// What the next turn's model is told this turn answered. Never more than the check kept.
pub(crate) fn remembered(reply: &TurnReply) -> Option<Message> {
    let text = match &reply.reply {
        Some(text) => text.clone(),
        None if !reply.facts.is_empty() => reply
            .facts
            .iter()
            .map(|fact| format!("{} {}={}", fact.source_id, fact.field, fact.value))
            .collect::<Vec<_>>()
            .join("; "),
        None => return None,
    };
    Some(Message {
        speaker: Speaker::Assistant,
        text,
    })
}

fn new_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the OS has randomness");
    hex::encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::TaskRoute;

    #[test]
    fn questions_sort_into_task_kinds() {
        assert_eq!(classify("3번 기체 배터리 몇이야"), TaskKind::Lookup);
        assert_eq!(classify("왜 시동이 안 걸려?"), TaskKind::Explain);
        assert_eq!(classify("어제 비행 요약해 줘"), TaskKind::Summary);
    }

    #[test]
    fn a_task_falls_back_to_the_other_ready_provider_with_its_default_model() {
        let mut settings = AssistantSettings::default();
        settings.enabled.claude_code = true;
        settings.enabled.codex = true;
        settings.routes.lookup = TaskRoute {
            provider: ProviderId::ClaudeCode,
            model: Some(ModelName::try_from("claude-sonnet-5-5".to_owned()).unwrap()),
            tools: true,
        };
        let only_codex = |provider| match provider {
            ProviderId::Codex => ProviderStatus::Ready,
            ProviderId::ClaudeCode => ProviderStatus::Unreachable,
        };
        assert_eq!(
            route_for(TaskKind::Lookup, &settings, only_codex),
            Some((ProviderId::Codex, None, true))
        );
        settings.enabled.codex = false;
        assert_eq!(route_for(TaskKind::Lookup, &settings, only_codex), None);
    }

    #[test]
    fn a_conversation_answers_only_its_owner() {
        let mut conversations = Conversations::default();
        let now = Instant::now();
        let (id, _) = conversations.begin(1, None, now).unwrap();
        assert!(conversations.begin(2, Some(&id), now).is_none());
        assert!(!conversations.close(2, &id));
        assert!(conversations.begin(1, Some(&id), now).is_some());
        assert!(conversations.close(1, &id));
        assert!(conversations.begin(1, Some(&id), now).is_none());
    }
}
