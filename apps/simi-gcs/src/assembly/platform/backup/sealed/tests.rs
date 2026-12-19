//! G8-02 frozen acceptance tests, rows S1 and S2: the sealed format against the old Python seal
//! (`parity/fixtures/backup/sealed.json`, dumped by `parity/fixtures/dump/backup_bundle.py`), and
//! a reader that refuses every damaged or costly file.

use std::io::{self, Read, Write};
use std::time::{Duration, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use super::*;

const PASSWORD: &str = "correct horse battery staple";
const CHEAP: Kdf = Kdf {
    log_n: 10,
    r: 8,
    p: 1,
};

#[derive(Deserialize)]
struct Fixture {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    log_n: u8,
    r: u32,
    p: u32,
    password: String,
    salt: String,
    nonce_prefix: String,
    created_at_us: u64,
    created_at: String,
    plaintext: Plaintext,
    head: String,
    sealed_len: usize,
    sealed_sha256: String,
    sealed: Option<String>,
}

#[derive(Deserialize)]
struct Plaintext {
    len: usize,
    seed: u64,
}

fn fixture() -> Fixture {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../parity/fixtures/backup/sealed.json"
    ))
    .unwrap();
    serde_json::from_str(&text).unwrap()
}

/// Byte `i` is `(i * 31 + seed) mod 251`, as the dump made it.
fn plaintext(len: usize, seed: u64) -> Vec<u8> {
    (0..len as u64)
        .map(|i| u8::try_from((i * 31 + seed) % 251).unwrap())
        .collect()
}

fn sha_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn params_of(case: &Case) -> SealParams {
    SealParams {
        kdf: Kdf {
            log_n: case.log_n,
            r: case.r,
            p: case.p,
        },
        salt: hex::decode(&case.salt).unwrap().try_into().unwrap(),
        nonce_prefix: hex::decode(&case.nonce_prefix).unwrap().try_into().unwrap(),
        created_at: UNIX_EPOCH + Duration::from_micros(case.created_at_us),
    }
}

/// `plain` sealed in writes of at most `piece` bytes.
fn seal_in_pieces(password: &str, params: &SealParams, plain: &[u8], piece: usize) -> Vec<u8> {
    let mut writer = SealingWriter::new(Vec::new(), password, params).unwrap();
    for part in plain.chunks(piece.max(1)) {
        writer.write_all(part).unwrap();
    }
    writer.finish().unwrap()
}

fn seal(password: &str, params: &SealParams, plain: &[u8]) -> Vec<u8> {
    seal_in_pieces(password, params, plain, plain.len())
}

/// Everything the reader yields before it ends or fails, and how it ended.
fn open_all(sealed: &[u8], password: &str) -> (Vec<u8>, Result<(), Option<SealError>>) {
    let mut reader = match OpeningReader::new(sealed, password) {
        Ok(reader) => reader,
        Err(error) => return (Vec::new(), Err(SealError::of(&error))),
    };
    let mut plain = Vec::new();
    let mut buf = vec![0; 64 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return (plain, Ok(())),
            Ok(read) => plain.extend_from_slice(&buf[..read]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return (plain, Err(SealError::of(&error))),
        }
    }
}

fn head_len(sealed: &[u8]) -> usize {
    12 + usize::try_from(u32::from_be_bytes(sealed[8..12].try_into().unwrap())).unwrap()
}

/// The sealed file with its header JSON changed by `change`, its length field rewritten.
fn with_header(sealed: &[u8], change: impl FnOnce(&mut Value)) -> Vec<u8> {
    let end = head_len(sealed);
    let mut header: Value = serde_json::from_slice(&sealed[12..end]).unwrap();
    change(&mut header);
    let header = serde_json::to_vec(&header).unwrap();
    let mut out = MAGIC.to_vec();
    out.extend_from_slice(&u32::try_from(header.len()).unwrap().to_be_bytes());
    out.extend_from_slice(&header);
    out.extend_from_slice(&sealed[end..]);
    out
}

