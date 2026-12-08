//! Secrets sealed to one drone (`dxsky_agent/secret_envelope.py`, `backend/platform/secret_envelope.py`).
//!
//! A config push names a secret by reference; its value travels beside the document sealed to the
//! drone's X25519 key: X25519 with a fresh ephemeral key, HKDF-SHA256 over both ids and both public
//! keys, and AES-256-GCM whose associated data binds the envelope to one request and one document.
//! The envelope carries no signature because the request around it is signed.

use std::collections::BTreeMap;
use std::fmt;

use aes_gcm::aead::{AeadInOut, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use simi_wire::signing::{B64Error, KEY_BYTES, b64url_decode, b64url_encode};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroizing;

/// Also the HKDF salt, so the scheme and the salt cannot drift apart.
pub const ENVELOPE_SCHEME: &str = "dxsky-envelope-v1";
pub const ENVELOPE_AAD_SCHEME: &str = "dxsky-envelope-aad-v2";
/// Compared whole on open: an algorithm field that admits a family can be downgraded.
pub const ENVELOPE_ALG: &str = "x25519-hkdf-sha256-aes256gcm";
pub const SECRET_DIGEST_SCHEME: &str = "dxsky-secret-v1";

pub const MAX_SECRETS: usize = 16;
/// Characters, not bytes, as Python's `len` counts them.
pub const MAX_REF: usize = 256;
/// Characters, not bytes, as Python's `len` counts them.
pub const MAX_SECRET_VALUE: usize = 1024;
pub const MAX_PLAINTEXT_BYTES: usize = 16 * 1024;
/// The drone writes secret values into a root-loaded environment file, where each of these would forge
/// a line.
pub const FORBIDDEN_CHARACTERS: [char; 3] = ['\n', '\r', '\0'];

const NONCE_BYTES: usize = 12;
const TAG_BYTES: usize = 16;

/// A drone's X25519 public key, the one its pairing acknowledgement vouched for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncryptionKey([u8; KEY_BYTES]);

impl EncryptionKey {
    pub fn parse(text: &str) -> Result<Self, B64Error> {
        b64url_decode::<KEY_BYTES>(text).map(Self)
    }

    pub fn to_b64url(&self) -> String {
        b64url_encode(&self.0)
    }

    /// A low-order point makes every shared secret all zeros, whatever the other side's key.
    pub(crate) fn is_low_order(&self) -> bool {
        !StaticSecret::from([1; KEY_BYTES])
            .diffie_hellman(&PublicKey::from(self.0))
            .was_contributory()
    }
}

/// The drone side's X25519 private key. The GCS never holds one for a real drone; this opens envelopes
/// in tests and in simulated drones. `Debug` prints only the public half.
pub struct DecryptionKey(StaticSecret);

impl DecryptionKey {
    pub fn from_bytes(secret: [u8; KEY_BYTES]) -> Self {
        Self(StaticSecret::from(secret))
    }

    pub fn encryption_key(&self) -> EncryptionKey {
        EncryptionKey(PublicKey::from(&self.0).to_bytes())
    }
}

impl fmt::Debug for DecryptionKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("DecryptionKey")
            .field(&self.encryption_key().to_b64url())
            .finish()
    }
}

/// A secret value and its version. `Debug` prints only the version.
pub struct Secret {
    value: Zeroizing<String>,
    version: u64,
}

impl Secret {
    pub fn value(&self) -> &str {
        &self.value
    }

