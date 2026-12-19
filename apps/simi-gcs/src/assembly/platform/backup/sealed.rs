//! The old DX-Sky sealed file (`.dxsbak`, `.dxsmodels`), byte for byte as the old GCS wrote it
//! (`backend/platform/storage/backup_bundle.py`).
//!
//! The head is the magic `DXSKYBK1`, the header's length as a big-endian u32, and the header:
//! JSON with sorted keys and no spaces. The key is the first 32 bytes of a 64-byte scrypt of the
//! password; `key_check` is the sha256 of `dxsky-backup-key-check\0` and the last 32. The
//! plaintext goes out in 4 MiB chunks. A record is a flag byte (1 on the final record), the
//! sealed length as a big-endian u32, then AES-256-GCM ciphertext and tag. The nonce is the
//! 7-byte prefix, the record index as a big-endian u32 and the final flag; the additional data is
//! the whole head. A chunk goes out only when more than 4 MiB is buffered, so the final record
//! always comes, empty or not.
//!
//! A reader that never saw the final record, or that finds bytes after it, refuses the file. A
//! header that asks scrypt for more than 128 MiB or for p > 4 is refused before scrypt runs.

use std::fmt;
use std::io::{self, Read, Write};
use std::time::{SystemTime, UNIX_EPOCH};

use aes_gcm::Aes256Gcm;
use aes_gcm::aead::{AeadInOut, KeyInit, Nonce};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use sha2::Sha256;
use subtle::ConstantTimeEq as _;
use zeroize::Zeroizing;

#[cfg(test)]
mod tests;

pub const MAGIC: &[u8; 8] = b"DXSKYBK1";
pub const CHUNK_BYTES: usize = 4 * 1024 * 1024;
/// A header longer than this is refused.
pub const MAX_HEADER_BYTES: usize = 64 * 1024;
/// A reader refuses a header whose scrypt needs more memory than this (`128 · n · r`).
pub const MAX_KDF_MEMORY_BYTES: u64 = 128 * 1024 * 1024;
pub const MAX_KDF_P: u32 = 4;

const FORMAT: u64 = 1;
const CIPHER: &str = "AES-256-GCM";
const KEY_CHECK_LABEL: &[u8] = b"dxsky-backup-key-check\0";
const TAG_BYTES: usize = 16;
const SALT_BYTES: usize = 16;
const PREFIX_BYTES: usize = 7;
/// The flag byte and the sealed length in front of each record.
const RECORD_HEAD_BYTES: usize = 5;

/// The longest backup password, in characters, as the old GCS allowed.
pub const PASSWORD_MAX_CHARS: usize = 1024;

/// Why a backup password is refused before any work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bounds {
    TooShort,
    TooLong,
}

/// `min_chars` to [`PASSWORD_MAX_CHARS`] characters.
pub fn password_bounds(password: &str, min_chars: usize) -> Result<(), Bounds> {
    let chars = password.chars().count();
    if chars < min_chars {
        Err(Bounds::TooShort)
    } else if chars > PASSWORD_MAX_CHARS {
        Err(Bounds::TooLong)
    } else {
        Ok(())
    }
}

/// A backup password as a request carries it. Wiped when dropped and never shown by `Debug`.
#[derive(Clone)]
pub struct Password(Zeroizing<String>);

impl Password {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Password(..)")
    }
}

impl<'de> Deserialize<'de> for Password {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Password, D::Error> {
        String::deserialize(deserializer).map(|text| Password(Zeroizing::new(text)))
    }
}

/// scrypt's cost. `n` is `2^log_n`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Kdf {
    pub log_n: u8,
    pub r: u32,
    pub p: u32,
}

impl Kdf {
    /// What every new sealed file uses: 128 MiB.
    pub const WRITER: Kdf = Kdf {
        log_n: 17,
        r: 8,
        p: 1,
    };
}

/// What a writer draws at random and the time its header records.
#[derive(Debug, Clone)]
pub struct SealParams {
    pub kdf: Kdf,
    pub salt: [u8; 16],
    pub nonce_prefix: [u8; 7],
    /// Written as UTC ISO 8601 with `Z`, with microseconds only when they are not zero.
    pub created_at: SystemTime,
}

impl SealParams {
    /// A fresh salt and nonce prefix, and now.
    pub fn fresh(kdf: Kdf) -> io::Result<SealParams> {
        let mut salt = [0; SALT_BYTES];
        let mut nonce_prefix = [0; PREFIX_BYTES];
        getrandom::fill(&mut salt).map_err(io::Error::other)?;
        getrandom::fill(&mut nonce_prefix).map_err(io::Error::other)?;
        Ok(SealParams {
            kdf,
            salt,
            nonce_prefix,
            created_at: SystemTime::now(),
        })
    }

