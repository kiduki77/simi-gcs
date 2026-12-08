//! Signed HTTP between the GCS and the drone agent (`dxsky_common/device_auth.py`,
//! `dxsky_agent/response_signing.py`, `dxsky_common/identity_ids.py`).
//!
//! The GCS signs every request with its Ed25519 key over a nine-line canonical string. The agent signs
//! every response to a signed request, error statuses included, over the request's signature, the
//! status, and sha256 of the body. A response body is only reachable through [`VerifiedBody`], which
//! only [`verify_response`] builds, so nothing reads bytes the device did not sign.

use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use serde::de::DeserializeOwned;
use sha2::{Digest as _, Sha256};

use crate::release::FileDigest;

pub const SIGNING_SCHEME: &str = "dxsky-v1";
pub const RESPONSE_SCHEME: &str = "dxsky-resp-v2";

pub const HEADER_DEVICE: &str = "X-DXSky-Device";
pub const HEADER_GCS: &str = "X-DXSky-GCS";
pub const HEADER_TIMESTAMP: &str = "X-DXSky-Timestamp";
pub const HEADER_NONCE: &str = "X-DXSky-Nonce";
pub const HEADER_SIGNATURE: &str = "X-DXSky-Signature";
pub const HEADER_DEVICE_SIGNATURE: &str = "X-DXSky-Device-Signature";
pub const HEADER_SERVER_TIME: &str = "X-DXSky-Server-Time";

/// Seconds a signed request's timestamp may sit either side of the agent's clock.
pub const CLOCK_SKEW_S: u64 = 120;
pub const NONCE_BYTES: usize = 16;
pub const KEY_BYTES: usize = 32;
pub const SIGNATURE_BYTES: usize = 64;

/// The requests the agent serves without a signature, so their responses carry none either.
pub const PUBLIC_REQUESTS: [(&str, &str); 3] = [
    ("GET", "/health"),
    ("GET", "/api/v1/identity"),
    ("POST", "/api/v1/pairing/claim"),
];

/// The two artifact downloads the agent streams without a response signature
/// (`dxsky_agent.response_signing.UNSIGNED_PATHS`). Their bytes are checked with [`verify_download`]
/// against the sha256 in the signed listing that named them.
///
/// `path` is the percent-decoded path, as the agent's ASGI scope carries it, not the raw path that was
/// signed. The patterns are matched as Python's `re.match` does: `.` stops at a line break, and `$` also
/// matches before one final `\n`.
pub fn is_unsigned_response_path(path: &str) -> bool {
    if let Some(rest) = path.strip_prefix("/api/v1/sorties/") {
        // ^/api/v1/sorties/[^/]+/files/.+$
        return rest.split_once('/').is_some_and(|(sortie, tail)| {
            !sortie.is_empty()
                && tail.strip_prefix("files/").is_some_and(|file| {
                    let file = file.strip_suffix('\n').unwrap_or(file);
                    !file.is_empty() && !file.contains('\n')
                })
        });
    }
    // ^/api/v1/captures/[^/]+$
    path.strip_prefix("/api/v1/captures/")
        .is_some_and(|name| !name.is_empty() && !name.contains('/'))
}

/// Bytes of an unsigned artifact download whose sha256 is the one the signed listing named. The
/// fields are private and [`verify_download`] is the only constructor:
///
/// ```compile_fail,E0451
/// let download = simi_wire::signing::VerifiedDownload { body: Vec::new() };
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedDownload {
    body: Vec<u8>,
}

impl VerifiedDownload {
    pub fn bytes(&self) -> &[u8] {
        &self.body
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.body
    }
}

/// The download's sha256 is not the one the signed listing named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadMismatch {
    pub expected: FileDigest,
    pub actual: FileDigest,
}

impl fmt::Display for DownloadMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the download hashes to {} where the signed listing names {}",
            self.actual, self.expected
        )
    }
}

impl std::error::Error for DownloadMismatch {}

