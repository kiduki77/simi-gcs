//! The zip reader behind [`crate::package`]. It reads what Python 3.12's
//! `zipfile` reads, and refuses an archive whose headers claim more than a
//! `.dxmodel` may hold before it reads or allocates past them.
//!
//! The end record comes first: an entry count or central directory size
//! over the package limits is refused from those two numbers. The central
//! directory is then walked one record at a time, each allocation bounded
//! by a 16-bit length, and the walk stops at the record past the limit.

use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};

use crate::package::MAX_ENTRIES;
use crate::{Rejected, Stage};

const EOCD_SIGNATURE: &[u8; 4] = b"PK\x05\x06";
const EOCD_LEN: u64 = 22;
const MAX_COMMENT: u64 = 0xffff;
const ZIP64_LOCATOR_SIGNATURE: &[u8; 4] = b"PK\x06\x07";
const ZIP64_LOCATOR_LEN: u64 = 20;
const ZIP64_EOCD_SIGNATURE: &[u8; 4] = b"PK\x06\x06";
const ZIP64_EOCD_LEN: u64 = 56;
const CENTRAL_SIGNATURE: &[u8; 4] = b"PK\x01\x02";
const CENTRAL_LEN: u64 = 46;
const LOCAL_SIGNATURE: &[u8; 4] = b"PK\x03\x04";
const LOCAL_LEN: u64 = 30;
/// The largest central directory that can still hold [`MAX_ENTRIES`]
/// records: each is 46 bytes plus three 16-bit lengths.
const MAX_CENTRAL_BYTES: u64 = MAX_ENTRIES as u64 * (CENTRAL_LEN + 3 * 0xffff);
/// `zipfile.MAX_EXTRACT_VERSION`.
const MAX_EXTRACT_VERSION: u8 = 63;
const ZIP64_EXTRA: u16 = 0x0001;
const UNICODE_PATH_EXTRA: u16 = 0x7075;

pub(crate) const FLAG_ENCRYPTED: u16 = 1 << 0;
const FLAG_DATA_DESCRIPTOR: u16 = 1 << 3;
const FLAG_COMPRESSED_PATCH: u16 = 1 << 5;
const FLAG_STRONG_ENCRYPTION: u16 = 1 << 6;
const FLAG_UTF8: u16 = 1 << 11;
const METHOD_STORED: u16 = 0;
const METHOD_DEFLATED: u16 = 8;

/// Code page 437, bytes 0x80..=0xFF: names without the UTF-8 flag.
const CP437_HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»\
░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";

/// One central directory record, sizes already widened by its ZIP64 field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    /// The name as Python decodes it: UTF-8 under flag bit 11, else cp437.
    pub name: String,
    pub flags: u16,
    pub method: u16,
    pub crc32: u32,
    pub compressed_size: u64,
    pub size: u64,
    pub external_attr: u32,
    /// The record carries an Info-ZIP Unicode Path field (0x7075), which
    /// Python would read as the entry's real name.
    pub unicode_path: bool,
    /// Where the local header starts, after prepended data is accounted
    /// for. Negative when the archive lies about its offsets.
    header_offset: i128,
    /// Where the next local header or the central directory starts. An
    /// entry's data must end by then.
    end_offset: u64,
}

pub(crate) struct Archive<R> {
    reader: R,
    pub entries: Vec<Entry>,
}

fn reject(reason: &str) -> Rejected {
    Rejected::new(Stage::Package, reason)
}

fn not_a_zip<T>(_: T) -> Rejected {
    reject("not_a_zip")
}

fn corrupt<T>(_: T) -> Rejected {
    reject("corrupt_entry")
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"))
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"))
}

fn read_at<R: Read + Seek>(reader: &mut R, at: u64, buf: &mut [u8]) -> io::Result<()> {
    reader.seek(SeekFrom::Start(at))?;
    reader.read_exact(buf)
}

fn decode_name(raw: &[u8], flags: u16) -> Option<String> {
    if flags & FLAG_UTF8 != 0 {
        return String::from_utf8(raw.to_vec()).ok();
    }
    Some(
        raw.iter()
            .map(|&byte| match byte {
                0..=0x7f => char::from(byte),
                _ => CP437_HIGH
                    .chars()
                    .nth(usize::from(byte - 0x80))
                    .expect("cp437 has 128 high characters"),
            })
            .collect(),
    )
}