    pub fn version(&self) -> u64 {
        self.version
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Secret")
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

/// What one envelope carries: at most [`MAX_SECRETS`] secrets by reference, each within the drone's
/// limits.
#[derive(Debug, Default)]
pub struct Secrets(BTreeMap<String, Secret>);

impl Secrets {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds or replaces one secret, refusing what the drone would refuse after opening.
    pub fn insert(
        &mut self,
        reference: String,
        value: Zeroizing<String>,
        version: u64,
    ) -> Result<(), SecretRefusal> {
        if let Some(refusal) = secret_refusal(&reference, &value) {
            return Err(refusal);
        }
        if self.0.len() == MAX_SECRETS && !self.0.contains_key(&reference) {
            return Err(SecretRefusal::TooMany);
        }
        self.0.insert(reference, Secret { value, version });
        Ok(())
    }

    pub fn get(&self, reference: &str) -> Option<&Secret> {
        self.0.get(reference)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &Secret)> {
        self.0
            .iter()
            .map(|(reference, secret)| (reference.as_str(), secret))
    }
}

/// Why a secret cannot be delivered. The GCS refuses it in the form, so an undeliverable password
/// never reaches a push.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretRefusal {
    RefInvalid,
    TooLong,
    ForbiddenCharacter,
    TooMany,
}

impl SecretRefusal {
    /// The refusal code the old GCS and the contract vectors use.
    pub fn code(self) -> &'static str {
        match self {
            Self::RefInvalid => "secret_ref_invalid",
            Self::TooLong => "secret_too_long",
            Self::ForbiddenCharacter => "secret_forbidden_character",
            Self::TooMany => "envelope_too_many_secrets",
        }
    }
}

impl fmt::Display for SecretRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for SecretRefusal {}

/// The drone's limits on one secret, checked in its order: the reference, then the length, then the
/// characters of the value.
pub fn secret_refusal(reference: &str, value: &str) -> Option<SecretRefusal> {
    if reference.is_empty()
        || reference.chars().count() > MAX_REF
        || reference.contains(FORBIDDEN_CHARACTERS)
    {
        return Some(SecretRefusal::RefInvalid);
    }
    if value.chars().count() > MAX_SECRET_VALUE {
        return Some(SecretRefusal::TooLong);
    }
    if value.contains(FORBIDDEN_CHARACTERS) {
        return Some(SecretRefusal::ForbiddenCharacter);
    }
    None
}

/// Lowercase hex sha256 of the scheme, the reference, and the value, one per line: two machines agree
/// on a stored secret without sending it.
pub fn secret_digest(reference: &str, value: &str) -> String {
    let mut message = Zeroizing::new(String::with_capacity(
        SECRET_DIGEST_SCHEME.len() + reference.len() + value.len() + 2,
    ));
    for (index, part) in [SECRET_DIGEST_SCHEME, reference, value].iter().enumerate() {
        if index > 0 {
            message.push('\n');
        }
        message.push_str(part);
    }
    Sha256::digest(message.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Who seals to whom, for which request and which document. The drone fills these from its own state
/// and the push it received, so an envelope opens only for that push.
#[derive(Debug, Clone, Copy)]
pub struct EnvelopeContext<'a> {
    pub device_id: &'a str,
    pub gcs_id: &'a str,
    pub request_id: &'a str,
    pub document_digest: &'a str,
}

impl EnvelopeContext<'_> {
    fn info(&self, ephemeral_public_key: &str, device_encryption_key: &str) -> String {
        [
            ENVELOPE_SCHEME,
            self.device_id,
            self.gcs_id,
            ephemeral_public_key,
            device_encryption_key,
        ]
        .join("\n")
    }

    fn aad(&self) -> String {
        [
            ENVELOPE_AAD_SCHEME,
            self.device_id,
            self.gcs_id,
            self.request_id,
            self.document_digest,
        ]
        .join("\n")
    }
}

/// The envelope as it travels in the push body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealedEnvelope {
    pub alg: String,
    pub ephemeral_public_key: String,
    pub nonce: String,
    pub ciphertext: String,
}

/// Seals `secrets` to `recipient` with a fresh ephemeral key and nonce from the operating system. The
/// ephemeral key is drawn inside the secret type that zeroizes it; it panics if the random source
/// that just gave the nonce fails.
pub fn seal(
    context: &EnvelopeContext<'_>,
    recipient: &EncryptionKey,
    secrets: &Secrets,
) -> Result<SealedEnvelope, SealError> {
    let mut nonce = [0u8; NONCE_BYTES];
    getrandom::fill(&mut nonce).map_err(|_| SealError::NoRandomness)?;
    seal_with(context, recipient, secrets, &StaticSecret::random(), nonce)
}

