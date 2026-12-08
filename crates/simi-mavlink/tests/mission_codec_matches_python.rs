//! Compares the mission and fence codecs with fixtures dumped from the old Python GCS
//! (`parity/fixtures/dump/mission.py`).

use num_traits::FromPrimitive;
use serde::Deserialize;
use simi_mavlink::mavlink::dialects::ardupilotmega::{MISSION_ITEM_INT_DATA, MavCmd, MavFrame};
use simi_mavlink::{
    CodecError, FenceKind, FencePolygon, Firmware, FirmwareVersion, MissionCodec, MissionKind,
    Profile, VehicleClass, Vertex, WireItem, fence_codec,
};

const FIXTURE: &str = include_str!("../../../parity/fixtures/mavlink/mission_codec.json");

#[derive(Deserialize)]
struct Fixture {
    cases: Vec<Case>,
}

#[derive(Deserialize, Debug)]
#[serde(tag = "fn", rename_all = "snake_case")]
enum Case {
    Encode {
        firmware: String,
        verified: bool,
        input: Vec<Item>,
        result: Expected,
    },
    Decode {
        firmware: String,
        verified: bool,
        input: Vec<Item>,
        result: Expected,
    },
    Fence {
        polygons: Vec<Polygon>,
        result: Expected,
    },
}

#[derive(Deserialize, Debug)]
#[serde(untagged)]
enum Expected {
    Items { items: Vec<Item> },
    Error { error: String },
}

#[derive(Deserialize, Debug, Clone)]
struct Item {
    seq: u16,
    frame: u8,
    command: u16,
    current: u8,
    autocontinue: u8,
    params: [f32; 4],
    x: i32,
    y: i32,
    z: f32,
    mission_type: u8,
}

#[derive(Deserialize, Debug)]
struct Polygon {
    inclusion: bool,
    vertices: Vec<Point>,
}

#[derive(Deserialize, Debug)]
struct Point {
    x: i32,
    y: i32,
}

impl Item {
    fn wire_item(&self) -> WireItem {
        WireItem {
            frame: MavFrame::from_u8(self.frame).expect("known frame"),
            command: MavCmd::from_u16(self.command).expect("known command"),
            current: self.current,
            autocontinue: self.autocontinue,
            params: self.params,
            x: self.x,
            y: self.y,
            z: self.z,
        }
    }

    fn on_wire(&self) -> MISSION_ITEM_INT_DATA {
        let kind = match self.mission_type {
            0 => MissionKind::Mission,
            1 => MissionKind::Fence,
            other => panic!("mission type {other}"),
        };
        self.wire_item().to_wire(self.seq, 1, 1, kind)
    }
}

/// Bit-exact, so a sign or rounding difference in any float fails.
fn bits(item: &WireItem) -> (u8, u16, u8, u8, [u32; 4], i32, i32, u32) {
    (
        item.frame as u8,
        item.command as u16,
        item.current,
        item.autocontinue,
        item.params.map(f32::to_bits),
        item.x,
        item.y,
        item.z.to_bits(),
    )
}

fn codec(firmware: &str, verified: bool) -> Result<MissionCodec, CodecError> {
    let (firmware, version) = match (firmware, verified) {
        ("ardupilot", true) => (Firmware::ArduPilot, None),
        ("px4", true) => (Firmware::Px4, Some((1, 18))),
        ("px4", false) => (Firmware::Px4, Some((1, 15))),
        other => panic!("firmware {other:?}"),
    };
    let profile = Profile::Resolved {
        firmware,
        class: VehicleClass::Multicopter,
    };
    let version = version.map(|(major, minor)| FirmwareVersion {
        major,
        minor,
        patch: 0,
    });
    MissionCodec::for_vehicle(profile, version)
}

fn check(case: usize, actual: Result<Vec<WireItem>, CodecError>, expected: &Expected) {
    match (actual, expected) {
        (Ok(actual), Expected::Items { items }) => {
            assert_eq!(actual.len(), items.len(), "case {case}: item count");
            for (seq, (actual, expected)) in actual.iter().zip(items).enumerate() {
                assert_eq!(usize::from(expected.seq), seq, "case {case}: old seq");
                assert_eq!(
                    bits(actual),
                    bits(&expected.wire_item()),
                    "case {case}: item {seq}"
                );
            }
        }
        (Err(actual), Expected::Error { error }) => {
            assert_eq!(actual.code(), error, "case {case}: error");
        }
        (actual, expected) => panic!("case {case}: {actual:?}, old code gave {expected:?}"),
    }
}

#[test]
fn mission_codec_matches_python() {
    let cases = serde_json::from_str::<Fixture>(FIXTURE)
        .expect("fixture parses")
        .cases;
    assert_eq!(cases.len(), 202);
    for (index, case) in cases.iter().enumerate() {
        match case {
            Case::Encode {
                firmware,
                verified,
                input,
                result,
            } => {
                let logical: Vec<_> = input.iter().map(Item::wire_item).collect();
                let actual = codec(firmware, *verified).and_then(|codec| codec.encode(&logical));
                check(index, actual, result);
            }
            Case::Decode {
                firmware,
                verified,
                input,
                result,
            } => {
                let wire: Vec<_> = input.iter().map(Item::on_wire).collect();
                let actual = codec(firmware, *verified).and_then(|codec| codec.decode(&wire));
                check(index, actual, result);
            }
            Case::Fence { polygons, result } => {
                let polygons: Vec<_> = polygons
                    .iter()
                    .map(|polygon| FencePolygon {
                        kind: if polygon.inclusion {
                            FenceKind::Inclusion
                        } else {
                            FenceKind::Exclusion
                        },
                        vertices: polygon
                            .vertices
                            .iter()
                            .map(|point| Vertex {
                                lat_e7: point.x,
                                lon_e7: point.y,
                            })
                            .collect(),
                    })
                    .collect();
                let actual = fence_codec::encode(&polygons);
                if let Ok(items) = &actual {
                    let wire: Vec<_> = items
                        .iter()
                        .enumerate()
                        .map(|(seq, item)| item.to_wire(seq as u16, 1, 1, MissionKind::Fence))
                        .collect();
                    assert_eq!(
                        fence_codec::decode(&wire).as_ref(),
                        Ok(&polygons),
                        "case {index}: fence items read back"
                    );
                }
                check(index, actual, result);
            }
        }
    }
}
