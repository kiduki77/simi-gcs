//! The check of a model's answer: its cited addresses become fact cards, and its prose (the
//! reply, guesses, next checks) holds no number.
//!
//! Every number the operator sees is in a [`FactCard`] the server built from a row it kept this
//! turn. Prose is plain text, shown verbatim and never rendered as Markdown or HTML; the prose
//! rule is in `prose`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use utoipa::ToSchema;

use crate::facts::{FactCard, FactSource};
use crate::provider::RawAnswer;

/// One row the answer may cite: a source id and the fields read under it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct EvidenceRow {
    pub source_id: String,
    #[schema(value_type = Object)]
    pub fields: Map<String, Value>,
}

/// A guess with the cards it rests on.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct EvidenceGuess {
    /// Plain text, shown verbatim and never rendered as Markdown or HTML.
    pub text: String,
    pub facts: Vec<FactCard>,
}

/// Why part of an answer did not survive the check. No variant carries text the model wrote;
/// the details go to the server log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum EvidenceProblem {
    /// No kept row has this source id, or the path leads to no scalar leaf.
    UnknownFact,
    /// The leaf is not a value the operator may see as a card: operator text, a sysid, a clock
    /// reading, an argument of the call, or a row of a vehicle not known at turn start.
    NotAFact,
    /// More addresses than a part may cite.
    TooManyFacts,
    /// A character outside the closed set prose may hold.
    UnsupportedCharacters,
    /// A token that is not `{{vehicle:N}}` for a vehicle known at turn start, does not stand
    /// alone, or a brace left over.
    UnknownVehicle,
    /// A vehicle written other than as a token: a registered name, or a vehicle word next to or
    /// glued to a letter or a number-like word.
    PlainVehicleName,
    /// A number in prose: a digit, a Roman or look-alike run, or a number word.
    NumberInProse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AnswerPart {
    Fact,
    Guess,
    NextCheck,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DroppedPart {
    pub part: AnswerPart,
    pub problem: EvidenceProblem,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CheckedAnswer {
    pub reply: Option<String>,
    /// Set when the model wrote a reply and the check hid it.
    pub withheld: Option<EvidenceProblem>,
    pub facts: Vec<FactCard>,
    pub guesses: Vec<EvidenceGuess>,
    pub next_checks: Vec<String>,
    pub dropped: Vec<DroppedPart>,
}

/// Cards for the cited addresses, and prose that passes the prose rule.
pub(crate) fn check(raw: RawAnswer, source: &FactSource) -> CheckedAnswer {
    let _ = (raw, source);
    todo!("G7-02 cards: check an answer")
}

#[cfg(test)]
mod tests;
