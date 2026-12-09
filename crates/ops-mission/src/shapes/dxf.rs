//! ASCII DXF drawings. `POINT`, `LINE`, `LWPOLYLINE` and `POLYLINE` entities become shapes named
//! after their layer; a closed polyline is a polygon, and an arc segment (a bulge) is followed in
//! steps of at most 10 degrees. Text, hatches, blocks, meshes and the rest are left out. A drawing
//! carries no CRS, so the request must name one.

use std::f64::consts::PI;

use simi_geo::crs::HorizontalCrs;

use super::{ImportRefusal, ShapeKind, Shapes, SourceShape, decode_text};

const MAX_ARC_STEP_RAD: f64 = 10.0 * PI / 180.0;
const CLOSED: i32 = 1;
const POLYFACE_OR_MESH: i32 = 16 | 64;

pub(super) fn read(
    bytes: &[u8],
    shapes: &mut Shapes,
) -> Result<Option<HorizontalCrs>, ImportRefusal> {
    if bytes.starts_with(b"AutoCAD Binary DXF") {
        return Err(ImportRefusal::UnsupportedFormat);
    }
    let text = decode_text(bytes, None);
    let pairs = group_pairs(&text)?;
    if pairs.first() != Some(&(0, "SECTION")) {
        return Err(ImportRefusal::InvalidFile);
    }
    let Some(start) = pairs
        .windows(2)
        .position(|w| w[0] == (0, "SECTION") && w[1] == (2, "ENTITIES"))
    else {
        return Ok(None);
    };
    let body = &pairs[start + 2..];
    let end = body
        .iter()
        .position(|pair| *pair == (0, "ENDSEC"))
        .ok_or(ImportRefusal::InvalidFile)?;
    let entities = split_entities(&body[..end])?;
    let mut reader = Reader { shapes, index: 0 };
    let mut rest = entities.as_slice();
    while let [(kind, groups), tail @ ..] = rest {
        rest = tail;
        match *kind {
            "POINT" => {
                let x = number(groups, 10)?;
                let y = number(groups, 20)?;
                reader.height(groups, 30)?;
                reader.push(groups, ShapeKind::Point, vec![[x, y]])?;
            }
            "LINE" => {
                let from = [number(groups, 10)?, number(groups, 20)?];
                let to = [number(groups, 11)?, number(groups, 21)?];
                reader.height(groups, 30)?;
                reader.height(groups, 31)?;
                reader.push(groups, ShapeKind::Polyline, vec![from, to])?;
            }
            "LWPOLYLINE" => {
                reader.height(groups, 38)?;
                let vertices = lwpolyline_vertices(groups)?;
                reader.polyline(groups, &vertices)?;
            }
            "POLYLINE" => {
                let count = rest
                    .iter()
                    .take_while(|(kind, _)| *kind == "VERTEX")
                    .count();
                let (vertices, tail) = rest.split_at(count);
                rest = tail;
                if let [("SEQEND", _), after @ ..] = rest {
                    rest = after;
                }
                if flags(groups)? & POLYFACE_OR_MESH != 0 {
                    continue;
                }
                let mut points = Vec::with_capacity(vertices.len());
                for (_, vertex) in vertices {
                    reader.height(vertex, 30)?;
                    points.push(Vertex {
                        at: [number(vertex, 10)?, number(vertex, 20)?],
                        bulge: optional_number(vertex, 42)?.unwrap_or(0.0),
                    });
                }
                reader.polyline(groups, &points)?;
            }
            _ => {}
        }
    }
    Ok(None)
}

type Groups<'a> = Vec<(i32, &'a str)>;

/// Code and value lines, two by two, with comments (code 999) left out.
fn group_pairs(text: &str) -> Result<Groups<'_>, ImportRefusal> {
    let mut lines = text.lines();
    let mut pairs = Vec::new();
    while let Some(code) = lines.next() {
        if code.trim().is_empty() && lines.clone().next().is_none() {
            break;
        }
        let value = lines.next().ok_or(ImportRefusal::InvalidFile)?;
        let code: i32 = code
            .trim()
            .parse()
            .map_err(|_| ImportRefusal::InvalidFile)?;
        if code != 999 {
            pairs.push((code, value.trim()));
        }
    }
    Ok(pairs)
}

