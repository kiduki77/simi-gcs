//! One assistant turn: pick the task kind and provider, ask the provider with the turn's
//! evidence, and keep only what the evidence confirms.

use std::collections::{HashMap, VecDeque};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::cards::AssistantCard;
use crate::evidence::{DroppedPart, EvidenceGuess, EvidenceProblem, EvidenceRow};
use crate::facts::FactCard;
use crate::fast_path::Refusal;
use crate::provider::{ImageMediaType, Message, ProviderStatus, Speaker, TurnImage};
use crate::settings::{AssistantSettings, ModelName, ProviderId, TaskKind};
use crate::survey::{RememberedRun, SurveyDraft, SurveyTurn};

pub const MAX_UTTERANCE_CHARS: usize = 500;
/// The most a turn's image may be, decoded. A 1280x960 JPEG map snapshot is 0.3 to 0.6 MiB.
pub const MAX_IMAGE_BYTES: usize = 1024 * 1024;
const MAX_ROUTE_CHARS: usize = 300;
const MAX_REF_CHARS: usize = 128;
/// UTC-12:00 to UTC+14:00, the offsets in use.
const OFFSET_MINUTES: std::ops::RangeInclusive<i16> = -720..=840;
const HISTORY_MESSAGES: usize = 10;
const CONVERSATION_IDLE: std::time::Duration = std::time::Duration::from_secs(8 * 60 * 60);
/// Open conversations one user may hold. A new one closes their least recently used.
pub const MAX_CONVERSATIONS_PER_USER: usize = 8;
const MAX_CONVERSATIONS: usize = 256;
const MAX_REMEMBERED_CHARS: usize = 2000;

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

impl ScreenRef {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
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
    /// A map image for this turn alone. It reaches a provider only when the caller turned on
    /// `external_image_consent` in their own preferences.
    #[schema(value_type = Option<TurnImage>)]
    pub image: Option<ScreenImage>,
    /// The auto-survey form, from the survey screen.
    pub survey: Option<SurveyDraft>,
}

impl TurnRequest {
    pub(crate) fn utterance(&self) -> &str {
        &self.utterance.0
    }
}

/// A PNG or JPEG of at most 1 MiB, its standard base64 decoding to bytes that start as the
/// media type says.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "TurnImage")]
pub struct ScreenImage(TurnImage);

impl ScreenImage {
    pub(crate) fn into_inner(self) -> TurnImage {
        self.0
    }
}

impl TryFrom<TurnImage> for ScreenImage {
    type Error = &'static str;

    fn try_from(image: TurnImage) -> Result<Self, Self::Error> {
        use base64::Engine as _;
        const REFUSED: &str = "an image is a PNG or JPEG of at most 1 MiB, in standard base64";
        if image.data.len() > MAX_IMAGE_BYTES.div_ceil(3) * 4 {
            return Err(REFUSED);
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&image.data)
            .map_err(|_| REFUSED)?;
        let magic: &[u8] = match image.media_type {
            ImageMediaType::Png => b"\x89PNG\r\n\x1a\n",
            ImageMediaType::Jpeg => &[0xFF, 0xD8, 0xFF],
        };
        if bytes.len() > MAX_IMAGE_BYTES || !bytes.starts_with(magic) {
            return Err(REFUSED);
        }
        Ok(ScreenImage(image))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "by", rename_all = "snake_case")]
pub enum AnsweredBy {
    /// A rule answered before any model, such as refusing a vehicle command.
    FastPath,
    Provider {
        provider: ProviderId,
        /// As the provider names it.
        model: String,
    },
}

/// A checked answer, its fact cards, and the rows of the turn.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct TurnReply {
    pub conversation_id: String,
    pub task: TaskKind,
    pub answered_by: AnsweredBy,
    /// Set when the turn was refused without asking a model.
    pub refusal: Option<Refusal>,
    /// Plain text, shown verbatim and never rendered as Markdown or HTML: a screen puts it in a
    /// text node. Absent when the model wrote none or the check hid it.
    pub reply: Option<String>,
    /// Why the check hid the reply. The screen says so and offers to ask again. The cards still
    /// show.
    pub withheld: Option<EvidenceProblem>,
    /// Every value the reply shows, each read from a row the server kept this turn.
    pub facts: Vec<FactCard>,
    pub guesses: Vec<EvidenceGuess>,
    /// Plain text, shown verbatim like `reply`.
    pub next_checks: Vec<String>,
    /// Facts, guesses, and next checks the check removed, and why.
    pub dropped: Vec<DroppedPart>,
    /// Every row of this turn.
    pub evidence: Vec<EvidenceRow>,
    /// The approval cards this turn drafted, pending until their owner approves them. They show
    /// even when the check hid the reply.
    pub cards: Vec<AssistantCard>,
    /// The survey form after this turn, for a turn that sent one.
    pub survey: Option<SurveyTurn>,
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
    id: String,
    history: VecDeque<Message>,
    used: Instant,
    /// The last survey run the conversation started.
    survey_run: Option<RememberedRun>,
}