/// S1. With the case's salt, nonce prefix and time, sealing gives the old GCS's bytes: whole for
/// the small cases, by sha256 for the rest, however the plaintext is written. Opening gives the
/// plaintext back; a wrong password is `wrong_password`.
#[test]
fn export_format_matches_python_vector() {
    let fixture = fixture();
    assert!(fixture.cases.len() >= 8, "the fixture holds every case");
    let mut seen_sizes = Vec::new();
    let mut seen_log_n = Vec::new();
    for case in &fixture.cases {
        let at = format!(
            "n 2^{} {} bytes {}",
            case.log_n, case.plaintext.len, case.created_at
        );
        seen_sizes.push(case.plaintext.len);
        seen_log_n.push(case.log_n);
        let params = params_of(case);
        let plain = plaintext(case.plaintext.len, case.plaintext.seed);
        let sealed = seal(&case.password, &params, &plain);
        assert_eq!(
            hex::encode(&sealed[..head_len(&sealed).min(sealed.len())]),
            case.head,
            "{at}: the head"
        );
        assert_eq!(sealed.len(), case.sealed_len, "{at}: the length");
        assert_eq!(sha_hex(&sealed), case.sealed_sha256, "{at}: the bytes");
        if let Some(whole) = &case.sealed {
            assert_eq!(hex::encode(&sealed), *whole, "{at}: every byte");
        }
        let piece = if case.plaintext.len < 4096 { 1 } else { 65_537 };
        let pieces = seal_in_pieces(&case.password, &params, &plain, piece);
        assert_eq!(
            sha_hex(&pieces),
            case.sealed_sha256,
            "{at}: the same bytes when written {piece} bytes at a time"
        );

        let (opened, end) = open_all(&sealed, &case.password);
        assert_eq!(end, Ok(()), "{at}: it opens");
        assert!(opened == plain, "{at}: opening gives the plaintext back");

        let (opened, end) = open_all(&sealed, &format!("{}!", case.password));
        assert_eq!(
            end,
            Err(Some(SealError::WrongPassword)),
            "{at}: a wrong password"
        );
        assert!(opened.is_empty(), "{at}: a wrong password yields nothing");
    }
    for size in [
        0,
        1,
        CHUNK_BYTES - 1,
        CHUNK_BYTES,
        CHUNK_BYTES + 1,
        2 * CHUNK_BYTES + 1,
    ] {
        assert!(seen_sizes.contains(&size), "a case of {size} bytes");
    }
    assert!(seen_log_n.contains(&10) && seen_log_n.contains(&17));
}

