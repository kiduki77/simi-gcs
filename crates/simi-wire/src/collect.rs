//! Flight-data channels as the drone writes them (`dxsky_common/channels.py`, `collect_live.py`): the
//! per-channel `.jsonl` files a sortie bundle carries, and the agent's live stream
//! `GET /api/v1/collect/stream`. A sample line is `{seq, t, fc_boot_ns, v}`; the drone writes each one as
//! canonical JSON, so a parsed [`Sample`] re-serializes to the same bytes.
//!
//! Readers follow the old GCS (`backend/contracts/collect_live_message.py`): every envelope is a closed key
//! set, and a message that breaks any rule is refused whole. Sample values are only checked against a
//! schema when the caller asks ([`schema_for`], [`Sample::values_error`]).

use std::collections::BTreeMap;
use std::fmt;
use std::num::{NonZeroU8, NonZeroU64};
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::file_name::is_reserved_device_name;

pub const COLLECT_LIVE_SCHEMA_VERSION: u64 = 1;
pub const CHANNEL_SCHEMA_VERSION: u64 = 1;
pub const STREAM_PATH: &str = "/api/v1/collect/stream";
/// Capability word and block name in the agent's `/api/v1/capabilities`.
pub const CAPABILITY_WORD: &str = "collect_live";

/// One WebSocket message from the agent. The old GCS cap; the agent batches far below it.
pub const MAX_STREAM_MESSAGE_BYTES: usize = 256 * 1024;
/// One line of a sortie channel file. The drone's spool drops a partial line past 1 MiB
/// (`dxsky_common/spool.py` `_MAX_PARTIAL_BYTES`), so no longer line is ever filed.
pub const MAX_COLLECT_LINE_BYTES: usize = 1024 * 1024;
/// Refused lines reported per channel file before reading stops. A healthy file has none, a torn
/// write one.
pub const MAX_LINE_ERRORS: usize = 1000;
pub const MAX_CHANNEL_NAME_LEN: usize = 96;
pub const MAX_SUBSCRIPTIONS: usize = 256;
pub const MAX_HZ: f64 = 200.0;
/// Never thinned by `max_hz`: a dropped event or clock relation is a fact the GCS could never recover.
pub const UNTHROTTLED_CHANNELS: [&str; 2] = ["clock", "events"];

/// A channel name: `^[a-z][a-z0-9_]*(\.[a-z0-9_]+)*$`, at most 96 characters. It is also a file name
/// in the sortie bundle (`channels/<name>.jsonl`), so a first part that is a Windows device name
/// (`nul`, `com1`) is refused.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ChannelName(String);

impl ChannelName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn is_channel_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.len() > MAX_CHANNEL_NAME_LEN || !bytes.first().is_some_and(u8::is_ascii_lowercase) {
        return false;
    }
    let word = |byte: &u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_';
    let mut parts = name.split('.');
    let head_ok = parts
        .next()
        .is_some_and(|head| head.bytes().all(|b| word(&b)) && !is_reserved_device_name(head));
    head_ok && parts.all(|part| !part.is_empty() && part.bytes().all(|b| word(&b)))
}

impl TryFrom<String> for ChannelName {
    type Error = ShapeError;

    fn try_from(name: String) -> Result<Self, ShapeError> {
        if is_channel_name(&name) {
            Ok(Self(name))
        } else {
            Err(ShapeError("channel name shape"))
        }
    }
}

impl From<ChannelName> for String {
    fn from(name: ChannelName) -> Self {
        name.0
    }
}

impl fmt::Display for ChannelName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A value rule a field's type cannot carry. serde reports it inside the parse error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShapeError(pub(crate) &'static str);

impl fmt::Display for ShapeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ShapeError {}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct NonEmpty(String);

impl NonEmpty {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for NonEmpty {
    type Error = ShapeError;

