//! The check of a model's answer: its cited addresses become fact cards, and its prose (the
//! reply, guesses, next checks) holds no number.
//!
//! Every number the operator sees is in a [`FactCard`] the server built from a row it kept this
//! turn. Prose is plain text, shown verbatim and never rendered as Markdown or HTML; the prose
//! rule is in `prose`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use utoipa::ToSchema;

use crate::facts::{self, FactCard, FactSource};
use crate::prose;
use crate::provider::{RawAnswer, RawFact};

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

/// Cards shown per reply, and per guess.
const MAX_CARDS: usize = 24;
/// Distinct addresses read per part. Addresses that resolve to nothing count too, so a long
/// list of made-up addresses costs bounded work.
const MAX_ADDRESSES: usize = 48;

/// Cards for the cited addresses, and prose that passes the prose rule. A withheld reply keeps
/// its cards.
pub(crate) fn check(raw: RawAnswer, source: &FactSource) -> CheckedAnswer {
    let mut dropped = Vec::new();
    let (facts, problems) = cards(&raw.facts, source);
    dropped.extend(problems.into_iter().map(|problem| DroppedPart {
        part: AnswerPart::Fact,
        problem,
    }));
    let mut guesses = Vec::new();
    for guess in raw.guesses {
        if guess.text.trim().is_empty() {
            continue;
        }
        match guessed(&guess.text, &guess.facts, source) {
            Ok(guess) => guesses.push(guess),
            Err(problem) => dropped.push(DroppedPart {
                part: AnswerPart::Guess,
                problem,
            }),
        }
    }
    let mut next_checks = Vec::new();
    for text in raw
        .next_checks
        .iter()
        .filter(|text| !text.trim().is_empty())
    {
        match prose::shown(text, source.fleet) {
            Ok(text) => next_checks.push(text),
            Err(problem) => dropped.push(DroppedPart {
                part: AnswerPart::NextCheck,
                problem,
            }),
        }
    }
    let (reply, withheld) = match raw.reply.filter(|reply| !reply.trim().is_empty()) {
        Some(reply) => match prose::shown(&reply, source.fleet) {
            Ok(shown) => (Some(shown), None),
            Err(problem) => {
                tracing::info!(?problem, "assistant reply withheld");
                (None, Some(problem))
            }
        },
        None => (None, None),
    };
    CheckedAnswer {
        reply,
        withheld,
        facts,
        guesses,
        next_checks,
        dropped,
    }
}

/// The cards of one part's addresses, first-cited order, once each, and why the others gave
/// none. Past [`MAX_ADDRESSES`] distinct addresses or [`MAX_CARDS`] cards, one `too_many_facts`.
fn cards(addresses: &[RawFact], source: &FactSource) -> (Vec<FactCard>, Vec<EvidenceProblem>) {
    let mut read: Vec<&RawFact> = Vec::new();
    let mut cards: Vec<FactCard> = Vec::new();
    let mut problems = Vec::new();
    let mut too_many = false;
    for address in addresses {
        if read.contains(&address) {
            continue;
        }
        if read.len() == MAX_ADDRESSES {
            too_many = true;
            break;
        }
        read.push(address);
        match facts::resolve(source, address) {
            Ok(card) if cards.contains(&card) => {}
            Ok(_) if cards.len() == MAX_CARDS => too_many = true,
            Ok(card) => cards.push(card),
            Err(problem) => problems.push(problem),
        }
    }
    if too_many {
        problems.push(EvidenceProblem::TooManyFacts);
    }
    (cards, problems)
}

/// A guess with its cards: 1 to [`MAX_CARDS`] addresses that all resolve, and text that passes
/// the prose rule.
fn guessed(
    text: &str,
    addresses: &[RawFact],
    source: &FactSource,
) -> Result<EvidenceGuess, EvidenceProblem> {
    let (facts, problems) = cards(addresses, source);
    if let Some(problem) = problems.into_iter().next_back() {
        return Err(problem);
    }
    if facts.is_empty() {
        return Err(EvidenceProblem::UnknownFact);
    }
    let text = prose::shown(text, source.fleet)?;
    Ok(EvidenceGuess { text, facts })
}

#[cfg(test)]
mod tests;