/// Checks an artifact download from an [`is_unsigned_response_path`] route against the sha256 its
/// signed listing carried.
pub fn verify_download(
    expected: FileDigest,
    body: Vec<u8>,
) -> Result<VerifiedDownload, DownloadMismatch> {
    let actual = FileDigest::of(&body);
    if actual == expected {
        Ok(VerifiedDownload { body })
    } else {
        Err(DownloadMismatch { expected, actual })
    }
}

/// Padding-free base64url, the encoding of every key, nonce, and signature on the wire.
pub fn b64url_encode(raw: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(raw)
}

/// Decodes exactly `N` bytes. Like the drone's `b64url_decode(expect=N)`, a key or signature has one
/// spelling: padding, `+`, `/`, the wrong length, and non-zero spare bits are refused.
pub fn b64url_decode<const N: usize>(text: &str) -> Result<[u8; N], B64Error> {
    if text.len() != (N * 8).div_ceil(6) {
        return Err(B64Error);
    }
    let mut raw = [0; N];
    match URL_SAFE_NO_PAD.decode_slice(text, &mut raw) {
        Ok(written) if written == N => Ok(raw),
        _ => Err(B64Error),
    }
}

/// The text is not the one base64url spelling of the expected number of bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct B64Error;

impl fmt::Display for B64Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not the canonical padding-free base64url spelling of the expected bytes")
    }
}

impl std::error::Error for B64Error {}

const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const ID_DIGEST_BYTES: usize = 10;

/// `dx-` and 16 Crockford base32 digits of the first 10 bytes of sha256(public key).
pub fn device_id_for(public_key: &[u8; KEY_BYTES]) -> String {
    id_for("dx-", public_key)
}

/// `gcs-` and 16 Crockford base32 digits of the first 10 bytes of sha256(public key).
pub fn gcs_id_for(public_key: &[u8; KEY_BYTES]) -> String {
    id_for("gcs-", public_key)
}

fn id_for(prefix: &str, public_key: &[u8; KEY_BYTES]) -> String {
    let digest = Sha256::digest(public_key);
    // 80 bits are exactly 16 five-bit digits, so no padding bits are involved.
    let value = digest[..ID_DIGEST_BYTES]
        .iter()
        .fold(0u128, |acc, &byte| acc << 8 | u128::from(byte));
    let mut id = String::with_capacity(prefix.len() + 16);
    id.push_str(prefix);
    for index in (0..16).rev() {
        id.push(char::from(
            CROCKFORD[(value >> (index * 5)) as usize & 0x1f],
        ));
    }
    id
}

/// A paired device: its Ed25519 key and the `device_id` derived from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceKey {
    device_id: String,
    key: VerifyingKey,
}

impl DeviceKey {
    /// Reads the base64url public key the device reports. The id is derived, never taken on trust.
    pub fn parse(public_key: &str) -> Result<Self, DeviceKeyError> {
        let raw = b64url_decode::<KEY_BYTES>(public_key).map_err(|_| DeviceKeyError)?;
        Self::from_bytes(&raw)
    }

    pub fn from_bytes(raw: &[u8; KEY_BYTES]) -> Result<Self, DeviceKeyError> {
        let key = VerifyingKey::from_bytes(raw).map_err(|_| DeviceKeyError)?;
        Ok(Self {
            device_id: device_id_for(raw),
            key,
        })
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub fn public_key(&self) -> String {
        b64url_encode(self.key.as_bytes())
    }

    pub(crate) fn verifies(&self, message: &[u8], signature: &[u8; SIGNATURE_BYTES]) -> bool {
        self.key
            .verify_strict(message, &Signature::from_bytes(signature))
            .is_ok()
    }
}

/// The text is not a base64url Ed25519 public key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceKeyError;

impl fmt::Display for DeviceKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a base64url Ed25519 public key")
    }
}

impl std::error::Error for DeviceKeyError {}

/// The `X-DXSky-Nonce` value: 22 characters of `[A-Za-z0-9_-]`, the only shape the agent takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nonce(String);

pub const NONCE_LENGTH: usize = 22;

