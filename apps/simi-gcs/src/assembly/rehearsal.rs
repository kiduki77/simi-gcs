//! The rehearsal's paired Studio (G4-27): the newest live pairing with an address, reached over
//! mutual TLS with the GCS identity certificate and the pairing's Studio certificate pinned.

use std::sync::Arc;

use accounts::Accounts;
use ops_mission::rehearsal::StudioPairing;
use simi_identity::GcsIdentity;

#[cfg(test)]
#[path = "rehearsal_tests.rs"]
mod tests;

/// The [`StudioPairing`] the rehearsal routes take.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "G4-27 scaffold: the assembly wires it")
)]
pub(crate) fn paired_studios(
    accounts: Accounts,
    identity: Arc<GcsIdentity>,
) -> Arc<dyn StudioPairing> {
    let _ = (accounts, identity);
    todo!("G4-27: the paired Studio over mutual TLS")
}
