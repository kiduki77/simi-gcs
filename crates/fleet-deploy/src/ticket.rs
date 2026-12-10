//! Download tickets. A ticket is 32 random bytes in base64url (43
//! characters). The store keeps its sha256 only, so a copy of `gcs.db` lets
//! no one download.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use simi_wire::ai::Ticket;

/// A ticket stops working this long after it was issued, or when its job
/// ends, whichever comes first.
pub const TICKET_TTL: Duration = Duration::from_secs(24 * 60 * 60);

pub fn mint() -> Ticket {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("the OS has randomness");
    Ticket::try_from(URL_SAFE_NO_PAD.encode(bytes)).expect("32 bytes are 43 base64url characters")
}

/// What the store keeps of a ticket.
pub fn stored_form(ticket: &Ticket) -> String {
    ticket.sha256_hex()
}

/// The stored form of a ticket the vehicle presents, or `None` when it is
/// not shaped like one.
pub fn presented(text: &str) -> Option<String> {
    Ticket::try_from(text.to_owned())
        .ok()
        .map(|ticket| stored_form(&ticket))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minted_tickets_parse_and_differ() {
        let (one, two) = (mint(), mint());
        assert_eq!(one.expose().len(), 43);
        assert_ne!(one.expose(), two.expose());
        assert_eq!(presented(one.expose()), Some(stored_form(&one)));
        assert_eq!(presented("short"), None);
    }
}
