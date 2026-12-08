//! The pairing code and the proofs that bind it to both certificates.
//!
//! An admin shows a 10-character Crockford base32 code, the drone pairing
//! code's format ([`simi_identity::pairing::PairingCode`]). The Studio never
//! sends it. Both sides stretch it with scrypt, salted by the two
//! certificate fingerprints, into a key, and each MACs the pair of
//! fingerprints under its own label. The GCS checks the Studio's MAC
//! against the fingerprint of the certificate the Studio presented and of
//! its own certificate, so a relay in the middle, which shows each side a
//! different certificate, cannot pass on a proof. The GCS answers with its
//! own MAC, so the Studio learns the GCS saw the same code. Five attempts
//! burn the code.
//!
//! A relay can still capture the Studio's proof and search codes offline,
//! where no attempt limit reaches. The 50-bit code space, at a scrypt
//! hash per guess, is what makes that search hopeless.

use std::sync::Arc;
use std::time::{Duration, Instant};

use hmac::{Hmac, KeyInit as _, Mac as _};
use sha2::{Digest, Sha256};
use simi_http::Actor;
pub use simi_identity::pairing::{CODE_LENGTH, PairingCode};
use subtle::ConstantTimeEq;

use super::tls::Fingerprint;

pub const CODE_LIFETIME: Duration = Duration::from_secs(10 * 60);
/// Proof attempts a code allows, the one that pairs included.
pub const MAX_ATTEMPTS: u8 = 5;

pub const SCHEME: &str = "simi-studio-pair-v1";
/// scrypt N = 2^17, r = 8, p = 1: 128 MiB and a few tenths of a second per
/// guess.
const SCRYPT_LOG_N: u8 = 17;
const SCRYPT_R: u32 = 8;
const SCRYPT_P: u32 = 1;

/// Crockford base32, as [`PairingCode::parse`] reads it: no I, L, O, or U.
const CODE_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// The display splits the code into two groups of this many characters.
const GROUP: usize = CODE_LENGTH / 2;

/// A uniformly random code. 32 divides 256, so masking a random byte keeps
/// every character equally likely.
pub fn generate_code() -> PairingCode {
    let mut bytes = [0u8; CODE_LENGTH];
    getrandom::fill(&mut bytes).expect("the OS random source is available");
    let text: String = bytes
        .iter()
        .map(|byte| char::from(CODE_ALPHABET[usize::from(byte & 31)]))
        .collect();
    PairingCode::parse(&text).expect("the alphabet is the code alphabet")
}

/// `XXXXX-XXXXX`, as the admin reads it out. [`PairingCode::parse`] takes it
/// back with or without the dash, in either case.
pub fn display_code(code: &PairingCode) -> String {
    let (first, second) = code.as_str().split_at(GROUP);
    format!("{first}-{second}")
}

/// Which side made a proof.
#[derive(Debug, Clone, Copy)]
pub enum Side {
    Studio,
    Gcs,
}

impl Side {
    fn label(self) -> &'static str {
        match self {
            Side::Studio => "studio",
            Side::Gcs => "gcs",
        }
    }
}

/// The scrypt-stretched code for one pair of certificates. Slow: run it on
/// the blocking pool.
pub struct ProofKey([u8; 32]);

impl ProofKey {
    pub fn derive(code: &PairingCode, gcs: Fingerprint, studio: Fingerprint) -> ProofKey {
        let salt = Sha256::new()
            .chain_update(SCHEME)
            .chain_update(gcs.as_bytes())
            .chain_update(studio.as_bytes())
            .finalize();
        let params = scrypt::Params::new(SCRYPT_LOG_N, SCRYPT_R, SCRYPT_P)
            .expect("the scrypt parameters are valid");
        let mut key = [0u8; 32];
        scrypt::scrypt(code.as_str().as_bytes(), &salt, &params, &mut key)
            .expect("32 bytes is a valid scrypt output length");
        ProofKey(key)
    }

    /// `HMAC-SHA256(key, "simi-studio-pair-v1 <side>" || gcs || studio)`.
    pub fn proof(&self, side: Side, gcs: Fingerprint, studio: Fingerprint) -> [u8; 32] {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.0).expect("HMAC takes any key length");
        mac.update(SCHEME.as_bytes());
        mac.update(b" ");
        mac.update(side.label().as_bytes());
        mac.update(gcs.as_bytes());
        mac.update(studio.as_bytes());
        mac.finalize().into_bytes().into()
    }

    pub fn verify(&self, side: Side, gcs: Fingerprint, studio: Fingerprint, proof: &[u8]) -> bool {
        bool::from(self.proof(side, gcs, studio).ct_eq(proof))
    }
}

/// The one code an admin has open. Showing a new code replaces it.
struct ActiveCode {
    code: Arc<PairingCode>,
    issuer: Actor,
    expires_at: Instant,
    attempts: u8,
}

/// One proof attempt against the open code, already counted.
pub struct Attempt {
    pub code: Arc<PairingCode>,
    /// The admin who showed the code. Tokens it issues name them as creator.
    pub issuer: Actor,
}

#[derive(Default)]
pub struct CodeSlot(Option<ActiveCode>);

impl CodeSlot {
    pub fn open(&mut self, issuer: Actor, now: Instant) -> Arc<PairingCode> {
        let active = self.0.insert(ActiveCode {
            code: Arc::new(generate_code()),
            issuer,
            expires_at: now + CODE_LIFETIME,
            attempts: 0,
        });
        Arc::clone(&active.code)
    }