fn split_entities<'a>(
    pairs: &[(i32, &'a str)],
) -> Result<Vec<(&'a str, Groups<'a>)>, ImportRefusal> {
    let mut entities: Vec<(&str, Groups<'_>)> = Vec::new();
    for &(code, value) in pairs {
        match (code, entities.last_mut()) {
            (0, _) => entities.push((value, Vec::new())),
            (_, Some((_, groups))) => groups.push((code, value)),
            (_, None) => return Err(ImportRefusal::InvalidFile),
        }
    }
    Ok(entities)
}

fn optional_number(groups: &[(i32, &str)], code: i32) -> Result<Option<f64>, ImportRefusal> {
    groups
        .iter()
        .find(|(c, _)| *c == code)
        .map(|(_, value)| {
            value
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .ok_or(ImportRefusal::InvalidFile)
        })
        .transpose()
}

fn number(groups: &[(i32, &str)], code: i32) -> Result<f64, ImportRefusal> {
    optional_number(groups, code)?.ok_or(ImportRefusal::InvalidFile)
}

fn flags(groups: &[(i32, &str)]) -> Result<i32, ImportRefusal> {
    groups
        .iter()
        .find(|(c, _)| *c == 70)
        .map_or(Ok(0), |(_, value)| {
            value.parse().map_err(|_| ImportRefusal::InvalidFile)
        })
}

/// Whether a polyline's own coordinate system is the drawing's: extrusion `(0, 0, 1)`. Any other
/// tilts or mirrors its vertices, which this reader does not undo.
fn in_world_plane(groups: &[(i32, &str)]) -> Result<bool, ImportRefusal> {
    Ok(optional_number(groups, 210)?.unwrap_or(0.0) == 0.0
        && optional_number(groups, 220)?.unwrap_or(0.0) == 0.0
        && optional_number(groups, 230)?.unwrap_or(1.0) == 1.0)
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Vertex {
    at: [f64; 2],
    /// The tangent of a quarter of the arc's angle to the next vertex; positive turns left.
    bulge: f64,
}

/// Each `10` starts a vertex; the `20` and `42` after it belong to it.
fn lwpolyline_vertices(groups: &[(i32, &str)]) -> Result<Vec<Vertex>, ImportRefusal> {
    let parse = |value: &str| {
        value
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .ok_or(ImportRefusal::InvalidFile)
    };
    let mut vertices: Vec<Vertex> = Vec::new();
    let mut has_y = Vec::new();
    for &(code, value) in groups {
        match (code, vertices.last_mut()) {
            (10, _) => {
                vertices.push(Vertex {
                    at: [parse(value)?, f64::NAN],
                    bulge: 0.0,
                });
                has_y.push(false);
            }
            (20, Some(vertex)) => {
                vertex.at[1] = parse(value)?;
                *has_y.last_mut().expect("one per vertex") = true;
            }
            (42, Some(vertex)) => vertex.bulge = parse(value)?,
            _ => {}
        }
    }
    if has_y.contains(&false) {
        return Err(ImportRefusal::InvalidFile);
    }
    Ok(vertices)
}

/// The points of an arc from `from` to `to` with `bulge`, both ends left out.
fn arc(from: [f64; 2], to: [f64; 2], bulge: f64) -> Vec<[f64; 2]> {
    let (dx, dy) = (to[0] - from[0], to[1] - from[1]);
    let chord = dx.hypot(dy);
    if bulge == 0.0 || chord == 0.0 {
        return Vec::new();
    }
    let sweep = 4.0 * bulge.atan();
    let offset = chord / 2.0 * (1.0 - bulge * bulge) / (2.0 * bulge);
    let centre = [
        (from[0] + to[0]) / 2.0 - dy / chord * offset,
        (from[1] + to[1]) / 2.0 + dx / chord * offset,
    ];
    let radius = (from[0] - centre[0]).hypot(from[1] - centre[1]);
    let start = (from[1] - centre[1]).atan2(from[0] - centre[0]);
    let steps = (sweep.abs() / MAX_ARC_STEP_RAD).ceil() as usize;
    (1..steps)
        .map(|k| {
            let angle = start + sweep * k as f64 / steps as f64;
            [
                centre[0] + radius * angle.cos(),
                centre[1] + radius * angle.sin(),
            ]
        })
        .collect()
}

struct Reader<'s> {
    shapes: &'s mut Shapes,
    /// The order of the shape-making entity, from 0.
    index: usize,
}

impl Reader<'_> {
    fn height(&mut self, groups: &[(i32, &str)], code: i32) -> Result<(), ImportRefusal> {
        if let Some(z) = optional_number(groups, code)? {
            self.shapes.height(z);
        }
        Ok(())
    }

    fn push(
        &mut self,
        groups: &[(i32, &str)],
        kind: ShapeKind,
        points: Vec<[f64; 2]>,
    ) -> Result<(), ImportRefusal> {
        let layer = groups
            .iter()
            .find(|(code, _)| *code == 8)
            .map(|(_, layer)| (*layer).to_owned())
            .filter(|layer| !layer.is_empty());
        let shape = SourceShape {
            index: self.index,
            name: layer,
            kind,
            points,
            properties: Default::default(),
        };
        self.index += 1;
        self.shapes.push(shape)
    }

    fn polyline(
        &mut self,
        groups: &[(i32, &str)],
        vertices: &[Vertex],
    ) -> Result<(), ImportRefusal> {
        if !in_world_plane(groups)? {
            return Err(ImportRefusal::InvalidGeometry { index: self.index });
        }
        let closed = flags(groups)? & CLOSED != 0;
        let mut points = Vec::with_capacity(vertices.len());
        for (i, vertex) in vertices.iter().enumerate() {
            points.push(vertex.at);
            let next = match vertices.get(i + 1) {
                Some(next) => next,
                None if closed => &vertices[0],
                None => break,
            };
            points.extend(arc(vertex.at, next.at, vertex.bulge));
            super::check_vertices(self.index, points.len())?;
        }
        let kind = if closed {
            ShapeKind::Polygon
        } else {
            ShapeKind::Polyline
        };
        self.push(groups, kind, points)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mirrored_polyline_is_refused() {
        let dxf = "0
SECTION
2
ENTITIES
0
LWPOLYLINE
8
A
90
2
70
0
10
1
20
1
10
2
20
2
230
-1.0
0
ENDSEC
0
EOF
";
        let mut shapes = Shapes::default();
        assert_eq!(
            read(dxf.as_bytes(), &mut shapes),
            Err(ImportRefusal::InvalidGeometry { index: 0 })
        );
    }

    #[test]
    fn a_bulge_of_one_is_a_half_circle_turning_left() {
        let points = arc([0.0, 0.0], [2.0, 0.0], 1.0);
        assert_eq!(points.len(), 17);
        for [x, y] in &points {
            assert!(((x - 1.0).hypot(*y) - 1.0).abs() < 1e-12);
            assert!(
                *y < 0.0,
                "counter-clockwise from the start passes below the chord"
            );
        }
        assert!(arc([0.0, 0.0], [2.0, 0.0], 0.0).is_empty());
        assert!(arc([0.0, 0.0], [2.0, 0.0], -1.0).iter().all(|p| p[1] > 0.0));
    }
}