/// S2. Damage anywhere refuses the file without yielding plaintext past the bad record, and a
/// costly or oversized header is refused before scrypt: `bundle_invalid`, never
/// `wrong_password`.
#[test]
fn opening_refuses_damage_and_costly_headers() {
    let params = SealParams {
        kdf: CHEAP,
        salt: [7; 16],
        nonce_prefix: [9; 7],
        created_at: UNIX_EPOCH + Duration::from_secs(1_797_649_445),
    };
    let plain = plaintext(2 * CHUNK_BYTES + 10, 17);
    let sealed = seal(PASSWORD, &params, &plain);
    let head = head_len(&sealed);
    let record = 5 + CHUNK_BYTES + 16;
    assert_eq!(
        sealed.len(),
        head + 2 * record + 5 + 10 + 16,
        "two full records and a final one"
    );
    let (opened, end) = open_all(&sealed, PASSWORD);
    assert_eq!(end, Ok(()));
    assert!(opened == plain);

    for k in 0..3 {
        let mut flipped = sealed.clone();
        flipped[head + k * record + 5 + 3] ^= 0x01;
        let (opened, end) = open_all(&flipped, PASSWORD);
        assert_eq!(
            end,
            Err(Some(SealError::BundleTampered)),
            "a flipped byte in record {k}"
        );
        assert!(
            opened.len() <= k * CHUNK_BYTES && plain.starts_with(&opened),
            "record {k} flipped: {} bytes yielded, none past the bad record",
            opened.len()
        );
    }

    let mut flag = sealed.clone();
    flag[head] = 1;
    let (opened, end) = open_all(&flag, PASSWORD);
    assert_eq!(
        end,
        Err(Some(SealError::BundleTampered)),
        "a first record marked final"
    );
    assert!(opened.is_empty());

    for (case, cut) in [
        ("the final record cut short", sealed.len() - 1),
        ("the final record gone", head + 2 * record),
        ("cut inside a record header", head + 2 * record + 3),
        ("cut inside a full record", head + record + 1000),
    ] {
        let (opened, end) = open_all(&sealed[..cut], PASSWORD);
        assert_eq!(end, Err(Some(SealError::BundleTampered)), "{case}");
        assert!(
            opened.len() <= 2 * CHUNK_BYTES && plain.starts_with(&opened),
            "{case}: only authenticated plaintext"
        );
    }

    let mut trailing = sealed.clone();
    trailing.push(0);
    let (_, end) = open_all(&trailing, PASSWORD);
    assert_eq!(
        end,
        Err(Some(SealError::BundleTampered)),
        "a byte after the final record"
    );
    let mut second_final = sealed.clone();
    second_final.extend_from_slice(&sealed[head + 2 * record..]);
    let (_, end) = open_all(&second_final, PASSWORD);
    assert_eq!(
        end,
        Err(Some(SealError::BundleTampered)),
        "a record after the final record"
    );

    for (case, costly) in [
        (
            "n 2^20, r 8: 1 GiB",
            with_header(&sealed, |header| {
                header["kdf"]["n"] = 1_048_576.into();
            }),
        ),
        (
            "n 2^17, r 16: 256 MiB",
            with_header(&sealed, |header| {
                header["kdf"]["n"] = 131_072.into();
                header["kdf"]["r"] = 16.into();
            }),
        ),
        (
            "p 5",
            with_header(&sealed, |header| {
                header["kdf"]["p"] = 5.into();
            }),
        ),
        (
            "n 2^31",
            with_header(&sealed, |header| {
                header["kdf"]["n"] = 2_147_483_648_u64.into();
            }),
        ),
    ] {
        let (opened, end) = open_all(&costly, PASSWORD);
        assert_eq!(end, Err(Some(SealError::BundleInvalid)), "{case}");
        assert!(opened.is_empty(), "{case}");
    }

    let mut oversized = MAGIC.to_vec();
    let length = u32::try_from(MAX_HEADER_BYTES + 1).unwrap();
    oversized.extend_from_slice(&length.to_be_bytes());
    oversized.extend(std::iter::repeat_n(b' ', MAX_HEADER_BYTES + 1));
    oversized.extend_from_slice(&sealed[head..]);
    let (_, end) = open_all(&oversized, PASSWORD);
    assert_eq!(
        end,
        Err(Some(SealError::BundleInvalid)),
        "a header over 64 KiB"
    );

    let mut foreign = sealed.clone();
    foreign[..8].copy_from_slice(b"NOTABAK1");
    let (_, end) = open_all(&foreign, PASSWORD);
    assert_eq!(
        end,
        Err(Some(SealError::BundleUnsupported)),
        "another magic"
    );

    let mut head_flipped = sealed.clone();
    let at = head - 3;
    head_flipped[at] ^= 0x01;
    let (opened, end) = open_all(&head_flipped, PASSWORD);
    assert!(
        matches!(
            end,
            Err(Some(SealError::BundleInvalid | SealError::BundleTampered))
        ),
        "a flipped header byte authenticates nothing: {end:?}"
    );
    assert!(opened.is_empty());

    assert_eq!(MAX_KDF_MEMORY_BYTES, 128 * 1024 * 1024);
    assert_eq!(
        Kdf::WRITER,
        Kdf {
            log_n: 17,
            r: 8,
            p: 1
        }
    );
}
