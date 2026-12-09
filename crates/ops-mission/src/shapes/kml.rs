//! KML 2.2 placemarks: `Point`, `LineString` and `Polygon`, alone or in a `MultiGeometry`.
//!
//! A document type is refused outright, so no entity can be declared, and a reference to anything
//! but the five predefined entities or a character is refused too. Nothing is fetched.

use std::collections::BTreeMap;
use std::sync::Arc;

use quick_xml::XmlVersion;
use quick_xml::events::{BytesStart, Event};
use simi_geo::crs::HorizontalCrs;

use super::{ImportRefusal, ShapeKind, Shapes, SourceShape, check_vertices, limits};

fn invalid<E>(_: E) -> ImportRefusal {
    ImportRefusal::InvalidFile
}

pub(super) fn read(
    bytes: &[u8],
    shapes: &mut Shapes,
) -> Result<Option<HorizontalCrs>, ImportRefusal> {
    let mut reader = quick_xml::Reader::from_reader(bytes);
    let mut state = State::default();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf).map_err(invalid)? {
            Event::DocType(_) => return Err(ImportRefusal::InvalidFile),
            Event::Start(element) => state.start(&element)?,
            Event::Empty(element) => {
                state.start(&element)?;
                state.end(shapes)?;
            }
            Event::End(_) => state.end(shapes)?,
            Event::Text(text) => state.text.push_str(&text.xml10_content().map_err(invalid)?),
            Event::CData(text) => state.text.push_str(&text.decode().map_err(invalid)?),
            Event::GeneralRef(reference) => {
                let resolved = match reference.resolve_char_ref().map_err(invalid)? {
                    Some(c) => c,
                    None => match reference.decode().map_err(invalid)?.as_ref() {
                        "lt" => '<',
                        "gt" => '>',
                        "amp" => '&',
                        "apos" => '\'',
                        "quot" => '"',
                        _ => return Err(ImportRefusal::InvalidFile),
                    },
                };
                state.text.push(resolved);
            }
            Event::Eof => break,
            Event::Comment(_) | Event::Decl(_) | Event::PI(_) => {}
        }
        buf.clear();
    }
    if !state.path.is_empty() || !state.seen_root {
        return Err(ImportRefusal::InvalidFile);
    }
    Ok(Some(HorizontalCrs::Wgs84))
}

#[derive(Debug, Default)]
struct Placemark {
    name: Option<String>,
    properties: BTreeMap<String, String>,
    geometries: Vec<(ShapeKind, Vec<[f64; 2]>)>,
    has_hole: bool,
}

#[derive(Debug, Default)]
struct State {
    /// Local names of the open elements.
    path: Vec<String>,
    /// The text of the element being read; cleared at every tag.
    text: String,
    placemark: Option<Placemark>,
    /// The `name` attribute of the open `Data` or `SimpleData`.
    data_name: Option<String>,
    placemarks: usize,
    seen_root: bool,
}

impl State {
    fn start(&mut self, element: &BytesStart<'_>) -> Result<(), ImportRefusal> {
        let name = std::str::from_utf8(element.local_name().into_inner())
            .map_err(|_| ImportRefusal::InvalidFile)?
            .to_owned();
        if self.path.len() >= limits::MAX_XML_DEPTH {
            return Err(ImportRefusal::InvalidFile);
        }
        if self.path.is_empty() {
            if name != "kml" {
                return Err(ImportRefusal::InvalidFile);
            }
            self.seen_root = true;
        }
        match name.as_str() {
            "Placemark" if self.placemark.is_some() => return Err(ImportRefusal::InvalidFile),
            "Placemark" => self.placemark = Some(Placemark::default()),
            "Data" | "SimpleData" => {
                self.data_name = element
                    .try_get_attribute("name")
                    .map_err(|_| ImportRefusal::InvalidFile)?
                    .map(|attribute| attribute.normalized_value(XmlVersion::Implicit1_0))
                    .transpose()
                    .map_err(|_| ImportRefusal::InvalidFile)?
                    .map(|value| value.trim().to_owned());
            }
            _ => {}
        }
        self.path.push(name);
        self.text.clear();
        Ok(())
    }

    fn end(&mut self, shapes: &mut Shapes) -> Result<(), ImportRefusal> {
        let name = self.path.pop().ok_or(ImportRefusal::InvalidFile)?;
        let parent = self.path.last().map(String::as_str);
        let index = self.placemarks;
        let text = std::mem::take(&mut self.text);
        let Some(placemark) = self.placemark.as_mut() else {
            return Ok(());
        };
        match (name.as_str(), parent) {
            ("Placemark", _) => {
                let placemark = self.placemark.take().expect("inside a placemark");
                self.placemarks += 1;
                if placemark.has_hole {
                    return Err(ImportRefusal::InvalidGeometry { index });
                }
                let properties = Arc::new(placemark.properties);
                for (kind, points) in placemark.geometries {
                    shapes.push(SourceShape {
                        index,
                        name: placemark.name.clone(),
                        kind,
                        points,
                        properties: Arc::clone(&properties),
                    })?;
                }
            }
            ("name", Some("Placemark")) => {
                placemark.name = Some(text.trim().to_owned()).filter(|name| !name.is_empty());
            }
            ("value", Some("Data")) | ("SimpleData", _) => {
                if let Some(key) = self.data_name.clone() {
                    placemark.properties.insert(key, text.trim().to_owned());
                }
            }
            ("coordinates", Some(geometry)) => {
                let kind = match geometry {
                    "Point" => ShapeKind::Point,
                    "LineString" => ShapeKind::Polyline,
                    "LinearRing" if self.path.iter().any(|p| p == "innerBoundaryIs") => {
                        placemark.has_hole = true;
                        return Ok(());
                    }
                    "LinearRing" => ShapeKind::Polygon,
                    _ => return Ok(()),
                };
                shapes.check_room(placemark.geometries.len())?;
                let points = coordinates(&text, index, shapes)?;
                placemark.geometries.push((kind, points));
            }
            _ => {}
        }
        Ok(())
    }
}

/// `lon,lat[,alt]` tuples separated by whitespace. Some writers put a space after the comma.
fn coordinates(
    text: &str,
    index: usize,
    shapes: &mut Shapes,
) -> Result<Vec<[f64; 2]>, ImportRefusal> {
    let joined = text.split(',').map(str::trim).collect::<Vec<_>>().join(",");
    let mut points = Vec::new();
    for tuple in joined.split_whitespace() {
        check_vertices(index, points.len() + 1)?;
        let values = tuple
            .split(',')
            .map(str::parse::<f64>)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| ImportRefusal::InvalidGeometry { index })?;
        match values[..] {
            [lon, lat] => points.push([lon, lat]),
            [lon, lat, z] => {
                shapes.height(z);
                points.push([lon, lat]);
            }
            _ => return Err(ImportRefusal::InvalidGeometry { index }),
        }
    }
    Ok(points)
}
