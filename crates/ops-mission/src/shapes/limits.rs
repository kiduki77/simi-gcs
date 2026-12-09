//! How much of an untrusted file the readers take, and zip archives opened under those limits.

use std::io::{Cursor, Read};

use super::ImportRefusal;

const MIB: u64 = 1024 * 1024;
pub const MAX_FILE_BYTES: u64 = 20 * MIB;
/// The most all entries read from one archive may unpack to, together.
pub const MAX_UNPACKED_BYTES: u64 = 100 * MIB;
pub const MAX_ENTRIES: usize = 64;
pub const MAX_FEATURES: usize = 5000;
pub const MAX_VERTICES: usize = 20_000;
/// The most bytes the response JSON of one import may take.
pub const MAX_RESULT_BYTES: u64 = 32 * MIB;
/// The most elements a KML document may nest, its root included.
pub const MAX_XML_DEPTH: usize = 64;

/// A zip archive whose every entry name stays inside it. Reading counts unpacked bytes as they
/// come, so a declared size that lies cannot get past [`MAX_UNPACKED_BYTES`].
pub(super) struct Archive<'a> {
    zip: zip::ZipArchive<Cursor<&'a [u8]>>,
    names: Vec<String>,
    unpacked: u64,
}

impl<'a> Archive<'a> {
    pub(super) fn open(bytes: &'a [u8]) -> Result<Self, ImportRefusal> {
        let zip =
            zip::ZipArchive::new(Cursor::new(bytes)).map_err(|_| ImportRefusal::InvalidFile)?;
        if zip.len() > MAX_ENTRIES {
            return Err(ImportRefusal::TooManyEntries);
        }
        let names = (0..zip.len())
            .map(|index| match zip.name_for_index(index) {
                Some(Ok(name)) if stays_inside(&name) => Ok(name.into_owned()),
                _ => Err(ImportRefusal::InvalidFile),
            })
            .collect::<Result<_, _>>()?;
        Ok(Archive {
            zip,
            names,
            unpacked: 0,
        })
    }

    /// Entry names in archive order, `/` separated.
    pub(super) fn names(&self) -> &[String] {
        &self.names
    }

    pub(super) fn read(&mut self, index: usize) -> Result<Vec<u8>, ImportRefusal> {
        let entry = self
            .zip
            .by_index(index)
            .map_err(|_| ImportRefusal::InvalidFile)?;
        let room = MAX_UNPACKED_BYTES - self.unpacked;
        let mut bytes = Vec::new();
        entry
            .take(room + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| ImportRefusal::InvalidFile)?;
        if bytes.len() as u64 > room {
            return Err(ImportRefusal::ArchiveTooLarge);
        }
        self.unpacked += bytes.len() as u64;
        Ok(bytes)
    }
}

/// A relative path with no parent step, drive, root, backslash or NUL. Nothing is written to
/// disk, but a name that would escape on extraction marks an archive built to attack.
fn stays_inside(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('/')
        && !name.contains(['\\', ':', '\0'])
        && name.split('/').all(|part| part != "..")
}

#[cfg(test)]
mod tests {
    use super::stays_inside;

    #[test]
    fn names_that_leave_the_archive_are_refused() {
        for name in ["doc.kml", "layers/a.shp", "a/./b.dbf", "a..b.kml"] {
            assert!(stays_inside(name), "{name}");
        }
        for name in [
            "../doc.kml",
            "a/../../b.shp",
            "/etc/passwd",
            "C:/x.kml",
            "..\\x.kml",
            "x\0.kml",
            "",
        ] {
            assert!(!stays_inside(name), "{name:?}");
        }
    }
}