/// Open conversations, in memory, each owner's least recently used first. Only the owner may
/// continue or close one. A conversation opens only once its first turn was answered.
#[derive(Default)]
pub(crate) struct Conversations {
    by_owner: HashMap<i64, VecDeque<Conversation>>,
    count: usize,
}

impl Conversations {
    /// The history of `owner`'s conversation `id`. `None`: there is none, or it sat idle too long.
    pub(crate) fn history(&mut self, owner: i64, id: &str, now: Instant) -> Option<Vec<Message>> {
        let open = self.by_owner.get(&owner)?;
        let at = open.iter().position(|c| c.id == id)?;
        if now.duration_since(open[at].used) >= CONVERSATION_IDLE {
            self.take(owner, at);
            return None;
        }
        Some(open[at].history.iter().cloned().collect())
    }

    /// The last survey run `owner`'s conversation `id` started.
    pub(crate) fn survey_run(&self, owner: i64, id: &str) -> Option<RememberedRun> {
        self.by_owner
            .get(&owner)?
            .iter()
            .find(|c| c.id == id)?
            .survey_run
            .clone()
    }

    /// Records an answered turn and returns its conversation id. With `id` `None` a conversation
    /// opens, closing the owner's least recently used one past the per-user cap, or the least
    /// recently used of all past the global cap. A conversation closed during the turn stays
    /// closed. `survey_run`, when given, replaces the run the conversation keeps.
    pub(crate) fn remember(
        &mut self,
        owner: i64,
        id: Option<&str>,
        said: Message,
        answered: Option<Message>,
        survey_run: Option<RememberedRun>,
        now: Instant,
    ) -> String {
        let mut conversation = match id {
            Some(id) => {
                let found = self
                    .by_owner
                    .get(&owner)
                    .and_then(|open| open.iter().position(|c| c.id == id));
                match found {
                    Some(at) => self.take(owner, at),
                    None => return id.to_owned(),
                }
            }
            None => {
                self.make_room(owner, now);
                Conversation {
                    id: new_id(),
                    history: VecDeque::new(),
                    used: now,
                    survey_run: None,
                }
            }
        };
        conversation.used = now;
        if survey_run.is_some() {
            conversation.survey_run = survey_run;
        }
        conversation.history.push_back(said);
        conversation.history.extend(answered);
        while conversation.history.len() > HISTORY_MESSAGES {
            conversation.history.pop_front();
        }
        let id = conversation.id.clone();
        self.by_owner
            .entry(owner)
            .or_default()
            .push_back(conversation);
        self.count += 1;
        id
    }

    /// Whether a conversation of `owner`'s was closed.
    pub(crate) fn close(&mut self, owner: i64, id: &str) -> bool {
        let found = self
            .by_owner
            .get(&owner)
            .and_then(|open| open.iter().position(|c| c.id == id));
        found.map(|at| self.take(owner, at)).is_some()
    }

    fn take(&mut self, owner: i64, at: usize) -> Conversation {
        let open = self
            .by_owner
            .get_mut(&owner)
            .expect("owner has conversations");
        let conversation = open.remove(at).expect("position is in range");
        if open.is_empty() {
            self.by_owner.remove(&owner);
        }
        self.count -= 1;
        conversation
    }

    fn make_room(&mut self, owner: i64, now: Instant) {
        if let Some(open) = self.by_owner.get(&owner) {
            let idle = open
                .iter()
                .take_while(|c| now.duration_since(c.used) >= CONVERSATION_IDLE)
                .count();
            let over = (open.len() + 1).saturating_sub(MAX_CONVERSATIONS_PER_USER);
            for _ in 0..idle.max(over) {
                self.take(owner, 0);
            }
        }
        if self.count >= MAX_CONVERSATIONS {
            let oldest = self
                .by_owner
                .iter()
                .min_by_key(|(_, open)| open.front().map(|c| c.used))
                .map(|(&owner, _)| owner);
            if let Some(oldest) = oldest {
                self.take(oldest, 0);
            }
        }
    }
}