    /// The header with `key_check`, as the old writer serialized it.
    fn header(&self, key_check: &str) -> String {
        format!(
            "{{\"chunk_bytes\":{CHUNK_BYTES},\"cipher\":\"{CIPHER}\",\"created_at\":\"{}\",\
             \"format\":{FORMAT},\"kdf\":{{\"n\":{},\"name\":\"scrypt\",\"p\":{},\"r\":{},\
             \"salt\":\"{}\"}},\"key_check\":\"{key_check}\",\"nonce_prefix\":\"{}\"}}",
            utc_iso(self.created_at),
            1u64 << self.kdf.log_n,
            self.kdf.p,
            self.kdf.r,
            STANDARD.encode(self.salt),
            STANDARD.encode(self.nonce_prefix),
        )
    }

    /// The length of a sealed file of `plain_bytes` plaintext bytes.
    pub fn sealed_len(&self, plain_bytes: u64) -> u64 {
        let head = 12 + self.header(&"0".repeat(64)).len() as u64;
        let chunk = CHUNK_BYTES as u64;
        let records = plain_bytes.saturating_sub(1) / chunk + 1;
        head + plain_bytes + records * (RECORD_HEAD_BYTES + TAG_BYTES) as u64
    }
}

/// `datetime.isoformat()` of a UTC time with `+00:00` as `Z`.
fn utc_iso(at: SystemTime) -> String {
    let since = at.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = since.as_secs();
    let micros = since.subsec_micros();
    let (year, month, day) = civil_from_days(secs / 86_400);
    let of_day = secs % 86_400;
    let time = format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
        of_day / 3600,
        of_day / 60 % 60,
        of_day % 60
    );
    if micros == 0 {
        format!("{time}Z")
    } else {
        format!("{time}.{micros:06}Z")
    }
}

/// Year, month and day of a day count since 1970-01-01 (H. Hinnant's `civil_from_days`).
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

/// Why a sealed file does not open. Each is the API code of the same name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SealError {
    WrongPassword,
    /// The head is unreadable, too long, or asks scrypt for too much.
    BundleInvalid,
    /// Not a sealed file, or a format, cipher or chunk size this GCS does not read.
    BundleUnsupported,
    /// A record does not authenticate, the final record is missing, or bytes follow it.
    BundleTampered,
}

impl SealError {
    /// The seal error an [`OpeningReader`] read failed with. `None` for any other error, such as
    /// the drive's.
    pub fn of(error: &io::Error) -> Option<SealError> {
        error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<SealError>())
            .copied()
    }

    pub fn code(self) -> &'static str {
        match self {
            SealError::WrongPassword => "wrong_password",
            SealError::BundleInvalid => "bundle_invalid",
            SealError::BundleUnsupported => "bundle_unsupported",
            SealError::BundleTampered => "bundle_tampered",
        }
    }

    fn into_io(self) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, self)
    }
}

impl fmt::Display for SealError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for SealError {}

/// The AES key and the key check, from a 64-byte scrypt of the password.
fn derive(password: &str, salt: &[u8], kdf: Kdf) -> io::Result<(Aes256Gcm, String)> {
    use sha2::Digest as _;

    let params = scrypt::Params::new(kdf.log_n, kdf.r, kdf.p)
        .map_err(|_| SealError::BundleInvalid.into_io())?;
    let mut material = Zeroizing::new([0u8; 64]);
    scrypt::scrypt(password.as_bytes(), salt, &params, material.as_mut_slice())
        .expect("64 bytes is a valid scrypt output length");
    let cipher = Aes256Gcm::new_from_slice(&material[..32]).expect("an AES-256 key is 32 bytes");
    let check = Sha256::new()
        .chain_update(KEY_CHECK_LABEL)
        .chain_update(&material[32..])
        .finalize();
    Ok((cipher, hex::encode(check)))
}

fn nonce(prefix: &[u8; PREFIX_BYTES], index: u32, last: bool) -> Nonce<Aes256Gcm> {
    let mut nonce = [0u8; 12];
    nonce[..PREFIX_BYTES].copy_from_slice(prefix);
    nonce[PREFIX_BYTES..11].copy_from_slice(&index.to_be_bytes());
    nonce[11] = u8::from(last);
    Nonce::<Aes256Gcm>::from(nonce)
}

/// Seals what is written to it into `sink`. [`SealingWriter::finish`] writes the final record;
/// a writer dropped without it leaves a file every reader refuses.
pub struct SealingWriter<W: Write> {
    sink: W,
    cipher: Aes256Gcm,
    prefix: [u8; PREFIX_BYTES],
    head: Vec<u8>,
    buffer: Vec<u8>,
    index: u32,
}

