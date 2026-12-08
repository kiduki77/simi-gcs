//! Onboard AI detection messages (`dxsky_common/ai_detections.py`), relayed by the agent on
//! `GET /api/v1/ai/detections/stream` and drawn over live video. Values follow the drone's rules. Unknown
//! keys are ignored here, where the drone as producer refuses them; the old GCS read them the same way
//! (`backend/contracts/ai_detection_message.py`).

use std::fmt;
use std::num::{NonZeroU8, NonZeroU32};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::ContentHash;
use crate::collect::{NonEmpty, NonNegative, SchemaV1, ShapeError, Stamp, present};

pub const STREAM_PATH: &str = "/api/v1/ai/detections/stream";
/// One message is one onboard datagram; the drone's `MAX_DATAGRAM_BYTES`.
pub const MAX_DETECTION_MESSAGE_BYTES: usize = 60 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DetectionsType {
    #[serde(rename = "detections")]
    Detections,
}

/// Detections on one video frame. An empty `boxes` is a heartbeat: the model ran and saw nothing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DetectionMessage {
    #[serde(rename = "type")]
    pub kind: DetectionsType,
    pub schema_version: SchemaV1,
    pub sysid: NonZeroU8,
    pub workload: NonEmpty,
    #[serde(serialize_with = "hash_out", deserialize_with = "hash_in")]
    pub release_digest: ContentHash,
    pub profile_revision: u64,
    pub frame: DetectionFrame,
    pub inference: Inference,
    pub boxes: Vec<DetectionBox>,
}

/// Which frame the boxes belong to. The overlay joins on `(stream_id, stream_epoch, rtp_timestamp)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DetectionFrame {
    pub stream_id: NonEmpty,
    pub stream_epoch: u64,
    pub rtp_timestamp: u32,
    pub frame_seq: u64,
    pub ssrc: u32,
    pub width: NonZeroU32,
    pub height: NonZeroU32,
    #[serde(deserialize_with = "open_stamp")]
    pub capture: Stamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Inference {
    pub latency_ms: NonNegative,
}

/// A box in normalized image coordinates, top-left origin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DetectionBox {
    pub x: Unit,
    pub y: Unit,
    pub w: Unit,
    pub h: Unit,
    pub class_id: u64,
    pub label: String,
    pub score: Unit,
    #[serde(default)]
    pub track_id: Option<u64>,
}

/// A finite number in `[0, 1]`.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub struct Unit(f64);

impl Unit {
    pub fn get(self) -> f64 {
        self.0
    }
}

impl TryFrom<f64> for Unit {
    type Error = ShapeError;

    fn try_from(value: f64) -> Result<Self, ShapeError> {
        if (0.0..=1.0).contains(&value) {
            Ok(Self(value))
        } else {
            Err(ShapeError("not a number in [0, 1]"))
        }
    }
}

impl From<Unit> for f64 {
    fn from(value: Unit) -> Self {
        value.0
    }
}

fn hash_out<S: Serializer>(hash: &ContentHash, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(hash)
}

fn hash_in<'de, D: Deserializer<'de>>(deserializer: D) -> Result<ContentHash, D::Error> {
    String::deserialize(deserializer)?
        .parse()
        .map_err(serde::de::Error::custom)
}

#[derive(Deserialize)]
struct OpenStamp {
    t_ns: u64,
    domain: NonEmpty,
    method: NonEmpty,
    #[serde(deserialize_with = "present")]
    sigma_ns: Option<u64>,
}

fn open_stamp<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Stamp, D::Error> {
    let stamp = OpenStamp::deserialize(deserializer)?;
    Ok(Stamp {
        t_ns: stamp.t_ns,
        domain: stamp.domain,
        method: stamp.method,
        sigma_ns: stamp.sigma_ns,
    })
}

#[derive(Debug)]
pub enum DetectionError {
    TooLarge { len: usize },
    Malformed(serde_json::Error),
}

impl fmt::Display for DetectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { len } => write!(
                f,
                "detection message is {len} bytes, over {MAX_DETECTION_MESSAGE_BYTES}"
            ),
            Self::Malformed(error) => write!(f, "malformed detection message: {error}"),
        }
    }
}

impl std::error::Error for DetectionError {}

impl DetectionMessage {
    pub fn parse(raw: &[u8]) -> Result<Self, DetectionError> {
        if raw.len() > MAX_DETECTION_MESSAGE_BYTES {
            return Err(DetectionError::TooLarge { len: raw.len() });
        }
        serde_json::from_slice(raw).map_err(DetectionError::Malformed)
    }
}

/// `a - b` on the 32-bit RTP clock, wrapping: positive when `a` is later. Half the ring away reads as
/// earlier.
pub fn rtp_diff(a: u32, b: u32) -> i32 {
    a.wrapping_sub(b).cast_signed()
}