/// `zipfile._EndRecData`: the end record either closes the file or sits in
/// its last 64 KiB, found by a backward search.
fn find_end_record<R: Read + Seek>(reader: &mut R, len: u64) -> Result<(u64, [u8; 22]), Rejected> {
    let mut record = [0u8; EOCD_LEN as usize];
    if len < EOCD_LEN {
        return Err(reject("not_a_zip"));
    }
    read_at(reader, len - EOCD_LEN, &mut record).map_err(not_a_zip)?;
    if &record[..4] == EOCD_SIGNATURE && record[20..] == [0, 0] {
        return Ok((len - EOCD_LEN, record));
    }
    let window_start = len.saturating_sub(MAX_COMMENT + EOCD_LEN);
    let mut window = vec![0u8; usize::try_from(len - window_start).expect("at most 64 KiB")];
    read_at(reader, window_start, &mut window).map_err(not_a_zip)?;
    let found = window
        .windows(4)
        .rposition(|bytes| bytes == EOCD_SIGNATURE)
        .ok_or_else(|| reject("not_a_zip"))?;
    record.copy_from_slice(
        window
            .get(found..found + EOCD_LEN as usize)
            .ok_or_else(|| reject("not_a_zip"))?,
    );
    Ok((window_start + found as u64, record))
}

/// The numbers the end records declare.
struct Directory {
    entries: u64,
    size: u64,
    offset: u64,
    /// Where the central directory must end: the ZIP64 end record, or the
    /// end record when there is none.
    end: u64,
}

/// `zipfile._EndRecData64`: a ZIP64 locator right before the end record
/// means the ZIP64 end record right before it holds the real numbers.
fn read_directory<R: Read + Seek>(reader: &mut R, len: u64) -> Result<Directory, Rejected> {
    let (at, record) = find_end_record(reader, len)?;
    let mut directory = Directory {
        entries: u64::from(u16_at(&record, 8).max(u16_at(&record, 10))),
        size: u64::from(u32_at(&record, 12)),
        offset: u64::from(u32_at(&record, 16)),
        end: at,
    };
    let Some(locator_at) = at.checked_sub(ZIP64_LOCATOR_LEN) else {
        return Ok(directory);
    };
    let mut locator = [0u8; ZIP64_LOCATOR_LEN as usize];
    read_at(reader, locator_at, &mut locator).map_err(not_a_zip)?;
    if &locator[..4] != ZIP64_LOCATOR_SIGNATURE {
        return Ok(directory);
    }
    if u32_at(&locator, 4) != 0 || u32_at(&locator, 16) > 1 {
        return Err(reject("not_a_zip"));
    }
    let zip64_at = locator_at
        .checked_sub(ZIP64_EOCD_LEN)
        .ok_or_else(|| reject("not_a_zip"))?;
    let mut zip64 = [0u8; ZIP64_EOCD_LEN as usize];
    read_at(reader, zip64_at, &mut zip64).map_err(not_a_zip)?;
    if &zip64[..4] == ZIP64_EOCD_SIGNATURE {
        directory = Directory {
            entries: u64_at(&zip64, 24).max(u64_at(&zip64, 32)),
            size: u64_at(&zip64, 40),
            offset: u64_at(&zip64, 48),
            end: zip64_at,
        };
    }
    Ok(directory)
}

/// The fields of a ZIP64 extra field (0x0001) that replace 32-bit values
/// set to 0xFFFFFFFF, in the order the format stores them.
fn take_zip64(data: &mut &[u8], value: &mut u64) -> Result<(), ()> {
    if *value != u64::from(u32::MAX) && *value != u64::MAX {
        return Ok(());
    }
    let (head, rest) = data.split_first_chunk::<8>().ok_or(())?;
    *value = u64::from_le_bytes(*head);
    *data = rest;
    Ok(())
}

/// Walks extra fields the way `ZipInfo._decodeExtra` does: a field that
/// runs past the end is an error, a short tail is ignored. Returns whether
/// a Unicode Path field was present.
fn decode_extra(extra: &[u8], sizes: &mut [&mut u64]) -> Result<bool, ()> {
    let mut unicode_path = false;
    let mut rest = extra;
    while rest.len() >= 4 {
        let id = u16_at(rest, 0);
        let len = usize::from(u16_at(rest, 2));
        let mut data = rest.get(4..4 + len).ok_or(())?;
        match id {
            ZIP64_EXTRA => {
                for value in sizes.iter_mut() {
                    take_zip64(&mut data, value)?;
                }
            }
            UNICODE_PATH_EXTRA => unicode_path = true,
            _ => {}
        }
        rest = &rest[4 + len..];
    }
    Ok(unicode_path)
}