    /// Counts an attempt before any hashing, so a client that hangs up
    /// mid-proof still spends it. `None` when no code is open, it expired,
    /// or its attempts are spent.
    pub fn attempt(&mut self, now: Instant) -> Option<Attempt> {
        let active = self.0.as_mut()?;
        if now >= active.expires_at || active.attempts >= MAX_ATTEMPTS {
            self.0 = None;
            return None;
        }
        active.attempts += 1;
        if active.attempts == MAX_ATTEMPTS {
            tracing::warn!("last attempt on the pairing code");
        }
        Some(Attempt {
            code: Arc::clone(&active.code),
            issuer: active.issuer.clone(),
        })
    }

    /// A code pairs once.
    pub fn consume(&mut self) {
        self.0 = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fingerprints() -> (Fingerprint, Fingerprint) {
        use rustls::pki_types::CertificateDer;
        (
            Fingerprint::of(&CertificateDer::from(vec![1u8])),
            Fingerprint::of(&CertificateDer::from(vec![2u8])),
        )
    }

    fn code(text: &str) -> PairingCode {
        PairingCode::parse(text).unwrap()
    }

    #[test]
    fn a_proof_binds_the_code_both_fingerprints_and_the_side() {
        let (gcs, studio) = fingerprints();
        let key = ProofKey::derive(&code("04291-7ABCD"), gcs, studio);
        let proof = key.proof(Side::Studio, gcs, studio);
        assert!(key.verify(Side::Studio, gcs, studio, &proof));
        assert!(!key.verify(Side::Gcs, gcs, studio, &proof), "sides differ");
        assert!(
            !key.verify(Side::Studio, studio, gcs, &proof),
            "order matters"
        );
        let relayed = ProofKey::derive(&code("04291-7ABCD"), studio, studio);
        assert!(
            !relayed.verify(Side::Studio, studio, studio, &proof),
            "a relay's certificate changes the key"
        );
        let wrong = ProofKey::derive(&code("04291-7ABCE"), gcs, studio);
        assert!(!wrong.verify(Side::Studio, gcs, studio, &proof));
    }

    #[test]
    fn a_code_carries_at_least_50_bits() {
        let distinct: std::collections::BTreeSet<_> = CODE_ALPHABET.iter().collect();
        assert_eq!(distinct.len(), 32);
        assert_eq!(CODE_LENGTH, 10);
        let bits = CODE_LENGTH as f64 * (distinct.len() as f64).log2();
        assert!(bits >= 50.0, "{bits} bits");
        for _ in 0..200 {
            let code = generate_code();
            assert_eq!(code.as_str().len(), CODE_LENGTH);
            assert!(code.as_str().bytes().all(|b| CODE_ALPHABET.contains(&b)));
            assert!(!format!("{code:?}").contains(code.as_str()));
        }
    }

    /// A relay that captured one Studio proof hashes each candidate code
    /// with scrypt. The search must not fit in a pairing code's 10 minutes,
    /// nor in any budget an attacker would spend on one pairing.
    #[test]
    fn a_captured_proof_has_no_small_search_space() {
        let codes = (CODE_ALPHABET.len() as u128).pow(CODE_LENGTH as u32);
        assert!(codes >= 1 << 50, "{codes} codes");
        let six_digit_codes = 10u128.pow(6);
        assert!(codes / six_digit_codes > 1_000_000_000);
    }

    #[test]
    fn a_displayed_code_reads_back_however_it_is_typed() {
        let generated = generate_code();
        let shown = display_code(&generated);
        assert_eq!(shown.len(), CODE_LENGTH + 1);
        assert_eq!(shown.as_bytes()[GROUP], b'-');
        for typed in [
            shown.clone(),
            shown.to_lowercase(),
            shown.replace('-', ""),
            format!(" {} ", shown.replace('-', " ")),
        ] {
            assert_eq!(
                PairingCode::parse(&typed).unwrap().as_str(),
                generated.as_str(),
                "{typed:?}"
            );
        }
        assert_eq!(
            code("O1IL0-ABCDE").as_str(),
            "01110ABCDE",
            "Crockford reads O as 0, I and L as 1"
        );
        assert!(PairingCode::parse("ABCDE-FGHJ").is_err(), "nine characters");
        assert!(
            PairingCode::parse("ABCDE-FGHJU").is_err(),
            "U is not in the alphabet"
        );
    }

    #[test]
    fn a_code_expires_burns_and_pairs_once() {
        let admin = Actor::User {
            id: 1,
            username: "admin".to_owned(),
            role: simi_http::Role::Admin,
        };
        let now = Instant::now();
        let mut slot = CodeSlot::default();
        assert!(slot.attempt(now).is_none());
        slot.open(admin.clone(), now);
        assert!(
            slot.attempt(now + CODE_LIFETIME - Duration::from_secs(1))
                .is_some()
        );
        assert!(slot.attempt(now + CODE_LIFETIME).is_none());

        slot.open(admin.clone(), now);
        for _ in 0..MAX_ATTEMPTS {
            assert!(slot.attempt(now).is_some());
        }
        assert!(slot.attempt(now).is_none(), "attempts are spent");

        slot.open(admin.clone(), now);
        let newest = slot.open(admin, now);
        let attempt = slot.attempt(now).expect("the newest code is open");
        assert!(
            Arc::ptr_eq(&attempt.code, &newest),
            "a new code replaces the old"
        );
        slot.consume();
        assert!(slot.attempt(now).is_none());
    }
}
