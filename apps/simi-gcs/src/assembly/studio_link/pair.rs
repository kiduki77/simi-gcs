//! The pairing code and the proofs that bind it to both certificates.
//!
//! An admin shows a 6-digit code. The Studio never sends it. Both sides
//! stretch it with scrypt, salted by the two certificate fingerprints, into
//! a key, and each MACs the pair of fingerprints under its own label. The
//! GCS checks the Studio's MAC against the fingerprint of the certificate
//! the Studio presented and of its own certificate, so a relay in the
//! middle, which shows each side a different certificate, cannot pass on a
//! proof. The GCS answers with its own MAC, so the Studio learns the GCS
//! saw the same code. Five wrong proofs burn the code.

use std::time::{Duration, Instant};

use hmac::{Hmac, KeyInit as _, Mac as _};
use sha2::{Digest, Sha256};
use simi_http::Actor;
use subtle::ConstantTimeEq;

use super::tls::Fingerprint;

pub const CODE_DIGITS: usize = 6;
pub const CODE_LIFETIME: Duration = Duration::from_secs(10 * 60);
/// Wrong proofs a code survives.
pub const MAX_FAILURES: u8 = 5;

pub const SCHEME: &str = "simi-studio-pair-v1";
/// scrypt N = 2^17, r = 8, p = 1: 128 MiB and a few tenths of a second per
/// guess, so an offline search of all 10^6 codes outlasts the code.
const SCRYPT_LOG_N: u8 = 17;
const SCRYPT_R: u32 = 8;
const SCRYPT_P: u32 = 1;

/// Six decimal digits. `Debug` does not print them.
#[derive(Clone, PartialEq, Eq)]
pub struct PairingCode(String);

impl PairingCode {
    pub fn generate() -> PairingCode {
        // Rejection sampling keeps every code equally likely.
        const CODES: u32 = 10u32.pow(CODE_DIGITS as u32);
        const LIMIT: u32 = u32::MAX - u32::MAX % CODES;
        loop {
            let mut bytes = [0u8; 4];
            getrandom::fill(&mut bytes).expect("the OS random source is available");
            let value = u32::from_le_bytes(bytes);
            if value < LIMIT {
                return PairingCode(format!("{:0CODE_DIGITS$}", value % CODES));
            }
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[cfg(test)]
    pub fn from_digits(digits: &str) -> PairingCode {
        assert!(digits.len() == CODE_DIGITS && digits.bytes().all(|b| b.is_ascii_digit()));
        PairingCode(digits.to_owned())
    }
}

impl std::fmt::Debug for PairingCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PairingCode(..)")
    }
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
pub struct ActiveCode {
    pub code: PairingCode,
    /// The admin who showed it. Tokens it issues name them as creator.
    pub issuer: Actor,
    expires_at: Instant,
    failures: u8,
}

/// What the pairing route may do with the code it found.
pub enum Admission<'a> {
    Open(&'a ActiveCode),
    /// No code, an expired one, or one burned by wrong proofs.
    Closed,
}

#[derive(Default)]
pub struct CodeSlot(Option<ActiveCode>);

impl CodeSlot {
    pub fn open(&mut self, issuer: Actor, now: Instant) -> &ActiveCode {
        self.0.insert(ActiveCode {
            code: PairingCode::generate(),
            issuer,
            expires_at: now + CODE_LIFETIME,
            failures: 0,
        })
    }

    pub fn admit(&mut self, now: Instant) -> Admission<'_> {
        if self.0.as_ref().is_some_and(|code| now >= code.expires_at) {
            self.0 = None;
        }
        match &self.0 {
            Some(code) => Admission::Open(code),
            None => Admission::Closed,
        }
    }

    /// Counts a wrong proof, closing the code at [`MAX_FAILURES`].
    pub fn fail(&mut self) {
        if let Some(code) = &mut self.0 {
            code.failures += 1;
            if code.failures >= MAX_FAILURES {
                tracing::warn!("pairing code burned after {MAX_FAILURES} wrong proofs");
                self.0 = None;
            }
        }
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

    #[test]
    fn a_proof_binds_the_code_both_fingerprints_and_the_side() {
        let (gcs, studio) = fingerprints();
        let code = PairingCode::from_digits("042917");
        let key = ProofKey::derive(&code, gcs, studio);
        let proof = key.proof(Side::Studio, gcs, studio);
        assert!(key.verify(Side::Studio, gcs, studio, &proof));
        assert!(!key.verify(Side::Gcs, gcs, studio, &proof), "sides differ");
        assert!(
            !key.verify(Side::Studio, studio, gcs, &proof),
            "order matters"
        );
        let relayed = ProofKey::derive(&code, studio, studio);
        assert!(
            !relayed.verify(Side::Studio, studio, studio, &proof),
            "a relay's certificate changes the key"
        );
        let wrong = ProofKey::derive(&PairingCode::from_digits("042918"), gcs, studio);
        assert!(!wrong.verify(Side::Studio, gcs, studio, &proof));
    }

    #[test]
    fn codes_are_six_digits_and_do_not_print() {
        for _ in 0..100 {
            let code = PairingCode::generate();
            assert_eq!(code.as_str().len(), CODE_DIGITS);
            assert!(code.as_str().bytes().all(|b| b.is_ascii_digit()));
            assert!(!format!("{code:?}").contains(code.as_str()));
        }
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
        assert!(matches!(slot.admit(now), Admission::Closed));
        slot.open(admin.clone(), now);
        assert!(matches!(
            slot.admit(now + CODE_LIFETIME - Duration::from_secs(1)),
            Admission::Open(_)
        ));
        assert!(matches!(slot.admit(now + CODE_LIFETIME), Admission::Closed));

        slot.open(admin.clone(), now);
        for _ in 1..MAX_FAILURES {
            slot.fail();
        }
        assert!(matches!(slot.admit(now), Admission::Open(_)));
        slot.fail();
        assert!(matches!(slot.admit(now), Admission::Closed));

        slot.open(admin.clone(), now);
        let newest = slot.open(admin, now).code.clone();
        match slot.admit(now) {
            Admission::Open(active) => {
                assert!(active.code == newest, "a new code replaces the old");
            }
            Admission::Closed => panic!("the newest code is open"),
        }
        slot.consume();
        assert!(matches!(slot.admit(now), Admission::Closed));
    }
}
