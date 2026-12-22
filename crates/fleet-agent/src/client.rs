//! Signed HTTP and WebSocket to one paired drone agent (`backend/fleet/agent_request_signing.py`,
//! `adapters/signed_agent_transport.py`, `adapters/signed_agent_websocket.py`).
//!
//! Every connection is TLS 1.3 pinned to the drone's paired key, and the pin is checked before a byte
//! of the request is written. Every request carries the GCS's signature. A response body is handed
//! out only as a [`VerifiedBody`], after the drone's signature over it checked out.

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use http_body_util::{BodyExt as _, Full, LengthLimitError, Limited};
use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use hyper::header::HOST;
use hyper::{Request, Uri};
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use rustls::{CertificateError, Error as TlsError};
use simi_identity::{GcsIdentity, PinRefusal, PinVerifier};
use simi_wire::signing::{
    DeviceKey, HEADER_DEVICE_SIGNATURE, Nonce, RequestToSign, ResponseRejected, SignedRequest,
    UnsignableField, VerifiedBody, verify_response,
};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::HeaderValue;

use crate::identity_alert::ResponseAuthentication;

/// One exchange, connection and handshake included, gives up after this long. A large read gives
/// its body a budget of its own on top (see [`AgentClient::get_limited`]).
pub const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const JSON: &str = "application/json";

/// A drone this GCS paired with: where its agent listens and the key it must prove.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedAgent {
    pub address: SocketAddr,
    pub device: DeviceKey,
}

/// The session with one paired agent. Cheap to clone.
#[derive(Clone)]
pub struct AgentClient {
    gcs: Arc<GcsIdentity>,
    agent: PairedAgent,
    tls: TlsConnector,
    /// Told whether each response verified, when the client belongs to a [`crate::FleetAgent`].
    alerts: Option<Arc<ResponseAuthentication>>,
}

pub type AgentWebSocket = WebSocketStream<TlsStream<TcpStream>>;

impl AgentClient {
    pub fn new(gcs: Arc<GcsIdentity>, agent: PairedAgent) -> Self {
        let pinned = PinVerifier::new(agent.device.clone()).client_config();
        Self {
            gcs,
            agent,
            tls: TlsConnector::from(Arc::new(pinned)),
            alerts: None,
        }
    }

    pub(crate) fn reporting_to(mut self, alerts: Arc<ResponseAuthentication>) -> Self {
        self.alerts = Some(alerts);
        self
    }

    pub fn agent(&self) -> &PairedAgent {
        &self.agent
    }

    /// A signed `GET`. `path_and_query` goes on the wire and into the signature byte for byte.
    pub async fn get(&self, path_and_query: &str) -> Result<VerifiedBody, AgentError> {
        self.send("GET", path_and_query, "", Vec::new(), ReadLimit::USUAL)
            .await
    }

    /// A signed `GET` whose answer may be up to `max_bytes`, not the usual 4 MiB. A longer body is
    /// [`AgentError::ResponseTooLarge`], refused without reading past `max_bytes`. [`TIMEOUT`]
    /// bounds the exchange up to the headers, and `body_timeout` the body after them, so a slow
    /// link can still bring a large answer.
    pub async fn get_limited(
        &self,
        path_and_query: &str,
        max_bytes: usize,
        body_timeout: Duration,
    ) -> Result<VerifiedBody, AgentError> {
        let limit = ReadLimit {
            body_timeout: Some(body_timeout),
            max_bytes,
            ..ReadLimit::USUAL
        };
        self.send("GET", path_and_query, "", Vec::new(), limit)
            .await
    }

    pub async fn post_json(
        &self,
        path_and_query: &str,
        body: Vec<u8>,
    ) -> Result<VerifiedBody, AgentError> {
        self.send("POST", path_and_query, JSON, body, ReadLimit::USUAL)
            .await
    }

