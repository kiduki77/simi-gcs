//! The sorties a paired vehicle holds for the ground (spec REC-16, REC-17): its signed listing, read
//! up to [`MAX_LISTING_BYTES`] and parsed only after its signature checked out, and ranged reads of
//! its files.
//!
//! The agent streams files unsigned (`dxsky_agent/response_signing.py` `UNSIGNED_PATHS`). The pin
//! proves the device, and the signed listing's sha256, which the GCS checks over the whole file,
//! proves the bytes. Each chunk must still name the listed size in `Content-Range` and the listed
//! sha256 in `X-DXSky-SHA256`, so a file that changed on the vehicle stops the download at once.

use std::fmt;
use std::num::NonZeroU64;
use std::time::Duration;

use http_body_util::{BodyExt as _, LengthLimitError, Limited};

pub use simi_wire::collect::Stamp;
use simi_wire::sortie::{
    LISTING_PATH, MAX_LISTING_BYTES, ReleaseAnswerError, YIELD_PATH, YieldAnswerInvalid,
    parse_release_answer, parse_yield_answer, release_path,
};
/// The listing, release and yield answers as the wire contract reads them, for the assembly to turn
/// into the records terms.
pub use simi_wire::sortie::{
    ListingError, RejectedSortie, ReleaseAnswer, ReleaseReason, SortieFile, SortieId,
    SortieListing, SortieOffer, SortieState, YieldAnswer, parse_listing,
};

use crate::client::{AgentClient, AgentError};

/// How long the listing's body may take after its headers: 16 MiB at about 1 Mbit/s.
pub const LISTING_BODY_TIMEOUT: Duration = Duration::from_secs(150);
/// How long one chunk's body may take after its headers.
pub const CHUNK_BODY_TIMEOUT: Duration = Duration::from_secs(60);
/// The header carrying the file's sha256 on every chunk.
pub const HEADER_SHA256: &str = "x-dxsky-sha256";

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
        .get_limited(LISTING_PATH, MAX_LISTING_BYTES, LISTING_BODY_TIMEOUT)
        .await
        .map_err(SortieListingError::Agent)?;
    if answer.status() != 200 {
        return Err(SortieListingError::Status(answer.status()));
    }
    parse_listing(answer.bytes()).map_err(SortieListingError::Listing)
}

/// One ranged read of a listed file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk<'a> {
    pub sortie_id: &'a str,
    /// The file's path in the listing, `/`-separated.
    pub path: &'a str,
    pub offset: u64,
    /// At least 1.
    pub len: u64,
    /// As listed: lowercase hex, and the whole file's size.
    pub sha256: &'a str,
    pub size: u64,
}

#[derive(Debug)]
pub enum ChunkError {
    /// No connection, no answer in time, or not the paired device (`TlsPinMismatch`).
    Agent(AgentError),
    /// The agent answered with a status other than 200 or 206.
    Status(u16),
    /// The agent sent the whole file for a read that does not start at 0.
    RangeNotHonored,
    /// `Content-Range` names another range or another size than the listing.
    ContentRangeMismatch,
    /// `X-DXSky-SHA256` is not the listed sha256: the file changed on the vehicle.
    HashHeaderMismatch,
    /// More bytes than asked for, or none.
    BadLength,
}

impl fmt::Display for ChunkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Agent(error) => error.fmt(f),
            Self::Status(status) => write!(f, "sortie file answered {status}"),
            Self::RangeNotHonored => f.write_str("the agent did not honor the range"),
            Self::ContentRangeMismatch => f.write_str("the agent sent another range"),
            Self::HashHeaderMismatch => f.write_str("the file's sha256 header changed"),
            Self::BadLength => f.write_str("the chunk is longer than asked, or empty"),
        }
    }
}

impl std::error::Error for ChunkError {}