fn seal_with(
    context: &EnvelopeContext<'_>,
    recipient: &EncryptionKey,
    secrets: &Secrets,
    ephemeral: &StaticSecret,
    nonce: [u8; NONCE_BYTES],
) -> Result<SealedEnvelope, SealError> {
    let plaintext = plaintext(secrets)?;
    let ephemeral_public_key = b64url_encode(PublicKey::from(ephemeral).as_bytes());
    let shared = ephemeral.diffie_hellman(&PublicKey::from(recipient.0));
    if !shared.was_contributory() {
        return Err(SealError::WeakRecipientKey);
    }
    let cipher = cipher(
        shared.as_bytes(),
        &context.info(&ephemeral_public_key, &recipient.to_b64url()),
    );
    let mut buffer = Vec::with_capacity(plaintext.len() + TAG_BYTES);
    buffer.extend_from_slice(plaintext.as_bytes());
    cipher
        .encrypt_in_place(&Nonce::from(nonce), context.aad().as_bytes(), &mut buffer)
        .map_err(|_| SealError::TooLarge)?;
    Ok(SealedEnvelope {
        alg: ENVELOPE_ALG.to_owned(),
        ephemeral_public_key,
        nonce: b64url_encode(&nonce),
        ciphertext: b64url_encode(&buffer),
    })
}

fn cipher(shared: &[u8; KEY_BYTES], info: &str) -> Aes256Gcm {
    let mut key = Zeroizing::new([0u8; KEY_BYTES]);
    Hkdf::<Sha256>::new(Some(ENVELOPE_SCHEME.as_bytes()), shared)
        .expand(info.as_bytes(), key.as_mut())
        .expect("32 bytes is a valid HKDF-SHA256 output length");
    Aes256Gcm::new_from_slice(key.as_ref()).expect("an AES-256 key is 32 bytes")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SealError {
    /// The secrets serialize to more than [`MAX_PLAINTEXT_BYTES`].
    TooLarge,
    /// The recipient key is a low-order point, so the shared secret would be all zeros.
    WeakRecipientKey,
    NoRandomness,
}

impl fmt::Display for SealError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooLarge => "envelope_too_large",
            Self::WeakRecipientKey => "the drone's encryption key is a low-order point",
            Self::NoRandomness => "the operating system random source failed",
        })
    }
}

impl std::error::Error for SealError {}

/// Opens an envelope as the drone does. Every failure is the same [`EnvelopeInvalid`]: telling them
/// apart would answer questions about the key.
pub fn open(
    envelope: &SealedEnvelope,
    key: &DecryptionKey,
    context: &EnvelopeContext<'_>,
) -> Result<Secrets, EnvelopeInvalid> {
    if envelope.alg != ENVELOPE_ALG {
        return Err(EnvelopeInvalid);
    }
    let nonce = b64url_decode::<NONCE_BYTES>(&envelope.nonce).map_err(|_| EnvelopeInvalid)?;
    let ephemeral =
        b64url_decode::<KEY_BYTES>(&envelope.ephemeral_public_key).map_err(|_| EnvelopeInvalid)?;
    if envelope.ciphertext.len() > (MAX_PLAINTEXT_BYTES + TAG_BYTES).div_ceil(3) * 4 {
        return Err(EnvelopeInvalid);
    }
    let mut buffer = Zeroizing::new(
        URL_SAFE_NO_PAD
            .decode(&envelope.ciphertext)
            .map_err(|_| EnvelopeInvalid)?,
    );
    if buffer.len() > MAX_PLAINTEXT_BYTES + TAG_BYTES {
        return Err(EnvelopeInvalid);
    }
    let shared = key.0.diffie_hellman(&PublicKey::from(ephemeral));
    if !shared.was_contributory() {
        return Err(EnvelopeInvalid);
    }
    let cipher = cipher(
        shared.as_bytes(),
        &context.info(
            &envelope.ephemeral_public_key,
            &key.encryption_key().to_b64url(),
        ),
    );
    cipher
        .decrypt_in_place(&Nonce::from(nonce), context.aad().as_bytes(), &mut *buffer)
        .map_err(|_| EnvelopeInvalid)?;
    parse_plaintext(&buffer)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plaintext {
    secrets: BTreeMap<String, Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    value: String,
    #[serde(default)]
    version: u64,
}

fn parse_plaintext(plaintext: &[u8]) -> Result<Secrets, EnvelopeInvalid> {
    if plaintext.len() > MAX_PLAINTEXT_BYTES {
        return Err(EnvelopeInvalid);
    }
    let parsed: Plaintext = serde_json::from_slice(plaintext).map_err(|_| EnvelopeInvalid)?;
    if parsed.secrets.len() > MAX_SECRETS {
        return Err(EnvelopeInvalid);
    }
    let mut secrets = Secrets::new();
    for (reference, entry) in parsed.secrets {
        secrets
            .insert(reference, Zeroizing::new(entry.value), entry.version)
            .map_err(|_| EnvelopeInvalid)?;
    }
    Ok(secrets)
}

/// The envelope does not open for this drone, request, and document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnvelopeInvalid;

impl fmt::Display for EnvelopeInvalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("unsupported envelope")
    }
}

