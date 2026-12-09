//! KMZ: a zip whose `doc.kml`, or failing that its first `.kml` entry, is the document.

use simi_geo::crs::HorizontalCrs;

use super::limits::Archive;
use super::{ImportRefusal, Shapes, kml};

pub(super) fn read(
    bytes: &[u8],
    shapes: &mut Shapes,
) -> Result<Option<HorizontalCrs>, ImportRefusal> {
    let mut archive = Archive::open(bytes)?;
    let names = archive.names();
    let index = names
        .iter()
        .position(|name| name == "doc.kml")
        .or_else(|| {
            names
                .iter()
                .position(|name| name.to_ascii_lowercase().ends_with(".kml"))
        })
        .ok_or(ImportRefusal::InvalidFile)?;
    let document = archive.read(index)?;
    kml::read(&document, shapes)
}