    fn try_from(text: String) -> Result<Self, ShapeError> {
        if text.is_empty() {
            Err(ShapeError("empty string"))
        } else {
            Ok(Self(text))
        }
    }
}

impl From<NonEmpty> for String {
    fn from(text: NonEmpty) -> Self {
        text.0
    }
}

/// The literal `1` in a `schema_version` field. `true` and `1.0` are refused, as the drone refuses them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct SchemaV1;

impl TryFrom<u64> for SchemaV1 {
    type Error = ShapeError;

    fn try_from(version: u64) -> Result<Self, ShapeError> {
        if version == 1 {
            Ok(Self)
        } else {
            Err(ShapeError("schema_version is not 1"))
        }
    }
}

impl From<SchemaV1> for u64 {
    fn from(_: SchemaV1) -> Self {
        1
    }
}

/// A finite number at or above zero.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub struct NonNegative(f64);

impl NonNegative {
    pub fn get(self) -> f64 {
        self.0
    }
}

impl TryFrom<f64> for NonNegative {
    type Error = ShapeError;

    fn try_from(value: f64) -> Result<Self, ShapeError> {
        if value.is_finite() && value >= 0.0 {
            Ok(Self(value))
        } else {
            Err(ShapeError("not a finite non-negative number"))
        }
    }
}

impl From<NonNegative> for f64 {
    fn from(value: NonNegative) -> Self {
        value.0
    }
}

/// A key that must be on the wire but may hold `null`. serde would otherwise read a missing key as `None`.
pub(crate) fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer)
}

/// `Stamp.as_json()`: when something happened, on which clock, how it was measured, and its 1-sigma.
/// `domain` and `method` stay strings so a reader built before a new method still reads the line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stamp {
    pub t_ns: u64,
    pub domain: NonEmpty,
    pub method: NonEmpty,
    #[serde(deserialize_with = "present")]
    pub sigma_ns: Option<u64>,
}

/// One sample line. `seq` is the channel's spool sequence and the idempotency key of the hand-over.
/// `fc_boot_ns` is the FC boot clock time, `null` when unknown. A value missing from one reading is
/// `null` in `v`, never absent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sample {
    pub seq: NonZeroU64,
    pub t: Stamp,
    #[serde(deserialize_with = "present")]
    pub fc_boot_ns: Option<u64>,
    pub v: Map<String, Value>,
}

