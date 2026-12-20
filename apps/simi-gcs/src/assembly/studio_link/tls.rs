//! The studio-link TLS listener. The GCS presents its identity certificate
//! and every client must present a self-signed Ed25519 certificate and
//! prove it holds the key. No CA judges either side: each side pins the
//! other's certificate fingerprint at pairing.
//!
//! The GCS also calls the paired Studio's own listener for rehearsals
//! ([`StudioTransport`]): the same mutual TLS the other way round, the
//! Studio's certificate pinned ([`PinnedStudio`]).

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use axum::extract::connect_info::Connected;
use axum::serve::{IncomingStream, Listener};
use http_body_util::{BodyExt as _, Full, LengthLimitError, Limited};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use ops_mission::rehearsal::{EXCHANGE_TIMEOUT, MAX_RESPONSE_BYTES};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, DistinguishedName, Error,
    PeerIncompatible, ServerConfig, SignatureScheme,
};
use sha2::{Digest, Sha256};
use sim_api::BoxFuture;
use sim_api::client::{Method, Request, Response, Transport, TransportError};
use simi_identity::GcsIdentity;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time::{Instant, Sleep};
use tokio_rustls::server::TlsStream;
use tokio_rustls::{TlsAcceptor, TlsConnector};

/// A slow or silent client gives up its handshake after this.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Finished handshakes waiting for the server to take them.
const ACCEPTED_BACKLOG: usize = 64;
/// Open connections, handshakes included. Further clients wait in the OS
/// backlog. One Studio needs a few.
pub const MAX_CONNECTIONS: usize = 32;
/// A connection that neither reads nor writes for this long is closed.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// SHA-256 of a DER certificate. Pairing stores it; the hex form is what
/// crosses the wire and what an admin compares by eye.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Fingerprint([u8; 32]);

impl Fingerprint {
    pub fn of(certificate: &CertificateDer<'_>) -> Fingerprint {
        Fingerprint(Sha256::digest(certificate.as_ref()).into())
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn hex(&self) -> String {
        hex::encode(self.0)
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Fingerprint({})", self.hex())
    }
}

/// Who is on the other end of one studio-link connection. Handlers take it
/// as `ConnectInfo<StudioPeer>`.
#[derive(Debug, Clone, Copy)]
pub struct StudioPeer {
    pub addr: SocketAddr,
    pub fingerprint: Fingerprint,
}

impl Connected<IncomingStream<'_, StudioListener>> for StudioPeer {
    fn connect_info(stream: IncomingStream<'_, StudioListener>) -> StudioPeer {
        *stream.remote_addr()
    }
}

/// TLS 1.3 with the GCS identity certificate and a required client
/// certificate.
pub fn server_config(identity: &GcsIdentity) -> ServerConfig {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let algorithms = provider.signature_verification_algorithms;
    // The identity crate keeps the private key to itself; its config's
    // resolver presents the certificate and signs with it.
    let resolver = identity.tls_server_config().cert_resolver;
    ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("the provider supports TLS 1.3")
        .with_client_cert_verifier(Arc::new(SelfSignedClient { algorithms }))
        .with_cert_resolver(resolver)
}

/// Accepts any Ed25519 certificate whose key signs the handshake. Which
/// certificate is allowed to do what is the routes' business, by
/// fingerprint.
#[derive(Debug)]
struct SelfSignedClient {
    algorithms: WebPkiSupportedAlgorithms,
}

impl ClientCertVerifier for SelfSignedClient {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    /// Names, dates, and chains decide nothing. The certificate is parsed
    /// and its key checked in [`Self::verify_tls13_signature`].
    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(PeerIncompatible::Tls12NotOffered.into())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        if dss.scheme != SignatureScheme::ED25519 {
            return Err(PeerIncompatible::NoSignatureSchemesInCommon.into());
        }
        verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

/// One studio-link connection. Holds its share of [`MAX_CONNECTIONS`]
/// until dropped, and fails its reads and writes once idle for the
/// listener's idle timeout.
pub struct LinkStream {
    inner: TlsStream<TcpStream>,
    idle: Duration,
    deadline: Pin<Box<Sleep>>,
    _permit: OwnedSemaphorePermit,
}

impl LinkStream {
    fn new(inner: TlsStream<TcpStream>, idle: Duration, permit: OwnedSemaphorePermit) -> Self {
        LinkStream {
            inner,
            idle,
            deadline: Box::pin(tokio::time::sleep(idle)),
            _permit: permit,
        }
    }

