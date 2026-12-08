//! Fence polygons as MAVLink fence items (MAV_MISSION_TYPE_FENCE). Each vertex is one
//! NAV_FENCE_POLYGON_VERTEX item whose param1 is its polygon's vertex count. Fence items have no
//! home item on any firmware.

use mavlink::dialects::ardupilotmega::{MISSION_ITEM_INT_DATA, MavCmd, MavFrame};

use crate::mission_codec::{CodecError, WireItem, check_seq};

pub const MIN_FENCE_VERTICES: usize = 3;
/// All polygons together. ArduPilot 4.5.7 SITL stored 60 and refused 70 (the old GCS measured
/// it); other firmware may store more.
pub const MAX_FENCE_VERTICES: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FenceKind {
    /// The vehicle must stay inside.
    Inclusion,
    /// The vehicle must stay outside.
    Exclusion,
}

impl FenceKind {
    fn command(self) -> MavCmd {
        match self {
            Self::Inclusion => MavCmd::MAV_CMD_NAV_FENCE_POLYGON_VERTEX_INCLUSION,
            Self::Exclusion => MavCmd::MAV_CMD_NAV_FENCE_POLYGON_VERTEX_EXCLUSION,
        }
    }

    fn of(command: MavCmd) -> Option<Self> {
        match command {
            MavCmd::MAV_CMD_NAV_FENCE_POLYGON_VERTEX_INCLUSION => Some(Self::Inclusion),
            MavCmd::MAV_CMD_NAV_FENCE_POLYGON_VERTEX_EXCLUSION => Some(Self::Exclusion),
            _ => None,
        }
    }
}

/// WGS84 degrees × 1e7, as MISSION_ITEM_INT carries them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Vertex {
    pub lat_e7: i32,
    pub lon_e7: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FencePolygon {
    pub kind: FenceKind,
    pub vertices: Vec<Vertex>,
}

/// Refuses the whole set before anything is sent, so a vehicle never holds part of it.
pub fn encode(polygons: &[FencePolygon]) -> Result<Vec<WireItem>, CodecError> {
    let total = polygons.iter().map(|polygon| polygon.vertices.len()).sum();
    if total > MAX_FENCE_VERTICES {
        return Err(CodecError::FenceTooManyVertices { total });
    }
    if let Some(polygon) = polygons
        .iter()
        .position(|polygon| polygon.vertices.len() < MIN_FENCE_VERTICES)
    {
        return Err(CodecError::FenceTooFewVertices { polygon });
    }
    Ok(polygons
        .iter()
        .flat_map(|polygon| {
            let count = polygon.vertices.len() as f32;
            polygon.vertices.iter().map(move |vertex| WireItem {
                frame: MavFrame::MAV_FRAME_GLOBAL,
                command: polygon.kind.command(),
                current: 0,
                autocontinue: 1,
                params: [count, 0.0, 0.0, 0.0],
                x: vertex.lat_e7,
                y: vertex.lon_e7,
                z: 0.0,
            })
        })
        .collect())
}

/// Reads polygons back. Any item that is not a vertex of a whole polygon fails the set: a circle,
/// a return point, or a count that does not match its run.
pub fn decode(wire: &[MISSION_ITEM_INT_DATA]) -> Result<Vec<FencePolygon>, CodecError> {
    check_seq(wire)?;
    let mut polygons = Vec::new();
    let mut rest = wire;
    while let Some(first) = rest.first() {
        let bad = Err(CodecError::FenceBadItem { seq: first.seq });
        let Some(kind) = FenceKind::of(first.command) else {
            return bad;
        };
        let count = first.param1;
        let whole = count.fract() == 0.0 && count >= MIN_FENCE_VERTICES as f32;
        let Some(run) = rest.get(..count as usize).filter(|_| whole) else {
            return bad;
        };
        if let Some(item) = run
            .iter()
            .find(|item| item.command != first.command || item.param1 != count)
        {
            return Err(CodecError::FenceBadItem { seq: item.seq });
        }
        polygons.push(FencePolygon {
            kind,
            vertices: run
                .iter()
                .map(|item| Vertex {
                    lat_e7: item.x,
                    lon_e7: item.y,
                })
                .collect(),
        });
        rest = &rest[run.len()..];
    }
    Ok(polygons)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mission_codec::MissionKind;

    fn polygon(kind: FenceKind, vertices: usize) -> FencePolygon {
        FencePolygon {
            kind,
            vertices: (0..vertices as i32)
                .map(|i| Vertex {
                    lat_e7: 345_611_195 + i * 1_000,
                    lon_e7: 1_272_059_363 - i * 700,
                })
                .collect(),
        }
    }

    fn on_wire(items: &[WireItem]) -> Vec<MISSION_ITEM_INT_DATA> {
        items
            .iter()
            .enumerate()
            .map(|(seq, item)| item.to_wire(seq as u16, 255, 0, MissionKind::Fence))
            .collect()
    }

    #[test]
    fn polygons_round_trip() {
        let polygons = vec![
            polygon(FenceKind::Inclusion, 5),
            polygon(FenceKind::Exclusion, 3),
            polygon(FenceKind::Exclusion, 4),
        ];
        let wire = on_wire(&encode(&polygons).unwrap());
        assert_eq!(wire.len(), 12);
        assert_eq!(decode(&wire).unwrap(), polygons);
        assert_eq!(decode(&[]), Ok(Vec::new()));
    }

    #[test]
    fn a_set_the_vehicle_cannot_hold_whole_is_refused_before_sending() {
        assert_eq!(
            encode(&[
                polygon(FenceKind::Inclusion, 30),
                polygon(FenceKind::Exclusion, 31)
            ]),
            Err(CodecError::FenceTooManyVertices { total: 61 })
        );
        assert_eq!(
            encode(&[
                polygon(FenceKind::Inclusion, 4),
                polygon(FenceKind::Exclusion, 2)
            ]),
            Err(CodecError::FenceTooFewVertices { polygon: 1 })
        );
    }

    #[test]
    fn items_that_are_not_whole_polygons_fail_the_read() {
        let wire = on_wire(&encode(&[polygon(FenceKind::Inclusion, 4)]).unwrap());

        let mut short = wire.clone();
        short.pop();
        assert_eq!(decode(&short), Err(CodecError::FenceBadItem { seq: 0 }));

        let mut mixed = wire.clone();
        mixed[2].command = MavCmd::MAV_CMD_NAV_FENCE_POLYGON_VERTEX_EXCLUSION;
        assert_eq!(decode(&mixed), Err(CodecError::FenceBadItem { seq: 2 }));

        let mut circle = wire.clone();
        circle[0].command = MavCmd::MAV_CMD_NAV_FENCE_CIRCLE_INCLUSION;
        assert_eq!(decode(&circle), Err(CodecError::FenceBadItem { seq: 0 }));

        let mut fractional = wire.clone();
        for item in &mut fractional {
            item.param1 = 4.5;
        }
        assert_eq!(
            decode(&fractional),
            Err(CodecError::FenceBadItem { seq: 0 })
        );

        let mut gap = wire;
        gap[3].seq = 4;
        assert_eq!(decode(&gap), Err(CodecError::BadWireSeq));
    }
}
