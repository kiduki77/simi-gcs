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
enum Pin {
    /// A paired drone: only its key.
    Paired(DeviceKey),
    /// Before pairing, for `GET /api/v1/identity` alone ([`crate::first_contact`]): any Ed25519 key,
    /// still proven by `CertificateVerify`. The claim that follows pins the key first contact saw, and
    /// the pairing code proves that key belongs to the drone the operator is standing at.
    FirstContact,
}

/// The rustls verifier that accepts only the paired drone's key. Build connections with
/// [`PinVerifier::client_config`].
#[derive(Debug)]
pub struct PinVerifier {
    pin: Pin,
}

impl PinVerifier {
    pub fn new(paired: DeviceKey) -> Self {
        Self {
            pin: Pin::Paired(paired),
        }
    }

    /// Private to the crate so that [`crate::first_contact::read_identity`] is the only request a
    /// first-contact connection ever carries.
    pub(crate) fn first_contact() -> Self {
        Self {
            pin: Pin::FirstContact,
        }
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

    /// The certificate's key, if this pin accepts it.
    fn pinned_key(&self, certificate: &CertificateDer<'_>) -> Result<[u8; KEY_BYTES], Error> {
        let key = certificate_key(certificate)?;
        match &self.pin {
            Pin::Paired(paired) if DeviceKey::from_bytes(&key).ok().as_ref() != Some(paired) => {
                Err(refused(PinRefusal::OtherKey))
            }
            Pin::Paired(_) | Pin::FirstContact => Ok(key),
        }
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
        self.pinned_key(end_entity)
            .map(|_| ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(PeerIncompatible::Tls12NotOffered.into())
    }

    /// Checks the pin again on the certificate it is handed, so the signature can never be verified
    /// against a key the pin did not accept.
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let key = self.pinned_key(cert)?;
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
pub(crate) mod tests {
    use ed25519_dalek::SigningKey;
    use rustls::server::{ClientHello, ResolvesServerCert};
    use rustls::sign::{self, CertifiedKey};
    use rustls::{
        AlertDescription, ClientConnection, ProtocolVersion, ServerConfig, ServerConnection,
        SignatureAlgorithm,
    };
    use simi_wire::signing::SIGNATURE_BYTES;

    use super::*;
    use crate::cert::tests::{contract, identity_from_seed, seed};
    use crate::cert::{ALWAYS_VALID, pkcs8, self_signed};

    const DRONE_NAME: &str = "dx-PRQ8CZX2YCXFWRPN";
    const ADDRESS: &str = "192.0.2.7";
    const EXPIRED_IN_2001: &[u8] = b"\x30\x1e\x17\x0d000101000000Z\x17\x0d010101000000Z";

    pub(crate) fn keys() -> (SigningKey, SigningKey) {
        let contract = contract();
        (
            SigningKey::from_bytes(&seed(&contract, "device_ed25519")),
            SigningKey::from_bytes(&seed(&contract, "gcs_ed25519")),
        )
    }

    fn device(key: &SigningKey) -> DeviceKey {
        DeviceKey::from_bytes(key.verifying_key().as_bytes()).expect("key")
    }

    fn pinned(key: &SigningKey) -> ClientConfig {
        PinVerifier::new(device(key)).client_config()
    }

    /// A client trusting `verifier` that offers `versions`.
    fn client_with(
        verifier: impl ServerCertVerifier + 'static,
        versions: &[&'static SupportedProtocolVersion],
    ) -> ClientConfig {
        ClientConfig::builder_with_provider(crypto_provider())
            .with_protocol_versions(versions)
            .expect("versions")
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth()
    }

    #[derive(Debug)]
    struct Presents(Arc<CertifiedKey>);

    impl ResolvesServerCert for Presents {
        fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
            Some(Arc::clone(&self.0))
        }
    }

    /// A server presenting `chain` and signing its handshake with `signing`, which need not hold the
    /// key of any certificate in it.
    fn server_with(
        chain: Vec<Vec<u8>>,
        signing: Arc<dyn sign::SigningKey>,
        versions: &[&'static SupportedProtocolVersion],
    ) -> ServerConfig {
        let presented = CertifiedKey::new(
            chain.into_iter().map(CertificateDer::from).collect(),
            signing,
        );
        ServerConfig::builder_with_provider(crypto_provider())
            .with_protocol_versions(versions)
            .expect("versions")
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(Presents(Arc::new(presented))))
    }

    fn loaded(key: &SigningKey) -> Arc<dyn sign::SigningKey> {
        crypto_provider()
            .key_provider
            .load_private_key(pkcs8(key))
            .expect("an Ed25519 key")
    }

    fn server(
        certificate: Vec<u8>,
        signer: &SigningKey,
        versions: &[&'static SupportedProtocolVersion],
    ) -> ServerConfig {
        server_with(vec![certificate], loaded(signer), versions)
    }

    pub(crate) fn drone(key: &SigningKey) -> ServerConfig {
        server(
            self_signed(key, DRONE_NAME, ALWAYS_VALID),
            key,
            protocol_versions(),
        )
    }

    fn tls12_drone(key: &SigningKey) -> ServerConfig {
        server(
            self_signed(key, DRONE_NAME, ALWAYS_VALID),
            key,
            &[&rustls::version::TLS12],
        )
    }

    /// A server key whose handshake signature is the same bytes whatever it is asked to sign.
    #[derive(Debug, Clone)]
    struct FixedSignature(Vec<u8>);

    impl sign::SigningKey for FixedSignature {
        fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn sign::Signer>> {
            offered
                .contains(&SignatureScheme::ED25519)
                .then(|| Box::new(self.clone()) as Box<dyn sign::Signer>)
        }

        fn algorithm(&self) -> SignatureAlgorithm {
            SignatureAlgorithm::ED25519
        }
    }

    impl sign::Signer for FixedSignature {
        fn sign(&self, _message: &[u8]) -> Result<Vec<u8>, Error> {
            Ok(self.0.clone())
        }

        fn scheme(&self) -> SignatureScheme {
            SignatureScheme::ED25519
        }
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
        let (client, _) =
            handshake(pinned(&drone_key), drone(&drone_key), ADDRESS).expect("the paired drone");
        assert_eq!(client.protocol_version(), Some(ProtocolVersion::TLSv1_3));
    }

    #[test]
    fn pin_rejects_other_cert() {
        let (drone_key, other_key) = keys();
        let error =
            handshake(pinned(&drone_key), drone(&other_key), ADDRESS).expect_err("another drone");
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
            PinVerifier::first_contact().client_config(),
        ] {
            let impostor = server(copied.clone(), &other_key, protocol_versions());
            let error = handshake(client, impostor, ADDRESS).expect_err("an impostor");
            assert_eq!(
                error,
                Error::InvalidCertificate(CertificateError::BadSignature)
            );
        }
    }

    /// The pin reads the end-entity certificate alone. The paired certificate anywhere else in the
    /// chain lends the attacker's key nothing.
    #[test]
    fn extra_certificates_do_not_help() {
        let (drone_key, other_key) = keys();
        let paired = self_signed(&drone_key, DRONE_NAME, ALWAYS_VALID);
        let attacker = self_signed(&other_key, DRONE_NAME, ALWAYS_VALID);
        for (chain, refusal) in [
            (
                vec![attacker.clone(), paired.clone()],
                refused(PinRefusal::OtherKey),
            ),
            (
                vec![paired.clone(), attacker.clone()],
                Error::InvalidCertificate(CertificateError::BadSignature),
            ),
        ] {
            let signed_by_attacker = server_with(chain, loaded(&other_key), protocol_versions());
            let error = handshake(pinned(&drone_key), signed_by_attacker, ADDRESS)
                .expect_err("the attacker's key signs");
            assert_eq!(error.to_string(), refusal.to_string());
        }

        let error = PinVerifier::new(device(&drone_key))
            .verify_server_cert(
                &CertificateDer::from(attacker),
                &[CertificateDer::from(paired)],
                &ServerName::try_from(ADDRESS).expect("server name"),
                &[],
                UnixTime::now(),
            )
            .expect_err("the attacker's leaf");
        assert_eq!(PinRefusal::of(&error), Some(PinRefusal::OtherKey));
    }

    /// The identity point as a key, with R the identity and s zero, verifies every message under
    /// cofactorless `verify`. Only `verify_strict` refuses it.
    #[test]
    fn small_order_key_with_trivial_signature_is_refused() {
        let (drone_key, _) = keys();
        let mut identity_point = [0u8; KEY_BYTES];
        identity_point[0] = 1;
        let mut certificate = self_signed(&drone_key, DRONE_NAME, ALWAYS_VALID);
        let at = certificate
            .windows(ED25519_SPKI_PREFIX.len())
            .position(|window| window == ED25519_SPKI_PREFIX)
            .expect("an Ed25519 SubjectPublicKeyInfo")
            + ED25519_SPKI_PREFIX.len();
        certificate[at..at + KEY_BYTES].copy_from_slice(&identity_point);
        let mut trivial = vec![0u8; SIGNATURE_BYTES];
        trivial[0] = 1;
        let weak = DeviceKey::from_bytes(&identity_point).expect("the identity point decodes");
        for client in [
            PinVerifier::first_contact().client_config(),
            PinVerifier::new(weak).client_config(),
        ] {
            let forger = server_with(
                vec![certificate.clone()],
                Arc::new(FixedSignature(trivial.clone())),
                protocol_versions(),
            );
            let error = handshake(client, forger, ADDRESS).expect_err("a small-order key");
            assert_eq!(
                error,
                Error::InvalidCertificate(CertificateError::BadSignature)
            );
        }
    }

    /// With the certificate check waved through, the signature check alone still holds the pin.
    #[test]
    fn signature_check_refuses_an_unpinned_certificate() {
        #[derive(Debug)]
        struct SignatureOnly(PinVerifier);

        impl ServerCertVerifier for SignatureOnly {
            fn verify_server_cert(
                &self,
                _end_entity: &CertificateDer<'_>,
                _intermediates: &[CertificateDer<'_>],
                _server_name: &ServerName<'_>,
                _ocsp_response: &[u8],
                _now: UnixTime,
            ) -> Result<ServerCertVerified, Error> {
                Ok(ServerCertVerified::assertion())
            }

            fn verify_tls12_signature(
                &self,
                message: &[u8],
                cert: &CertificateDer<'_>,
                dss: &DigitallySignedStruct,
            ) -> Result<HandshakeSignatureValid, Error> {
                self.0.verify_tls12_signature(message, cert, dss)
            }

            fn verify_tls13_signature(
                &self,
                message: &[u8],
                cert: &CertificateDer<'_>,
                dss: &DigitallySignedStruct,
            ) -> Result<HandshakeSignatureValid, Error> {
                self.0.verify_tls13_signature(message, cert, dss)
            }

            fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
                self.0.supported_verify_schemes()
            }
        }

        let (drone_key, other_key) = keys();
        let client = client_with(
            SignatureOnly(PinVerifier::new(device(&drone_key))),
            protocol_versions(),
        );
        let error = handshake(client, drone(&other_key), ADDRESS).expect_err("another drone");
        assert_eq!(
            PinRefusal::of(&error),
            Some(PinRefusal::OtherKey),
            "{error}"
        );
    }

    #[test]
    fn pin_ignores_dates_and_names() {
        let (drone_key, _) = keys();
        let expired = self_signed(&drone_key, "not-the-drone", EXPIRED_IN_2001);
        handshake(
            pinned(&drone_key),
            server(expired, &drone_key, protocol_versions()),
            ADDRESS,
        )
        .expect("the key is the identity, whatever the certificate says around it");
    }

    #[test]
    fn sni_is_irrelevant() {
        let (drone_key, other_key) = keys();
        for name in ["unrelated.example", ADDRESS, "localhost"] {
            let (_, server) =
                handshake(pinned(&drone_key), drone(&drone_key), name).expect("any name");
            assert_eq!(server.server_name(), None, "{name} went on the wire");
            let error =
                handshake(pinned(&drone_key), drone(&other_key), name).expect_err("any name");
            assert_eq!(PinRefusal::of(&error), Some(PinRefusal::OtherKey));
        }
    }

    /// The client offers TLS 1.3 alone, so a TLS 1.2 server finds no version in common.
    #[test]
    fn tls12_is_never_offered() {
        let (drone_key, _) = keys();
        let error =
            handshake(pinned(&drone_key), tls12_drone(&drone_key), ADDRESS).expect_err("TLS 1.2");
        assert_eq!(
            error,
            Error::AlertReceived(AlertDescription::ProtocolVersion)
        );
    }

    /// Even a client that offers TLS 1.2 gets no TLS 1.2 handshake past the pin.
    #[test]
    fn tls12_signature_is_refused_when_offered() {
        let (drone_key, _) = keys();
        let offers_tls12 = client_with(
            PinVerifier::new(device(&drone_key)),
            &[&rustls::version::TLS12, &rustls::version::TLS13],
        );
        let error = handshake(offers_tls12, tls12_drone(&drone_key), ADDRESS).expect_err("TLS 1.2");
        assert_eq!(
            error,
            Error::PeerIncompatible(PeerIncompatible::Tls12NotOffered)
        );
    }

    #[test]
    fn first_contact_accepts_any_drone_key() {
        let (drone_key, other_key) = keys();
        for key in [drone_key, other_key] {
            handshake(
                PinVerifier::first_contact().client_config(),
                drone(&key),
                ADDRESS,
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
            PinVerifier::new(device).client_config(),
            identity.tls_server_config(),
            ADDRESS,
        )
        .expect("a drone pinning this GCS");
        let presented = client.peer_certificates().expect("a certificate");
        assert_eq!(presented, [identity.tls_certificate()]);
    }
}