impl std::error::Error for EnvelopeInvalid {}

/// `json.dumps(payload, sort_keys=True, separators=(",", ":"), ensure_ascii=False)` of
/// `{"secrets": {ref: {"value": ..., "version": ...}}}`, written straight into a buffer that never
/// reallocates, so no stray copy of a value outlives it.
fn plaintext(secrets: &Secrets) -> Result<Zeroizing<String>, SealError> {
    let mut out = Bounded(Zeroizing::new(String::with_capacity(MAX_PLAINTEXT_BYTES)));
    out.push("{\"secrets\":{")?;
    for (index, (reference, secret)) in secrets.iter().enumerate() {
        if index > 0 {
            out.push(",")?;
        }
        out.json_string(reference)?;
        out.push(":{\"value\":")?;
        out.json_string(secret.value())?;
        out.push(",\"version\":")?;
        out.push(&secret.version.to_string())?;
        out.push("}")?;
    }
    out.push("}}")?;
    Ok(out.0)
}

struct Bounded(Zeroizing<String>);

impl Bounded {
    fn push(&mut self, text: &str) -> Result<(), SealError> {
        if self.0.len() + text.len() > MAX_PLAINTEXT_BYTES {
            return Err(SealError::TooLarge);
        }
        self.0.push_str(text);
        Ok(())
    }

