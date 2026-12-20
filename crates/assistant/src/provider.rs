//! The port to a model provider. The CLI adapters run through the desktop shell ([`crate::shell`]);
//! tests use a fake. An adapter sees only what [`ProviderRequest`] carries, never a route or a session. Its
//! only way into the API is the turn's MCP credential, which reaches the `Read` tools and dies
//! with the turn.

use std::pin::Pin;

use serde::{Deserialize, Serialize};
use simi_secrets::Secret;
use utoipa::ToSchema;

use crate::evidence::EvidenceRow;
use crate::settings::{ModelName, TaskKind};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What this PC knows about a provider right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProviderStatus {
    /// Installed, and logged in or given a key.
    Ready,
    NotInstalled,
    /// Installed, with no login and no key.
    NotLoggedIn,
    /// The desktop shell that runs the provider did not answer, so whether it is installed or
    /// logged in is unknown. The screen asks the operator to start the desktop app.
    Unreachable,
}

/// Why a provider gave no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderFailure {
    Unreachable,
    RateLimited,
    /// It answered with something that is not a [`RawAnswer`].
    BadAnswer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Speaker {
    Operator,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub speaker: Speaker,
    pub text: String,
}

macro_rules! vehicle_rule {
    () => {
        "Name a vehicle only as {{vehicle:N}}, where N is the sysid of a vehicle this GCS has: \
         one the vehicle list or the screen shows. The operator reads it as \"N번 기체\", so \
         write the particle for 기체 after it (는, 가, 를, 와, 로). Put a space, a line start or \
         an opening mark such as \"(\" before it, and no letter or digit right after it: \
         \"현재 {{vehicle:3}}는\", never \"현재{{vehicle:3}}\". Never write a vehicle's number \
         or name as plain text, such as \"3번 기체\", \"기체 3\", \"3호기\", \"vehicle 3\", \
         \"기체 A\" or the name it was registered under: the text is withheld. A vehicle's name \
         is a card."
    };
}

/// How an answer names a vehicle. Every tool description carries it.
pub const VEHICLE_RULE: &str = vehicle_rule!();

/// The line every tool description ends with.
pub(crate) const CITE_RULE: &str =
    "Cite a value by its row's source_id and its JSON Pointer in facts, and write no number.";

/// What a provider is told before every turn: the shape of its answer and the check it meets.
pub const INSTRUCTIONS: &str = concat!(
    "Answer only from the rows of this turn: the turn's own rows and the rows your tool calls ",
    "return. Each row has a source_id and fields.\n",
    "Reply in Korean, as JSON: {\"reply\": text or null, \"facts\": [{\"source_id\": id, ",
    "\"path\": path}], \"guesses\": [{\"text\": text, \"facts\": [{\"source_id\": id, ",
    "\"path\": path}]}], \"next_checks\": [text]}.\n",
    "- Every value the operator should see goes in \"facts\" as the address of one value in a ",
    "row: the row's source_id, and the JSON Pointer of the value inside the row's fields, such ",
    "as {\"source_id\": \"ops_get_vehicle#1\", \"path\": \"/battery/value/remaining_pct\"}. To ",
    "show how many items a list holds, cite the list: the call's source_id and \"/\" plus the ",
    "list's field, or \"\" for a list the tool returned whole. Write no value. The server copies ",
    "the value from the row and shows it as a card next to the reply, with its vehicle, field, ",
    "unit and time. A guess lists the facts it rests on.\n",
    "- The reply, guesses and next checks hold no numbers at all: no digits, no Korean or ",
    "English number words, no Roman numerals, no dates or clock times. Not \"77%\", \"칠십칠\", ",
    "\"일곱\", \"두 대\", \"한 번\", \"한번\", \"첫째\", \"첫번째\", \"둘 다\", \"하나도\", ",
    "\"하나뿐\", \"절반\", \"정오\", \"three\", \"twice\", \"XII\". Write about values in words ",
    "(\"배터리가 낮습니다\", \"위성 수는 카드에 있습니다\"), and say \"다시\", \"먼저\", ",
    "\"모두\", \"각각\", \"차례로\" instead of counting. A number in the text withholds that ",
    "text; the cards still show.\n- ",
    vehicle_rule!(),
    "\n- Write lists with \"- \" at a line start, never \"1.\".\n",
    "- The text is plain, shown exactly as written. Use only Hangul syllables, ASCII letters, ",
    "spaces, line breaks, and the marks . , ! ? : ; ( ) [ ] ' \" / - _ . Any other character ",
    "withholds the text.",
);

