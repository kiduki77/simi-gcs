//! scrypt password hashes in the old Python GCS's stored form
//! (`backend/accounts/password_hashing.py`):
//! `scrypt$n=<N>,r=<r>,p=<p>,dklen=32$<salt hex>$<hash hex>`. Each hash
//! carries its own parameters, so the cost of new hashes can rise while old
//! ones still verify. The old server wrote N=2^14; new hashes use N=2^17.

use subtle::ConstantTimeEq;

/// N=2^17, r=8 takes 128 MiB while it runs.
const NEW: Params = Params {
    log_n: 17,
    r: 8,
    p: 1,
};
const HASH_BYTES: usize = 32;
const SALT_BYTES: usize = 16;

/// A stored value outside these bounds is refused rather than run, so a bad
/// row cannot make one login allocate gigabytes or spin for minutes.
const LOG_N: std::ops::RangeInclusive<u8> = 10..=20;
const R: std::ops::RangeInclusive<u32> = 1..=16;
const P: std::ops::RangeInclusive<u32> = 1..=4;

pub(crate) const MIN_PASSWORD_CHARS: usize = 8;
pub(crate) const MAX_PASSWORD_CHARS: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Params {
    log_n: u8,
    r: u32,
    p: u32,
}

struct Stored {
    params: Params,
    salt: [u8; SALT_BYTES],
    hash: [u8; HASH_BYTES],
}

/// A password for the account CLI to hand out once: 80 random bits as hex.
pub(crate) fn temporary() -> String {
    let mut bytes = [0u8; 10];
    getrandom::fill(&mut bytes).expect("the OS random source is available");
    hex::encode(bytes)
}

pub(crate) fn hash(password: &str) -> String {
    let mut salt = [0u8; SALT_BYTES];
    getrandom::fill(&mut salt).expect("the OS random source is available");
    let derived = derive(password, &salt, NEW);
    format!(
        "scrypt$n={},r={},p={},dklen={HASH_BYTES}${}${}",
        1u64 << NEW.log_n,
        NEW.r,
        NEW.p,
        hex::encode(salt),
        hex::encode(derived)
    )
}

/// False for a wrong password and for a stored value this build cannot read.
pub(crate) fn verify(password: &str, stored: &str) -> bool {
    let Some(stored) = parse(stored) else {
        tracing::error!("stored password hash is not a supported scrypt hash");
        return false;
    };
    derive(password, &stored.salt, stored.params)
        .ct_eq(&stored.hash)
        .into()
}

/// Costs the same as [`verify`] of a new hash, so a login for an unknown
/// username takes as long as one with a wrong password.
pub(crate) fn spend_verification_cost(password: &str) {
    let _ = derive(password, &[0u8; SALT_BYTES], NEW);
}

fn parse(stored: &str) -> Option<Stored> {
    let mut parts = stored.split('$');
    let (Some("scrypt"), Some(params), Some(salt), Some(hash), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return None;
    };
    let mut fields = params.split(',');
    let (Some(n), Some(r), Some(p), Some(dklen), None) = (
        field(fields.next(), "n"),
        field(fields.next(), "r"),
        field(fields.next(), "p"),
        field(fields.next(), "dklen"),
        fields.next(),
    ) else {
        return None;
    };
    if !n.is_power_of_two() || dklen != HASH_BYTES as u64 {
        return None;
    }
    let params = Params {
        log_n: u8::try_from(n.trailing_zeros()).ok()?,
        r: u32::try_from(r).ok()?,
        p: u32::try_from(p).ok()?,
    };
    if !(LOG_N.contains(&params.log_n) && R.contains(&params.r) && P.contains(&params.p)) {
        return None;
    }
    let mut stored = Stored {
        params,
        salt: [0u8; SALT_BYTES],
        hash: [0u8; HASH_BYTES],
    };
    hex::decode_to_slice(salt, &mut stored.salt).ok()?;
    hex::decode_to_slice(hash, &mut stored.hash).ok()?;
    Some(stored)
}

/// The number in `<name>=<number>`.
fn field(text: Option<&str>, name: &str) -> Option<u64> {
    text?.strip_prefix(name)?.strip_prefix('=')?.parse().ok()
}

fn derive(password: &str, salt: &[u8], params: Params) -> [u8; HASH_BYTES] {
    let params =
        scrypt::Params::new(params.log_n, params.r, params.p).expect("parameters within bounds");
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
            assert_eq!(case.algorithm, "scrypt$n=16384,r=8,p=1,dklen=32");
            let stored = format!("{}${}${}", case.algorithm, case.salt, case.hash);
            assert!(verify(&case.password, &stored), "{:?}", case.password);
            let wrong = format!("{}x", case.password);
            assert!(!verify(&wrong, &stored), "{wrong:?} must not verify");
        }
    }

    #[test]
    fn new_hashes_carry_n_2_17_and_verify() {
        let first = hash("correct horse");
        let second = hash("correct horse");
        assert!(
            first.starts_with("scrypt$n=131072,r=8,p=1,dklen=32$"),
            "{first}"
        );
        assert_ne!(first, second);
        assert!(verify("correct horse", &first));
        assert!(!verify("correct horsf", &first));
    }

    #[test]
    fn unreadable_or_out_of_bounds_hashes_never_verify() {
        let salt = "00".repeat(SALT_BYTES);
        let hash = "00".repeat(HASH_BYTES);
        for stored in [
            "bcrypt$whatever".to_owned(),
            format!("scrypt$n=1073741824,r=8,p=1,dklen=32${salt}${hash}"),
            format!("scrypt$n=16383,r=8,p=1,dklen=32${salt}${hash}"),
            format!("scrypt$n=16384,r=64,p=1,dklen=32${salt}${hash}"),
            format!("scrypt$n=16384,r=8,p=1,dklen=64${salt}${hash}"),
            format!("scrypt$n=16384,r=8,p=1${salt}${hash}"),
            format!("scrypt$n=16384,r=8,p=1,dklen=32${salt}${hash}$extra"),
        ] {
            assert!(parse(&stored).is_none(), "{stored}");
        }
    }
}
