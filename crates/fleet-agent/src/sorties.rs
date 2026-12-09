//! The sorties a paired vehicle holds for the ground (spec REC-16): its signed listing, read up to
//! [`MAX_LISTING_BYTES`] and parsed only after its signature checked out.

use std::fmt;

pub use simi_wire::collect::Stamp;
use simi_wire::sortie::{LISTING_PATH, MAX_LISTING_BYTES};
/// The listing as the wire contract reads it, for the assembly to turn into the index's terms.
pub use simi_wire::sortie::{
    ListingError, RejectedSortie, SortieFile, SortieListing, SortieOffer, SortieState,
    parse_listing,
};

use crate::client::{AgentClient, AgentError};

#[derive(Debug)]
pub enum SortieListingError {
    /// No verified answer: unreachable, not the paired device, unsigned, or over 16 MiB.
    Agent(AgentError),
    /// The agent answered, signed, with a status other than 200.
    Status(u16),
    /// A signed 200 whose body does not read as a listing this GCS knows.
    Listing(ListingError),
}

impl fmt::Display for SortieListingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Agent(error) => error.fmt(f),
            Self::Status(status) => write!(f, "sortie listing answered {status}"),
            Self::Listing(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for SortieListingError {}

/// `GET /api/v1/sorties` on the paired agent.
pub async fn list_sorties(client: &AgentClient) -> Result<SortieListing, SortieListingError> {
    let answer = client
        .get_limited(LISTING_PATH, MAX_LISTING_BYTES)
        .await
        .map_err(SortieListingError::Agent)?;
    if answer.status() != 200 {
        return Err(SortieListingError::Status(answer.status()));
    }
    parse_listing(answer.bytes()).map_err(SortieListingError::Listing)
}