impl<W: Write> SealingWriter<W> {
    /// Derives the key and writes the head.
    pub fn new(mut sink: W, password: &str, params: &SealParams) -> io::Result<SealingWriter<W>> {
        let (cipher, key_check) = derive(password, &params.salt, params.kdf)?;
        let header = params.header(&key_check);
        let length = u32::try_from(header.len()).expect("a header fits in a u32");
        let mut head = MAGIC.to_vec();
        head.extend_from_slice(&length.to_be_bytes());
        head.extend_from_slice(header.as_bytes());
        sink.write_all(&head)?;
        Ok(SealingWriter {
            sink,
            cipher,
            prefix: params.nonce_prefix,
            head,
            buffer: Vec::with_capacity(CHUNK_BYTES + TAG_BYTES),
            index: 0,
        })
    }

    /// Seals what is buffered as the final record and answers the sink.
    pub fn finish(mut self) -> io::Result<W> {
        self.emit(true)?;
        self.sink.flush()?;
        Ok(self.sink)
    }

    fn emit(&mut self, last: bool) -> io::Result<()> {
        let nonce = nonce(&self.prefix, self.index, last);
        self.cipher
            .encrypt_in_place(&nonce, &self.head, &mut self.buffer)
            .map_err(|_| io::Error::other("a record could not be sealed"))?;
        let length = u32::try_from(self.buffer.len()).expect("a record fits in a u32");
        let mut record = Vec::with_capacity(RECORD_HEAD_BYTES + self.buffer.len());
        record.push(u8::from(last));
        record.extend_from_slice(&length.to_be_bytes());
        record.extend_from_slice(&self.buffer);
        self.buffer.clear();
        self.sink.write_all(&record)?;
        self.index = self
            .index
            .checked_add(1)
            .ok_or_else(|| io::Error::other("too many records"))?;
        Ok(())
    }
}

