//! Frames on the wire: parsing received bytes, encoding and signing outgoing messages, and which
//! HEARTBEAT counts as a vehicle's autopilot.

use std::collections::VecDeque;
use std::time::{Instant, SystemTime};

use ops_api::{SigningKey, Sysid};
use simi_mavlink::mavlink::dialects::ardupilotmega::{MavAutopilot, MavMessage, MavType};
use simi_mavlink::mavlink::error::MessageReadError;
use simi_mavlink::mavlink::{
    MAVLinkMessageRaw, MAVLinkV2MessageRaw, MavHeader, MavlinkReader, Message,
};

use crate::signing::SharedSigning;

/// One CRC-valid frame in the dialect, with its raw bytes for the signature check.
pub(crate) struct Parsed {
    pub header: MavHeader,
    pub message: MavMessage,
    pub raw: MAVLinkMessageRaw,
}

/// Turns received bytes into frames. Keeps a partial frame for the next chunk, skips frames that
/// fail CRC or are not in the dialect.
pub(crate) struct FrameParser {
    reader: MavlinkReader<VecDeque<u8>>,
}

impl FrameParser {
    pub fn new() -> Self {
        Self {
            reader: MavlinkReader::new(VecDeque::new()),
        }
    }

    pub fn push(&mut self, bytes: &[u8]) -> Vec<Parsed> {
        self.reader.get_mut().extend(bytes);
        let mut frames = Vec::new();
        loop {
            match self.reader.read_any_raw_message::<MavMessage>() {
                Ok(raw) => {
                    if let Ok(message) =
                        MavMessage::parse(raw.version(), raw.message_id(), raw.payload())
                    {
                        let header = MavHeader {
                            system_id: raw.system_id(),
                            component_id: raw.component_id(),
                            sequence: raw.sequence(),
                        };
                        frames.push(Parsed {
                            header,
                            message,
                            raw,
                        });
                    }
                }
                Err(MessageReadError::Parse(_)) => {}
                Err(MessageReadError::Io(_)) => return frames,
            }
        }
    }
}

/// Encodes a MAVLink 2 frame, signed with `key` when the link signs.
pub(crate) fn encode(
    header: MavHeader,
    message: &MavMessage,
    signing: Option<(&SharedSigning, Sysid, &SigningKey)>,
    wall: SystemTime,
    now: Instant,
) -> Vec<u8> {
    let mut raw = MAVLinkV2MessageRaw::new();
    match signing {
        Some((signing, sysid, key)) => {
            raw.serialize_message_for_signing(header, message);
            signing.sign(&mut raw, sysid, key, wall, now);
        }
        None => raw.serialize_message(header, message),
    }
    raw.raw_bytes().to_vec()
}

/// A HEARTBEAT that keeps a link and a route alive: from an autopilot (not MAV_AUTOPILOT_INVALID,
/// not a GCS) at component 0 or 1, from a valid sysid. A companion computer that reports itself
/// as a generic autopilot from component 191 does not count.
pub(crate) fn autopilot_heartbeat(header: &MavHeader, message: &MavMessage) -> Option<Sysid> {
    let MavMessage::HEARTBEAT(heartbeat) = message else {
        return None;
    };
    if heartbeat.autopilot == MavAutopilot::MAV_AUTOPILOT_INVALID
        || heartbeat.mavtype == MavType::MAV_TYPE_GCS
        || !matches!(header.component_id, 0 | 1)
    {
        return None;
    }
    u8::try_from(header.system_id).ok().and_then(Sysid::new)
}

#[cfg(test)]
mod tests {
    use simi_mavlink::mavlink::dialects::ardupilotmega::HEARTBEAT_DATA;

    use super::*;

    fn heartbeat(autopilot: MavAutopilot, mavtype: MavType) -> MavMessage {
        MavMessage::HEARTBEAT(HEARTBEAT_DATA {
            autopilot,
            mavtype,
            ..HEARTBEAT_DATA::DEFAULT
        })
    }

    #[test]
    fn parser_joins_split_frames_and_skips_garbage() {
        let header = MavHeader {
            system_id: 1,
            component_id: 1,
            sequence: 7,
        };
        let message = heartbeat(MavAutopilot::MAV_AUTOPILOT_INVALID, MavType::MAV_TYPE_GCS);
        let frame = encode(header, &message, None, SystemTime::now(), Instant::now());
        let mut stream = vec![0xFD, 0x00, 0x42];
        stream.extend_from_slice(&frame);
        stream.extend_from_slice(&frame);
        let (first, rest) = stream.split_at(stream.len() - 5);

        let mut parser = FrameParser::new();
        assert_eq!(parser.push(first).len(), 1);
        let tail = parser.push(rest);
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].header, header);
    }

    #[test]
    fn only_autopilot_heartbeats_count() {
        let from = |system_id, component_id| MavHeader {
            system_id,
            component_id,
            sequence: 0,
        };
        let ardupilot = heartbeat(
            MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
            MavType::MAV_TYPE_QUADROTOR,
        );
        let sysid = Sysid::new(3);
        assert_eq!(autopilot_heartbeat(&from(3, 1), &ardupilot), sysid);
        assert_eq!(autopilot_heartbeat(&from(3, 0), &ardupilot), sysid);
        assert_eq!(autopilot_heartbeat(&from(3, 191), &ardupilot), None);
        assert_eq!(autopilot_heartbeat(&from(0, 1), &ardupilot), None);
        assert_eq!(autopilot_heartbeat(&from(255, 1), &ardupilot), None);
        let gcs = heartbeat(MavAutopilot::MAV_AUTOPILOT_INVALID, MavType::MAV_TYPE_GCS);
        assert_eq!(autopilot_heartbeat(&from(3, 1), &gcs), None);
        let gcs_claiming_autopilot = heartbeat(
            MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
            MavType::MAV_TYPE_GCS,
        );
        assert_eq!(
            autopilot_heartbeat(&from(3, 1), &gcs_claiming_autopilot),
            None
        );
    }
}
