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
#![expect(
    dead_code,
    reason = "G8-02 acceptance-test scaffolding; the implementation wires the seal and removes this"
)]

use std::io::{self, Read, Write};
use std::time::SystemTime;

#[cfg(test)]
mod tests;

pub const MAGIC: &[u8; 8] = b"DXSKYBK1";
pub const CHUNK_BYTES: usize = 4 * 1024 * 1024;
/// A header longer than this is refused.
pub const MAX_HEADER_BYTES: usize = 64 * 1024;
/// A reader refuses a header whose scrypt needs more memory than this (`128 · n · r`).
pub const MAX_KDF_MEMORY_BYTES: u64 = 128 * 1024 * 1024;
pub const MAX_KDF_P: u32 = 4;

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
    pub fn fresh(kdf: Kdf) -> SealParams {
        let _ = kdf;
        todo!("G8-02")
    }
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
        let _ = error;
        todo!("G8-02")
    }
}

/// Seals what is written to it into `sink`. [`SealingWriter::finish`] writes the final record;
/// a writer dropped without it leaves a file every reader refuses.
pub struct SealingWriter<W: Write> {
    sink: W,
}

impl<W: Write> SealingWriter<W> {
    /// Derives the key and writes the head.
    pub fn new(sink: W, password: &str, params: &SealParams) -> io::Result<SealingWriter<W>> {
        let _ = (sink, password, params);
        todo!("G8-02")
    }

    /// Seals what is buffered as the final record and answers the sink.
    pub fn finish(self) -> io::Result<W> {
        let _ = self.sink;
        todo!("G8-02")
    }
}

impl<W: Write> Write for SealingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = buf;
        todo!("G8-02")
    }

    fn flush(&mut self) -> io::Result<()> {
        todo!("G8-02")
    }
}

/// Opens a sealed file. Reads answer plaintext only from records that authenticated, and end
/// only after the final record and the end of `source`. A failed read carries its
/// [`SealError`] (see [`SealError::of`]); an error of `source` comes back as it was.
pub struct OpeningReader<R: Read> {
    source: R,
}

impl<R: Read> OpeningReader<R> {
    /// Reads and checks the head, then derives the key and checks the password. A refusal carries
    /// its [`SealError`]; an error of `source` comes back as it was.
    pub fn new(source: R, password: &str) -> io::Result<OpeningReader<R>> {
        let _ = (source, password);
        todo!("G8-02")
    }
}

impl<R: Read> Read for OpeningReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let _ = (buf, &mut self.source);
        todo!("G8-02")
    }
}
