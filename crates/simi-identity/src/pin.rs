//! TLS to a drone agent, trusted by the drone's paired Ed25519 key and nothing else
//! (`dxsky_common/transport_tls.py`, `backend/platform/transport_tls.py`).
//!
//! The agent serves a self-signed certificate made from its identity key. There is no CA. The GCS
//! accepts the connection only when the certificate carries the key the drone paired with and the
//! TLS 1.3 `CertificateVerify` is signed by that key, which proves the server holds the private half.
//! Names, dates, and chains are not checked: a field vehicle's clock may read 1970, and the key alone
//! is the drone's identity. TLS 1.3 only, as the agent serves: its `CertificateVerify` signs a fixed
//! context prefix, so a TLS signature can never be replayed as one of this system's signed messages.

use std::fmt;
use std::sync::Arc;

use ed25519_dalek::{Signature, VerifyingKey};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error, OtherError, PeerIncompatible,
    SignatureScheme, SupportedProtocolVersion,
};
use simi_wire::signing::{DeviceKey, KEY_BYTES};

/// `SubjectPublicKeyInfo { id-Ed25519, BIT STRING }` up to the 32 key bytes.
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

/// Which key the server must prove it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::large_enum_variant,
    reason = "one per connection, moved once into its verifier"
)]
pub enum Pin {
    /// A paired drone: only its key.
    Paired(DeviceKey),
    /// Before pairing, for `GET /api/v1/identity` alone: any Ed25519 key, still proven by
    /// `CertificateVerify`. The claim that follows pins the key the identity document names, and the
    /// pairing code proves that key belongs to the drone the operator is standing at.
    FirstContact,
}

/// The rustls verifier for [`Pin`]. Build connections with [`PinVerifier::client_config`].
#[derive(Debug)]
pub struct PinVerifier {
    pin: Pin,
}

impl PinVerifier {
    pub fn new(pin: Pin) -> Self {
        Self { pin }
    }

    /// TLS 1.3 only, no client certificate, and no SNI: the server name never decides anything, so it
    /// does not go on the wire either.
    pub fn client_config(self) -> ClientConfig {
        let mut config = ClientConfig::builder_with_provider(crypto_provider())
            .with_protocol_versions(protocol_versions())
            .expect("the provider supports TLS 1.3")
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(self))
            .with_no_client_auth();
        config.enable_sni = false;
        config
    }
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let key = certificate_key(end_entity)?;
        match &self.pin {
            Pin::Paired(paired) if DeviceKey::from_bytes(&key).ok().as_ref() != Some(paired) => {
                Err(refused(PinRefusal::OtherKey))
            }
            Pin::Paired(_) | Pin::FirstContact => Ok(ServerCertVerified::assertion()),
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
        let key = certificate_key(cert)?;
        if dss.scheme != SignatureScheme::ED25519 {
            return Err(refused(PinRefusal::NotEd25519));
        }
        let verifying =
            VerifyingKey::from_bytes(&key).map_err(|_| refused(PinRefusal::NotEd25519))?;
        let signature = Signature::from_slice(dss.signature())
            .map_err(|_| Error::InvalidCertificate(CertificateError::BadSignature))?;
        verifying
            .verify_strict(message, &signature)
            .map(|()| HandshakeSignatureValid::assertion())
            .map_err(|_| Error::InvalidCertificate(CertificateError::BadSignature))
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

/// Why a server's certificate was refused. Wrapped in [`CertificateError::Other`], so a caller can tell
/// "this is not the paired drone" from a network failure and never fall back to anything else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinRefusal {
    Unreadable,
    NotEd25519,
    OtherKey,
}

impl PinRefusal {
    /// The refusal inside a rustls error, if that is what failed the handshake.
    pub fn of(error: &Error) -> Option<Self> {
        match error {
            Error::InvalidCertificate(CertificateError::Other(OtherError(inner))) => {
                inner.downcast_ref::<Self>().copied()
            }
            _ => None,
        }
    }
}