fn read_vec(reader: &mut impl Read, len: u16) -> io::Result<Vec<u8>> {
    let mut data = vec![0u8; usize::from(len)];
    reader.read_exact(&mut data)?;
    Ok(data)
}

fn read_central_record(reader: &mut impl Read, concat: i128) -> Result<(Entry, u64), Rejected> {
    let mut fixed = [0u8; CENTRAL_LEN as usize];
    reader.read_exact(&mut fixed).map_err(not_a_zip)?;
    if &fixed[..4] != CENTRAL_SIGNATURE {
        return Err(reject("not_a_zip"));
    }
    let name_len = u16_at(&fixed, 28);
    let extra_len = u16_at(&fixed, 30);
    let comment_len = u16_at(&fixed, 32);
    let raw_name = read_vec(reader, name_len).map_err(not_a_zip)?;
    let extra = read_vec(reader, extra_len).map_err(not_a_zip)?;
    let comment = io::copy(&mut reader.take(u64::from(comment_len)), &mut io::sink());
    if comment.map_err(not_a_zip)? != u64::from(comment_len) {
        return Err(reject("not_a_zip"));
    }
    if fixed[6] > MAX_EXTRACT_VERSION {
        return Err(reject("not_a_zip"));
    }
    let flags = u16_at(&fixed, 8);
    let name = decode_name(&raw_name, flags).ok_or_else(|| reject("invalid_entry_name"))?;
    let mut size = u64::from(u32_at(&fixed, 24));
    let mut compressed_size = u64::from(u32_at(&fixed, 20));
    let mut header_offset = u64::from(u32_at(&fixed, 42));
    let unicode_path = decode_extra(
        &extra,
        &mut [&mut size, &mut compressed_size, &mut header_offset],
    )
    .map_err(not_a_zip)?;
    let entry = Entry {
        name,
        flags,
        method: u16_at(&fixed, 10),
        crc32: u32_at(&fixed, 16),
        compressed_size,
        size,
        external_attr: u32_at(&fixed, 38),
        unicode_path,
        header_offset: i128::from(header_offset) + concat,
        end_offset: 0,
    };
    let record_len =
        CENTRAL_LEN + u64::from(name_len) + u64::from(extra_len) + u64::from(comment_len);
    Ok((entry, record_len))
}

impl<R: Read + Seek> Archive<R> {
    /// `zipfile.ZipFile(path)`: reads the end records and the central
    /// directory.
    pub(crate) fn open(mut reader: R) -> Result<Archive<R>, Rejected> {
        let len = reader.seek(SeekFrom::End(0)).map_err(not_a_zip)?;
        let directory = read_directory(&mut reader, len)?;
        if directory.entries > MAX_ENTRIES as u64 || directory.size > MAX_CENTRAL_BYTES {
            return Err(reject("too_many_entries"));
        }
        // Python trusts the size, not the offset: the directory ends where
        // the end records start, and the difference shifts every offset,
        // so data prepended to the zip is skipped.
        let start = directory
            .end
            .checked_sub(directory.size)
            .ok_or_else(|| reject("not_a_zip"))?;
        let concat = i128::from(start) - i128::from(directory.offset);
        reader.seek(SeekFrom::Start(start)).map_err(not_a_zip)?;
        let mut central = BufReader::new((&mut reader).take(directory.size));
        let mut entries: Vec<Entry> = Vec::new();
        let mut walked = 0u64;
        while walked < directory.size {
            if entries.len() == MAX_ENTRIES {
                return Err(reject("too_many_entries"));
            }
            let (entry, record_len) = read_central_record(&mut central, concat)?;
            entries.push(entry);
            walked += record_len;
        }
        drop(central);
        let offsets: Vec<i128> = entries.iter().map(|entry| entry.header_offset).collect();
        for (index, entry) in entries.iter_mut().enumerate() {
            let next = offsets
                .iter()
                .enumerate()
                .filter(|&(other, &offset)| other != index && offset >= entry.header_offset)
                .map(|(_, &offset)| offset)
                .min();
            entry.end_offset = next.map_or(start, |offset| u64::try_from(offset).unwrap_or(0));
        }
        Ok(Archive { reader, entries })
    }

