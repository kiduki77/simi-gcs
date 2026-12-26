//! The import table of a PE image, read from the file, and the version resource of a DLL.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

/// The DLL names the import directory lists, or `None` when `path` is no PE image.
pub(crate) fn imports(path: &Path) -> io::Result<Option<Vec<String>>> {
    let mut file = File::open(path)?;
    let mut image = Image { file: &mut file };
    let Some(header) = image.header()? else {
        return Ok(None);
    };
    let Some(mut offset) = header.offset(header.import_rva) else {
        return Ok(Some(Vec::new()));
    };
    let mut names = Vec::new();
    loop {
        let descriptor = image.bytes(offset, 20)?;
        if descriptor.iter().all(|byte| *byte == 0) {
            break;
        }
        let name_rva = u32::from_le_bytes(descriptor[12..16].try_into().expect("4 bytes"));
        let name = header
            .offset(name_rva)
            .map(|at| image.c_string(at))
            .transpose()?
            .ok_or_else(|| io::Error::other("an import name outside every section"))?;
        names.push(name);
        offset += 20;
    }
    Ok(Some(names))
}

struct Header {
    import_rva: u32,
    /// Virtual address, virtual size, raw offset and raw size of each section.
    sections: Vec<(u32, u32, u32, u32)>,
}

impl Header {
    fn offset(&self, rva: u32) -> Option<u64> {
        if rva == 0 {
            return None;
        }
        self.sections
            .iter()
            .find(|(address, virtual_size, _, raw_size)| {
                rva >= *address && rva < address + (*virtual_size).max(*raw_size)
            })
            .map(|(address, _, raw, _)| u64::from(rva - address + raw))
    }
}

struct Image<'a> {
    file: &'a mut File,
}

impl Image<'_> {
    fn bytes(&mut self, at: u64, len: usize) -> io::Result<Vec<u8>> {
        self.file.seek(SeekFrom::Start(at))?;
        let mut bytes = vec![0; len];
        self.file.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    fn c_string(&mut self, at: u64) -> io::Result<String> {
        self.file.seek(SeekFrom::Start(at))?;
        let mut name = Vec::new();
        let mut byte = [0u8];
        while name.len() < 512 {
            self.file.read_exact(&mut byte)?;
            if byte[0] == 0 {
                return Ok(String::from_utf8_lossy(&name).into_owned());
            }
            name.push(byte[0]);
        }
        Err(io::Error::other("an import name with no end"))
    }

    fn header(&mut self) -> io::Result<Option<Header>> {
        let len = self.file.metadata()?.len();
        if len < 0x40 || self.bytes(0, 2)? != b"MZ" {
            return Ok(None);
        }
        let le16 = |bytes: &[u8], at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
        let le32 = |bytes: &[u8], at: usize| {
            u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"))
        };
        let pe = u64::from(le32(&self.bytes(0x3c, 4)?, 0));
        if pe + 24 > len || self.bytes(pe, 4)? != b"PE\0\0" {
            return Ok(None);
        }
        let coff = self.bytes(pe + 4, 20)?;
        let sections = usize::from(le16(&coff, 2));
        let optional_size = usize::from(le16(&coff, 16));
        let optional = self.bytes(pe + 24, optional_size)?;
        let (count_at, directories_at) = match le16(&optional, 0) {
            0x20b => (108, 112),
            0x10b => (92, 96),
            _ => return Ok(None),
        };
        let directories = le32(&optional, count_at);
        let import_rva = if directories > 1 && optional.len() >= directories_at + 16 {
            le32(&optional, directories_at + 8)
        } else {
            0
        };
        let table = self.bytes(pe + 24 + optional_size as u64, sections * 40)?;
        let sections = table
            .chunks(40)
            .map(|section| {
                (
                    le32(section, 12),
                    le32(section, 8),
                    le32(section, 20),
                    le32(section, 16),
                )
            })
            .collect();
        Ok(Some(Header {
            import_rva,
            sections,
        }))
    }
}

/// The file version of a DLL's `VS_FIXEDFILEINFO`, as `a.b.c.d`.
pub(crate) fn file_version(bytes: &[u8]) -> Option<String> {
    const SIGNATURE: [u8; 4] = 0xfeef_04bd_u32.to_le_bytes();
    let at = bytes.windows(4).position(|window| window == SIGNATURE)?;
    let word = |offset: usize| -> Option<u32> {
        Some(u32::from_le_bytes(
            bytes.get(at + offset..at + offset + 4)?.try_into().ok()?,
        ))
    };
    let (high, low) = (word(8)?, word(12)?);
    Some(format!(
        "{}.{}.{}.{}",
        high >> 16,
        high & 0xffff,
        low >> 16,
        low & 0xffff
    ))
}
