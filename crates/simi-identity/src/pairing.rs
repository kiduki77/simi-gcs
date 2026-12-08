//! Pairing with a drone from the code its operator reads off it (`dxsky_common/pairing_code.py`,
//! `dxsky_agent/pairing.py`, `backend/platform/gcs_identity.py`).
//!
//! `sudo dxsky pair` on the drone shows a 10-character Crockford base32 code and publishes a salt. Both
//! sides stretch the code with scrypt into a key that MACs the GCS's claim and the drone's
//! acknowledgement, so each side proves it saw the same code. The GCS also signs the claim with its
//! identity key, and the drone signs the acknowledgement and its X25519 encryption key with its own.

use std::fmt;

use ed25519_dalek::{Signature, VerifyingKey};
use hmac::{Hmac, KeyInit as _, Mac as _};
use sha2::Sha256;
use simi_wire::signing::{
    B64Error, DeviceKey, KEY_BYTES, Nonce, SIGNATURE_BYTES, b64url_decode, b64url_encode,
};
use zeroize::{Zeroize as _, Zeroizing};

use crate::envelope::EncryptionKey;
use crate::key::GcsIdentity;

pub const PAIR_PROOF_SCHEME: &str = "dxsky-pair-v1";
pub const PAIR_ACK_V2_SCHEME: &str = "dxsky-pair-ack-v2";
pub const PAIR_POP_SCHEME: &str = "dxsky-pair-pop-v1";
pub const ENCRYPTION_KEY_SCHEME: &str = "dxsky-enc-key-v1";

pub const CODE_LENGTH: usize = 10;
pub const SALT_BYTES: usize = 16;
/// scrypt N = 2^15, r = 8, p = 1: about 32 MiB. Any difference from the drone fails every pairing.
pub const SCRYPT_LOG_N: u8 = 15;
pub const SCRYPT_R: u32 = 8;
pub const SCRYPT_P: u32 = 1;
const PAIRING_KEY_BYTES: usize = 32;
const MAC_BYTES: usize = 32;

/// No I, L, O, or U, so a code read aloud never becomes another valid code.
const CODE_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// Hyphens as phones, word processors, and chat apps rewrite them.
const SEPARATOR_DASHES: [char; 8] = [
    '-', '\u{2010}', '\u{2011}', '\u{2012}', '\u{2013}', '\u{2014}', '\u{2015}', '\u{2212}',
];

/// A pairing code in its one normalized spelling. `Debug` does not print it.
pub struct PairingCode([u8; CODE_LENGTH]);

impl PairingCode {
    /// Normalizes what the operator typed exactly as the drone does: drop whitespace and dashes, refuse
    /// anything non-ASCII, uppercase, read O as 0 and I and L as 1, then require 10 alphabet
    /// characters. Rejecting here means scrypt never runs on input that cannot be a code.
    pub fn parse(text: &str) -> Result<Self, InvalidPairingCode> {
        let mut code = [0u8; CODE_LENGTH];
        let mut length = 0;
        for c in text
            .chars()
            .filter(|&c| !is_python_space(c) && !SEPARATOR_DASHES.contains(&c))
        {
            // Refused before uppercasing: "ß".upper() is "SS", two valid characters.
            if !c.is_ascii() {
                code.zeroize();
                return Err(InvalidPairingCode);
            }
            let folded = match c.to_ascii_uppercase() {
                'O' => '0',
                'I' | 'L' => '1',
                other => other,
            };
            if length == CODE_LENGTH || !CODE_ALPHABET.contains(&(folded as u8)) {
                code.zeroize();
                return Err(InvalidPairingCode);
            }
            code[length] = folded as u8;
            length += 1;
        }
        if length == CODE_LENGTH {
            Ok(Self(code))
        } else {
            code.zeroize();
            Err(InvalidPairingCode)
        }
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).expect("the code alphabet is ASCII")
    }
}

impl Drop for PairingCode {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl fmt::Debug for PairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PairingCode(..)")
    }
}

/// Python's `str.isspace`: Unicode `White_Space` plus the four ASCII information separators.
fn is_python_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidPairingCode;

impl fmt::Display for InvalidPairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "a pairing code is {CODE_LENGTH} characters of Crockford base32"
        )
    }
}

impl std::error::Error for InvalidPairingCode {}

/// The salt the drone's open pairing offer publishes (`pairing_salt` in `GET /api/v1/identity`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairingSalt([u8; SALT_BYTES]);

