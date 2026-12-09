//! GeoJSON (RFC 7946): a feature collection, a feature or a bare geometry. Coordinates are WGS84
//! unless an old-style `crs` member names one of the Korean grids by its EPSG code.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Map, Value};
use simi_geo::crs::HorizontalCrs;

use super::{ImportRefusal, Properties, ShapeKind, Shapes, SourceShape, check_vertices};

pub(super) fn read(
    bytes: &[u8],
    shapes: &mut Shapes,
) -> Result<Option<HorizontalCrs>, ImportRefusal> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let root: Value = serde_json::from_slice(bytes).map_err(|_| ImportRefusal::InvalidFile)?;
    let root = root.as_object().ok_or(ImportRefusal::InvalidFile)?;
    let crs = declared_crs(root)?;
    match type_of(root)? {
        "FeatureCollection" => {
            let features = root
                .get("features")
                .and_then(Value::as_array)
                .ok_or(ImportRefusal::InvalidFile)?;
            for (index, feature) in features.iter().enumerate() {
                let feature = feature.as_object().ok_or(ImportRefusal::InvalidFile)?;
                read_feature(feature, index, shapes)?;
            }
        }
        "Feature" => read_feature(root, 0, shapes)?,
        _ => {
            let source = Source {
                index: 0,
                name: None,
                properties: Properties::default(),
            };
            read_geometry(root, &source, shapes)?;
        }
    }
    Ok(Some(crs))
}

fn type_of(object: &Map<String, Value>) -> Result<&str, ImportRefusal> {
    object
        .get("type")
        .and_then(Value::as_str)
        .ok_or(ImportRefusal::InvalidFile)
}

/// The CRS a GeoJSON 2008 `crs` member names, WGS84 when there is none.
fn declared_crs(root: &Map<String, Value>) -> Result<HorizontalCrs, ImportRefusal> {
    let Some(member) = root.get("crs").filter(|crs| !crs.is_null()) else {
        return Ok(HorizontalCrs::Wgs84);
    };
    let name = member
        .pointer("/properties/name")
        .and_then(Value::as_str)
        .ok_or_else(|| ImportRefusal::CrsUnsupported {
            crs: member.to_string().chars().take(64).collect(),
        })?;
    let unsupported = || ImportRefusal::CrsUnsupported {
        crs: name.chars().take(64).collect(),
    };
    let upper = name.trim().to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "URN:OGC:DEF:CRS:OGC:1.3:CRS84" | "URN:OGC:DEF:CRS:OGC::CRS84" | "CRS84"
    ) {
        return Ok(HorizontalCrs::Wgs84);
    }
    let code = upper
        .strip_prefix("URN:OGC:DEF:CRS:EPSG::")
        .or_else(|| upper.strip_prefix("EPSG:"))
        .and_then(|code| code.parse().ok())
        .ok_or_else(unsupported)?;
    HorizontalCrs::from_epsg(code).ok_or_else(unsupported)
}

struct Source {
    index: usize,
    name: Option<String>,
    properties: Properties,
}

fn read_feature(
    feature: &Map<String, Value>,
    index: usize,
    shapes: &mut Shapes,
) -> Result<(), ImportRefusal> {
    if type_of(feature)? != "Feature" {
        return Err(ImportRefusal::InvalidFile);
    }
    let mut properties = BTreeMap::new();
    if let Some(given) = feature.get("properties").and_then(Value::as_object) {
        for (key, value) in given {
            let text = match value {
                Value::Null => continue,
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            properties.insert(key.clone(), text);
        }
    }
    let name = ["name", "Name", "NAME"]
        .iter()
        .find_map(|key| properties.get(*key))
        .cloned();
    let source = Source {
        index,
        name,
        properties: Arc::new(properties),
    };
    match feature.get("geometry") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::Object(geometry)) => read_geometry(geometry, &source, shapes),
        Some(_) => Err(ImportRefusal::InvalidGeometry { index }),
    }
}

fn read_geometry(
    geometry: &Map<String, Value>,
    source: &Source,
    shapes: &mut Shapes,
) -> Result<(), ImportRefusal> {
    let index = source.index;
    let invalid = || ImportRefusal::InvalidGeometry { index };
    let kind = type_of(geometry).map_err(|_| invalid())?;
    if kind == "GeometryCollection" {
        let members = geometry
            .get("geometries")
            .and_then(Value::as_array)
            .ok_or_else(invalid)?;
        for member in members {
            read_geometry(member.as_object().ok_or_else(invalid)?, source, shapes)?;
        }
        return Ok(());
    }
    let coordinates = geometry.get("coordinates").ok_or_else(invalid)?;
    let mut push = |shape_kind, points| {
        shapes.push(SourceShape {
            index,
            name: source.name.clone(),
            kind: shape_kind,
            points,
            properties: Arc::clone(&source.properties),
        })
    };
    let mut dropped_z = false;
    let mut line = |value: &Value| positions(value, index, &mut dropped_z);
    match kind {
        "Point" => {
            let points = line(&Value::Array(vec![coordinates.clone()]))?;
            push(ShapeKind::Point, points)?;
        }
        "MultiPoint" => {
            for point in line(coordinates)? {
                push(ShapeKind::Point, vec![point])?;
            }
        }
        "LineString" => push(ShapeKind::Polyline, line(coordinates)?)?,
        "MultiLineString" => {
            for member in array(coordinates, index)? {
                push(ShapeKind::Polyline, line(member)?)?;
            }
        }
        "Polygon" => push(
            ShapeKind::Polygon,
            outer_ring(coordinates, index, &mut line)?,
        )?,
        "MultiPolygon" => {
            for polygon in array(coordinates, index)? {
                push(ShapeKind::Polygon, outer_ring(polygon, index, &mut line)?)?;
            }
        }
        _ => return Err(invalid()),
    }
    shapes.dropped_z |= dropped_z;
    Ok(())
}

fn array(value: &Value, index: usize) -> Result<&Vec<Value>, ImportRefusal> {
    value
        .as_array()
        .ok_or(ImportRefusal::InvalidGeometry { index })
}

/// The one ring of a polygon. A polygon with holes is refused: a shape here is one ring.
fn outer_ring(
    rings: &Value,
    index: usize,
    line: &mut impl FnMut(&Value) -> Result<Vec<[f64; 2]>, ImportRefusal>,
) -> Result<Vec<[f64; 2]>, ImportRefusal> {
    match &array(rings, index)?[..] {
        [outer] => line(outer),
        _ => Err(ImportRefusal::InvalidGeometry { index }),
    }
}

fn positions(
    value: &Value,
    index: usize,
    dropped_z: &mut bool,
) -> Result<Vec<[f64; 2]>, ImportRefusal> {
    let invalid = || ImportRefusal::InvalidGeometry { index };
    let list = array(value, index)?;
    check_vertices(index, list.len())?;
    list.iter()
        .map(|position| {
            let numbers = position
                .as_array()
                .ok_or_else(invalid)?
                .iter()
                .map(Value::as_f64)
                .collect::<Option<Vec<_>>>()
                .ok_or_else(invalid)?;
            match numbers[..] {
                [x, y] => Ok([x, y]),
                [x, y, z, ..] => {
                    *dropped_z |= z != 0.0;
                    Ok([x, y])
                }
                _ => Err(invalid()),
            }
        })
        .collect()
}
