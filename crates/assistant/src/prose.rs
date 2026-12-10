//! The prose rule: model-written text holds no number and names a vehicle only by token.

use crate::Fleet;
use crate::evidence::EvidenceProblem;

/// The text the operator sees, with each `{{vehicle:N}}` rendered as "N번 기체", or why it is
/// withheld.
pub(crate) fn shown(text: &str, fleet: &Fleet) -> Result<String, EvidenceProblem> {
    let _ = (text, fleet);
    todo!("G7-02 cards: the prose rule")
}

#[cfg(test)]
mod tests;