    fn progressed(&mut self) {
        let next = Instant::now() + self.idle;
        self.deadline.as_mut().reset(next);
    }

    /// Turns a pending read or write into an error once the deadline passes.
    fn pending_or_idle<T>(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<T>> {
        ready!(self.deadline.as_mut().poll(cx));
        Poll::Ready(Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "studio-link connection idle",
        )))
    }
}

impl AsyncRead for LinkStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Ready(result) => {
                this.progressed();
                Poll::Ready(result)
            }
            Poll::Pending => this.pending_or_idle(cx),
        }
    }
}

impl AsyncWrite for LinkStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_write(cx, buf) {
            Poll::Ready(result) => {
                this.progressed();
                Poll::Ready(result)
            }
            Poll::Pending => this.pending_or_idle(cx),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// Hands axum connections whose TLS handshake finished. Handshakes run on
/// their own tasks, so one silent client holds up nobody.
pub struct StudioListener {
    local_addr: SocketAddr,
    accepted: mpsc::Receiver<(LinkStream, StudioPeer)>,
}

impl StudioListener {
    pub fn new(tcp: TcpListener, config: ServerConfig) -> std::io::Result<StudioListener> {
        Self::with_limits(tcp, config, MAX_CONNECTIONS, IDLE_TIMEOUT)
    }

    pub(super) fn with_limits(
        tcp: TcpListener,
        config: ServerConfig,
        max_connections: usize,
        idle: Duration,
    ) -> std::io::Result<StudioListener> {
        let local_addr = tcp.local_addr()?;
        let (send, accepted) = mpsc::channel(ACCEPTED_BACKLOG);
        let limits = Limits {
            open: Arc::new(Semaphore::new(max_connections)),
            idle,
        };
        tokio::spawn(accept_loop(
            tcp,
            TlsAcceptor::from(Arc::new(config)),
            limits,
            send,
        ));
        Ok(StudioListener {
            local_addr,
            accepted,
        })
    }
}

struct Limits {
    open: Arc<Semaphore>,
    idle: Duration,
}

async fn accept_loop(
    tcp: TcpListener,
    acceptor: TlsAcceptor,
    limits: Limits,
    send: mpsc::Sender<(LinkStream, StudioPeer)>,
) {
    while !send.is_closed() {
        let permit = Arc::clone(&limits.open)
            .acquire_owned()
            .await
            .expect("the semaphore is never closed");
        let (stream, addr) = match tcp.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                tracing::warn!(%error, "studio-link accept failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let acceptor = acceptor.clone();
        let handoff = send.clone();
        let idle = limits.idle;
        tokio::spawn(async move {
            let stream =
                match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                    Ok(Ok(stream)) => stream,
                    Ok(Err(error)) => {
                        tracing::info!(%addr, %error, "studio-link handshake refused");
                        return;
                    }
                    Err(_) => return,
                };
            let Some(certificate) = stream
                .get_ref()
                .1
                .peer_certificates()
                .and_then(<[_]>::first)
            else {
                return;
            };
            let peer = StudioPeer {
                addr,
                fingerprint: Fingerprint::of(certificate),
            };
            let _ = handoff
                .send((LinkStream::new(stream, idle, permit), peer))
                .await;
        });
    }
}

impl Listener for StudioListener {
    type Io = LinkStream;
    type Addr = StudioPeer;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.accepted.recv().await {
            Some(accepted) => accepted,
            // The accept loop never ends while this receiver lives.
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Err(std::io::Error::other(format!(
            "a studio-link listener on {} has no single peer",
            self.local_addr
        )))
    }
}

impl StudioListener {
    pub fn bound_to(&self) -> SocketAddr {
        self.local_addr
    }
}

/// Accepts only the server certificate whose SHA-256 is the pairing's pin,
/// and a TLS 1.3 handshake its Ed25519 key signed.
#[derive(Debug)]
pub struct PinnedStudio {
    pin: String,
    algorithms: WebPkiSupportedAlgorithms,
}

impl PinnedStudio {
    /// `fingerprint` is the hex SHA-256 the pairing stored.
    pub fn new(fingerprint: &str) -> PinnedStudio {
        PinnedStudio {
            pin: fingerprint.to_ascii_lowercase(),
            algorithms: rustls::crypto::aws_lc_rs::default_provider()
                .signature_verification_algorithms,
        }
    }
}

/// What [`PinnedStudio`] refuses another certificate with.
const PIN_REFUSED: Error =
    Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure);