    /// Python's `json` escapes with `ensure_ascii=False`: quote, backslash, and the C0 controls only.
    fn json_string(&mut self, text: &str) -> Result<(), SealError> {
        self.push("\"")?;
        let mut rest = text;
        while let Some(at) = rest.find(|c: char| c == '"' || c == '\\' || c < ' ') {
            self.push(&rest[..at])?;
            let c = rest[at..].chars().next().expect("found at a char boundary");
            let short = match c {
                '"' => Some("\\\""),
                '\\' => Some("\\\\"),
                '\n' => Some("\\n"),
                '\r' => Some("\\r"),
                '\t' => Some("\\t"),
                '\u{8}' => Some("\\b"),
                '\u{c}' => Some("\\f"),
                _ => None,
            };
            match short {
                Some(escape) => self.push(escape)?,
                None => self.push(&format!("\\u{:04x}", u32::from(c)))?,
            }
            rest = &rest[at + c.len_utf8()..];
        }
        self.push(rest)?;
        self.push("\"")
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::{Value, json};

    use super::*;

    fn contract() -> Value {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../simi-wire/vectors/contract-vectors.json");
        serde_json::from_slice(&std::fs::read(path).expect("contract-vectors.json")).expect("json")
    }

    fn text<'a>(value: &'a Value, pointer: &str) -> &'a str {
        value
            .pointer(pointer)
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("{pointer} is not a string"))
    }

    fn hex<const N: usize>(text: &str) -> [u8; N] {
        let bytes: Vec<u8> = (0..text.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hex"))
            .collect();
        bytes.try_into().expect("length")
    }

    fn hex_of(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    struct Vector {
        contract: Value,
    }

    impl Vector {
        fn new() -> Self {
            Self {
                contract: contract(),
            }
        }

        fn context(&self) -> EnvelopeContext<'_> {
            EnvelopeContext {
                device_id: text(&self.contract, "/identities/device_id"),
                gcs_id: text(&self.contract, "/identities/gcs_id"),
                request_id: text(&self.contract, "/envelope/request_id"),
                document_digest: text(&self.contract, "/envelope/document_digest"),
            }
        }

        fn device(&self) -> DecryptionKey {
            DecryptionKey::from_bytes(hex(text(&self.contract, "/seeds/device_x25519")))
        }

        fn secrets(&self) -> Secrets {
            let mut secrets = Secrets::new();
            secrets
                .insert(
                    text(&self.contract, "/envelope/secret/ref").to_owned(),
                    Zeroizing::new(text(&self.contract, "/envelope/secret/value").to_owned()),
                    self.contract["envelope"]["secret"]["version"]
                        .as_u64()
                        .expect("version"),
                )
                .expect("the vector secret is deliverable");
            secrets
        }

        fn sealed(&self) -> SealedEnvelope {
            serde_json::from_value(self.contract["envelope"]["sealed"].clone()).expect("sealed")
        }
    }

    #[test]
    fn envelope_vectors() {
        let vector = Vector::new();
        let v = &vector.contract;
        let context = vector.context();
        let device = vector.device();
        let ephemeral = StaticSecret::from(hex::<32>(text(v, "/seeds/ephemeral_x25519")));
        let ephemeral_public_key = b64url_encode(PublicKey::from(&ephemeral).as_bytes());

        assert_eq!(
            device.encryption_key().to_b64url(),
            text(v, "/identities/device_x25519_public_key")
        );
        assert_eq!(
            ephemeral_public_key,
            text(v, "/identities/ephemeral_public_key")
        );
        assert_eq!(
            context.info(&ephemeral_public_key, &device.encryption_key().to_b64url()),
            text(v, "/envelope/hkdf_info")
        );
        assert_eq!(context.aad(), text(v, "/envelope/aad"));

        let shared = ephemeral.diffie_hellman(&PublicKey::from(device.encryption_key().0));
        let mut key = [0u8; 32];
        Hkdf::<Sha256>::new(Some(ENVELOPE_SCHEME.as_bytes()), shared.as_bytes())
            .expand(text(v, "/envelope/hkdf_info").as_bytes(), &mut key)
            .expect("expand");
        assert_eq!(hex_of(&key), text(v, "/envelope/key_hex"));

        let secrets = vector.secrets();
        assert_eq!(
            plaintext(&secrets).expect("fits").as_str(),
            text(v, "/envelope/plaintext")
        );

        let sealed = seal_with(
            &context,
            &device.encryption_key(),
            &secrets,
            &ephemeral,
            hex(text(v, "/seeds/envelope_nonce")),
        )
        .expect("seals");
        assert_eq!(sealed, vector.sealed());
        assert_eq!(
            serde_json::to_value(&sealed).expect("json"),
            v["envelope"]["sealed"]
        );

        let opened = open(&vector.sealed(), &device, &context).expect("the drone's envelope opens");
        let secret = opened
            .get(text(v, "/envelope/secret/ref"))
            .expect("the vector secret");
        assert_eq!(secret.value(), text(v, "/envelope/secret/value"));
        assert_eq!(secret.version(), 3);
        assert_eq!(opened.len(), 1);

        assert_eq!(
            secret_digest(
                text(v, "/envelope/secret/ref"),
                text(v, "/envelope/secret/value")
            ),
            text(v, "/envelope/secret/installed_digest")
        );
    }

    #[test]
    fn secret_limit_vectors() {
        let contract = contract();
        let limits = &contract["secrets"];
        assert_eq!(limits["max_secrets"], json!(MAX_SECRETS));
        assert_eq!(limits["max_ref"], json!(MAX_REF));
        assert_eq!(limits["max_secret_value"], json!(MAX_SECRET_VALUE));
        assert_eq!(limits["max_plaintext_bytes"], json!(MAX_PLAINTEXT_BYTES));
        assert_eq!(
            limits["forbidden_characters"],
            json!(FORBIDDEN_CHARACTERS.map(String::from))
        );
        let cases = limits["cases"].as_array().expect("cases");
        assert_eq!(cases.len(), 12);
        for case in cases {
            let refusal = secret_refusal(text(case, "/ref"), text(case, "/value"));
            assert_eq!(
                refusal.map(SecretRefusal::code),
                case["refusal"].as_str(),
                "{}",
                text(case, "/why")
            );
        }
    }

    #[test]
    fn sealed_envelopes_open_only_for_their_request_and_document() {
        let vector = Vector::new();
        let device = vector.device();
        let context = vector.context();
        let sealed = seal(&context, &device.encryption_key(), &vector.secrets()).expect("seals");
        assert_eq!(open(&sealed, &device, &context).expect("opens").len(), 1);

        let replayed = EnvelopeContext {
            request_id: "req-0000000002",
            ..context
        };
        assert_eq!(
            open(&sealed, &device, &replayed).unwrap_err(),
            EnvelopeInvalid
        );
        let other_document = EnvelopeContext {
            document_digest: "00",
            ..context
        };
        assert_eq!(
            open(&sealed, &device, &other_document).unwrap_err(),
            EnvelopeInvalid
        );
        let other_device = DecryptionKey::from_bytes([9; 32]);
        assert_eq!(
            open(&sealed, &other_device, &context).unwrap_err(),
            EnvelopeInvalid
        );

        let mut downgraded = sealed.clone();
        downgraded.alg = "x25519-hkdf-sha256-aes128gcm".to_owned();
        assert_eq!(
            open(&downgraded, &device, &context).unwrap_err(),
            EnvelopeInvalid
        );

        let mut flipped = URL_SAFE_NO_PAD.decode(&sealed.ciphertext).expect("b64");
        flipped[0] ^= 1;
        let tampered = SealedEnvelope {
            ciphertext: b64url_encode(&flipped),
            ..sealed
        };
        assert_eq!(
            open(&tampered, &device, &context).unwrap_err(),
            EnvelopeInvalid
        );
    }

    #[test]
    fn every_seal_draws_a_fresh_nonce_and_ephemeral_key() {
        let vector = Vector::new();
        let recipient = vector.device().encryption_key();
        let secrets = vector.secrets();
        let first = seal(&vector.context(), &recipient, &secrets).expect("seals");
        let second = seal(&vector.context(), &recipient, &secrets).expect("seals");
        assert_ne!(first.nonce, second.nonce, "nonce reused");
        assert_ne!(
            first.ephemeral_public_key, second.ephemeral_public_key,
            "ephemeral key reused"
        );
    }

    /// Whoever picks a low-order ephemeral key knows the all-zero shared secret and could seal
    /// anything to any drone.
    #[test]
    fn a_low_order_ephemeral_key_does_not_open() {
        let vector = Vector::new();
        let device = vector.device();
        let context = vector.context();
        let ephemeral_public_key = b64url_encode(&[0; KEY_BYTES]);
        let cipher = cipher(
            &[0; KEY_BYTES],
            &context.info(&ephemeral_public_key, &device.encryption_key().to_b64url()),
        );
        let mut buffer = br#"{"secrets":{"secret://x":{"value":"forged","version":1}}}"#.to_vec();
        cipher
            .encrypt_in_place(
                &Nonce::from([0; NONCE_BYTES]),
                context.aad().as_bytes(),
                &mut buffer,
            )
            .expect("seals");
        let forged = SealedEnvelope {
            alg: ENVELOPE_ALG.to_owned(),
            ephemeral_public_key,
            nonce: b64url_encode(&[0; NONCE_BYTES]),
            ciphertext: b64url_encode(&buffer),
        };
        assert_eq!(
            open(&forged, &device, &context).unwrap_err(),
            EnvelopeInvalid
        );
    }

    #[test]
    fn low_order_recipient_key_is_refused() {
        let vector = Vector::new();
        let zero = EncryptionKey([0; 32]);
        assert_eq!(
            seal(&vector.context(), &zero, &vector.secrets()).unwrap_err(),
            SealError::WeakRecipientKey
        );
    }

    #[test]
    fn secrets_past_the_limits_are_refused_before_sealing() {
        let mut secrets = Secrets::new();
        for index in 0..MAX_SECRETS {
            secrets
                .insert(format!("secret://{index}"), Zeroizing::new("v".into()), 0)
                .expect("within the count");
        }
        assert_eq!(
            secrets.insert("secret://one-more".into(), Zeroizing::new("v".into()), 0),
            Err(SecretRefusal::TooMany)
        );
        secrets
            .insert("secret://0".into(), Zeroizing::new("replaced".into()), 1)
            .expect("replacing keeps the count");

        let mut large = Secrets::new();
        for index in 0..MAX_SECRETS {
            large
                .insert(
                    format!("secret://{index}"),
                    Zeroizing::new("\u{1}".repeat(MAX_SECRET_VALUE)),
                    0,
                )
                .expect("each value is within its limit");
        }
        let vector = Vector::new();
        let device = vector.device();
        assert_eq!(
            seal(&vector.context(), &device.encryption_key(), &large).unwrap_err(),
            SealError::TooLarge
        );
    }

    #[test]
    fn plaintext_escapes_as_python_json() {
        let tricky: String = (0u8..0x20)
            .map(char::from)
            .filter(|c| !FORBIDDEN_CHARACTERS.contains(c))
            .chain("\"\\/\u{7f}\u{2028}비".chars())
            .collect();
        let mut secrets = Secrets::new();
        secrets
            .insert("secret://é\"".into(), Zeroizing::new(tricky.clone()), 7)
            .expect("deliverable");
        let expected = simi_wire::to_canonical(
            &json!({"secrets": {"secret://é\"": {"value": tricky, "version": 7}}}),
        )
        .expect("canonical");
        assert_eq!(plaintext(&secrets).expect("fits").as_str(), expected);
    }

    #[test]
    fn plaintext_shape_is_strict() {
        for (why, document) in [
            ("extra top-level key", r#"{"secrets":{},"x":1}"#),
            (
                "extra entry key",
                r#"{"secrets":{"r":{"value":"v","extra":1}}}"#,
            ),
            (
                "boolean version",
                r#"{"secrets":{"r":{"value":"v","version":true}}}"#,
            ),
            (
                "negative version",
                r#"{"secrets":{"r":{"value":"v","version":-1}}}"#,
            ),
            (
                "float version",
                r#"{"secrets":{"r":{"value":"v","version":1.0}}}"#,
            ),
            ("newline in value", r#"{"secrets":{"r":{"value":"a\nb"}}}"#),
            ("empty ref", r#"{"secrets":{"":{"value":"v"}}}"#),
            ("no secrets", r#"{}"#),
        ] {
            assert!(parse_plaintext(document.as_bytes()).is_err(), "{why}");
        }
        let defaulted = parse_plaintext(br#"{"secrets":{"r":{"value":"v"}}}"#).expect("parses");
        assert_eq!(defaulted.get("r").expect("r").version(), 0);
    }

    #[test]
    fn debug_never_prints_secret_values() {
        let vector = Vector::new();
        let printed = format!("{:?} {:?}", vector.secrets(), vector.device());
        assert!(!printed.contains("caster-pass"), "{printed}");
        assert!(!printed.contains("BgYGBgYG"), "{printed}");
    }
}