impl PairingSalt {
    pub fn parse(text: &str) -> Result<Self, B64Error> {
        b64url_decode::<SALT_BYTES>(text).map(Self)
    }
}

/// The key scrypt stretches from the code. `Debug` does not print it.
pub struct PairingKey(Zeroizing<[u8; PAIRING_KEY_BYTES]>);

impl PairingKey {
    /// Runs scrypt, about 100 ms and 32 MiB. Call it off the async runtime.
    pub fn derive(code: &PairingCode, salt: &PairingSalt) -> Self {
        let params = scrypt::Params::new(SCRYPT_LOG_N, SCRYPT_R, SCRYPT_P)
            .expect("the drone's scrypt parameters are valid");
        let mut key = Zeroizing::new([0u8; PAIRING_KEY_BYTES]);
        scrypt::scrypt(code.as_str().as_bytes(), &salt.0, &params, key.as_mut())
            .expect("32 bytes is a valid scrypt output length");
        Self(key)
    }

    fn mac(&self, message: &[u8]) -> Hmac<Sha256> {
        let mut mac = Hmac::<Sha256>::new_from_slice(self.0.as_ref())
            .expect("HMAC takes a key of any length");
        mac.update(message);
        mac
    }

    fn mac_hex(&self, message: &[u8]) -> String {
        hex(&self.mac(message).finalize().into_bytes())
    }
}

impl fmt::Debug for PairingKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PairingKey(..)")
    }
}

/// The body of `POST /api/v1/pairing/claim`, less its `schema_version`. `Debug` prints neither proof.
#[derive(Clone)]
pub struct Claim {
    pub device_id: String,
    pub gcs_id: String,
    pub gcs_public_key: String,
    pub nonce: Nonce,
    pub timestamp: i64,
    /// The GCS's signature proving it holds the private half of `gcs_public_key`.
    pub gcs_pop: String,
    /// HMAC under the pairing key, proving the GCS saw the code.
    pub proof: String,
    /// The key first contact saw. The acknowledgement must carry this key and no other.
    device: DeviceKey,
}

impl Claim {
    /// A claim to `device`, the key the drone proved at first contact
    /// ([`crate::first_contact::DeviceIdentity::device`]).
    pub fn new(
        identity: &GcsIdentity,
        key: &PairingKey,
        device: &DeviceKey,
        nonce: Nonce,
        timestamp: i64,
    ) -> Self {
        let device_id = device.device_id();
        let pop = pop_message(device_id, identity.gcs_id(), nonce.as_str(), timestamp);
        let proof = proof_message(
            identity.gcs_id(),
            identity.public_key(),
            nonce.as_str(),
            timestamp,
            device_id,
        );
        Self {
            device_id: device_id.to_owned(),
            gcs_id: identity.gcs_id().to_owned(),
            gcs_public_key: identity.public_key().to_owned(),
            gcs_pop: b64url_encode(&identity.sign(pop.as_bytes()).to_bytes()),
            proof: key.mac_hex(proof.as_bytes()),
            nonce,
            timestamp,
            device: device.clone(),
        }
    }

    /// Checks the drone's answer to this claim: it carries the key first contact saw and that key's
    /// device id, the acknowledgement MAC proves it saw the same code, and its signatures cover the
    /// acknowledgement and its encryption key. A relay that answered first contact with one key and
    /// passes on another drone's acknowledgement fails here. Nothing from the answer may be stored
    /// unless this returns `Ok`.
    pub fn verify_ack(
        &self,
        key: &PairingKey,
        ack: &ClaimAck<'_>,
    ) -> Result<PairedDevice, AckRejected> {
        let raw = b64url_decode::<KEY_BYTES>(ack.device_public_key)
            .map_err(|_| AckRejected::DeviceKey)?;
        let device = DeviceKey::from_bytes(&raw).map_err(|_| AckRejected::DeviceKey)?;
        let verifying = VerifyingKey::from_bytes(&raw).map_err(|_| AckRejected::DeviceKey)?;
        if device != self.device {
            return Err(AckRejected::OtherDevice);
        }
        if ack.device_id != self.device_id {
            return Err(AckRejected::DeviceIdMismatch);
        }
        let encryption_key = EncryptionKey::parse(ack.encryption_key)
            .ok()
            .filter(|key| !key.is_low_order())
            .ok_or(AckRejected::EncryptionKey)?;

        let message = ack_v2_message(
            &self.gcs_id,
            &self.gcs_public_key,
            self.nonce.as_str(),
            ack.device_id,
            ack.device_public_key,
            ack.encryption_key,
            ack.encryption_key_epoch,
        );
        let mac = parse_mac(ack.ack_mac).ok_or(AckRejected::AckMac)?;
        key.mac(message.as_bytes())
            .verify_slice(&mac)
            .map_err(|_| AckRejected::AckMac)?;
        if !verifies(&verifying, &message, ack.signature) {
            return Err(AckRejected::Signature);
        }
        let announcement =
            encryption_key_message(ack.device_id, ack.encryption_key_epoch, ack.encryption_key);
        if !verifies(&verifying, &announcement, ack.encryption_key_signature) {
            return Err(AckRejected::EncryptionKeySignature);
        }
        Ok(PairedDevice {
            device,
            encryption_key,
            encryption_key_epoch: ack.encryption_key_epoch,
        })
    }
}