/// What the next turn's model is told this turn answered: the reply and the shown cards'
/// vehicle, path and value. Never more than the check kept, and never more than
/// [`MAX_REMEMBERED_CHARS`].
pub(crate) fn remembered(reply: Option<&str>, facts: &[FactCard]) -> Option<Message> {
    if reply.is_none() && facts.is_empty() {
        return None;
    }
    let cards = facts.iter().map(FactCard::remembered);
    let text = reply
        .map(str::to_owned)
        .into_iter()
        .chain(cards)
        .collect::<Vec<_>>()
        .join("\n");
    Some(Message {
        speaker: Speaker::Assistant,
        text: text.chars().take(MAX_REMEMBERED_CHARS).collect(),
    })
}

pub(crate) fn new_id() -> String {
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

    fn said(text: &str) -> Message {
        Message {
            speaker: Speaker::Operator,
            text: text.to_owned(),
        }
    }

    #[test]
    fn a_conversation_answers_only_its_owner() {
        let mut conversations = Conversations::default();
        let now = Instant::now();
        let id = conversations.remember(1, None, said("안녕"), None, None, now);
        assert!(conversations.history(2, &id, now).is_none());
        assert!(!conversations.close(2, &id));
        assert_eq!(conversations.history(1, &id, now).unwrap(), [said("안녕")]);
        assert!(conversations.close(1, &id));
        assert!(conversations.history(1, &id, now).is_none());
    }

    #[test]
    fn conversations_are_capped_for_everyone_and_idle_ones_end() {
        let mut conversations = Conversations::default();
        let start = Instant::now();
        let first = conversations.remember(0, None, said("1"), None, None, start);
        for user in 1..=MAX_CONVERSATIONS as i64 {
            let used = start + std::time::Duration::from_millis(user.unsigned_abs());
            conversations.remember(user, None, said("1"), None, None, used);
        }
        assert_eq!(conversations.count, MAX_CONVERSATIONS);
        assert!(conversations.history(0, &first, start).is_none());

        let used = start + std::time::Duration::from_secs(60);
        let idle = conversations.remember(1, None, said("1"), None, None, used);
        assert!(
            conversations
                .history(1, &idle, used + CONVERSATION_IDLE)
                .is_none()
        );
    }

    #[test]
    fn the_conversation_remembers_shown_cards() {
        let calls = [crate::tools::ToolRows::of(
            "ops_get_vehicle",
            1,
            serde_json::from_value(serde_json::json!({ "sysid": 3 })).unwrap(),
            1_793_163_781_000,
            serde_json::json!({ "sysid": 3, "battery": { "remaining_pct": 77 } }),
        )];
        let fleet = crate::Fleet::from([(3, None)]);
        let card = crate::facts::resolve(
            &crate::facts::FactSource {
                turn_rows: &[],
                turn_at_ms: 1_793_163_780_000,
                calls: &calls,
                fleet: &fleet,
            },
            &crate::provider::RawFact {
                source_id: "ops_get_vehicle#1".to_owned(),
                path: "/battery/remaining_pct".to_owned(),
            },
        )
        .unwrap();

        let message = remembered(
            Some("3번 기체의 배터리가 낮습니다."),
            std::slice::from_ref(&card),
        )
        .unwrap();
        assert_eq!(message.speaker, Speaker::Assistant);
        for part in [
            "3번 기체의 배터리가 낮습니다.",
            "/battery/remaining_pct",
            "77",
            "3",
        ] {
            assert!(message.text.contains(part), "{part}: {}", message.text);
        }
        let cards_only = remembered(None, &[card]).unwrap().text;
        for part in ["/battery/remaining_pct", "77"] {
            assert!(cards_only.contains(part), "{part}: {cards_only}");
        }
        assert_eq!(remembered(None, &[]), None);
    }

    #[test]
    fn a_remembered_reply_is_cut_to_its_cap() {
        let reply = "가".repeat(MAX_REMEMBERED_CHARS * 2);
        let text = remembered(Some(&reply), &[]).unwrap().text;
        assert_eq!(text.chars().count(), MAX_REMEMBERED_CHARS);
    }
}
