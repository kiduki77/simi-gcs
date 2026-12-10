//! Fact cards: the only place a number reaches the operator.
//!
//! The model cites a value by its address, a row's `source_id` and an RFC 6901 JSON Pointer into
//! the row's fields. [`resolve`] copies that one leaf out of a row the server kept this turn, with
//! its vehicle, unit and freshness. The model never writes a value into a card.

use serde::Serialize;
use utoipa::ToSchema;

use crate::Fleet;
use crate::evidence::{EvidenceProblem, EvidenceRow};
use crate::provider::RawFact;
use crate::tools::ToolRows;
use crate::unit::FactUnit;

/// A value the server read this turn, shown to the operator as a card. Only [`resolve`] builds
/// one, from a row the server kept; there is no public constructor and no `Deserialize`.
///
/// ```compile_fail
/// use assistant::{FactCard, FactFreshness, FactQuantity, FactValue};
/// let _ = FactCard {
///     vehicle: None,
///     source_id: String::new(),
///     quantity: FactQuantity::ListLength { list: String::new() },
///     value: FactValue::Flag { value: true },
///     freshness: FactFreshness::Read { at_ms: 0 },
/// };
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct FactCard {
    /// A vehicle known at turn start, or `None` when the row names no vehicle.
    vehicle: Option<u8>,
    /// The row it was read from: `<tool>#<call>`, `<tool>#<call>/<field>/<i>`, `turn/now`.
    source_id: String,
    quantity: FactQuantity,
    value: FactValue,
    freshness: FactFreshness,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FactQuantity {
    /// A leaf of the row by its JSON Pointer: `/battery/value/remaining_pct`.
    Field { path: String },
    /// The length of a list this call returned, as `ToolRows` named it. Not a total over pages.
    ListLength { list: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FactValue {
    /// A float, or an integer within ±(2^53−1).
    Number {
        #[schema(value_type = f64)]
        value: serde_json::Number,
        unit: Option<FactUnit>,
    },
    /// An integer outside ±(2^53−1), as its decimal digits, so the screen never rounds it.
    BigInteger {
        digits: String,
        unit: Option<FactUnit>,
    },
    /// A wall time, Unix milliseconds.
    Instant {
        at_ms: i64,
    },
    Text {
        value: String,
    },
    Flag {
        value: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "basis", rename_all = "snake_case")]
pub enum FactFreshness {
    /// The vehicle reported it at `at_ms`, as the row's ops `Observed` wrapper says. `stale` is
    /// the wrapper's own verdict.
    Observed { at_ms: i64, stale: bool },
    /// The row says nothing about when. The server read it at `at_ms`.
    Read { at_ms: i64 },
}

/// What a turn's answer may cite: the turn rows and every kept call, with the vehicles and names
/// read once at turn start.
pub(crate) struct FactSource<'a> {
    pub(crate) turn_rows: &'a [EvidenceRow],
    pub(crate) turn_at_ms: i64,
    pub(crate) calls: &'a [ToolRows],
    pub(crate) fleet: &'a Fleet,
}

/// One address to a card, or why there is none (`UnknownFact`, `NotAFact`).
pub(crate) fn resolve(source: &FactSource, address: &RawFact) -> Result<FactCard, EvidenceProblem> {
    let _ = (source, address);
    todo!("G7-02 cards: resolve an address to a fact card")
}

/// Whether an integer leaf under `key` is a wall time in Unix milliseconds, shown as an
/// [`FactValue::Instant`]. Every integer field the API documents as Unix milliseconds is one.
pub fn is_instant_key(key: &str) -> bool {
    let _ = key;
    todo!("G7-02 cards: instant keys")
}

#[cfg(test)]
mod tests;
