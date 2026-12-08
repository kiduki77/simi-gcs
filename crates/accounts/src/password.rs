//! scrypt password hashes, the parameters the old Python GCS used
//! (`backend/accounts/password_hashing.py`). The stored form is
//! `scrypt$n=16384,r=8,p=1,dklen=32$<salt hex>$<hash hex>`; the first part
//! is the old `ALGORITHM_ID`, so the fixture pins algorithm and parameters.

use subtle::ConstantTimeEq;

const ALGORITHM: &str = "scrypt$n=16384,r=8,p=1,dklen=32";
const LOG_N: u8 = 14;
const R: u32 = 8;
const P: u32 = 1;
const HASH_BYTES: usize = 32;
const SALT_BYTES: usize = 16;

pub(crate) const MIN_PASSWORD_CHARS: usize = 8;
pub(crate) const MAX_PASSWORD_CHARS: usize = 128;

pub(crate) fn hash(password: &str) -> String {
    let mut salt = [0u8; SALT_BYTES];
    getrandom::fill(&mut salt).expect("the OS random source is available");
    let derived = derive(password, &salt);
    format!("{ALGORITHM}${}${}", hex::encode(salt), hex::encode(derived))
}

/// False for a wrong password and for a stored value this build cannot read.
pub(crate) fn verify(password: &str, stored: &str) -> bool {
    let Some((salt, expected)) = parse(stored) else {
        tracing::error!("stored password hash is not in the scrypt format");
        return false;
    };
    derive(password, &salt).ct_eq(&expected).into()
}

/// Costs the same as [`verify`], so a login for an unknown username takes
/// as long as one with a wrong password.
pub(crate) fn spend_verification_cost(password: &str) {
    let _ = derive(password, &[0u8; SALT_BYTES]);
}

fn parse(stored: &str) -> Option<([u8; SALT_BYTES], [u8; HASH_BYTES])> {
    let rest = stored.strip_prefix(ALGORITHM)?.strip_prefix('$')?;
    let (salt, hash) = rest.split_once('$')?;
    let mut salt_bytes = [0u8; SALT_BYTES];
    let mut hash_bytes = [0u8; HASH_BYTES];
    hex::decode_to_slice(salt, &mut salt_bytes).ok()?;
    hex::decode_to_slice(hash, &mut hash_bytes).ok()?;
    Some((salt_bytes, hash_bytes))
}

fn derive(password: &str, salt: &[u8]) -> [u8; HASH_BYTES] {
    let params = scrypt::Params::new(LOG_N, R, P).expect("fixed scrypt parameters");
    let mut out = [0u8; HASH_BYTES];
    scrypt::scrypt(password.as_bytes(), salt, &params, &mut out)
        .expect("output length matches the parameters");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(serde::Deserialize)]
    struct Fixture {
        cases: Vec<Case>,
    }

    #[derive(serde::Deserialize)]
    struct Case {
        algorithm: String,
        password: String,
        salt: String,
        hash: String,
    }

    #[test]
    fn scrypt_verifies_python_hash() {
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../parity/fixtures/accounts/scrypt.json"
        ))
        .unwrap();
        let fixture: Fixture = serde_json::from_str(&text).unwrap();
        assert!(!fixture.cases.is_empty());
        for case in &fixture.cases {
            assert_eq!(case.algorithm, ALGORITHM);
            let stored = format!("{}${}${}", case.algorithm, case.salt, case.hash);
            assert!(verify(&case.password, &stored), "{:?}", case.password);
            let wrong = format!("{}x", case.password);
            assert!(!verify(&wrong, &stored), "{wrong:?} must not verify");
        }
    }

    #[test]
    fn new_hash_verifies_and_salts_differ() {
        let first = hash("correct horse");
        let second = hash("correct horse");
        assert_ne!(first, second);
        assert!(verify("correct horse", &first));
        assert!(!verify("correct horsf", &first));
        assert!(!verify("correct horse", "bcrypt$whatever"));
    }
}