    /// `ZipFile.open(entry).read()`: checks the local header against the
    /// central directory and copies the entry to `out`. The entry must yield
    /// exactly its declared size with the declared CRC-32; at most one byte
    /// past the declared size is ever decompressed.
    pub(crate) fn copy_entry(
        &mut self,
        index: usize,
        out: &mut impl Write,
    ) -> Result<(), Rejected> {
        let entry = &self.entries[index];
        if entry.flags & (FLAG_COMPRESSED_PATCH | FLAG_STRONG_ENCRYPTION) != 0 {
            return Err(reject("corrupt_entry"));
        }
        let start = u64::try_from(entry.header_offset).map_err(corrupt)?;
        let mut fixed = [0u8; LOCAL_LEN as usize];
        read_at(&mut self.reader, start, &mut fixed).map_err(corrupt)?;
        if &fixed[..4] != LOCAL_SIGNATURE {
            return Err(reject("corrupt_entry"));
        }
        let flags = u16_at(&fixed, 6);
        let name_len = u16_at(&fixed, 26);
        let extra_len = u16_at(&fixed, 28);
        let raw_name = read_vec(&mut self.reader, name_len).map_err(corrupt)?;
        let extra = read_vec(&mut self.reader, extra_len).map_err(corrupt)?;
        if decode_name(&raw_name, flags).as_ref() != Some(&entry.name) {
            return Err(reject("corrupt_entry"));
        }
        let data_start = start + LOCAL_LEN + u64::from(name_len) + u64::from(extra_len);
        if data_start.saturating_add(entry.compressed_size) > entry.end_offset {
            return Err(reject("corrupt_entry"));
        }
        if u16_at(&fixed, 8) != entry.method {
            return Err(reject("corrupt_entry"));
        }
        if flags & FLAG_DATA_DESCRIPTOR == 0 {
            let mut size = u64::from(u32_at(&fixed, 22));
            let mut compressed_size = u64::from(u32_at(&fixed, 18));
            decode_extra(&extra, &mut [&mut size, &mut compressed_size]).map_err(corrupt)?;
            if (u32_at(&fixed, 14), compressed_size, size)
                != (entry.crc32, entry.compressed_size, entry.size)
            {
                return Err(reject("corrupt_entry"));
            }
        }
        let raw = (&mut self.reader).take(entry.compressed_size);
        match entry.method {
            METHOD_STORED => drain(raw, entry, out),
            METHOD_DEFLATED => drain(flate2::read::DeflateDecoder::new(raw), entry, out),
            _ => Err(reject("corrupt_entry")),
        }
    }
}