    pub async fn put_json(
        &self,
        path_and_query: &str,
        body: Vec<u8>,
    ) -> Result<VerifiedBody, AgentError> {
        self.send("PUT", path_and_query, JSON, body, ReadLimit::USUAL)
            .await
    }

    /// A signed `DELETE` without a body.
    pub async fn delete(&self, path_and_query: &str) -> Result<VerifiedBody, AgentError> {
        self.send("DELETE", path_and_query, "", Vec::new(), ReadLimit::USUAL)
            .await
    }

    /// A signed `DELETE` whose answer may take up to `header_timeout` to begin, not [`TIMEOUT`].
    /// The body shares that bound.
    pub async fn delete_within(
        &self,
        path_and_query: &str,
        header_timeout: Duration,
    ) -> Result<VerifiedBody, AgentError> {
        let limit = ReadLimit {
            header_timeout,
            ..ReadLimit::USUAL
        };
        self.send("DELETE", path_and_query, "", Vec::new(), limit)
            .await
    }

    /// A signed JSON `POST` that gives up after `header_timeout`, connection included, not
    /// [`TIMEOUT`]. The body shares that bound.
    pub async fn post_within(
        &self,
        path_and_query: &str,
        body: Vec<u8>,
        header_timeout: Duration,
    ) -> Result<VerifiedBody, AgentError> {
        let limit = ReadLimit {
            header_timeout,
            ..ReadLimit::USUAL
        };
        self.send("POST", path_and_query, JSON, body, limit).await
    }

    /// A signed `GET` for a file the agent streams from its disk and does not sign
    /// (`dxsky_agent/response_signing.py` `UNSIGNED_PATHS`). The answer is trusted by the pin alone,
    /// and its body is handed out as it arrives. [`TIMEOUT`] bounds the exchange up to the headers.
    pub async fn get_streamed(
        &self,
        path_and_query: &str,
    ) -> Result<hyper::Response<StreamedBody>, AgentError> {
        self.get_streamed_with(path_and_query, &[]).await
    }