impl ServerCertVerifier for PinnedStudio {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        if Fingerprint::of(end_entity).hex() == self.pin {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(PIN_REFUSED)
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(PeerIncompatible::Tls12NotOffered.into())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        if dss.scheme != SignatureScheme::ED25519 {
            return Err(PeerIncompatible::NoSignatureSchemesInCommon.into());
        }
        verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

/// One HTTP/1.1 exchange per connection to the paired Studio's listener,
/// with the GCS identity certificate and the Studio's pinned. A request
/// goes out only after the handshake proved the pin.
pub struct StudioTransport {
    addr: SocketAddr,
    connector: TlsConnector,
}

impl StudioTransport {
    /// `config` comes from `GcsIdentity::tls_client_config` with a
    /// [`PinnedStudio`].
    pub fn new(addr: SocketAddr, config: ClientConfig) -> StudioTransport {
        StudioTransport {
            addr,
            connector: TlsConnector::from(Arc::new(config)),
        }
    }

    async fn exchange(&self, request: Request) -> Result<Response, TransportError> {
        let unreachable = |error: &dyn fmt::Display| TransportError::Unreachable(error.to_string());
        let tcp = TcpStream::connect(self.addr)
            .await
            .map_err(|error| unreachable(&error))?;
        let name = ServerName::try_from("studio").expect("a DNS name");
        let tls = self.connector.connect(name, tcp).await.map_err(|error| {
            let refused = error
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<Error>())
                .is_some_and(|inner| *inner == PIN_REFUSED);
            if refused {
                TransportError::PeerMismatch
            } else {
                unreachable(&error)
            }
        })?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
            .await
            .map_err(|error| unreachable(&error))?;
        tokio::spawn(connection);
        let method = match request.method {
            Method::Get => hyper::Method::GET,
            Method::Post => hyper::Method::POST,
            Method::Delete => hyper::Method::DELETE,
        };
        let mut builder = hyper::Request::builder()
            .method(method)
            .uri(&request.path)
            .header(hyper::header::HOST, self.addr.to_string());
        if let Some(authorization) = &request.authorization {
            builder = builder.header(hyper::header::AUTHORIZATION, authorization);
        }
        if request.body.is_some() {
            builder = builder.header(hyper::header::CONTENT_TYPE, "application/json");
        }
        let body = Full::new(Bytes::from(request.body.unwrap_or_default()));
        let outgoing = builder.body(body).map_err(|error| unreachable(&error))?;
        let answer = sender
            .send_request(outgoing)
            .await
            .map_err(|error| unreachable(&error))?;
        let status = answer.status().as_u16();
        // An answer past the cap is read as no body, which no operation takes.
        let body = match Limited::new(answer.into_body(), MAX_RESPONSE_BYTES)
            .collect()
            .await
        {
            Ok(collected) => collected.to_bytes().to_vec(),
            Err(error) if error.is::<LengthLimitError>() => Vec::new(),
            Err(error) => return Err(unreachable(&error)),
        };
        Ok(Response { status, body })
    }
}

impl Transport for StudioTransport {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            tokio::time::timeout(EXCHANGE_TIMEOUT, self.exchange(request))
                .await
                .unwrap_or_else(|_| {
                    Err(TransportError::Unreachable(
                        "Studio did not answer in time".to_owned(),
                    ))
                })
        })
    }
}