impl fmt::Debug for Claim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Claim")
            .field("device_id", &self.device_id)
            .field("gcs_id", &self.gcs_id)
            .field("gcs_public_key", &self.gcs_public_key)
            .field("nonce", &self.nonce)
            .field("timestamp", &self.timestamp)
            .finish_non_exhaustive()
    }
}

/// The fields of the drone's claim response that the acknowledgement covers.
#[derive(Debug, Clone, Copy)]
pub struct ClaimAck<'a> {
    pub device_id: &'a str,
    pub device_public_key: &'a str,
    pub ack_mac: &'a str,
    pub signature: &'a str,
    pub encryption_key: &'a str,
    pub encryption_key_epoch: u64,
    pub encryption_key_signature: &'a str,
}

/// A drone whose acknowledgement checked out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedDevice {
    pub device: DeviceKey,
    pub encryption_key: EncryptionKey,
    pub encryption_key_epoch: u64,
}

/// Which check the acknowledgement failed. For logs only: showing it to the operator tells an attacker
/// which part to forge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckRejected {
    DeviceKey,
    OtherDevice,
    DeviceIdMismatch,
    EncryptionKey,
    AckMac,
    Signature,
    EncryptionKeySignature,
}

impl fmt::Display for AckRejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::DeviceKey => "the device public key is not an Ed25519 key",
            Self::OtherDevice => "the device public key is not the key first contact saw",
            Self::DeviceIdMismatch => "the device id does not match the device public key",
            Self::EncryptionKey => {
                "the device encryption key is not an X25519 key or is a low-order point"
            }
            Self::AckMac => "the pairing code proof from the device did not match",
            Self::Signature => "the device signature did not verify",
            Self::EncryptionKeySignature => "the device encryption key signature did not verify",
        })
    }
}

impl std::error::Error for AckRejected {}

fn verifies(key: &VerifyingKey, message: &str, signature: &str) -> bool {
    b64url_decode::<SIGNATURE_BYTES>(signature).is_ok_and(|raw| {
        key.verify_strict(message.as_bytes(), &Signature::from_bytes(&raw))
            .is_ok()
    })
}

/// 64 lowercase hex digits, the only spelling `hmac.hexdigest()` writes.
fn parse_mac(text: &str) -> Option<[u8; MAC_BYTES]> {
    let digits = text.as_bytes();
    if digits.len() != MAC_BYTES * 2 {
        return None;
    }
    let nibble = |digit: u8| match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        _ => None,
    };
    let mut mac = [0u8; MAC_BYTES];
    for (byte, &[high, low]) in mac.iter_mut().zip(digits.as_chunks::<2>().0) {
        *byte = nibble(high)? << 4 | nibble(low)?;
    }
    Some(mac)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn pop_message(device_id: &str, gcs_id: &str, nonce: &str, timestamp: i64) -> String {
    [
        PAIR_POP_SCHEME,
        device_id,
        gcs_id,
        nonce,
        &timestamp.to_string(),
    ]
    .join("\n")
}

fn proof_message(
    gcs_id: &str,
    gcs_public_key: &str,
    nonce: &str,
    timestamp: i64,
    device_id: &str,
) -> String {
    [
        PAIR_PROOF_SCHEME,
        gcs_id,
        gcs_public_key,
        nonce,
        &timestamp.to_string(),
        device_id,
    ]
    .join("\n")
}

