//! Zipped ESRI shapefiles. Each `.shp` in the zip is a layer; its `.dbf` gives names and fields,
//! its `.cpg` the text encoding and its `.prj` the CRS. Every layer must name the same CRS, or all
//! must leave it to the request.

use std::collections::BTreeMap;
use std::sync::Arc;

use simi_geo::crs::{HorizontalCrs, PrjError};

use super::limits::Archive;
use super::{
    ImportRefusal, Properties, ShapeKind, Shapes, SourceShape, check_vertices, decode_text, limits,
    twice_area,
};

pub(super) fn read(
    bytes: &[u8],
    shapes: &mut Shapes,
) -> Result<Option<HorizontalCrs>, ImportRefusal> {
    let mut archive = Archive::open(bytes)?;
    let names = archive.names().to_vec();
    let find = |stem: &str, extension: &str| {
        let wanted = format!("{stem}.{extension}");
        names
            .iter()
            .position(|name| name.eq_ignore_ascii_case(&wanted))
    };
    let mut layers: Vec<(&str, usize)> = names
        .iter()
        .enumerate()
        .filter_map(|(at, name)| {
            let stem = name.get(..name.len().checked_sub(4)?)?;
            name[stem.len()..]
                .eq_ignore_ascii_case(".shp")
                .then_some((stem, at))
        })
        .collect();
    if layers.is_empty() {
        return Err(ImportRefusal::InvalidFile);
    }
    layers.sort_unstable();
    let mut layer_crs = Vec::with_capacity(layers.len());
    let mut index = 0;
    for (stem, at) in layers {
        let crs = find(stem, "prj")
            .map(|prj| prj_crs(&archive.read(prj)?))
            .transpose()?;
        layer_crs.push(crs);
        let encoding = find(stem, "cpg")
            .map(|cpg| archive.read(cpg).map(|bytes| decode_text(&bytes, None)))
            .transpose()?;
        let table = find(stem, "dbf")
            .map(|dbf| Table::open(archive.read(dbf)?, encoding.as_deref()))
            .transpose()?;
        read_layer(&archive.read(at)?, table.as_ref(), &mut index, shapes)?;
    }
    match &layer_crs[..] {
        [first, rest @ ..] if rest.iter().all(|crs| crs == first) => Ok(*first),
        _ => Err(ImportRefusal::InvalidFile),
    }
}

fn prj_crs(bytes: &[u8]) -> Result<HorizontalCrs, ImportRefusal> {
    HorizontalCrs::from_prj(&decode_text(bytes, None)).map_err(|error| match error {
        PrjError::Unreadable => ImportRefusal::InvalidFile,
        PrjError::Unsupported { name } => ImportRefusal::CrsUnsupported {
            crs: name.chars().take(64).collect(),
        },
    })
}

/// Little- and big-endian reads that fail instead of panicking past the end.
struct Bytes<'a>(&'a [u8]);

impl Bytes<'_> {
    fn array<const N: usize>(&self, at: usize) -> Result<[u8; N], ImportRefusal> {
        self.0
            .get(at..at.checked_add(N).ok_or(ImportRefusal::InvalidFile)?)
            .and_then(|slice| slice.try_into().ok())
            .ok_or(ImportRefusal::InvalidFile)
    }

    fn i32_be(&self, at: usize) -> Result<i32, ImportRefusal> {
        self.array(at).map(i32::from_be_bytes)
    }

    fn i32_le(&self, at: usize) -> Result<i32, ImportRefusal> {
        self.array(at).map(i32::from_le_bytes)
    }

    fn count_le(&self, at: usize) -> Result<usize, ImportRefusal> {
        usize::try_from(self.i32_le(at)?).map_err(|_| ImportRefusal::InvalidFile)
    }

    fn f64_le(&self, at: usize) -> Result<f64, ImportRefusal> {
        self.array(at).map(f64::from_le_bytes)
    }

    fn xy(&self, at: usize) -> Result<[f64; 2], ImportRefusal> {
        Ok([self.f64_le(at)?, self.f64_le(at + 8)?])
    }
}