/// One turn as a provider sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderRequest {
    /// [`INSTRUCTIONS`], the system prompt.
    pub instructions: &'static str,
    pub task: TaskKind,
    /// `None`: the provider's own default.
    pub model: Option<ModelName>,
    /// Absent when the task's route turns tools off.
    pub tools: Option<ToolAccess>,
    /// Earlier messages of the conversation, oldest first.
    pub history: Vec<Message>,
    pub utterance: String,
    /// The turn's own rows: the local time, any period the question names, the screen. The
    /// answer may cite them, and the rows its tool calls return.
    pub evidence: Vec<EvidenceRow>,
    /// The map image of this turn, present only when the caller consented in their own
    /// preferences.
    pub image: Option<TurnImage>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ImageMediaType {
    Png,
    Jpeg,
}

/// An image a turn carries, as the screen sent it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TurnImage {
    pub media_type: ImageMediaType,
    /// Standard base64.
    pub data: String,
}

/// How the provider's CLI reaches the tools during this turn: a bearer credential for
/// [`MCP_PATH`](crate::MCP_PATH) on this server, valid until the turn ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolAccess {
    pub credential: Secret,
    /// The tools the caller's role reaches this turn, by MCP name.
    pub tool_names: Vec<String>,
}

/// A model's answer before the check.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct RawAnswer {
    pub reply: Option<String>,
    /// Addresses of the values to show with the reply.
    #[serde(default)]
    pub facts: Vec<RawFact>,
    #[serde(default)]
    pub guesses: Vec<RawGuess>,
    #[serde(default)]
    pub next_checks: Vec<String>,
}

/// One value in a kept row. Any other key, such as a `value`, is ignored.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RawFact {
    pub source_id: String,
    /// RFC 6901 JSON Pointer into the row's fields. `""` for a list the tool returned whole.
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct RawGuess {
    pub text: String,
    /// The values the guess rests on. At least one.
    #[serde(default)]
    pub facts: Vec<RawFact>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProviderAnswer {
    /// The model that answered, as the provider names it.
    pub model: String,
    pub answer: RawAnswer,
}

pub trait Provider: Send + Sync + 'static {
    /// `key` is the API key stored for this provider, which may stand in for a login.
    fn status<'a>(&'a self, key: Option<&'a Secret>) -> BoxFuture<'a, ProviderStatus>;

    fn answer<'a>(
        &'a self,
        request: ProviderRequest,
        key: Option<Secret>,
    ) -> BoxFuture<'a, Result<ProviderAnswer, ProviderFailure>>;
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_old_fact_shape_is_not_a_raw_answer() {
        for facts in [
            json!([{ "source_id": "ops_get_vehicle#1", "field": "battery_pct", "value": 81.5 }]),
            json!(["ops_get_vehicle#1"]),
            json!(5),
            json!([{ "path": "/battery_pct" }]),
        ] {
            let answer =
                json!({ "reply": null, "facts": facts.clone(), "guesses": [], "next_checks": [] });
            assert!(
                serde_json::from_value::<RawAnswer>(answer).is_err(),
                "{facts} is not a list of addresses, so the adapter answers BadAnswer"
            );
        }
        let old_guess =
            json!({ "reply": null, "guesses": [{ "text": "약합니다.", "facts": ["turn/now"] }] });
        assert!(serde_json::from_value::<RawAnswer>(old_guess).is_err());
    }

    #[test]
    fn omitted_lists_are_empty() {
        assert_eq!(
            serde_json::from_value::<RawAnswer>(json!({ "reply": "네." })).unwrap(),
            RawAnswer {
                reply: Some("네.".to_owned()),
                facts: Vec::new(),
                guesses: Vec::new(),
                next_checks: Vec::new(),
            }
        );
        let answer: RawAnswer = serde_json::from_value(json!({
            "reply": null,
            "facts": [{ "source_id": "ops_get_vehicle#1", "path": "/battery/value/remaining_pct", "value": 99 }],
            "guesses": [{ "text": "곧 바닥납니다." }],
        }))
        .unwrap();
        assert_eq!(
            answer.facts,
            [RawFact {
                source_id: "ops_get_vehicle#1".to_owned(),
                path: "/battery/value/remaining_pct".to_owned(),
            }],
            "a value the model wrote is ignored"
        );
        assert_eq!(answer.guesses[0].facts, []);
    }
}
