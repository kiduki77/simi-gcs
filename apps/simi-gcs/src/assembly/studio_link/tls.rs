//! The studio-link TLS listener. The GCS presents its identity certificate
//! and every client must present a self-signed Ed25519 certificate and
//! prove it holds the key. No CA judges either side: each side pins the
//! other's certificate fingerprint at pairing.

use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::connect_info::Connected;
use axum::serve::{IncomingStream, Listener};
use rustls::client::danger::HandshakeSignatureValid;
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    DigitallySignedStruct, DistinguishedName, Error, PeerIncompatible, ServerConfig,
    SignatureScheme,
};
use sha2::{Digest, Sha256};
use simi_identity::GcsIdentity;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

/// A slow or silent client gives up its handshake after this.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Finished handshakes waiting for the server to take them.
const ACCEPTED_BACKLOG: usize = 64;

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

/// Hands axum connections whose TLS handshake finished. Handshakes run on
/// their own tasks, so one silent client holds up nobody.
pub struct StudioListener {
    local_addr: SocketAddr,
    accepted: mpsc::Receiver<(TlsStream<TcpStream>, StudioPeer)>,
}

impl StudioListener {
    pub fn new(tcp: TcpListener, config: ServerConfig) -> std::io::Result<StudioListener> {
        let local_addr = tcp.local_addr()?;
        let (send, accepted) = mpsc::channel(ACCEPTED_BACKLOG);
        tokio::spawn(accept_loop(tcp, TlsAcceptor::from(Arc::new(config)), send));
        Ok(StudioListener {
            local_addr,
            accepted,
        })
    }
}

async fn accept_loop(
    tcp: TcpListener,
    acceptor: TlsAcceptor,
    send: mpsc::Sender<(TlsStream<TcpStream>, StudioPeer)>,
) {
    while !send.is_closed() {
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
            let _ = handoff.send((stream, peer)).await;
        });
    }
}

impl Listener for StudioListener {
    type Io = TlsStream<TcpStream>;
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