impl Nonce {
    /// [`NONCE_BYTES`] from the operating system's random source, in base64url.
    ///
    /// # Panics
    ///
    /// When the operating system has no random source to give. No request can be signed safely then.
    pub fn generate() -> Self {
        let mut raw = [0; NONCE_BYTES];
        getrandom::fill(&mut raw).expect("the operating system random source failed");
        Self(b64url_encode(&raw))
    }

    /// A nonce given as text, for test vectors and replays of recorded requests.
    pub fn parse(text: &str) -> Result<Self, NonceError> {
        let shaped = text.len() == NONCE_LENGTH
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if shaped {
            Ok(Self(text.to_owned()))
        } else {
            Err(NonceError)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The text is not 22 characters of `[A-Za-z0-9_-]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NonceError;

impl fmt::Display for NonceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a nonce is 22 characters of [A-Za-z0-9_-]")
    }
}

impl std::error::Error for NonceError {}

/// What the GCS signs for one request. `raw_path` and `raw_query` are the percent-encoded bytes that go
/// on the wire (query without `?`): the agent hashes what it received, so re-encoding either side breaks
/// the signature. Take both from the URL the request is sent to, as the HTTP client will write it.
#[derive(Debug, Clone, Copy)]
pub struct RequestToSign<'a> {
    pub device_id: &'a str,
    pub method: &'a str,
    pub raw_path: &'a str,
    pub raw_query: &'a str,
    pub content_type: &'a str,
    pub timestamp: i64,
    pub nonce: &'a Nonce,
    pub body: &'a [u8],
}

impl RequestToSign<'_> {
    /// `canonical_request`: nine lines joined by `\n`, no trailing newline.
    ///
    /// Every field must reach the agent byte for byte. A line break would let two requests share one
    /// string. A path or query with anything but visible ASCII would be encoded again on the way, and an
    /// HTTP server strips the space around a header value, so a padded content type would be signed one
    /// way and checked another. Each is refused here rather than sent to fail.
    pub fn canonical(&self) -> Result<Vec<u8>, UnsignableField> {
        let visible = |text: &str| text.bytes().all(|b| b.is_ascii_graphic());
        let checks = [
            (
                "device_id",
                !self.device_id.is_empty() && visible(self.device_id),
            ),
            ("method", !self.method.is_empty() && visible(self.method)),
            (
                "raw_path",
                self.raw_path.starts_with('/') && visible(self.raw_path),
            ),
            ("raw_query", visible(self.raw_query)),
            (
                "content_type",
                self.content_type
                    .bytes()
                    .all(|b| b == b' ' || b.is_ascii_graphic())
                    && self.content_type.trim() == self.content_type,
            ),
        ];
        if let Some(&(field, _)) = checks.iter().find(|(_, ok)| !ok) {
            return Err(UnsignableField(field));
        }
        let lines = [
            SIGNING_SCHEME.to_owned(),
            self.device_id.to_owned(),
            self.method.to_uppercase(),
            self.raw_path.to_owned(),
            self.raw_query.to_owned(),
            self.content_type.to_lowercase(),
            self.timestamp.to_string(),
            self.nonce.as_str().to_owned(),
            sha256_hex(self.body),
        ];
        Ok(lines.join("\n").into_bytes())
    }

    /// Signs with the GCS key and returns the headers to send. Nothing else may set them: the agent
    /// checks the signature against exactly these values.
    pub fn sign(&self, gcs_key: &SigningKey) -> Result<SignedRequest, UnsignableField> {
        let signature =
            RequestSignature(b64url_encode(&gcs_key.sign(&self.canonical()?).to_bytes()));
        let mut headers = vec![
            (HEADER_DEVICE, self.device_id.to_owned()),
            (HEADER_GCS, gcs_id_for(gcs_key.verifying_key().as_bytes())),
            (HEADER_TIMESTAMP, self.timestamp.to_string()),
            (HEADER_NONCE, self.nonce.as_str().to_owned()),
            (HEADER_SIGNATURE, signature.0.clone()),
        ];
        if !self.content_type.is_empty() {
            headers.push((HEADER_CONTENT_TYPE, self.content_type.to_owned()));
        }
        Ok(SignedRequest { headers, signature })
    }
}

/// `Content-Type` is signed, so [`RequestToSign::sign`] sets it with the others.
pub const HEADER_CONTENT_TYPE: &str = "Content-Type";

/// The headers of one signed request, and the signature its response must cover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedRequest {
    headers: Vec<(&'static str, String)>,
    signature: RequestSignature,
}

impl SignedRequest {
    /// `X-DXSky-Device`, `-GCS`, `-Timestamp`, `-Nonce`, `-Signature`, and `Content-Type` when the
    /// request has one.
    pub fn headers(&self) -> &[(&'static str, String)] {
        &self.headers
    }

    pub fn signature(&self) -> &RequestSignature {
        &self.signature
    }
}

/// A request field the agent would not see byte for byte. Names the field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnsignableField(pub &'static str);

impl fmt::Display for UnsignableField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the signed request field {} must be visible ASCII with no surrounding space",
            self.0
        )
    }
}

impl std::error::Error for UnsignableField {}

/// The base64url signature the GCS sent in `X-DXSky-Signature`. The device's response signature covers
/// it, which binds each answer to the one question it answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestSignature(String);

impl RequestSignature {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RequestSignature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// `response_message`: the five lines the device signs for a response.
pub fn response_message(
    device_id: &str,
    request_signature: &RequestSignature,
    status: u16,
    body: &[u8],
) -> Vec<u8> {
    [
        RESPONSE_SCHEME,
        device_id,
        request_signature.as_str(),
        &status.to_string(),
        &sha256_hex(body),
    ]
    .join("\n")
    .into_bytes()
}

/// A response body whose `X-DXSky-Device-Signature` checked out. The fields are private and
/// [`verify_response`] is the only constructor:
///
/// ```compile_fail,E0451
/// let body = simi_wire::signing::VerifiedBody { status: 200, body: Vec::new() };
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedBody {
    status: u16,
    body: Vec<u8>,
}

impl VerifiedBody {
    pub fn status(&self) -> u16 {
        self.status
    }

    pub fn bytes(&self) -> &[u8] {
        &self.body
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.body
    }

    pub fn json<T: DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        serde_json::from_slice(&self.body)
    }
}

/// Why a response was not used. Its body was not read in any case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseRejected {
    /// No `X-DXSky-Device-Signature`, whatever the status. An unsigned 500 is as forgeable as an
    /// unsigned 200.
    Unsigned,
    /// The header is not 64 bytes of base64url.
    MalformedSignature,
    /// The signature does not cover this device, request, status, and body.
    BadSignature,
}

impl fmt::Display for ResponseRejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unsigned => "the device did not sign its response",
            Self::MalformedSignature => "the device response signature is not base64url Ed25519",
            Self::BadSignature => "the device response signature does not match",
        })
    }
}

impl std::error::Error for ResponseRejected {}

/// Checks the device's signature over a response before anything parses it. `signature_header` is the
/// `X-DXSky-Device-Signature` value, looked up case-insensitively by the caller.
pub fn verify_response(
    device: &DeviceKey,
    request_signature: &RequestSignature,
    status: u16,
    signature_header: Option<&str>,
    body: Vec<u8>,
) -> Result<VerifiedBody, ResponseRejected> {
    let header = signature_header.ok_or(ResponseRejected::Unsigned)?;
    let signature = b64url_decode::<SIGNATURE_BYTES>(header)
        .map_err(|_| ResponseRejected::MalformedSignature)?;
    let message = response_message(device.device_id(), request_signature, status, &body);
    if !device.verifies(&message, &signature) {
        return Err(ResponseRejected::BadSignature);
    }
    Ok(VerifiedBody { status, body })
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    use fmt::Write as _;
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            write!(hex, "{byte:02x}").expect("writing to a String cannot fail");
            hex
        })
}