impl Sample {
    /// `values_error` of `channels.py`: the keys are exactly the schema's, and each non-null value has
    /// the declared type.
    pub fn values_error(&self, schema: Schema) -> Option<ValuesError> {
        let same_keys =
            self.v.len() == schema.len() && schema.iter().all(|(key, _)| self.v.contains_key(*key));
        if !same_keys {
            return Some(ValuesError::KeysDiffer);
        }
        schema.iter().find_map(|(key, spec)| match &self.v[*key] {
            Value::Null => None,
            value if spec.kind.fits(value) => None,
            _ => Some(ValuesError::WrongType {
                field: (*key).to_owned(),
                expected: spec.kind,
            }),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValuesError {
    KeysDiffer,
    WrongType { field: String, expected: FieldType },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldType {
    Float,
    Int,
    Bool,
    Str,
    /// Hamilton `[w, x, y, z]`; what it rotates is the field's `reference`.
    Quaternion,
    IntArray,
    Object,
}

impl FieldType {
    fn fits(self, value: &Value) -> bool {
        let finite = |value: &Value| value.as_f64().is_some_and(f64::is_finite);
        let int = |value: &Value| value.is_i64() || value.is_u64();
        match self {
            Self::Float => finite(value),
            Self::Int => int(value),
            Self::Bool => value.is_boolean(),
            Self::Str => value.is_string(),
            Self::Quaternion => value
                .as_array()
                .is_some_and(|items| items.len() == 4 && items.iter().all(finite)),
            Self::IntArray => value.as_array().is_some_and(|items| items.iter().all(int)),
            Self::Object => value.is_object(),
        }
    }
}

/// `unit` is `None` for dimensionless or categorical values. `reference` is the frame or datum, or the
/// vocabulary of a categorical string.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldSpec {
    #[serde(deserialize_with = "present")]
    pub unit: Option<String>,
    #[serde(deserialize_with = "present")]
    pub reference: Option<String>,
    #[serde(rename = "type")]
    pub kind: FieldType,
}

const fn field(
    unit: Option<&'static str>,
    reference: Option<&'static str>,
    kind: FieldType,
) -> FieldSpecRef {
    FieldSpecRef {
        unit,
        reference,
        kind,
    }
}

/// [`FieldSpec`] in static tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldSpecRef {
    pub unit: Option<&'static str>,
    pub reference: Option<&'static str>,
    pub kind: FieldType,
}

impl FieldSpecRef {
    pub fn to_spec(self) -> FieldSpec {
        FieldSpec {
            unit: self.unit.map(str::to_owned),
            reference: self.reference.map(str::to_owned),
            kind: self.kind,
        }
    }
}

pub type Schema = &'static [(&'static str, FieldSpecRef)];

use FieldType::{Bool, Float, Int, IntArray, Quaternion, Str};

const DEG: Option<&'static str> = Some("deg");
const M: Option<&'static str> = Some("m");
const MPS: Option<&'static str> = Some("m/s");
const RADPS: Option<&'static str> = Some("rad/s");

pub const POSITION_SCHEMA: Schema = &[
    ("lat", field(DEG, Some("WGS84"), Float)),
    ("lon", field(DEG, Some("WGS84"), Float)),
    ("alt_amsl_m", field(M, Some("AMSL (MSL geoid)"), Float)),
    ("alt_rel_m", field(M, Some("above home"), Float)),
];

pub const ATTITUDE_SCHEMA: Schema = &[
    ("q", field(None, Some("body->NED"), Quaternion)),
    ("roll_rate", field(RADPS, Some("body FRD"), Float)),
    ("pitch_rate", field(RADPS, Some("body FRD"), Float)),
    ("yaw_rate", field(RADPS, Some("body FRD"), Float)),
];

pub const VELOCITY_SCHEMA: Schema = &[
    ("vn", field(MPS, Some("NED"), Float)),
    ("ve", field(MPS, Some("NED"), Float)),
    ("vd", field(MPS, Some("NED"), Float)),
];

pub const STATUS_SCHEMA: Schema = &[
    ("armed", field(None, None, Bool)),
    ("mode", field(None, Some("normalised mode name"), Str)),
    (
        "system_status",
        field(
            None,
            Some("uninit|boot|calibrating|standby|active|critical|emergency|poweroff|terminating"),
            Str,
        ),
    ),
];

pub const BATTERY_SCHEMA: Schema = &[
    ("voltage_v", field(Some("V"), None, Float)),
    (
        "current_a",
        field(Some("A"), Some("positive = discharge"), Float),
    ),
    ("remaining_pct", field(Some("%"), Some("0..100"), Float)),
];

pub const MISSION_CURRENT_SCHEMA: Schema = &[
    ("seq", field(None, Some("wire mission seq"), Int)),
    ("total", field(None, Some("item count"), Int)),
    (
        "state",
        field(
            None,
            Some("unknown|no_mission|not_started|active|paused|complete"),
            Str,
        ),
    ),
];

pub const GNSS_QUALITY_SCHEMA: Schema = &[
    (
        "fix_type",
        field(
            None,
            Some("no_gps|no_fix|2d|3d|dgps|rtk_float|rtk_fixed|static|ppp"),
            Str,
        ),
    ),
    ("h_acc_m", field(M, Some("1-sigma horizontal"), Float)),
    ("v_acc_m", field(M, Some("1-sigma vertical"), Float)),
    ("satellites", field(None, Some("satellites used"), Int)),
    ("hdop", field(None, None, Float)),
    (
        "source_field",
        field(None, Some("<protocol>:<message>"), Str),
    ),
];

pub const GIMBAL_ATTITUDE_SCHEMA: Schema = &[
    ("q", field(None, Some("gimbal->frame"), Quaternion)),
    ("frame", field(None, Some("body|earth|mixed"), Str)),
];

pub const GIMBAL_POINTING_SCHEMA: Schema = &[
    (
        "mode",
        field(None, Some("idle|pointing|override|blocked"), Str),
    ),
    ("source", field(None, Some("map"), Str)),
    ("reason", field(None, Some("snake_case word"), Str)),
    ("target_lat", field(DEG, Some("WGS84"), Float)),
    ("target_lon", field(DEG, Some("WGS84"), Float)),
    ("target_alt_rel_m", field(M, Some("above home"), Float)),
    ("yaw_deg", field(DEG, Some("vehicle heading"), Float)),
    ("pitch_deg", field(DEG, Some("horizon"), Float)),
    ("out_of_range", field(None, None, Bool)),
    (
        "error_deg",
        field(DEG, Some("setpoint vs reported attitude"), Float),
    ),
    (
        "setpoint_hz",
        field(Some("Hz"), Some("setpoints sent, last second"), Float),
    ),
    ("slant_range_m", field(M, Some("camera to target"), Float)),
    ("manager_sysid", field(None, Some("MAVLink system id"), Int)),
    (
        "manager_compid",
        field(None, Some("MAVLink component id"), Int),
    ),
    ("primary_sysid", field(None, Some("MAVLink system id"), Int)),
    (
        "primary_compid",
        field(None, Some("MAVLink component id"), Int),
    ),
];

pub const RC_INPUT_SCHEMA: Schema = &[
    (
        "channels_us",
        field(Some("us"), Some("PWM pulse width per RC channel"), IntArray),
    ),
    ("rssi_pct", field(Some("%"), Some("0..100"), Float)),
];

/// The drone's fixed channel schemas. `None` does not mean the name is invalid: names are an open set,
/// and such a channel is described only by its own descriptor.
pub fn schema_for(name: &str) -> Option<Schema> {
    let fixed = match name {
        "vehicle.position" => Some(POSITION_SCHEMA),
        "vehicle.attitude" => Some(ATTITUDE_SCHEMA),
        "vehicle.velocity" => Some(VELOCITY_SCHEMA),
        "vehicle.status" => Some(STATUS_SCHEMA),
        "mission.current" => Some(MISSION_CURRENT_SCHEMA),
        "rc.input" => Some(RC_INPUT_SCHEMA),
        _ => None,
    };
    fixed.or_else(|| {
        let mut parts = name.split('.');
        let (head, index, tail) = (parts.next()?, parts.next()?, parts.next());
        if parts.next().is_some() || index.is_empty() || !index.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        match (head, tail) {
            ("battery", None) => Some(BATTERY_SCHEMA),
            ("gnss", Some("quality")) => Some(GNSS_QUALITY_SCHEMA),
            ("gimbal", Some("attitude")) => Some(GIMBAL_ATTITUDE_SCHEMA),
            ("gimbal", Some("pointing")) => Some(GIMBAL_POINTING_SCHEMA),
            _ => None,
        }
    })
}

/// Who produced a channel, for audit and regeneration. Receivers never branch on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelSource {
    pub implementation: NonEmpty,
    pub version: NonEmpty,
    #[serde(default)]
    pub autopilot: Option<String>,
    #[serde(default)]
    pub autopilot_version: Option<String>,
}