impl fmt::Display for PinRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unreadable => "the server's certificate could not be read",
            Self::NotEd25519 => "the server's certificate does not carry an Ed25519 key",
            Self::OtherKey => "the server's key is not the key this drone paired with",
        })
    }
}

impl std::error::Error for PinRefusal {}

fn refused(refusal: PinRefusal) -> Error {
    Error::InvalidCertificate(CertificateError::Other(OtherError(Arc::new(refusal))))
}

/// The raw Ed25519 key a certificate carries.
pub(crate) fn certificate_key(der: &CertificateDer<'_>) -> Result<[u8; KEY_BYTES], Error> {
    let certificate =
        webpki::EndEntityCert::try_from(der).map_err(|_| refused(PinRefusal::Unreadable))?;
    let spki = certificate.subject_public_key_info();
    spki.as_ref()
        .strip_prefix(&ED25519_SPKI_PREFIX[..])
        .and_then(|key| <[u8; KEY_BYTES]>::try_from(key).ok())
        .ok_or_else(|| refused(PinRefusal::NotEd25519))
}

pub(crate) fn crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

static TLS13_ONLY: [&SupportedProtocolVersion; 1] = [&rustls::version::TLS13];

pub(crate) fn protocol_versions() -> &'static [&'static SupportedProtocolVersion] {
    &TLS13_ONLY
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::SigningKey;
    use rustls::server::{ClientHello, ResolvesServerCert};
    use rustls::sign::CertifiedKey;
    use rustls::{ClientConnection, ProtocolVersion, ServerConfig, ServerConnection};

    use super::*;
    use crate::cert::tests::{contract, identity_from_seed, seed};
    use crate::cert::{ALWAYS_VALID, pkcs8, self_signed};

    const DRONE_NAME: &str = "dx-PRQ8CZX2YCXFWRPN";
    const EXPIRED_IN_2001: &[u8] = b"\x30\x1e\x17\x0d000101000000Z\x17\x0d010101000000Z";

    fn keys() -> (SigningKey, SigningKey) {
        let contract = contract();
        (
            SigningKey::from_bytes(&seed(&contract, "device_ed25519")),
            SigningKey::from_bytes(&seed(&contract, "gcs_ed25519")),
        )
    }

    fn pinned(key: &SigningKey) -> ClientConfig {
        let device = DeviceKey::from_bytes(key.verifying_key().as_bytes()).expect("key");
        PinVerifier::new(Pin::Paired(device)).client_config()
    }

    #[derive(Debug)]
    struct Presents(Arc<CertifiedKey>);

    impl ResolvesServerCert for Presents {
        fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
            Some(Arc::clone(&self.0))
        }
    }

    /// A server presenting `certificate` and signing its handshake with `signer`, which need not be
    /// the certificate's key.
    fn server(
        certificate: Vec<u8>,
        signer: &SigningKey,
        versions: &[&'static SupportedProtocolVersion],
    ) -> ServerConfig {
        let provider = crypto_provider();
        let signing = provider
            .key_provider
            .load_private_key(pkcs8(signer))
            .expect("an Ed25519 key");
        let presented = CertifiedKey::new(vec![CertificateDer::from(certificate)], signing);
        ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(versions)
            .expect("versions")
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(Presents(Arc::new(presented))))
    }

    fn drone(key: &SigningKey) -> ServerConfig {
        server(
            self_signed(key, DRONE_NAME, ALWAYS_VALID),
            key,
            protocol_versions(),
        )
    }

    /// Runs a handshake in memory. Returns both ends, or the first error the client saw.
    fn handshake(
        client: ClientConfig,
        server: ServerConfig,
        name: &str,
    ) -> Result<(ClientConnection, ServerConnection), Error> {
        let name = ServerName::try_from(name.to_owned()).expect("server name");
        let mut client = ClientConnection::new(Arc::new(client), name)?;
        let mut server = ServerConnection::new(Arc::new(server))?;
        for _ in 0..10 {
            if !client.is_handshaking() && !server.is_handshaking() {
                return Ok((client, server));
            }
            let mut wire = Vec::new();
            client.write_tls(&mut wire).expect("to memory");
            server.read_tls(&mut wire.as_slice()).expect("from memory");
            let refused = server.process_new_packets().err();
            let mut wire = Vec::new();
            server.write_tls(&mut wire).expect("to memory");
            client.read_tls(&mut wire.as_slice()).expect("from memory");
            client.process_new_packets()?;
            if let Some(error) = refused {
                return Err(error);
            }
        }
        panic!("the handshake did not finish");
    }

    #[test]
    fn pin_accepts_paired_key_over_tls13() {
        let (drone_key, _) = keys();
        let (client, _) = handshake(pinned(&drone_key), drone(&drone_key), "192.0.2.7")
            .expect("the paired drone");
        assert_eq!(client.protocol_version(), Some(ProtocolVersion::TLSv1_3));
    }

    #[test]
    fn pin_rejects_other_cert() {
        let (drone_key, other_key) = keys();
        let error = handshake(pinned(&drone_key), drone(&other_key), "192.0.2.7")
            .expect_err("another drone");
        assert_eq!(
            PinRefusal::of(&error),
            Some(PinRefusal::OtherKey),
            "{error}"
        );
    }

    #[test]
    fn pin_rejects_paired_cert_without_its_private_key() {
        let (drone_key, other_key) = keys();
        let copied = self_signed(&drone_key, DRONE_NAME, ALWAYS_VALID);
        for client in [
            pinned(&drone_key),
            PinVerifier::new(Pin::FirstContact).client_config(),
        ] {
            let impostor = server(copied.clone(), &other_key, protocol_versions());
            let error = handshake(client, impostor, "192.0.2.7").expect_err("an impostor");
            assert_eq!(
                error,
                Error::InvalidCertificate(CertificateError::BadSignature)
            );
        }
    }

    #[test]
    fn pin_ignores_dates_and_names() {
        let (drone_key, _) = keys();
        let expired = self_signed(&drone_key, "not-the-drone", EXPIRED_IN_2001);
        handshake(
            pinned(&drone_key),
            server(expired, &drone_key, protocol_versions()),
            "192.0.2.7",
        )
        .expect("the key is the identity, whatever the certificate says around it");
    }

    #[test]
    fn sni_is_irrelevant() {
        let (drone_key, other_key) = keys();
        for name in ["unrelated.example", "192.0.2.7", "localhost"] {
            let (_, server) =
                handshake(pinned(&drone_key), drone(&drone_key), name).expect("any name");
            assert_eq!(server.server_name(), None, "{name} went on the wire");
            let error =
                handshake(pinned(&drone_key), drone(&other_key), name).expect_err("any name");
            assert_eq!(PinRefusal::of(&error), Some(PinRefusal::OtherKey));
        }
    }

    #[test]
    fn tls12_server_refused() {
        let (drone_key, _) = keys();
        let tls12 = server(
            self_signed(&drone_key, DRONE_NAME, ALWAYS_VALID),
            &drone_key,
            &[&rustls::version::TLS12],
        );
        let error = handshake(pinned(&drone_key), tls12, "192.0.2.7").expect_err("TLS 1.2");
        assert!(
            matches!(error, Error::PeerIncompatible(_) | Error::AlertReceived(_)),
            "{error:?}"
        );
    }

    #[test]
    fn first_contact_accepts_any_drone_key() {
        let (drone_key, other_key) = keys();
        for key in [drone_key, other_key] {
            handshake(
                PinVerifier::new(Pin::FirstContact).client_config(),
                drone(&key),
                "192.0.2.7",
            )
            .expect("before pairing");
        }
    }

    #[test]
    fn gcs_server_config_presents_its_certificate() {
        let contract = contract();
        let (identity, _directory) = identity_from_seed(&seed(&contract, "gcs_ed25519"));
        let device = DeviceKey::parse(identity.public_key()).expect("key");
        let (client, _) = handshake(
            PinVerifier::new(Pin::Paired(device)).client_config(),
            identity.tls_server_config(),
            "192.0.2.7",
        )
        .expect("a drone pinning this GCS");
        let presented = client.peer_certificates().expect("a certificate");
        assert_eq!(presented, [identity.tls_certificate()]);
    }
}