fn ack_v2_message(
    gcs_id: &str,
    gcs_public_key: &str,
    nonce: &str,
    device_id: &str,
    device_public_key: &str,
    encryption_key: &str,
    encryption_key_epoch: u64,
) -> String {
    [
        PAIR_ACK_V2_SCHEME,
        gcs_id,
        gcs_public_key,
        nonce,
        device_id,
        device_public_key,
        encryption_key,
        &encryption_key_epoch.to_string(),
    ]
    .join("\n")
}

fn encryption_key_message(device_id: &str, epoch: u64, encryption_key: &str) -> String {
    [
        ENCRYPTION_KEY_SCHEME,
        device_id,
        &epoch.to_string(),
        encryption_key,
    ]
    .join("\n")
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use ed25519_dalek::{Signer as _, SigningKey};
    use serde_json::Value;
    use simi_wire::signing::device_id_for;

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

    fn gcs_identity(contract: &Value) -> GcsIdentity {
        let seed = text(contract, "/seeds/gcs_ed25519");
        let raw: Vec<u8> = (0..seed.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&seed[at..at + 2], 16).expect("hex"))
            .collect();
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("gcs-identity.key");
        std::fs::write(&path, format!("{}\n", b64url_encode(&raw))).expect("write");
        GcsIdentity::load_or_create(&path).expect("loads").0
    }

    struct Fixture {
        contract: Value,
        identity: GcsIdentity,
        key: PairingKey,
        claim: Claim,
    }

    impl Fixture {
        fn new() -> Self {
            let contract = contract();
            let identity = gcs_identity(&contract);
            let pairing = &contract["pairing"];
            let code = PairingCode::parse(text(pairing, "/code")).expect("vector code");
            let salt_hex = text(pairing, "/salt_hex");
            let salt: Vec<u8> = (0..salt_hex.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(&salt_hex[at..at + 2], 16).expect("hex"))
                .collect();
            let key = PairingKey::derive(&code, &PairingSalt(salt.try_into().expect("16 bytes")));
            let device = DeviceKey::parse(text(&contract, "/identities/device_public_key"))
                .expect("vector device key");
            let claim = Claim::new(
                &identity,
                &key,
                &device,
                Nonce::parse(text(pairing, "/nonce")).expect("nonce"),
                pairing["timestamp"].as_i64().expect("timestamp"),
            );
            Self {
                contract,
                identity,
                key,
                claim,
            }
        }

        fn ack(&self) -> ClaimAck<'_> {
            let v = &self.contract;
            ClaimAck {
                device_id: text(v, "/identities/device_id"),
                device_public_key: text(v, "/identities/device_public_key"),
                ack_mac: "",
                signature: text(v, "/pairing/ack_v2_signature"),
                encryption_key: text(v, "/identities/device_x25519_public_key"),
                encryption_key_epoch: v["identities"]["encryption_key_epoch"]
                    .as_u64()
                    .expect("epoch"),
                encryption_key_signature: text(v, "/pairing/encryption_key_signature"),
            }
        }
    }

    /// A drone this test holds the key of, answering a claim made to it.
    struct Drone {
        key: SigningKey,
        public_key: String,
        device_id: String,
        device: DeviceKey,
    }

    impl Drone {
        fn new(seed: u8) -> Self {
            let key = SigningKey::from_bytes(&[seed; KEY_BYTES]);
            let raw = key.verifying_key().to_bytes();
            Self {
                public_key: b64url_encode(&raw),
                device_id: device_id_for(&raw),
                device: DeviceKey::from_bytes(&raw).expect("key"),
                key,
            }
        }
    }

    /// The MAC and both signatures of an honest answer, held so a `ClaimAck` can borrow them.
    struct Answer {
        device_id: String,
        device_public_key: String,
        encryption_key: String,
        epoch: u64,
        mac: String,
        signature: String,
        encryption_key_signature: String,
    }

    impl Answer {
        fn new(claim: &Claim, key: &PairingKey, drone: &Drone, encryption_key: &str) -> Self {
            let epoch = 1_757_600_123;
            let message = ack_v2_message(
                &claim.gcs_id,
                &claim.gcs_public_key,
                claim.nonce.as_str(),
                &drone.device_id,
                &drone.public_key,
                encryption_key,
                epoch,
            );
            let announcement = encryption_key_message(&drone.device_id, epoch, encryption_key);
            let sign = |text: &str| b64url_encode(&drone.key.sign(text.as_bytes()).to_bytes());
            Self {
                device_id: drone.device_id.clone(),
                device_public_key: drone.public_key.clone(),
                encryption_key: encryption_key.to_owned(),
                epoch,
                mac: key.mac_hex(message.as_bytes()),
                signature: sign(&message),
                encryption_key_signature: sign(&announcement),
            }
        }

        fn ack(&self) -> ClaimAck<'_> {
            ClaimAck {
                device_id: &self.device_id,
                device_public_key: &self.device_public_key,
                ack_mac: &self.mac,
                signature: &self.signature,
                encryption_key: &self.encryption_key,
                encryption_key_epoch: self.epoch,
                encryption_key_signature: &self.encryption_key_signature,
            }
        }
    }

    const ENCRYPTION_KEY: &str = "9bLW5g-Ud-MQwpgtqqbJE2wQihd3xZR-RI-jfWgXRVc";

    fn claim_to(fixture: &Fixture, device: &DeviceKey) -> Claim {
        Claim::new(
            &fixture.identity,
            &fixture.key,
            device,
            Nonce::generate(),
            1_757_600_100,
        )
    }

    fn ack_v1_message(fixture: &Fixture) -> String {
        let v = &fixture.contract;
        [
            "dxsky-pair-ack-v1",
            fixture.identity.gcs_id(),
            fixture.identity.public_key(),
            fixture.claim.nonce.as_str(),
            text(v, "/identities/device_id"),
            text(v, "/identities/device_public_key"),
        ]
        .join("\n")
    }

    #[test]
    fn pairing_vectors() {
        let fixture = Fixture::new();
        let v = &fixture.contract;
        let pairing = &v["pairing"];
        let claim = &fixture.claim;

        assert_eq!(v["constants"]["pairing_code_length"], CODE_LENGTH);
        assert_eq!(text(v, "/schemes/pair_proof"), PAIR_PROOF_SCHEME);
        assert_eq!(text(v, "/schemes/pair_ack_v2"), PAIR_ACK_V2_SCHEME);
        assert_eq!(text(v, "/schemes/pair_pop"), PAIR_POP_SCHEME);
        assert_eq!(text(v, "/schemes/encryption_key"), ENCRYPTION_KEY_SCHEME);
        assert_eq!(
            pairing["scrypt"],
            serde_json::json!({"n": 1 << SCRYPT_LOG_N, "r": SCRYPT_R, "p": SCRYPT_P, "length": PAIRING_KEY_BYTES})
        );

        assert_eq!(
            PairingCode::parse(text(pairing, "/code"))
                .expect("code")
                .as_str(),
            text(pairing, "/normalized")
        );
        assert_eq!(hex(fixture.key.0.as_ref()), text(pairing, "/key_hex"));

        assert_eq!(claim.gcs_id, text(v, "/identities/gcs_id"));
        assert_eq!(claim.gcs_public_key, text(v, "/identities/gcs_public_key"));
        assert_eq!(
            proof_message(
                &claim.gcs_id,
                &claim.gcs_public_key,
                claim.nonce.as_str(),
                claim.timestamp,
                &claim.device_id
            ),
            text(pairing, "/proof_message")
        );
        assert_eq!(claim.proof, text(pairing, "/proof_hex"));
        assert_eq!(
            pop_message(
                &claim.device_id,
                &claim.gcs_id,
                claim.nonce.as_str(),
                claim.timestamp
            ),
            text(pairing, "/pop_message")
        );
        assert_eq!(claim.gcs_pop, text(pairing, "/pop_signature"));

        assert_eq!(ack_v1_message(&fixture), text(pairing, "/ack_message"));
        assert_eq!(
            fixture.key.mac_hex(ack_v1_message(&fixture).as_bytes()),
            text(pairing, "/ack_mac_hex")
        );

        let ack = fixture.ack();
        let ack_v2 = ack_v2_message(
            &claim.gcs_id,
            &claim.gcs_public_key,
            claim.nonce.as_str(),
            ack.device_id,
            ack.device_public_key,
            ack.encryption_key,
            ack.encryption_key_epoch,
        );
        assert_eq!(ack_v2, text(pairing, "/ack_v2_message"));
        assert_eq!(
            encryption_key_message(ack.device_id, ack.encryption_key_epoch, ack.encryption_key),
            text(pairing, "/encryption_key_message")
        );
        let ack_mac = fixture.key.mac_hex(ack_v2.as_bytes());
        let paired = claim
            .verify_ack(
                &fixture.key,
                &ClaimAck {
                    ack_mac: &ack_mac,
                    ..ack
                },
            )
            .expect("the vector acknowledgement verifies");
        assert_eq!(paired.device.device_id(), text(v, "/identities/device_id"));
        assert_eq!(
            paired.encryption_key.to_b64url(),
            text(v, "/identities/device_x25519_public_key")
        );
        assert_eq!(paired.encryption_key_epoch, 1_757_600_000);

        let cases = pairing["normalize_cases"].as_array().expect("cases");
        assert_eq!(cases.len(), 16);
        for case in cases {
            let written = text(case, "/written");
            assert_eq!(
                PairingCode::parse(written)
                    .ok()
                    .as_ref()
                    .map(PairingCode::as_str),
                case["normalized"].as_str(),
                "{written:?}"
            );
        }
    }

    #[test]
    fn a_forged_acknowledgement_is_rejected() {
        let fixture = Fixture::new();
        let claim = &fixture.claim;
        let good = fixture.ack();
        let message = ack_v2_message(
            &claim.gcs_id,
            &claim.gcs_public_key,
            claim.nonce.as_str(),
            good.device_id,
            good.device_public_key,
            good.encryption_key,
            good.encryption_key_epoch,
        );
        let mac = fixture.key.mac_hex(message.as_bytes());
        let good = ClaimAck {
            ack_mac: &mac,
            ..good
        };
        claim.verify_ack(&fixture.key, &good).expect("baseline");

        let upper = mac.to_uppercase();
        let other_key = PairingKey(Zeroizing::new([1; PAIRING_KEY_BYTES]));
        let swapped_key = "UKYUCbHd0DJemxa3AOcZ6XcsBwALG9d4bpB8ZT0gSV0";
        let other_device = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE";
        for (why, ack, key, expected) in [
            (
                "a code the drone did not show",
                good,
                &other_key,
                AckRejected::AckMac,
            ),
            (
                "an uppercase MAC",
                ClaimAck {
                    ack_mac: &upper,
                    ..good
                },
                &fixture.key,
                AckRejected::AckMac,
            ),
            (
                "an encryption key swapped in transit",
                ClaimAck {
                    encryption_key: swapped_key,
                    ..good
                },
                &fixture.key,
                AckRejected::AckMac,
            ),
            (
                "an epoch rolled back",
                ClaimAck {
                    encryption_key_epoch: 1,
                    ..good
                },
                &fixture.key,
                AckRejected::AckMac,
            ),
            (
                "another device's key",
                ClaimAck {
                    device_public_key: other_device,
                    ..good
                },
                &fixture.key,
                AckRejected::OtherDevice,
            ),
            (
                "another device's id",
                ClaimAck {
                    device_id: "dx-0000000000000000",
                    ..good
                },
                &fixture.key,
                AckRejected::DeviceIdMismatch,
            ),
            (
                "a signature over something else",
                ClaimAck {
                    signature: good.encryption_key_signature,
                    ..good
                },
                &fixture.key,
                AckRejected::Signature,
            ),
            (
                "an encryption key signature over something else",
                ClaimAck {
                    encryption_key_signature: good.signature,
                    ..good
                },
                &fixture.key,
                AckRejected::EncryptionKeySignature,
            ),
            (
                "an empty encryption key",
                ClaimAck {
                    encryption_key: "",
                    ..good
                },
                &fixture.key,
                AckRejected::EncryptionKey,
            ),
        ] {
            assert_eq!(claim.verify_ack(key, &ack), Err(expected), "{why}");
        }
    }

    /// A relay that answered first contact as `target` and passes on `other`'s acknowledgement, MAC
    /// and signatures all valid, is caught by the key first contact saw.
    #[test]
    fn an_honest_answer_from_another_drone_is_rejected() {
        let fixture = Fixture::new();
        let target = Drone::new(3);
        let other = Drone::new(7);
        let claim = claim_to(&fixture, &target.device);
        let honest = Answer::new(&claim, &fixture.key, &target, ENCRYPTION_KEY);
        claim
            .verify_ack(&fixture.key, &honest.ack())
            .expect("baseline");
        let answer = Answer::new(&claim, &fixture.key, &other, ENCRYPTION_KEY);
        assert_eq!(
            claim.verify_ack(&fixture.key, &answer.ack()),
            Err(AckRejected::OtherDevice)
        );
    }

    #[test]
    fn an_answer_to_another_claim_is_rejected() {
        let fixture = Fixture::new();
        let drone = Drone::new(3);
        let first = claim_to(&fixture, &drone.device);
        let second = claim_to(&fixture, &drone.device);
        let answer = Answer::new(&first, &fixture.key, &drone, ENCRYPTION_KEY);
        first
            .verify_ack(&fixture.key, &answer.ack())
            .expect("baseline");
        assert_eq!(
            second.verify_ack(&fixture.key, &answer.ack()),
            Err(AckRejected::AckMac)
        );
    }

    #[test]
    fn a_low_order_encryption_key_is_rejected() {
        let fixture = Fixture::new();
        let drone = Drone::new(3);
        let claim = claim_to(&fixture, &drone.device);
        let mut order_four = [0; KEY_BYTES];
        order_four[0] = 1;
        for point in [[0; KEY_BYTES], order_four] {
            let answer = Answer::new(&claim, &fixture.key, &drone, &b64url_encode(&point));
            assert_eq!(
                claim.verify_ack(&fixture.key, &answer.ack()),
                Err(AckRejected::EncryptionKey),
                "{point:?}"
            );
        }
    }

    /// The identity point as the device key with R the identity and s zero verifies any message
    /// under cofactorless `verify`; only `verify_strict` refuses the weak key.
    #[test]
    fn a_signature_under_a_weak_device_key_is_rejected() {
        let fixture = Fixture::new();
        let mut identity_point = [0; KEY_BYTES];
        identity_point[0] = 1;
        let device_id = device_id_for(&identity_point);
        let weak = DeviceKey::from_bytes(&identity_point).expect("the identity point decodes");
        let claim = claim_to(&fixture, &weak);
        let mut anything = [0; SIGNATURE_BYTES];
        anything[0] = 1;
        let anything = b64url_encode(&anything);
        let device_public_key = b64url_encode(&identity_point);
        let epoch = 1;
        let message = ack_v2_message(
            &claim.gcs_id,
            &claim.gcs_public_key,
            claim.nonce.as_str(),
            &device_id,
            &device_public_key,
            ENCRYPTION_KEY,
            epoch,
        );
        let mac = fixture.key.mac_hex(message.as_bytes());
        let ack = ClaimAck {
            device_id: &device_id,
            device_public_key: &device_public_key,
            ack_mac: &mac,
            signature: &anything,
            encryption_key: ENCRYPTION_KEY,
            encryption_key_epoch: epoch,
            encryption_key_signature: &anything,
        };
        assert_eq!(
            claim.verify_ack(&fixture.key, &ack),
            Err(AckRejected::Signature)
        );
    }

    #[test]
    fn python_whitespace_is_the_separator_set() {
        let python: Vec<u32> = vec![
            0x9, 0xa, 0xb, 0xc, 0xd, 0x1c, 0x1d, 0x1e, 0x1f, 0x20, 0x85, 0xa0, 0x1680, 0x2000,
            0x2001, 0x2002, 0x2003, 0x2004, 0x2005, 0x2006, 0x2007, 0x2008, 0x2009, 0x200a, 0x2028,
            0x2029, 0x202f, 0x205f, 0x3000,
        ];
        let ours: Vec<u32> = (0..=0x10ffff)
            .filter_map(char::from_u32)
            .filter(|&c| is_python_space(c))
            .map(u32::from)
            .collect();
        assert_eq!(ours, python);
    }

    #[test]
    fn debug_never_prints_codes_or_keys() {
        let fixture = Fixture::new();
        let code = PairingCode::parse("ABCDE-FGHJK").expect("code");
        let printed = format!(
            "{code:?} {:?} {:?} {:?}",
            fixture.key, fixture.identity, fixture.claim
        );
        assert!(!printed.contains("ABCDE"), "{printed}");
        assert!(!printed.contains(&fixture.claim.proof), "{printed}");
        assert!(!printed.contains(&fixture.claim.gcs_pop), "{printed}");
        assert!(!printed.contains("0b341aa0"), "{printed}");
        assert!(!printed.contains("BAQEBAQE"), "{printed}");
    }
}