/// `clock_domain` counts the samples' `t`. `nominal_rate_hz` is the rate asked of the source; the
/// observed rate is recorded apart. `source` may be absent: the drone's own receiver does not need it
/// (`ChannelDescriptor.from_json`), and the old GCS read it the same way.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelDescriptor {
    pub schema_version: SchemaV1,
    pub name: ChannelName,
    #[serde(deserialize_with = "schema_map")]
    pub schema: BTreeMap<String, FieldSpec>,
    #[serde(default)]
    pub source: Option<ChannelSource>,
    pub clock_domain: NonEmpty,
    #[serde(deserialize_with = "present")]
    pub nominal_rate_hz: Option<NonNegative>,
}

fn schema_map<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, FieldSpec>, D::Error> {
    let schema = BTreeMap::<String, FieldSpec>::deserialize(deserializer)?;
    if schema.is_empty() || schema.contains_key("") {
        return Err(serde::de::Error::custom(
            "a channel has at least one field, each with a non-empty name",
        ));
    }
    Ok(schema)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GapReason {
    /// The agent dropped a batch for a client that read too slowly.
    AgentDrop,
    /// Samples never reached the agent (a seq jump on the collect socket).
    CollectDrop,
    /// The channel's numbering restarted; what was missed cannot be told.
    Reconnect,
}

/// A message from the agent on the live stream.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamMessage {
    /// Once, right after the upgrade. `sysid` and `device_id` are `None` before pairing.
    Hello {
        sysid: Option<NonZeroU8>,
        device_id: Option<String>,
        descriptors: Vec<ChannelDescriptor>,
    },
    /// A channel appeared or changed. It reaches the receiver before that channel's samples.
    Descriptor(ChannelDescriptor),
    /// One channel's lines, `seq` strictly increasing, at least one.
    Samples {
        channel: ChannelName,
        samples: Vec<Sample>,
    },
    /// `from_seq <= to_seq` when both are known.
    Gap {
        channel: ChannelName,
        reason: GapReason,
        from_seq: Option<NonZeroU64>,
        to_seq: Option<NonZeroU64>,
    },
}