const FILE_CODE: i32 = 9994;
const VERSION: i32 = 1000;
const HEADER_BYTES: usize = 100;

/// The records of one `.shp`. `index` counts features across layers.
fn read_layer(
    bytes: &[u8],
    table: Option<&Table<'_>>,
    index: &mut usize,
    shapes: &mut Shapes,
) -> Result<(), ImportRefusal> {
    let file = Bytes(bytes);
    if file.i32_be(0)? != FILE_CODE || file.i32_le(28)? != VERSION {
        return Err(ImportRefusal::InvalidFile);
    }
    let mut at = HEADER_BYTES;
    let mut ordinal = 0;
    while at < bytes.len() {
        let words =
            usize::try_from(file.i32_be(at + 4)?).map_err(|_| ImportRefusal::InvalidFile)?;
        let start = at + 8;
        let end = start + words * 2;
        let content = Bytes(bytes.get(start..end).ok_or(ImportRefusal::InvalidFile)?);
        let properties = table.map(|table| table.row(ordinal)).unwrap_or_default();
        let feature = Feature {
            index: *index,
            name: properties
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("name"))
                .map(|(_, value)| value.clone())
                .filter(|name| !name.is_empty()),
            properties: Arc::new(properties),
        };
        read_record(&content, &feature, shapes)?;
        *index += 1;
        ordinal += 1;
        at = end;
    }
    Ok(())
}

struct Feature {
    index: usize,
    name: Option<String>,
    properties: Properties,
}

impl Feature {
    fn shape(&self, kind: ShapeKind, points: Vec<[f64; 2]>) -> SourceShape {
        SourceShape {
            index: self.index,
            name: self.name.clone(),
            kind,
            points,
            properties: Arc::clone(&self.properties),
        }
    }
}

fn read_record(
    content: &Bytes<'_>,
    feature: &Feature,
    shapes: &mut Shapes,
) -> Result<(), ImportRefusal> {
    let index = feature.index;
    let shape_type = content.i32_le(0)?;
    let has_z = matches!(shape_type, 11 | 13 | 15 | 18);
    match shape_type {
        0 => {}
        1 | 11 | 21 => {
            if has_z {
                shapes.height(content.f64_le(20)?);
            }
            shapes.push(feature.shape(ShapeKind::Point, vec![content.xy(4)?]))?;
        }
        8 | 18 | 28 => {
            let count = content.count_le(36)?;
            check_vertices(index, count)?;
            let points = (0..count)
                .map(|i| content.xy(40 + 16 * i))
                .collect::<Result<Vec<_>, _>>()?;
            if has_z {
                heights(content, 40 + 16 * count, count, shapes)?;
            }
            for point in points {
                shapes.push(feature.shape(ShapeKind::Point, vec![point]))?;
            }
        }
        3 | 13 | 23 | 5 | 15 | 25 => {
            let parts = content.count_le(36)?;
            let count = content.count_le(40)?;
            if parts == 0 || parts > count {
                return Err(ImportRefusal::InvalidGeometry { index });
            }
            shapes.check_room(parts - 1)?;
            let points_at = 44 + 4 * parts;
            let mut starts = (0..parts)
                .map(|i| content.count_le(44 + 4 * i))
                .collect::<Result<Vec<_>, _>>()?;
            starts.push(count);
            if starts[0] != 0 || starts.windows(2).any(|pair| pair[0] >= pair[1]) {
                return Err(ImportRefusal::InvalidGeometry { index });
            }
            let mut rings = Vec::with_capacity(parts);
            for pair in starts.windows(2) {
                check_vertices(index, pair[1] - pair[0])?;
                let ring = (pair[0]..pair[1])
                    .map(|i| content.xy(points_at + 16 * i))
                    .collect::<Result<Vec<_>, _>>()?;
                rings.push(ring);
            }
            if has_z {
                heights(content, points_at + 16 * count, count, shapes)?;
            }
            let polygon = matches!(shape_type, 5 | 15 | 25);
            if polygon && rings.iter().any(|ring| twice_area(ring) > 0.0) {
                return Err(ImportRefusal::InvalidGeometry { index });
            }
            let kind = if polygon {
                ShapeKind::Polygon
            } else {
                ShapeKind::Polyline
            };
            for ring in rings {
                shapes.push(feature.shape(kind, ring))?;
            }
        }
        _ => return Err(ImportRefusal::InvalidGeometry { index }),
    }
    Ok(())
}

