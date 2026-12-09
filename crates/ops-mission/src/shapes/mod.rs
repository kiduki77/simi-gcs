//! Boundary and line files read into shapes (spec MIS-43): KML, KMZ, zipped shapefiles, GeoJSON
//! and DXF. The screen uses a shape as a survey area, a fence, a corridor centreline or patrol
//! points; the server keeps nothing.
//!
//! Every file is untrusted. [`limits`] caps its size, its archive and its shapes, a reader refuses
//! what it cannot read exactly, and the coordinate system comes from the file or the operator,
//! never from a guess.

mod dxf;
mod geojson;
pub mod http;
mod kml;
mod kmz;
pub mod limits;
mod shp;

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Serialize, Serializer};
use simi_geo::crs::HorizontalCrs;
use simi_http::DomainError;
use utoipa::ToSchema;

use crate::plan::PlanPoint;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ShapeKind {
    /// `points` is the ring without its closing point.
    Polygon,
    Polyline,
    /// `points` holds the one point.
    Point,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ImportedShape {
    pub name: Option<String>,
    pub kind: ShapeKind,
    pub points: Vec<PlanPoint>,
    /// The feature's attributes as text: KML extended data, shapefile fields, GeoJSON properties.
    #[serde(serialize_with = "shared_properties")]
    #[schema(value_type = BTreeMap<String, String>)]
    pub properties: Properties,
}

/// One feature's attributes, shared by every shape the feature makes, so a feature of many parts
/// holds them once.
pub type Properties = Arc<BTreeMap<String, String>>;

fn shared_properties<S: Serializer>(
    properties: &Properties,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    properties.as_ref().serialize(serializer)
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ShapeImport {
    pub shapes: Vec<ImportedShape>,
    /// Some coordinate carried a height other than 0, which the shapes leave out.
    pub dropped_z: bool,
    /// The EPSG code of the CRS the file was read in.
    pub crs: u32,
}

/// Why a file was not read. A refusal names the feature by its order in the file, from 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportRefusal {
    FileTooLarge,
    ArchiveTooLarge,
    TooManyEntries,
    /// The file name names no format this reader takes.
    UnsupportedFormat,
    /// The file does not say its CRS and the request named none.
    CrsRequired,
    CrsUnsupported {
        crs: String,
    },
    TooManyFeatures,
    TooManyVertices {
        index: usize,
    },
    InvalidGeometry {
        index: usize,
    },
    /// The shapes, with the attributes each one repeats, would make a response past
    /// [`limits::MAX_RESULT_BYTES`].
    ResultTooLarge,
    /// The content is not a well-formed file of its format, or is one this reader refuses to open:
    /// an XML document type, an archive entry whose path leaves the archive, an encrypted entry.
    InvalidFile,
}

impl DomainError for ImportRefusal {
    fn code(&self) -> &'static str {
        match self {
            Self::FileTooLarge => "file_too_large",
            Self::ArchiveTooLarge => "archive_too_large",
            Self::TooManyEntries => "too_many_entries",
            Self::UnsupportedFormat => "unsupported_format",
            Self::CrsRequired => "crs_required",
            Self::CrsUnsupported { .. } => "crs_unsupported",
            Self::TooManyFeatures => "too_many_features",
            Self::TooManyVertices { .. } => "too_many_vertices",
            Self::InvalidGeometry { .. } => "invalid_geometry",
            Self::ResultTooLarge => "result_too_large",
            Self::InvalidFile => "invalid_file",
        }
    }

    fn status(&self) -> axum::http::StatusCode {
        match self {
            Self::FileTooLarge => axum::http::StatusCode::PAYLOAD_TOO_LARGE,
            _ => axum::http::StatusCode::UNPROCESSABLE_ENTITY,
        }
    }

    fn params(&self) -> simi_http::Params {
        let mut params = simi_http::Params::new();
        match self {
            Self::CrsUnsupported { crs } => {
                params.insert("crs".to_owned(), crs.clone().into());
            }
            Self::TooManyVertices { index } | Self::InvalidGeometry { index } => {
                params.insert("index".to_owned(), (*index).into());
            }
            _ => {}
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShapeFormat {
    Kml,
    Kmz,
    /// A zip of `.shp` files with their `.dbf`, `.prj` and `.cpg`.
    ShapefileZip,
    GeoJson,
    Dxf,
}

impl ShapeFormat {
    pub fn from_filename(name: &str) -> Option<Self> {
        let (_, extension) = name.rsplit_once('.')?;
        match extension.to_ascii_lowercase().as_str() {
            "kml" => Some(Self::Kml),
            "kmz" => Some(Self::Kmz),
            "zip" => Some(Self::ShapefileZip),
            "geojson" | "json" => Some(Self::GeoJson),
            "dxf" => Some(Self::Dxf),
            _ => None,
        }
    }
}

/// The CRS an operator names: `5186` or `EPSG:5186`.
pub fn parse_crs(text: &str) -> Result<HorizontalCrs, ImportRefusal> {
    let trimmed = text.trim();
    let code = trimmed
        .get(..5)
        .filter(|prefix| prefix.eq_ignore_ascii_case("EPSG:"))
        .map_or(trimmed, |_| &trimmed[5..]);
    code.parse()
        .ok()
        .and_then(HorizontalCrs::from_epsg)
        .ok_or_else(|| ImportRefusal::CrsUnsupported {
            crs: trimmed.chars().take(64).collect(),
        })
}

/// Reads `bytes` as `format`. `requested` is the CRS for a file that does not carry one; a file
/// that names its own CRS is read in that one.
pub fn import(
    format: ShapeFormat,
    bytes: &[u8],
    requested: Option<HorizontalCrs>,
) -> Result<ShapeImport, ImportRefusal> {
    if bytes.len() as u64 > limits::MAX_FILE_BYTES {
        return Err(ImportRefusal::FileTooLarge);
    }
    let mut shapes = Shapes::default();
    let declared = match format {
        ShapeFormat::Kml => kml::read(bytes, &mut shapes)?,
        ShapeFormat::Kmz => kmz::read(bytes, &mut shapes)?,
        ShapeFormat::ShapefileZip => shp::read(bytes, &mut shapes)?,
        ShapeFormat::GeoJson => geojson::read(bytes, &mut shapes)?,
        ShapeFormat::Dxf => dxf::read(bytes, &mut shapes)?,
    };
    let crs = declared.or(requested).ok_or(ImportRefusal::CrsRequired)?;
    shapes.finish(crs)
}

/// One feature as a reader found it, in the file's CRS.
#[derive(Debug, Clone, PartialEq)]
struct SourceShape {
    index: usize,
    name: Option<String>,
    kind: ShapeKind,
    points: Vec<[f64; 2]>,
    properties: Properties,
}

/// What the readers collect, held to the shape, vertex and response limits as it grows.
#[derive(Debug, Default)]
struct Shapes {
    shapes: Vec<SourceShape>,
    dropped_z: bool,
    /// The most bytes the shapes so far take in the response JSON.
    json_bytes: u64,
}

impl Shapes {
    fn push(&mut self, shape: SourceShape) -> Result<(), ImportRefusal> {
        self.check_room(0)?;
        check_vertices(shape.index, shape.points.len())?;
        self.json_bytes += json_bytes(&shape);
        if JSON_ENVELOPE_BYTES + self.json_bytes > limits::MAX_RESULT_BYTES {
            return Err(ImportRefusal::ResultTooLarge);
        }
        self.shapes.push(shape);
        Ok(())
    }

    /// Refuses when `pending` shapes a reader still holds would leave no room for one more.
    fn check_room(&self, pending: usize) -> Result<(), ImportRefusal> {
        if self.shapes.len() + pending >= limits::MAX_FEATURES {
            return Err(ImportRefusal::TooManyFeatures);
        }
        Ok(())
    }

    fn height(&mut self, z: f64) {
        self.dropped_z |= z != 0.0;
    }

    fn finish(self, crs: HorizontalCrs) -> Result<ShapeImport, ImportRefusal> {
        let shapes = self
            .shapes
            .into_iter()
            .map(|shape| to_wgs84(shape, crs))
            .collect::<Result<_, _>>()?;
        Ok(ShapeImport {
            shapes,
            dropped_z: self.dropped_z,
            crs: crs.epsg(),
        })
    }
}

/// `{"shapes":[],"dropped_z":false,"crs":4326}`, with room to spare.
const JSON_ENVELOPE_BYTES: u64 = 64;

/// The most bytes `shape` adds to the response JSON. A number prints in at most 24 characters.
fn json_bytes(shape: &SourceShape) -> u64 {
    const SHAPE: u64 = r#"{"name":,"kind":"polyline","points":[],"properties":{}},"#.len() as u64;
    const POINT: u64 = r#"{"lat_deg":,"lon_deg":},"#.len() as u64 + 2 * 24;
    const ENTRY: u64 = r#""":"","#.len() as u64;
    let name = shape
        .name
        .as_deref()
        .map_or(4, |name| 2 + json_text_bytes(name));
    let properties: u64 = shape
        .properties
        .iter()
        .map(|(key, value)| ENTRY + json_text_bytes(key) + json_text_bytes(value))
        .sum();
    SHAPE + name + POINT * shape.points.len() as u64 + properties
}

/// The bytes `text` takes inside a JSON string, escapes included.
fn json_text_bytes(text: &str) -> u64 {
    text.chars()
        .map(|c| match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            c if c < ' ' => 6,
            c => c.len_utf8() as u64,
        })
        .sum()
}

fn check_vertices(index: usize, count: usize) -> Result<(), ImportRefusal> {
    if count > limits::MAX_VERTICES {
        return Err(ImportRefusal::TooManyVertices { index });
    }
    Ok(())
}

fn to_wgs84(shape: SourceShape, crs: HorizontalCrs) -> Result<ImportedShape, ImportRefusal> {
    let invalid = ImportRefusal::InvalidGeometry { index: shape.index };
    let mut points = shape.points;
    let enough = match shape.kind {
        ShapeKind::Point => points.len() == 1,
        ShapeKind::Polyline => points.len() >= 2 && points.iter().any(|p| *p != points[0]),
        ShapeKind::Polygon => {
            if points.len() > 1 && points.first() == points.last() {
                points.pop();
            }
            points.len() >= 3 && twice_area(&points) != 0.0
        }
    };
    if !enough {
        return Err(invalid);
    }
    let points = points
        .into_iter()
        .map(|[x, y]| {
            crs.to_wgs84(x, y).map(|p| PlanPoint {
                lat_deg: p.lat,
                lon_deg: p.lon,
            })
        })
        .collect::<Option<_>>()
        .ok_or(invalid)?;
    Ok(ImportedShape {
        name: shape.name,
        kind: shape.kind,
        points,
        properties: shape.properties,
    })
}

/// Twice the signed area of a ring, positive when counter-clockwise in a north-up plane.
fn twice_area(ring: &[[f64; 2]]) -> f64 {
    let n = ring.len();
    (0..n)
        .map(|i| {
            let [x0, y0] = ring[i];
            let [x1, y1] = ring[(i + 1) % n];
            x0 * y1 - x1 * y0
        })
        .sum()
}

/// Text from a file that may be UTF-8 or a legacy code page. Korean GIS and CAD files without a
/// declared encoding are almost always CP949.
fn decode_text(bytes: &[u8], label: Option<&str>) -> String {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_owned();
    }
    let encoding = label
        .and_then(|label| encoding_rs::Encoding::for_label(label.trim().as_bytes()))
        .unwrap_or(encoding_rs::EUC_KR);
    encoding.decode_without_bom_handling(bytes).0.into_owned()
}

#[cfg(test)]
mod tests;