/// `GET /api/v1/sorties/{id}/files/{path}` with `Range`. The bytes are not verified here; the caller
/// hashes the whole file.
pub async fn fetch_chunk(client: &AgentClient, chunk: &Chunk<'_>) -> Result<Vec<u8>, ChunkError> {
    let path = format!(
        "{LISTING_PATH}/{}/files/{}",
        encoded(chunk.sortie_id),
        chunk
            .path
            .split('/')
            .map(encoded)
            .collect::<Vec<_>>()
            .join("/")
    );
    let last = chunk.offset + chunk.len - 1;
    let response = client
        .get_streamed_with(
            &path,
            &[("range", format!("bytes={}-{last}", chunk.offset))],
        )
        .await
        .map_err(ChunkError::Agent)?;
    let status = response.status().as_u16();
    if status != 200 && status != 206 {
        return Err(ChunkError::Status(status));
    }
    if status == 200 && chunk.offset != 0 {
        return Err(ChunkError::RangeNotHonored);
    }
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    if header(HEADER_SHA256).as_deref() != Some(chunk.sha256) {
        return Err(ChunkError::HashHeaderMismatch);
    }
    let content_range = header("content-range");
    let len = usize::try_from(chunk.len).map_err(|_| ChunkError::BadLength)?;
    let read = Limited::new(response.into_body(), len).collect();
    let body = tokio::time::timeout(CHUNK_BODY_TIMEOUT, read)
        .await
        .map_err(|_| {
            ChunkError::Agent(AgentError::Unreachable(std::io::ErrorKind::TimedOut.into()))
        })?
        .map_err(|error| {
            if error.is::<LengthLimitError>() {
                ChunkError::BadLength
            } else {
                ChunkError::Agent(AgentError::Protocol(error.to_string()))
            }
        })?
        .to_bytes()
        .to_vec();
    if body.is_empty() {
        return Err(ChunkError::BadLength);
    }
    if status == 206 {
        let end = chunk.offset + body.len() as u64 - 1;
        let expected = format!("bytes {}-{end}/{}", chunk.offset, chunk.size);
        if content_range.as_deref() != Some(expected.as_str()) {
            return Err(ChunkError::ContentRangeMismatch);
        }
    }
    Ok(body)
}

/// How long a release may take to answer: the agent answers after removing the sortie's files and
/// syncing the shelf, and thousands of files on an SD card take tens of seconds.
pub const RELEASE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a log pull yield may take, connection included. The agent waits 1.5 s for its recorder.
pub const YIELD_TIMEOUT: Duration = Duration::from_millis(2500);

#[derive(Debug)]
pub enum SortieReleaseError {
    /// No verified answer: unreachable, not the paired device, unsigned, or no answer in
    /// [`RELEASE_TIMEOUT`].
    Agent(AgentError),
    /// The agent answered, signed, with a status or refusal the contract does not name for a
    /// release.
    Status(u16),
    /// A signed 200 that is no receipt for this sortie.
    Invalid,
}

impl fmt::Display for SortieReleaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Agent(error) => error.fmt(f),
            Self::Status(status) => write!(f, "sortie release answered {status}"),
            Self::Invalid => f.write_str("the sortie release receipt is invalid"),
        }
    }
}

impl std::error::Error for SortieReleaseError {}

/// `DELETE /api/v1/sorties/{id}?generation={generation}` on the paired agent.
pub async fn release_sortie(
    client: &AgentClient,
    id: &SortieId,
    generation: NonZeroU64,
) -> Result<ReleaseAnswer, SortieReleaseError> {
    let answer = client
        .delete_within(&release_path(id, generation), RELEASE_TIMEOUT)
        .await
        .map_err(SortieReleaseError::Agent)?;
    let answer =
        parse_release_answer(answer.status(), answer.bytes()).map_err(|error| match error {
            ReleaseAnswerError::Invalid => SortieReleaseError::Invalid,
            ReleaseAnswerError::Status(status) => SortieReleaseError::Status(status),
        })?;
    match &answer {
        ReleaseAnswer::Released { sortie_id, .. } if sortie_id != id.as_str() => {
            Err(SortieReleaseError::Invalid)
        }
        _ => Ok(answer),
    }
}

#[derive(Debug)]
pub enum FlightLogYieldError {
    /// No verified answer: unreachable, not the paired device, unsigned, or no answer in
    /// [`YIELD_TIMEOUT`].
    Agent(AgentError),
    /// The agent answered, signed, with a status other than 200 (404 or 405 from a companion
    /// without the route).
    Status(u16),
    /// A signed 200 without the two booleans.
    Invalid,
}

impl fmt::Display for FlightLogYieldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Agent(error) => error.fmt(f),
            Self::Status(status) => write!(f, "flight log yield answered {status}"),
            Self::Invalid => f.write_str("the flight log yield answer is invalid"),
        }
    }
}

impl std::error::Error for FlightLogYieldError {}

/// `POST /api/v1/flight-log/yield` on the paired agent.
pub async fn yield_flight_log(client: &AgentClient) -> Result<YieldAnswer, FlightLogYieldError> {
    let answer = client
        .post_within(YIELD_PATH, Vec::new(), YIELD_TIMEOUT)
        .await
        .map_err(FlightLogYieldError::Agent)?;
    if answer.status() != 200 {
        return Err(FlightLogYieldError::Status(answer.status()));
    }
    parse_yield_answer(answer.bytes()).map_err(|YieldAnswerInvalid| FlightLogYieldError::Invalid)
}

/// A path segment as the agent's router reads it back.
fn encoded(segment: &str) -> String {
    let mut encoded = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}