fn drain(source: impl Read, entry: &Entry, out: &mut impl Write) -> Result<(), Rejected> {
    let mut source = source.take(entry.size.saturating_add(1));
    let mut crc = crc32fast::Hasher::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut copied = 0u64;
    loop {
        let n = match source.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(reject("corrupt_entry")),
        };
        crc.update(&buf[..n]);
        out.write_all(&buf[..n]).map_err(corrupt)?;
        copied += n as u64;
    }
    if copied != entry.size || crc.finalize() != entry.crc32 {
        return Err(reject("corrupt_entry"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn cp437_matches_python() {
        assert_eq!(CP437_HIGH.chars().count(), 128);
        assert_eq!(decode_name(b"\x80\x9e\xe1\xff", 0).unwrap(), "Ç₧ß\u{a0}");
        assert_eq!(decode_name("é".as_bytes(), FLAG_UTF8).unwrap(), "é");
        assert_eq!(decode_name(b"\xff", FLAG_UTF8), None);
    }

    /// A central directory of `records` stored, empty entries named
    /// `e0000000`, `e0000001`, ..., built on demand, whose end record
    /// declares `declared_entries` and `declared_size`. The local headers
    /// are left out: nothing reads them.
    struct ManyEntries {
        records: u64,
        declared_entries: u16,
        declared_size: u32,
        pos: u64,
        bytes_read: u64,
    }

    const RECORD_LEN: u64 = CENTRAL_LEN + 8;

    impl ManyEntries {
        fn len(&self) -> u64 {
            self.records * RECORD_LEN + EOCD_LEN
        }

        fn byte(&self, at: u64) -> u8 {
            let directory = self.records * RECORD_LEN;
            if at >= directory {
                let mut end = Vec::from(*EOCD_SIGNATURE);
                end.extend_from_slice(&[0; 4]);
                end.extend_from_slice(&self.declared_entries.to_le_bytes());
                end.extend_from_slice(&self.declared_entries.to_le_bytes());
                end.extend_from_slice(&self.declared_size.to_le_bytes());
                end.extend_from_slice(&0u32.to_le_bytes());
                end.extend_from_slice(&[0; 2]);
                return end[(at - directory) as usize];
            }
            let index = at / RECORD_LEN;
            let mut record = Vec::from(*CENTRAL_SIGNATURE);
            record.extend_from_slice(&[20, 3, 20, 0]);
            record.extend_from_slice(&[0; 20]);
            record.extend_from_slice(&8u16.to_le_bytes());
            record.extend_from_slice(&[0; 16]);
            record.extend_from_slice(format!("e{index:07}").as_bytes());
            record[(at % RECORD_LEN) as usize]
        }
    }

    impl Read for ManyEntries {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = (buf.len() as u64).min(self.len().saturating_sub(self.pos)) as usize;
            for (offset, slot) in buf[..n].iter_mut().enumerate() {
                *slot = self.byte(self.pos + offset as u64);
            }
            self.pos += n as u64;
            self.bytes_read += n as u64;
            Ok(n)
        }
    }

    impl Seek for ManyEntries {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.pos = match to {
                SeekFrom::Start(at) => at,
                SeekFrom::End(delta) => self.len().checked_add_signed(delta).expect("in range"),
                SeekFrom::Current(delta) => self.pos.checked_add_signed(delta).expect("in range"),
            };
            Ok(self.pos)
        }
    }

    fn many(records: u64, declared_entries: u16, declared_size: u64) -> ManyEntries {
        ManyEntries {
            records,
            declared_entries,
            declared_size: u32::try_from(declared_size).unwrap_or(u32::MAX),
            pos: 0,
            bytes_read: 0,
        }
    }

    fn open_reason(archive: &mut ManyEntries) -> String {
        match Archive::open(archive) {
            Ok(opened) => format!("{} entries", opened.entries.len()),
            Err(rejected) => rejected.reason,
        }
    }

    #[test]
    fn the_generated_directory_is_a_zip() {
        let mut small = many(3, 3, 3 * RECORD_LEN);
        let archive = Archive::open(&mut small).unwrap();
        let names: Vec<&str> = archive.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["e0000000", "e0000001", "e0000002"]);
    }

    const MILLION: u64 = 1_000_000;

    #[test]
    fn a_million_entries_are_refused_from_the_end_record() {
        let mut honest = many(MILLION, u16::MAX, MILLION * RECORD_LEN);
        assert_eq!(open_reason(&mut honest), "too_many_entries");
        assert!(honest.bytes_read <= 64, "read {} bytes", honest.bytes_read);

        let mut hundred = many(100, 100, 100 * RECORD_LEN);
        assert_eq!(open_reason(&mut hundred), "too_many_entries");
        assert!(
            hundred.bytes_read <= 64,
            "read {} bytes",
            hundred.bytes_read
        );
    }

    #[test]
    fn a_central_directory_too_big_for_the_limit_is_refused_unread() {
        let mut lying_count = many(MILLION, 3, MILLION * RECORD_LEN);
        assert_eq!(open_reason(&mut lying_count), "too_many_entries");
        assert!(
            lying_count.bytes_read <= 64,
            "read {} bytes",
            lying_count.bytes_read
        );
    }

    #[test]
    fn the_walk_stops_at_the_first_record_past_the_limit() {
        let mut lying_both = many(MILLION, 3, 1000 * RECORD_LEN);
        assert_eq!(open_reason(&mut lying_both), "too_many_entries");
        assert!(
            lying_both.bytes_read <= 16 * 1024,
            "read {} bytes",
            lying_both.bytes_read
        );
    }

    #[test]
    fn a_short_file_is_not_a_zip() {
        let mut empty = Cursor::new(Vec::new());
        assert_eq!(Archive::open(&mut empty).err().unwrap().reason, "not_a_zip");
    }
}