#[derive(Debug)]
pub enum CollectError {
    /// Refused before parsing.
    TooLarge {
        len: usize,
        max: usize,
    },
    /// Not JSON, not an object, or a field breaks its rule. Carries serde's message.
    Malformed(serde_json::Error),
    /// `type` is missing or not a message the agent sends.
    UnknownType,
    EmptySamples,
    SeqNotIncreasing {
        index: usize,
    },
    DuplicateDescriptor(ChannelName),
    GapReversed,
}

impl fmt::Display for CollectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { len, max } => write!(f, "message is {len} bytes, over {max}"),
            Self::Malformed(error) => write!(f, "malformed message: {error}"),
            Self::UnknownType => f.write_str("type is not a collect stream message"),
            Self::EmptySamples => f.write_str("a samples batch has at least one sample"),
            Self::SeqNotIncreasing { index } => {
                write!(f, "samples[{index}].seq does not increase")
            }
            Self::DuplicateDescriptor(name) => write!(f, "hello repeats descriptor {name}"),
            Self::GapReversed => f.write_str("gap from_seq is after to_seq"),
        }
    }
}

impl std::error::Error for CollectError {}

impl From<serde_json::Error> for CollectError {
    fn from(error: serde_json::Error) -> Self {
        Self::Malformed(error)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HelloBody {
    #[serde(rename = "schema_version")]
    _schema_version: SchemaV1,
    #[serde(deserialize_with = "present")]
    sysid: Option<NonZeroU8>,
    #[serde(deserialize_with = "present")]
    device_id: Option<String>,
    descriptors: Vec<ChannelDescriptor>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DescriptorBody {
    descriptor: ChannelDescriptor,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SamplesBody {
    channel: ChannelName,
    samples: Vec<Sample>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GapBody {
    channel: ChannelName,
    reason: GapReason,
    #[serde(deserialize_with = "present")]
    from_seq: Option<NonZeroU64>,
    #[serde(deserialize_with = "present")]
    to_seq: Option<NonZeroU64>,
}

fn increasing(samples: &[Sample]) -> Result<(), CollectError> {
    if samples.is_empty() {
        return Err(CollectError::EmptySamples);
    }
    match samples
        .windows(2)
        .position(|pair| pair[1].seq <= pair[0].seq)
    {
        Some(index) => Err(CollectError::SeqNotIncreasing { index: index + 1 }),
        None => Ok(()),
    }
}

impl StreamMessage {
    /// One WebSocket text message, refused whole when it breaks any rule.
    pub fn parse(raw: &[u8]) -> Result<Self, CollectError> {
        if raw.len() > MAX_STREAM_MESSAGE_BYTES {
            return Err(CollectError::TooLarge {
                len: raw.len(),
                max: MAX_STREAM_MESSAGE_BYTES,
            });
        }
        let mut object = serde_json::from_slice::<Map<String, Value>>(raw)?;
        let Some(Value::String(kind)) = object.remove("type") else {
            return Err(CollectError::UnknownType);
        };
        let body = Value::Object(object);
        match kind.as_str() {
            "hello" => {
                let hello: HelloBody = serde_json::from_value(body)?;
                let mut seen = std::collections::BTreeSet::new();
                if let Some(repeat) = hello.descriptors.iter().find(|d| !seen.insert(&d.name)) {
                    return Err(CollectError::DuplicateDescriptor(repeat.name.clone()));
                }
                Ok(Self::Hello {
                    sysid: hello.sysid,
                    device_id: hello.device_id,
                    descriptors: hello.descriptors,
                })
            }
            "descriptor" => {
                let body: DescriptorBody = serde_json::from_value(body)?;
                Ok(Self::Descriptor(body.descriptor))
            }
            "samples" => {
                let body: SamplesBody = serde_json::from_value(body)?;
                increasing(&body.samples)?;
                Ok(Self::Samples {
                    channel: body.channel,
                    samples: body.samples,
                })
            }
            "gap" => {
                let gap: GapBody = serde_json::from_value(body)?;
                if let (Some(from), Some(to)) = (gap.from_seq, gap.to_seq)
                    && from > to
                {
                    return Err(CollectError::GapReversed);
                }
                Ok(Self::Gap {
                    channel: gap.channel,
                    reason: gap.reason,
                    from_seq: gap.from_seq,
                    to_seq: gap.to_seq,
                })
            }
            _ => Err(CollectError::UnknownType),
        }
    }
}

/// Why one line of a channel file was refused. The rest of the file still reads.
#[derive(Debug)]
pub enum LineError {
    TooLong {
        len: usize,
    },
    /// The last line has no newline: the writer stopped mid-line.
    Unterminated,
    Malformed(serde_json::Error),
    /// [`MAX_LINE_ERRORS`] lines were already refused. Reading stops here.
    TooManyErrors,
}

#[derive(Debug)]
pub struct CollectLineError {
    /// 1-based.
    pub line: usize,
    pub error: LineError,
}

impl fmt::Display for CollectLineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.error {
            LineError::TooLong { len } => write!(
                f,
                "line {} is {len} bytes, over {MAX_COLLECT_LINE_BYTES}",
                self.line
            ),
            LineError::Unterminated => write!(f, "line {} has no newline", self.line),
            LineError::Malformed(error) => write!(f, "line {}: {error}", self.line),
            LineError::TooManyErrors => write!(
                f,
                "line {}: {MAX_LINE_ERRORS} lines refused already, the rest is not read",
                self.line
            ),
        }
    }
}

impl std::error::Error for CollectLineError {}

/// The samples of one sortie channel file (`channels/<name>.jsonl`, `events.jsonl`, `clock.jsonl`), in
/// file order. Blank lines are skipped. Each bad line is its own error, so a caller can skip it as the
/// old GCS did and still read the rest. After [`MAX_LINE_ERRORS`] bad lines one
/// [`LineError::TooManyErrors`] ends the file, so a caller that keeps every error holds a bounded list.
pub fn collect_lines(file: &[u8]) -> impl Iterator<Item = Result<Sample, CollectLineError>> + '_ {
    let mut rest = file;
    let mut number = 0;
    let mut errors = 0;
    std::iter::from_fn(move || {
        loop {
            if rest.is_empty() {
                return None;
            }
            number += 1;
            let (line, terminated) = match rest.iter().position(|&b| b == b'\n') {
                Some(end) => {
                    let line = &rest[..end];
                    rest = &rest[end + 1..];
                    (line, true)
                }
                None => (std::mem::take(&mut rest), false),
            };
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let mut error = if line.len() > MAX_COLLECT_LINE_BYTES {
                LineError::TooLong { len: line.len() }
            } else if !terminated {
                LineError::Unterminated
            } else {
                match serde_json::from_slice::<Sample>(line) {
                    Ok(sample) => return Some(Ok(sample)),
                    Err(error) => LineError::Malformed(error),
                }
            };
            if errors == MAX_LINE_ERRORS {
                rest = &[];
                error = LineError::TooManyErrors;
            }
            errors += 1;
            return Some(Err(CollectLineError {
                line: number,
                error,
            }));
        }
    })
}

/// A channel pattern in a subscription: a name, `prefix.*`, or `*`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ChannelPattern(String);

impl ChannelPattern {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn matches(&self, channel: &str) -> bool {
        match self.0.as_str() {
            "*" => true,
            pattern => match pattern.strip_suffix('*') {
                Some(prefix) => channel.starts_with(prefix),
                None => pattern == channel,
            },
        }
    }

    /// Several entries can match one channel; the most specific one sets its rate.
    fn specificity(&self) -> (u8, usize) {
        match self.0.as_str() {
            "*" => (0, 0),
            pattern if pattern.ends_with(".*") => (1, pattern.len()),
            pattern => (2, pattern.len()),
        }
    }
}

impl TryFrom<String> for ChannelPattern {
    type Error = ShapeError;

    fn try_from(pattern: String) -> Result<Self, ShapeError> {
        let name = pattern.strip_suffix(".*").unwrap_or(&pattern);
        if pattern == "*" || is_channel_name(name) {
            Ok(Self(pattern))
        } else {
            Err(ShapeError("a channel pattern is a name, prefix.* or *"))
        }
    }
}

impl From<ChannelPattern> for String {
    fn from(pattern: ChannelPattern) -> Self {
        pattern.0
    }
}

/// `max_hz` in `(0, 200]`, or `None` for every sample.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub struct MaxHz(f64);

impl MaxHz {
    pub fn get(self) -> f64 {
        self.0
    }

    /// The thinning interval: at most one sample per `1 / max_hz`. The drone takes any positive rate,
    /// so a rate like `1e-300` is legal; its interval outlasts `Duration` and saturates to the longest.
    pub fn interval(self) -> Duration {
        Duration::try_from_secs_f64(1.0 / self.0).unwrap_or(Duration::MAX)
    }
}

impl TryFrom<f64> for MaxHz {
    type Error = ShapeError;

    fn try_from(rate: f64) -> Result<Self, ShapeError> {
        if rate > 0.0 && rate <= MAX_HZ {
            Ok(Self(rate))
        } else {
            Err(ShapeError("max_hz is not in (0, 200]"))
        }
    }
}

impl From<MaxHz> for f64 {
    fn from(rate: MaxHz) -> Self {
        rate.0
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelRequest {
    pub channel: ChannelPattern,
    #[serde(deserialize_with = "present")]
    pub max_hz: Option<MaxHz>,
}

/// GCS to agent. The latest subscribe replaces the one before; an empty list asks for nothing.
#[derive(Debug, Clone, PartialEq)]
pub struct Subscribe {
    channels: Vec<ChannelRequest>,
}

#[derive(Debug)]
pub enum SubscribeError {
    Malformed(serde_json::Error),
    NotSubscribe,
    TooMany { len: usize },
    RepeatedPattern(ChannelPattern),
}

impl fmt::Display for SubscribeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(error) => write!(f, "malformed subscribe: {error}"),
            Self::NotSubscribe => f.write_str("type is not subscribe"),
            Self::TooMany { len } => write!(f, "{len} subscriptions, over {MAX_SUBSCRIPTIONS}"),
            Self::RepeatedPattern(pattern) => write!(f, "pattern {} repeats", pattern.as_str()),
        }
    }
}

impl std::error::Error for SubscribeError {}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubscribeWire {
    #[serde(rename = "type")]
    kind: String,
    schema_version: SchemaV1,
    channels: Vec<ChannelRequest>,
}

impl Subscribe {
    /// The agent's rules (`collect_live.subscribe_error`): at most 256 entries, one per pattern. The
    /// agent closes the socket on a subscribe that breaks them, so the GCS checks before sending.
    pub fn new(channels: Vec<ChannelRequest>) -> Result<Self, SubscribeError> {
        if channels.len() > MAX_SUBSCRIPTIONS {
            return Err(SubscribeError::TooMany {
                len: channels.len(),
            });
        }
        let mut seen = std::collections::HashSet::new();
        if let Some(repeat) = channels.iter().find(|entry| !seen.insert(&entry.channel)) {
            return Err(SubscribeError::RepeatedPattern(repeat.channel.clone()));
        }
        Ok(Self { channels })
    }