    /// [`AgentClient::get_streamed`] with more request headers, such as `Range`. They are not part
    /// of the signature.
    pub async fn get_streamed_with(
        &self,
        path_and_query: &str,
        headers: &[(&'static str, String)],
    ) -> Result<hyper::Response<StreamedBody>, AgentError> {
        within_timeout(async {
            let uri = relative_uri(path_and_query)?;
            let signed = self.sign("GET", &uri, "", &[])?;
            let mut request = Request::builder()
                .method("GET")
                .uri(uri)
                .header(HOST, self.agent.address.to_string());
            for (name, value) in signed.headers() {
                request = request.header(*name, value);
            }
            for (name, value) in headers {
                request = request.header(*name, value);
            }
            let request = request.body(Full::new(Bytes::new())).map_err(protocol)?;
            let stream = self.connect().await?;
            let (mut sender, connection) =
                hyper::client::conn::http1::handshake(TokioIo::new(stream))
                    .await
                    .map_err(protocol)?;
            let connection = AbortOnDrop(tokio::spawn(connection));
            let response = sender.send_request(request).await.map_err(protocol)?;
            Ok(response.map(|body| StreamedBody {
                body,
                _connection: connection,
            }))
        })
        .await
    }

    /// A WebSocket whose upgrade request is signed. The agent does not sign its `101`, so the stream
    /// is trusted by the pin alone.
    pub async fn websocket(&self, path_and_query: &str) -> Result<AgentWebSocket, AgentError> {
        within_timeout(async {
            let uri: Uri = format!("wss://{}{path_and_query}", self.agent.address)
                .parse()
                .map_err(|_| AgentError::Unsignable(UnsignableField("raw_path")))?;
            let signed = self.sign("GET", &uri, "", &[])?;
            let mut request = uri.into_client_request().map_err(protocol)?;
            for (name, value) in signed.headers() {
                let value = HeaderValue::from_str(value).map_err(protocol)?;
                request.headers_mut().insert(*name, value);
            }
            let stream = self.connect().await?;
            let (socket, _) = tokio_tungstenite::client_async(request, stream)
                .await
                .map_err(protocol)?;
            Ok(socket)
        })
        .await
    }

    async fn send(
        &self,
        method: &'static str,
        path_and_query: &str,
        content_type: &str,
        body: Vec<u8>,
        limit: ReadLimit,
    ) -> Result<VerifiedBody, AgentError> {
        let headers_by = tokio::time::Instant::now() + limit.header_timeout;
        let timed_out = || AgentError::Unreachable(io::ErrorKind::TimedOut.into());
        let exchange = async {
            let uri = relative_uri(path_and_query)?;
            let signed = self.sign(method, &uri, content_type, &body)?;
            let mut request = Request::builder()
                .method(method)
                .uri(uri)
                .header(HOST, self.agent.address.to_string());
            for (name, value) in signed.headers() {
                request = request.header(*name, value);
            }
            let request = request
                .body(Full::new(Bytes::from(body)))
                .map_err(protocol)?;

            let stream = self.connect().await?;
            let (mut sender, connection) =
                hyper::client::conn::http1::handshake(TokioIo::new(stream))
                    .await
                    .map_err(protocol)?;
            let connection = AbortOnDrop(tokio::spawn(connection));
            let response = sender.send_request(request).await.map_err(protocol)?;
            Ok::<_, AgentError>((signed, connection, response))
        };
        let (signed, connection, response) = tokio::time::timeout_at(headers_by, exchange)
            .await
            .unwrap_or_else(|_| Err(timed_out()))?;
        let body_by = match limit.body_timeout {
            Some(budget) => tokio::time::Instant::now() + budget,
            None => headers_by,
        };
        let max_bytes = limit.max_bytes;
        let read = async {
            let status = response.status().as_u16();
            // A header that is not text is malformed, not missing.
            let signature = response
                .headers()
                .get(HEADER_DEVICE_SIGNATURE)
                .map(|value| value.to_str().unwrap_or_default().to_owned());
            let body = Limited::new(response.into_body(), max_bytes)
                .collect()
                .await
                .map_err(|error| {
                    if error.is::<LengthLimitError>() {
                        AgentError::ResponseTooLarge { limit: max_bytes }
                    } else {
                        AgentError::Protocol(error.to_string())
                    }
                })?
                .to_bytes()
                .to_vec();
            drop(connection);
            let verified = verify_response(
                &self.agent.device,
                signed.signature(),
                status,
                signature.as_deref(),
                body,
            );
            if let Some(alerts) = &self.alerts {
                let device_id = self.agent.device.device_id();
                alerts.observe(device_id, verified.is_ok(), unix_now_ms());
            }
            verified.map_err(AgentError::ResponseSignatureInvalid)
        };
        tokio::time::timeout_at(body_by, read)
            .await
            .unwrap_or_else(|_| Err(timed_out()))
    }

    /// Signs the path and query exactly as the request line will carry them.
    fn sign(
        &self,
        method: &str,
        uri: &Uri,
        content_type: &str,
        body: &[u8],
    ) -> Result<SignedRequest, AgentError> {
        let nonce = Nonce::generate();
        self.gcs
            .sign_request(&RequestToSign {
                device_id: self.agent.device.device_id(),
                method,
                raw_path: uri.path(),
                raw_query: uri.query().unwrap_or_default(),
                content_type,
                timestamp: unix_now(),
                nonce: &nonce,
                body,
            })
            .map_err(AgentError::Unsignable)
    }

    async fn connect(&self) -> Result<TlsStream<TcpStream>, AgentError> {
        let socket = TcpStream::connect(self.agent.address)
            .await
            .map_err(AgentError::Unreachable)?;
        let connected = self
            .tls
            .connect(ServerName::from(self.agent.address.ip()), socket)
            .await
            .map_err(handshake_error);
        if let (Err(AgentError::TlsPinMismatch(_)), Some(alerts)) = (&connected, &self.alerts) {
            alerts.observe(self.agent.device.device_id(), false, unix_now_ms());
        }
        connected
    }
}

/// How much of an answer [`AgentClient::send`] reads, and how long the body may take.
#[derive(Debug, Clone, Copy)]
struct ReadLimit {
    max_bytes: usize,
    /// How long the exchange may take up to the response headers, connection included.
    header_timeout: Duration,
    /// `None`: the body shares `header_timeout` with the rest of the exchange.
    body_timeout: Option<Duration>,
}

impl ReadLimit {
    const USUAL: ReadLimit = ReadLimit {
        max_bytes: MAX_RESPONSE_BYTES,
        header_timeout: TIMEOUT,
        body_timeout: None,
    };
}

/// Why an exchange with a paired agent gave nothing usable.
#[derive(Debug)]
pub enum AgentError {
    /// No connection, or no answer within [`TIMEOUT`].
    Unreachable(io::Error),
    /// The server did not prove it holds the paired key. Nothing was sent.
    TlsPinMismatch(TlsError),
    /// Any other TLS failure.
    Tls(TlsError),
    /// Not an HTTP or WebSocket exchange this client reads.
    Protocol(String),
    Unsignable(UnsignableField),
    /// The response body is longer than the exchange allows. Its signature was not checked.
    ResponseTooLarge {
        limit: usize,
    },
    /// The response was not signed by the paired key. Its body was not read.
    ResponseSignatureInvalid(ResponseRejected),
}

impl fmt::Display for AgentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreachable(error) => write!(f, "agent unreachable: {error}"),
            Self::TlsPinMismatch(error) => write!(f, "agent is not the paired device: {error}"),
            Self::Tls(error) => write!(f, "TLS: {error}"),
            Self::Protocol(reason) => write!(f, "agent protocol: {reason}"),
            Self::Unsignable(field) => field.fmt(f),
            Self::ResponseTooLarge { limit } => write!(f, "agent answer over {limit} bytes"),
            Self::ResponseSignatureInvalid(rejected) => rejected.fmt(f),
        }
    }
}

