//! The port to a model provider. The CLI adapters arrive with the desktop shell (G7-04); tests use
//! a fake. An adapter sees only what [`ProviderRequest`] carries, never a route or a session. Its
//! only way into the API is the turn's MCP credential, which reaches the `Read` tools and dies
//! with the turn.

use std::pin::Pin;

use serde::{Deserialize, Serialize};
use serde_json::Value;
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
         an opening mark such as \"(\" before it, and no digit right after it: \
         \"KARI-7 {{vehicle:3}}\", \"현재 {{vehicle:3}}는\", never \"1{{vehicle:3}}\", \
         \"현재{{vehicle:3}}\" or \"{{vehicle:3}}0%\". Never write a vehicle number as plain \
         text, such as \"3번 기체\", \"기체 3\", \"3호기\", \"77번은\" or \"vehicle 3\": the \
         reply is withheld."
    };
}

/// How an answer names a vehicle. Every tool description carries it.
pub const VEHICLE_RULE: &str = vehicle_rule!();

/// What a provider is told before every turn: the check its answer meets.
pub const INSTRUCTIONS: &str = concat!(
    "Answer only from the evidence rows of this turn and the results of the tools you call. ",
    "The server checks the answer before the operator sees it and withholds any reply that says ",
    "something no row holds.\n- ",
    vehicle_rule!(),
    "\n- Every other number is a value. Write it in digits, as a row holds it, in the unit its ",
    "field name carries, right after the number: \"22.8V\", \"35 m\". A number no row holds, ",
    "including one the operator typed, is withheld, and so are digits glued to letters that are ",
    "not a unit, such as \"1O\" or \"7l\". Never spell a number as a word, such as \"세 번\", ",
    "\"하나\", \"칠십칠\", \"twice\" or \"three\".\n",
    "- Write the length of a list you read right next to the list's noun: \"기체 2대\", ",
    "\"임무 3개\".\n- Write only dates and times that a row holds.\n",
    "- The reply is plain text, shown exactly as written and never rendered as Markdown or HTML. ",
    "Write no emphasis, headings, code marks, entities or tags.\n",
    "- Use only Hangul syllables, ASCII letters and digits, spaces, line breaks, the marks ",
    ". , ! ? : ; ( ) [ ] ' \" % / - + _ ~ and the unit signs °, ² and ³. Any other character ",
    "withholds the reply: emoji, curly quotes, ·, *, #, &, <, full-width forms, other scripts.",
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
    /// Every row the answer may cite. A fact or number not found here is dropped.
    pub evidence: Vec<EvidenceRow>,
}

/// How the provider's CLI reaches the tools during this turn: a bearer credential for
/// [`MCP_PATH`](crate::MCP_PATH) on this server, valid until the turn ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolAccess {
    pub credential: Secret,
}

/// A model's answer before the evidence check.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct RawAnswer {
    pub reply: Option<String>,
    pub facts: Vec<RawFact>,
    pub guesses: Vec<RawGuess>,
    pub next_checks: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct RawFact {
    pub source_id: String,
    pub field: String,
    pub value: Value,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct RawGuess {
    pub text: String,
    pub source_ids: Vec<String>,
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