    pub fn parse(value: Value) -> Result<Self, SubscribeError> {
        let wire: SubscribeWire =
            serde_json::from_value(value).map_err(SubscribeError::Malformed)?;
        if wire.kind != "subscribe" {
            return Err(SubscribeError::NotSubscribe);
        }
        Self::new(wire.channels)
    }

    pub fn channels(&self) -> &[ChannelRequest] {
        &self.channels
    }

    pub fn to_json(&self) -> String {
        let wire = SubscribeWire {
            kind: "subscribe".to_owned(),
            schema_version: SchemaV1,
            channels: self.channels.clone(),
        };
        serde_json::to_string(&wire).expect("a subscribe always serializes")
    }

    /// `None` when no entry matches the channel. Otherwise the most specific entry's rate, `None` inside
    /// meaning every sample.
    pub fn rate_for(&self, channel: &str) -> Option<Option<MaxHz>> {
        self.channels
            .iter()
            .filter(|entry| entry.channel.matches(channel))
            .max_by_key(|entry| entry.channel.specificity())
            .map(|entry| entry.max_hz)
    }
}

/// Whether `max_hz` thins this channel. `events` and `clock` never are.
pub fn throttled(channel: &str, rate: Option<MaxHz>) -> bool {
    rate.is_some() && !UNTHROTTLED_CHANNELS.contains(&channel)
}

/// One item per interval, the newest. The first item after a quiet interval goes at once; inside an
/// interval only the newest is held and it goes when the interval ends. Never an average, never a stale
/// one. The agent thins each client this way, and a GCS hub fanning one stream out at several rates
/// must thin the same way.
#[derive(Debug, Clone)]
pub struct LatestOnly<T> {
    interval: Duration,
    next_due: Option<Duration>,
    pending: Option<T>,
}

impl<T> LatestOnly<T> {
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            next_due: None,
            pending: None,
        }
    }

    /// `now` is time on one monotonic clock. Returns the item when it may go now.
    pub fn offer(&mut self, item: T, now: Duration) -> Option<T> {
        if self.next_due.is_none_or(|due| now >= due) {
            self.next_due = Some(now.saturating_add(self.interval));
            self.pending = None;
            return Some(item);
        }
        self.pending = Some(item);
        None
    }

    pub fn release(&mut self, now: Duration) -> Option<T> {
        let due = self.next_due?;
        if now < due {
            return None;
        }
        let item = self.pending.take()?;
        self.next_due = Some(now.saturating_add(self.interval));
        Some(item)
    }

    /// When the held item becomes due, if one is held.
    pub fn deadline(&self) -> Option<Duration> {
        self.pending.as_ref().and(self.next_due)
    }
}

/// The agent's `collect_live` capability block. Counters are for display; only `available` and the
/// schema version gate the stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectLiveCapability {
    pub available: bool,
    pub schema_version: u64,
    pub channels: u64,
    pub received: u64,
    pub rejected: u64,
    pub dropped: u64,
    pub undescribed: u64,
    pub last_rejection: Option<String>,
}

impl CollectLiveCapability {
    pub fn stream_usable(&self) -> bool {
        self.available && self.schema_version == COLLECT_LIVE_SCHEMA_VERSION
    }
}
