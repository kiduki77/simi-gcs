//! What the vehicle's camera just shot (spec FLT-27): the agent's capture folder, newest first, and
//! one file's bytes (`dxsky_agent/routes/artifacts.py`, `captures.py`).
//!
//! The listing is a signed response like any other. A file is not: the agent streams it from disk
//! without signing it, so the GCS streams it on to the screen in turn, trusting the pinned TLS. Names
//! are checked here before any request, never left to the agent.

use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use http_body_util::{BodyExt as _, Limited};
use serde::{Deserialize, Serialize};
use simi_http::{ApiError, DomainError, Params};
use utoipa::ToSchema;

use crate::client::{AgentClient, AgentError};

pub const CAPTURES_PATH: &str = "/api/v1/captures";
/// The most a listing returns.
pub const MAX_CAPTURES: u32 = 200;
pub const DEFAULT_CAPTURES: u32 = 50;
/// The largest file relayed. A 20 MP JPEG is about 10 MB, a DNG some 25.
pub const MAX_CAPTURE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_NAME_BYTES: usize = 255;

/// The image types the camera writes. Any other `Content-Type` goes out as
/// `application/octet-stream`, so the browser never renders a capture as a page.
const IMAGE_TYPES: [&str; 6] = [
    "image/jpeg",
    "image/png",
    "image/webp",
    "image/tiff",
    "image/heic",
    "image/x-adobe-dng",
];
const OCTET_STREAM: &str = "application/octet-stream";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CaptureList {
    pub sysid: u8,
    /// The folder the agent reads. Empty when the agent has none configured, which tells "nothing
    /// shot yet" from "looking in the wrong place".
    pub capture_root: String,
    /// Newest first by the vehicle's disk clock.
    pub captures: Vec<Capture>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Capture {
    pub name: String,
    pub bytes: u64,
    /// When the file reached the vehicle's disk, by the vehicle's clock: not a flight time.
    pub modified_ns: u64,
    pub media_type: String,
    /// Where this GCS serves the file.
    pub url: String,
}

/// A capture file name: one path segment of at most 255 bytes, not `.` or `..`, without control
/// characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureName(String);

impl CaptureName {
    pub fn parse(name: &str) -> Option<Self> {
        let plain = !name.is_empty()
            && name.len() <= MAX_NAME_BYTES
            && name != "."
            && name != ".."
            && !name
                .chars()
                .any(|c| c == '/' || c == '\\' || c.is_control());
        plain.then(|| Self(name.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The name as one percent-encoded path segment.
    fn encoded(&self) -> String {
        let mut encoded = String::with_capacity(self.0.len());
        for byte in self.0.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
                encoded.push(char::from(byte));
            } else {
                encoded.push_str(&format!("%{byte:02X}"));
            }
        }
        encoded
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureError {
    DeviceNotPaired {
        sysid: u8,
    },
    /// `limit` is not in `1..=200`.
    InvalidLimit,
    InvalidCaptureName,
    /// The agent has no such file, or no capture folder.
    CaptureNotFound,
    /// The file is larger than [`MAX_CAPTURE_BYTES`].
    CaptureTooLarge,
    /// No connection, or no answer within the client timeout.
    CompanionUnreachable,
    /// The agent did not prove the paired key, or its answer was not signed by it.
    CompanionUnverified,
    /// The agent answered with a status this route does not expect.
    CompanionFailed {
        status: u16,
    },
    /// The agent's listing does not read as one.
    CompanionUnreadable,
}

impl From<AgentError> for CaptureError {
    fn from(error: AgentError) -> Self {
        match error {
            AgentError::Unreachable(_) => Self::CompanionUnreachable,
            AgentError::TlsPinMismatch(_) | AgentError::ResponseSignatureInvalid(_) => {
                Self::CompanionUnverified
            }
            AgentError::Tls(_)
            | AgentError::Protocol(_)
            | AgentError::Unsignable(_)
            | AgentError::ResponseTooLarge { .. } => Self::CompanionUnreadable,
        }
    }
}

impl DomainError for CaptureError {
    fn code(&self) -> &'static str {
        match self {
            Self::DeviceNotPaired { .. } => "device_not_paired",
            Self::InvalidLimit => "invalid_capture_limit",
            Self::InvalidCaptureName => "invalid_capture_name",
            Self::CaptureNotFound => "capture_not_found",
            Self::CaptureTooLarge => "capture_too_large",
            Self::CompanionUnreachable => "companion_unreachable",
            Self::CompanionUnverified => "companion_unverified",
            Self::CompanionFailed { .. } => "companion_failed",
            Self::CompanionUnreadable => "companion_unreadable",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::DeviceNotPaired { .. } => StatusCode::CONFLICT,
            Self::InvalidLimit | Self::InvalidCaptureName => StatusCode::UNPROCESSABLE_ENTITY,
            Self::CaptureNotFound => StatusCode::NOT_FOUND,
            Self::CompanionUnreachable => StatusCode::SERVICE_UNAVAILABLE,
            Self::CaptureTooLarge
            | Self::CompanionUnverified
            | Self::CompanionFailed { .. }
            | Self::CompanionUnreadable => StatusCode::BAD_GATEWAY,
        }
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        match self {
            Self::DeviceNotPaired { sysid } => {
                params.insert("sysid".to_owned(), (*sysid).into());
            }
            Self::InvalidLimit => {
                params.insert("max".to_owned(), MAX_CAPTURES.into());
            }
            Self::CaptureTooLarge => {
                params.insert("max_bytes".to_owned(), MAX_CAPTURE_BYTES.into());
            }
            Self::CompanionFailed { status } => {
                params.insert("status".to_owned(), (*status).into());
            }
            Self::InvalidCaptureName
            | Self::CaptureNotFound
            | Self::CompanionUnreachable
            | Self::CompanionUnverified
            | Self::CompanionUnreadable => {}
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[
            "companion_captures_agent_companion_agent_not_configured",
            "http_companion_captures_fetch_capture_capture_too_large",
            "http_companion_captures_fetch_capture_companion_unreachable",
            "http_companion_captures_fetch_capture_companion_unreachable_2",
            "http_companion_captures_fetch_capture_invalid_capture_name",
            "http_companion_captures_list_captures_companion_unreachable",
            "http_companion_captures_list_captures_companion_unreachable_2",
        ]
    }
}

impl IntoResponse for CaptureError {
    fn into_response(self) -> Response {
        ApiError::from(self).into_response()
    }
}

#[derive(Deserialize)]
struct AgentList {
    capture_root: String,
    captures: Vec<AgentCapture>,
}

#[derive(Deserialize)]
struct AgentCapture {
    name: String,
    bytes: u64,
    modified_ns: u64,
    media_type: String,
}

/// The newest `limit` captures. A name the agent lists that this GCS would refuse to fetch is left
/// out, since a screen builds a link from it.
pub(crate) async fn list(
    client: &AgentClient,
    sysid: u8,
    limit: u32,
) -> Result<CaptureList, CaptureError> {
    if !(1..=MAX_CAPTURES).contains(&limit) {
        return Err(CaptureError::InvalidLimit);
    }
    let answer = client
        .get(&format!("{CAPTURES_PATH}?limit={limit}"))
        .await?;
    if answer.status() != 200 {
        return Err(CaptureError::CompanionFailed {
            status: answer.status(),
        });
    }
    let listing: AgentList = answer
        .json()
        .map_err(|_| CaptureError::CompanionUnreadable)?;
    let captures = listing
        .captures
        .into_iter()
        .filter_map(|capture| {
            let name = CaptureName::parse(&capture.name)?;
            Some(Capture {
                url: format!("/api/ops/v1/vehicles/{sysid}/captures/{}", name.encoded()),
                name: capture.name,
                bytes: capture.bytes,
                modified_ns: capture.modified_ns,
                media_type: capture.media_type,
            })
        })
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
        .collect();
    Ok(CaptureList {
        sysid,
        capture_root: listing.capture_root,
        captures,
    })
}

/// One capture's bytes, streamed as the agent sends them and cut off past [`MAX_CAPTURE_BYTES`].
pub(crate) async fn fetch(
    client: &AgentClient,
    name: &CaptureName,
) -> Result<Response, CaptureError> {
    let answer = client
        .get_streamed(&format!("{CAPTURES_PATH}/{}", name.encoded()))
        .await?;
    match answer.status().as_u16() {
        200 => {}
        404 => return Err(CaptureError::CaptureNotFound),
        status => return Err(CaptureError::CompanionFailed { status }),
    }
    let length = answer
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok()?.parse::<u64>().ok());
    if length.is_some_and(|length| length > MAX_CAPTURE_BYTES) {
        return Err(CaptureError::CaptureTooLarge);
    }
    let media_type = answer
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .and_then(|value| {
            IMAGE_TYPES
                .iter()
                .find(|image| image.eq_ignore_ascii_case(value))
        })
        .copied()
        .unwrap_or(OCTET_STREAM);
    let limit = usize::try_from(MAX_CAPTURE_BYTES).unwrap_or(usize::MAX);
    let body = Limited::new(answer.into_body(), limit).map_err(|error| {
        tracing::debug!(%error, "capture stream cut off");
        error
    });
    let mut response = Response::new(Body::new(body));
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(media_type));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if let Some(length) = length {
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_capture_name_is_one_plain_path_segment() {
        for name in ["IMG_0001.jpg", ".hidden.png", "사진 1.jpg", "a..b.jpg"] {
            assert!(CaptureName::parse(name).is_some(), "{name}");
        }
        let too_long = "a".repeat(256);
        for name in [
            "",
            ".",
            "..",
            "../x.jpg",
            "a/b.jpg",
            "..\\x.jpg",
            "a\0.jpg",
            "a\n.jpg",
            &too_long,
        ] {
            assert!(CaptureName::parse(name).is_none(), "{name:?}");
        }
    }

    #[test]
    fn a_capture_name_is_encoded_as_one_segment() {
        let name = CaptureName::parse("사진 1%.jpg").unwrap();
        assert_eq!(name.encoded(), "%EC%82%AC%EC%A7%84%201%25.jpg");
    }
}
