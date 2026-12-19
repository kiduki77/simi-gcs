//! The self-signed certificate the GCS serves TLS with (`backend/platform/transport_tls.py`
//! `self_signed_certificate`).
//!
//! A drone trusts the GCS by the Ed25519 key it paired with, never by a CA, so the certificate is only
//! a carrier for that key. It is written here field by field so that it is byte for byte the DER the
//! Python `cryptography` builder makes from the same key: subject and issuer `CN=<gcs id>`, a serial
//! derived from the key, validity from 1970 to 9999, and a critical `basicConstraints` with `CA:FALSE`.

use std::sync::Arc;

use ed25519_dalek::{Signer as _, SigningKey};
use rustls::client::danger::ServerCertVerifier;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ClientConfig, ServerConfig};
use zeroize::Zeroizing;

use crate::key::GcsIdentity;
use crate::pin::{crypto_provider, protocol_versions};

const SEQUENCE: u8 = 0x30;
const SET: u8 = 0x31;
const INTEGER: u8 = 0x02;
const BIT_STRING: u8 = 0x03;
const OCTET_STRING: u8 = 0x04;
const UTF8_STRING: u8 = 0x0c;

/// `[0] INTEGER 2`: X.509 v3.
const VERSION_3: &[u8] = &[0xa0, 0x03, INTEGER, 0x01, 0x02];
/// `AlgorithmIdentifier { id-Ed25519 }` (1.3.101.112), with no parameters.
const ED25519: &[u8] = &[SEQUENCE, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70];
/// `AttributeTypeAndValue` OID id-at-commonName (2.5.4.3).
const COMMON_NAME: &[u8] = &[0x06, 0x03, 0x55, 0x04, 0x03];
/// UTCTime 1970-01-01 00:00:00 to GeneralizedTime 9999-12-31 23:59:59, the widest X.509 allows. A
/// vehicle whose clock still reads 1970 serves the same certificate.
pub(crate) const ALWAYS_VALID: &[u8] = b"\x30\x20\x17\x0d700101000000Z\x18\x0f99991231235959Z";
/// `[3] Extensions { basicConstraints critical, CA:FALSE }`.
#[rustfmt::skip]
const NOT_A_CA: &[u8] = &[
    0xa3, 0x10, SEQUENCE, 0x0e,
    SEQUENCE, 0x0c, 0x06, 0x03, 0x55, 0x1d, 0x13, // id-ce-basicConstraints
    0x01, 0x01, 0xff, // critical
    OCTET_STRING, 0x02, SEQUENCE, 0x00, // no cA, no pathLen
];
/// `PrivateKeyInfo` v1 for Ed25519 up to the 32-byte seed (RFC 8410).
#[rustfmt::skip]
const PKCS8_ED25519_PREFIX: &[u8] = &[
    SEQUENCE, 0x2e, INTEGER, 0x01, 0x00,
    SEQUENCE, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70,
    OCTET_STRING, 0x22, OCTET_STRING, 0x20,
];

impl GcsIdentity {
    /// The DER certificate for this identity, the same bytes every time for the same key.
    pub fn tls_certificate(&self) -> CertificateDer<'static> {
        CertificateDer::from(self_signed(self.signing_key(), self.gcs_id(), ALWAYS_VALID))
    }

    /// A TLS 1.3 server configuration presenting [`Self::tls_certificate`], whose key drones pin.
    pub fn tls_server_config(&self) -> ServerConfig {
        ServerConfig::builder_with_provider(crypto_provider())
            .with_protocol_versions(protocol_versions())
            .expect("the provider supports TLS 1.3")
            .with_no_client_auth()
            .with_single_cert(vec![self.tls_certificate()], pkcs8(self.signing_key()))
            .expect("the certificate carries this key")
    }

    /// A TLS 1.3 client configuration that presents [`Self::tls_certificate`] as the client
    /// certificate, for a peer that knows the GCS by it. `verifier` judges the peer.
    pub fn tls_client_config(&self, verifier: Arc<dyn ServerCertVerifier>) -> ClientConfig {
        ClientConfig::builder_with_provider(crypto_provider())
            .with_protocol_versions(protocol_versions())
            .expect("the provider supports TLS 1.3")
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_client_auth_cert(vec![self.tls_certificate()], pkcs8(self.signing_key()))
            .expect("the certificate carries this key")
    }
}

/// The key in PKCS#8 for rustls, which takes the buffer and drops it without zeroizing.
pub(crate) fn pkcs8(key: &SigningKey) -> PrivateKeyDer<'static> {
    let seed = Zeroizing::new(key.to_bytes());
    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        [PKCS8_ED25519_PREFIX, &seed[..]].concat(),
    ))
}

