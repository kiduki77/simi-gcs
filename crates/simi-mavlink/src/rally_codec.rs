//! Rally points as mission items of `MAV_MISSION_TYPE_RALLY`. Each point is one
//! `MAV_CMD_NAV_RALLY_POINT` item in `MAV_FRAME_GLOBAL_RELATIVE_ALT_INT`, with no home item on any
//! firmware. The count of items is the vehicle's rally total, so the upload sets it and the GCS
//! never writes `RALLY_TOTAL`.

use mavlink::dialects::ardupilotmega::{MISSION_ITEM_INT_DATA, MavCmd, MavFrame};

use crate::mission_codec::{CodecError, WireItem, check_seq};

const E7: f64 = 1e7;

#[allow(deprecated, reason = "frame 6 is the one the old GCS verified in SITL")]
const FRAME: MavFrame = MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT_INT;

/// One rally point: WGS84 degrees and metres above home.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RallyItem {
    pub lat_deg: f64,
    pub lon_deg: f64,
    pub alt_m: f64,
}

pub fn encode(points: &[RallyItem]) -> Result<Vec<WireItem>, CodecError> {
    if points.len() > usize::from(u16::MAX) {
        return Err(CodecError::TooManyItems);
    }
    Ok(points
        .iter()
        .map(|point| WireItem {
            frame: FRAME,
            command: MavCmd::MAV_CMD_NAV_RALLY_POINT,
            current: 0,
            autocontinue: 1,
            params: [0.0; 4],
            x: (point.lat_deg * E7).round() as i32,
            y: (point.lon_deg * E7).round() as i32,
            z: point.alt_m as f32,
        })
        .collect())
}

/// Reads rally points back. Any item that is not a rally point above home fails the whole set.
/// Firmware may hand back the non-INT name of the same frame, as it does for mission items.
pub fn decode(wire: &[MISSION_ITEM_INT_DATA]) -> Result<Vec<RallyItem>, CodecError> {
    check_seq(wire)?;
    wire.iter()
        .map(|item| {
            let above_home =
                item.frame == FRAME || item.frame == MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT;
            if item.command != MavCmd::MAV_CMD_NAV_RALLY_POINT || !above_home {
                return Err(CodecError::RallyBadItem { seq: item.seq });
            }
            Ok(RallyItem {
                lat_deg: f64::from(item.x) / E7,
                lon_deg: f64::from(item.y) / E7,
                alt_m: f64::from(item.z),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mission_codec::MissionKind;

    fn points(count: usize) -> Vec<RallyItem> {
        (0..count)
            .map(|i| RallyItem {
                lat_deg: 36.35 + i as f64 * 0.001,
                lon_deg: 127.38 - i as f64 * 0.0007,
                alt_m: 30.0 + i as f64 * 2.5,
            })
            .collect()
    }

    fn on_wire(items: &[WireItem]) -> Vec<MISSION_ITEM_INT_DATA> {
        items
            .iter()
            .enumerate()
            .map(|(seq, item)| item.to_wire(seq as u16, 255, 0, MissionKind::Rally))
            .collect()
    }

    #[test]
    fn points_round_trip() {
        let points = points(10);
        let wire = on_wire(&encode(&points).unwrap());
        assert_eq!(wire.len(), 10);
        let back = decode(&wire).unwrap();
        for (sent, read) in points.iter().zip(&back) {
            assert!((sent.lat_deg - read.lat_deg).abs() < 1e-7);
            assert!((sent.lon_deg - read.lon_deg).abs() < 1e-7);
            assert_eq!(sent.alt_m, read.alt_m);
        }
        assert_eq!(decode(&[]), Ok(Vec::new()));
        assert_eq!(encode(&[]), Ok(Vec::new()));
    }

    #[test]
    fn a_point_is_one_rally_item_above_home_in_degrees_e7() {
        let wire = encode(&points(1)).unwrap();
        assert_eq!(wire[0].command, MavCmd::MAV_CMD_NAV_RALLY_POINT);
        assert_eq!(wire[0].frame, FRAME);
        assert_eq!((wire[0].x, wire[0].y), (363_500_000, 1_273_800_000));
        assert_eq!(wire[0].z, 30.0);
    }

    #[test]
    fn items_that_are_not_rally_points_fail_the_read() {
        let wire = on_wire(&encode(&points(3)).unwrap());

        let mut waypoint = wire.clone();
        waypoint[1].command = MavCmd::MAV_CMD_NAV_WAYPOINT;
        assert_eq!(decode(&waypoint), Err(CodecError::RallyBadItem { seq: 1 }));

        let mut frame = wire.clone();
        frame[2].frame = MavFrame::MAV_FRAME_GLOBAL;
        assert_eq!(decode(&frame), Err(CodecError::RallyBadItem { seq: 2 }));

        let mut plain = wire.clone();
        plain[0].frame = MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT;
        assert_eq!(decode(&plain).map(|points| points.len()), Ok(3));

        let mut gap = wire;
        gap[2].seq = 3;
        assert_eq!(decode(&gap), Err(CodecError::BadWireSeq));
    }
}