/// The Z array after the Z range at `at`.
fn heights(
    content: &Bytes<'_>,
    at: usize,
    count: usize,
    shapes: &mut Shapes,
) -> Result<(), ImportRefusal> {
    for i in 0..count {
        shapes.height(content.f64_le(at + 16 + 8 * i)?);
    }
    Ok(())
}

/// A dBASE table. A row is read when its `.shp` record is, so the table holds no more rows in
/// memory than the shapes that keep them.
struct Table<'e> {
    bytes: Vec<u8>,
    encoding: Option<&'e str>,
    /// Field names with their widths.
    fields: Vec<(String, usize)>,
    header: usize,
    row_bytes: usize,
    rows: usize,
}

impl<'e> Table<'e> {
    fn open(bytes: Vec<u8>, encoding: Option<&'e str>) -> Result<Self, ImportRefusal> {
        let invalid = ImportRefusal::InvalidFile;
        let file = Bytes(&bytes);
        let rows =
            usize::try_from(u32::from_le_bytes(file.array(4)?)).map_err(|_| invalid.clone())?;
        let header = usize::from(u16::from_le_bytes(file.array(8)?));
        let row_bytes = usize::from(u16::from_le_bytes(file.array(10)?));
        let mut fields = Vec::new();
        let mut at = 32;
        while at + 32 <= header {
            let descriptor = bytes.get(at..at + 32).ok_or(invalid.clone())?;
            if descriptor[0] == 0x0d {
                break;
            }
            let name = descriptor[..11]
                .split(|&b| b == 0)
                .next()
                .unwrap_or_default();
            fields.push((
                decode_text(name, encoding).trim().to_owned(),
                usize::from(descriptor[16]),
            ));
            at += 32;
        }
        if row_bytes != 1 + fields.iter().map(|(_, width)| width).sum::<usize>() {
            return Err(invalid);
        }
        let body = bytes.get(header..).ok_or(invalid.clone())?;
        if body.len() / row_bytes < rows {
            return Err(invalid);
        }
        if rows > limits::MAX_FEATURES {
            return Err(ImportRefusal::TooManyFeatures);
        }
        Ok(Table {
            bytes,
            encoding,
            fields,
            header,
            row_bytes,
            rows,
        })
    }

    /// Row `ordinal` as field name to trimmed text; none past the last row. A deleted row keeps
    /// its place, because the `.shp` record of the same order is its shape.
    fn row(&self, ordinal: usize) -> BTreeMap<String, String> {
        if ordinal >= self.rows {
            return BTreeMap::new();
        }
        let start = self.header + ordinal * self.row_bytes;
        let row = &self.bytes[start..start + self.row_bytes];
        let mut offset = 1;
        self.fields
            .iter()
            .map(|(name, width)| {
                let value = decode_text(&row[offset..offset + width], self.encoding);
                offset += width;
                (name.clone(), value.trim().to_owned())
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dbf_text_without_utf8_reads_as_cp949() {
        let mut dbf = vec![3, 126, 1, 1];
        dbf.extend(1u32.to_le_bytes());
        dbf.extend(65u16.to_le_bytes());
        dbf.extend(9u16.to_le_bytes());
        dbf.extend([0; 20]);
        let mut field = [0u8; 32];
        field[..4].copy_from_slice(b"NAME");
        field[11] = b'C';
        field[16] = 8;
        dbf.extend(field);
        dbf.push(0x0d);
        dbf.push(b' ');
        dbf.extend(b"\xb1\xb8\xbf\xaa A  ");
        let table = Table::open(dbf, None).unwrap();
        assert_eq!(table.row(0)["NAME"], "구역 A");
    }
}