impl std::error::Error for AgentError {}

fn protocol(error: impl fmt::Display) -> AgentError {
    AgentError::Protocol(error.to_string())
}

fn handshake_error(error: io::Error) -> AgentError {
    match error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<TlsError>())
    {
        Some(tls) if refused_by_pin(tls) => AgentError::TlsPinMismatch(tls.clone()),
        Some(tls) => AgentError::Tls(tls.clone()),
        None => AgentError::Unreachable(error),
    }
}

/// A certificate the pin refused, or a `CertificateVerify` the certificate's key did not sign.
pub(crate) fn refused_by_pin(error: &TlsError) -> bool {
    PinRefusal::of(error).is_some()
        || *error == TlsError::InvalidCertificate(CertificateError::BadSignature)
}

async fn within_timeout<T>(
    exchange: impl Future<Output = Result<T, AgentError>>,
) -> Result<T, AgentError> {
    tokio::time::timeout(TIMEOUT, exchange)
        .await
        .unwrap_or_else(|_| Err(AgentError::Unreachable(io::ErrorKind::TimedOut.into())))
}

fn relative_uri(path_and_query: &str) -> Result<Uri, AgentError> {
    path_and_query
        .parse()
        .ok()
        .filter(|uri: &Uri| uri.scheme().is_none() && uri.authority().is_none())
        .ok_or(AgentError::Unsignable(UnsignableField("raw_path")))
}

/// A response body read off the agent's connection, which lives as long as the body does.
pub struct StreamedBody {
    body: Incoming,
    _connection: AbortOnDrop<Result<(), hyper::Error>>,
}

impl Body for StreamedBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) fn unix_now() -> i64 {
    unix_now_ms() / 1000
}

pub(crate) fn unix_now_ms() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
}