impl<W: Write> Write for SealingWriter<W> {
    fn write(&mut self, mut buf: &[u8]) -> io::Result<usize> {
        let written = buf.len();
        while !buf.is_empty() {
            if self.buffer.len() == CHUNK_BYTES {
                self.emit(false)?;
            }
            let take = (CHUNK_BYTES - self.buffer.len()).min(buf.len());
            self.buffer.extend_from_slice(&buf[..take]);
            buf = &buf[take..];
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.sink.flush()
    }
}

/// Reads until `buf` is full or the source ends. Answers how much it read.
fn fill(source: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut read = 0;
    while read < buf.len() {
        match source.read(&mut buf[read..]) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(read)
}

/// What the head says, checked.
struct Header {
    kdf: Kdf,
    salt: Vec<u8>,
    prefix: [u8; PREFIX_BYTES],
    key_check: String,
}

impl Header {
    fn parse(text: &[u8]) -> Result<Header, SealError> {
        let document: Value = serde_json::from_slice(text).map_err(|_| SealError::BundleInvalid)?;
        let Some(document) = document.as_object() else {
            return Err(SealError::BundleUnsupported);
        };
        if document.get("format").and_then(Value::as_u64) != Some(FORMAT) {
            return Err(SealError::BundleUnsupported);
        }
        let kdf = document.get("kdf").and_then(Value::as_object);
        let supported = kdf.is_some_and(|kdf| kdf.get("name") == Some(&Value::from("scrypt")))
            && document.get("cipher") == Some(&Value::from(CIPHER))
            && document.get("chunk_bytes").and_then(Value::as_u64) == Some(CHUNK_BYTES as u64);
        let Some(kdf) = kdf.filter(|_| supported) else {
            return Err(SealError::BundleUnsupported);
        };
        let number = |key: &str| kdf.get(key).and_then(Value::as_u64);
        let (Some(n), Some(r), Some(p)) = (number("n"), number("r"), number("p")) else {
            return Err(SealError::BundleInvalid);
        };
        let affordable = n >= 2
            && n.is_power_of_two()
            && r >= 1
            && (1..=u64::from(MAX_KDF_P)).contains(&p)
            && 128u128 * u128::from(n) * u128::from(r) <= u128::from(MAX_KDF_MEMORY_BYTES);
        if !affordable {
            return Err(SealError::BundleInvalid);
        }
        let key_check = document
            .get("key_check")
            .and_then(Value::as_str)
            .filter(|check| check.len() == 64)
            .ok_or(SealError::BundleInvalid)?;
        let decoded = |value: Option<&Value>, len: usize| {
            value
                .and_then(Value::as_str)
                .and_then(|text| STANDARD.decode(text).ok())
                .filter(|raw| raw.len() == len)
                .ok_or(SealError::BundleInvalid)
        };
        let salt = decoded(kdf.get("salt"), SALT_BYTES)?;
        let prefix = decoded(document.get("nonce_prefix"), PREFIX_BYTES)?;
        Ok(Header {
            kdf: Kdf {
                log_n: u8::try_from(n.trailing_zeros()).expect("a u64 has at most 64 bits"),
                r: u32::try_from(r).map_err(|_| SealError::BundleInvalid)?,
                p: u32::try_from(p).expect("p is at most 4"),
            },
            salt,
            prefix: prefix.try_into().expect("checked to be 7 bytes"),
            key_check: key_check.to_owned(),
        })
    }
}

enum Opening {
    Records,
    Ended,
    Failed(SealError),
}

/// Opens a sealed file. Reads answer plaintext only from records that authenticated, and end
/// only after the final record and the end of `source`. A failed read carries its
/// [`SealError`] (see [`SealError::of`]); an error of `source` comes back as it was.
pub struct OpeningReader<R: Read> {
    source: R,
    cipher: Aes256Gcm,
    prefix: [u8; PREFIX_BYTES],
    head: Vec<u8>,
    index: u32,
    plain: Vec<u8>,
    at: usize,
    state: Opening,
}

impl<R: Read> OpeningReader<R> {
    /// Reads and checks the head, then derives the key and checks the password. A refusal carries
    /// its [`SealError`]; an error of `source` comes back as it was.
    pub fn new(mut source: R, password: &str) -> io::Result<OpeningReader<R>> {
        let mut head = vec![0u8; 12];
        if fill(&mut source, &mut head[..8])? != 8 || head[..8] != MAGIC[..] {
            return Err(SealError::BundleUnsupported.into_io());
        }
        if fill(&mut source, &mut head[8..])? != 4 {
            return Err(SealError::BundleInvalid.into_io());
        }
        let length = u32::from_be_bytes(head[8..12].try_into().expect("4 bytes")) as usize;
        if length == 0 || length > MAX_HEADER_BYTES {
            return Err(SealError::BundleInvalid.into_io());
        }
        head.resize(12 + length, 0);
        if fill(&mut source, &mut head[12..])? != length {
            return Err(SealError::BundleInvalid.into_io());
        }
        let header = Header::parse(&head[12..]).map_err(SealError::into_io)?;
        let (cipher, key_check) = derive(password, &header.salt, header.kdf)?;
        if !bool::from(key_check.as_bytes().ct_eq(header.key_check.as_bytes())) {
            return Err(SealError::WrongPassword.into_io());
        }
        Ok(OpeningReader {
            source,
            cipher,
            prefix: header.prefix,
            head,
            index: 0,
            plain: Vec::new(),
            at: 0,
            state: Opening::Records,
        })
    }

    /// Reads, authenticates and holds the next record. After the final one, checks that the
    /// source ends.
    fn next_record(&mut self) -> io::Result<()> {
        let mut record_head = [0u8; RECORD_HEAD_BYTES];
        if fill(&mut self.source, &mut record_head)? != RECORD_HEAD_BYTES {
            return Err(SealError::BundleTampered.into_io());
        }
        let last = match record_head[0] {
            0 => false,
            1 => true,
            _ => return Err(SealError::BundleTampered.into_io()),
        };
        let length = u32::from_be_bytes(record_head[1..].try_into().expect("4 bytes")) as usize;
        if !(TAG_BYTES..=CHUNK_BYTES + TAG_BYTES).contains(&length) {
            return Err(SealError::BundleTampered.into_io());
        }
        self.plain.clear();
        self.plain.resize(length, 0);
        self.at = 0;
        if fill(&mut self.source, &mut self.plain)? != length {
            self.plain.clear();
            return Err(SealError::BundleTampered.into_io());
        }
        let nonce = nonce(&self.prefix, self.index, last);
        if self
            .cipher
            .decrypt_in_place(&nonce, &self.head, &mut self.plain)
            .is_err()
        {
            self.plain.clear();
            return Err(SealError::BundleTampered.into_io());
        }
        self.index = self.index.wrapping_add(1);
        if last {
            if fill(&mut self.source, &mut [0u8; 1])? != 0 {
                self.plain.clear();
                return Err(SealError::BundleTampered.into_io());
            }
            self.state = Opening::Ended;
        }
        Ok(())
    }
}

impl<R: Read> Read for OpeningReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.at == self.plain.len() {
            match self.state {
                Opening::Ended => return Ok(0),
                Opening::Failed(error) => return Err(error.into_io()),
                Opening::Records => {
                    if let Err(error) = self.next_record() {
                        if let Some(seal) = SealError::of(&error) {
                            self.state = Opening::Failed(seal);
                        }
                        return Err(error);
                    }
                }
            }
        }
        let take = buf.len().min(self.plain.len() - self.at);
        buf[..take].copy_from_slice(&self.plain[self.at..self.at + take]);
        self.at += take;
        Ok(take)
    }
}