pub(crate) fn self_signed(key: &SigningKey, common_name: &str, validity: &[u8]) -> Vec<u8> {
    let public = key.verifying_key().to_bytes();
    let name = tlv(
        SEQUENCE,
        &tlv(
            SET,
            &tlv(
                SEQUENCE,
                &[COMMON_NAME, &tlv(UTF8_STRING, common_name.as_bytes())].concat(),
            ),
        ),
    );
    let spki = tlv(
        SEQUENCE,
        &[ED25519, &tlv(BIT_STRING, &[&[0][..], &public].concat())].concat(),
    );
    let tbs = tlv(
        SEQUENCE,
        &[
            VERSION_3,
            &tlv(INTEGER, &serial(&public)),
            ED25519,
            &name,
            validity,
            &name,
            &spki,
            NOT_A_CA,
        ]
        .concat(),
    );
    let signature = key.sign(&tbs).to_bytes();
    tlv(
        SEQUENCE,
        &[
            &tbs[..],
            ED25519,
            &tlv(BIT_STRING, &[&[0][..], &signature].concat()),
        ]
        .concat(),
    )
}

/// `int.from_bytes(public_key[:16], "big") >> 1 or 1` as a minimal DER INTEGER body. Halving keeps it
/// below 2^127 so it is positive, as RFC 5280 requires.
fn serial(public: &[u8; 32]) -> Vec<u8> {
    let mut high = [0u8; 16];
    high.copy_from_slice(&public[..16]);
    let value = (u128::from_be_bytes(high) >> 1).max(1);
    let bytes = value.to_be_bytes();
    let first = bytes
        .iter()
        .position(|&b| b != 0)
        .unwrap_or(bytes.len() - 1);
    let mut body = bytes[first..].to_vec();
    if body[0] & 0x80 != 0 {
        body.insert(0, 0);
    }
    body
}

/// One DER tag-length-value with a definite, minimal length.
fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let length = content.len();
    if length < 0x80 {
        out.push(length as u8);
    } else {
        let bytes = length.to_be_bytes();
        let first = bytes
            .iter()
            .position(|&b| b != 0)
            .unwrap_or(bytes.len() - 1);
        out.push(0x80 | (bytes.len() - first) as u8);
        out.extend_from_slice(&bytes[first..]);
    }
    out.extend_from_slice(content);
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::Path;

    use serde_json::Value;
    use simi_wire::signing::b64url_encode;

    use super::*;

    pub(crate) fn contract() -> Value {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../simi-wire/vectors/contract-vectors.json");
        serde_json::from_slice(&std::fs::read(path).expect("contract-vectors.json")).expect("json")
    }

    pub(crate) fn seed(contract: &Value, name: &str) -> [u8; 32] {
        let hex = contract["seeds"][name].as_str().expect("seed");
        let mut seed = [0u8; 32];
        for (at, byte) in seed.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[2 * at..2 * at + 2], 16).expect("hex");
        }
        seed
    }

    pub(crate) fn identity_from_seed(seed: &[u8; 32]) -> (GcsIdentity, tempfile::TempDir) {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("gcs-identity.key");
        std::fs::write(&path, format!("{}\n", b64url_encode(seed))).expect("write");
        (
            GcsIdentity::load_or_create(&path).expect("loads").0,
            directory,
        )
    }

    #[test]
    fn cert_der_matches_vector() {
        let contract = contract();
        let certificates = contract["transport_tls"]["certificates"]
            .as_array()
            .expect("certificates");
        assert_eq!(certificates.len(), 2);
        for vector in certificates {
            let why = vector["why"].as_str().expect("why");
            let seed = seed(&contract, vector["seed"].as_str().expect("seed name"));
            let expected = b64url_bytes(vector["der_b64url"].as_str().expect("der"));
            let key = SigningKey::from_bytes(&seed);
            assert_eq!(
                b64url_encode(key.verifying_key().as_bytes()),
                vector["public_key"].as_str().expect("public key"),
                "{why}"
            );
            let common_name = vector["common_name"].as_str().expect("common name");
            assert_eq!(
                self_signed(&key, common_name, ALWAYS_VALID),
                expected,
                "{why}"
            );
            if why == "gcs" {
                let (identity, _directory) = identity_from_seed(&seed);
                assert_eq!(identity.gcs_id(), common_name);
                assert_eq!(identity.tls_certificate().as_ref(), expected);
            }
        }
    }

    #[test]
    fn serial_is_halved_key_prefix_in_minimal_der() {
        let mut key = [0xffu8; 32];
        assert_eq!(serial(&key), [&[0x7f][..], &[0xff; 15]].concat());
        key[..16].fill(0);
        assert_eq!(serial(&key), [0x01], "zero becomes 1");
        key[15] = 0x02;
        assert_eq!(serial(&key), [0x01]);
        key[14] = 0x01;
        key[15] = 0x00;
        assert_eq!(serial(&key), [0x00, 0x80], "a high bit gets a sign byte");
    }

    fn b64url_bytes(text: &str) -> Vec<u8> {
        use base64::Engine as _;
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(text)
            .expect("base64url")
    }

    #[test]
    fn certificate_key_reads_back() {
        let contract = contract();
        let key = SigningKey::from_bytes(&seed(&contract, "device_ed25519"));
        let der = self_signed(&key, "dx-anything", ALWAYS_VALID);
        assert_eq!(
            crate::pin::certificate_key(&CertificateDer::from(der)),
            Ok(key.verifying_key().to_bytes())
        );
    }
}
