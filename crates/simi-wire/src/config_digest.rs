//! The vehicle config document and its digest (`dxsky_common/vehicle_config.py`, config_schema 6).
//!
//! The GCS pushes a [`DesiredConfig`]. The vehicle validates it with its pydantic model, applies it, and
//! reports `sha256(canonical_json(model_dump(mode="json")) minus revision, digest, setup)`. The GCS
//! computes the same digest over what it pushed, so equal digests prove the vehicle runs that document.
//! The Rust types therefore serialize to the exact pydantic dump: every field, defaults filled, `None`
//! as `null`, except the fields the drone's serializers drop (absent optional sections, an absent
//! collection port, recording while off, absent task regions). [`DesiredConfig::validate`] refuses
//! what the drone's validators refuse, so the GCS never pushes a document the vehicle would reject.

use std::fmt;
use std::str::FromStr;

use serde::ser::SerializeStruct as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::canonical::{CanonicalError, ContentHash, to_canonical};
use crate::pystr::python_isspace;
use crate::strict_text::{self, StrictJsonError};

pub const SCHEMA_VERSION: u32 = 1;

/// Top-level sections the digest does not cover: the digest itself, the apply counter, and the setup
/// wizard's progress, none of which describe the vehicle.
pub const DIGEST_EXCLUDES: [&str; 3] = ["revision", "digest", "setup"];

/// Top-level sections left out of every dump when empty, so a document without them keeps the digest
/// an older build computed.
pub const OPTIONAL_SECTIONS: [&str; 3] = ["ai", "mavlink", "payload"];

/// A push whose changes all sit under these prefixes applies at once, armed or not, with no restart.
pub const LIVE_APPLY_PREFIXES: [&str; 2] = ["ai.", "payload.camera."];

/// The fields `GET /api/v1/config` may return, per section (`vehicle_config.PUBLIC_FIELDS`).
pub const PUBLIC_FIELDS: [(&str, &[&str]); 14] = [
    ("", &["schema_version", "revision", "digest"]),
    ("vehicle", &["sysid", "name", "autopilot"]),
    ("fc", &["device", "baud", "collect_device", "collect_baud"]),
    ("network", &["kind", "interface"]),
    ("gcs", &["mode", "host", "link_port", "discovery_port"]),
    (
        "video",
        &[
            "enabled",
            "camera",
            "camera_host",
            "rtsp_ingest_base",
            "record",
        ],
    ),
    ("rtk", &["enabled", "profile_name"]),
    (
        "rtk.ntrip",
        &["host", "port", "mount", "user", "credential_ref"],
    ),
    ("agent", &["port", "bind"]),
    ("setup", &["mode", "completed_steps", "completed_at"]),
    ("ai", &["task_profile"]),
    ("mavlink", &[]),
    (
        "mavlink.signing",
        &[
            "enabled",
            "credential_ref",
            "key_version",
            "enforce_gcs_inbound",
        ],
    ),
    ("payload", &["camera"]),
];

pub const RTK_SECRET_PREFIX: &str = "secret://rtk/";
pub const MAVLINK_SECRET_PREFIX: &str = "secret://mavlink/";
pub const MAX_REGIONS: usize = 8;
pub const REGION_POINTS: std::ops::RangeInclusive<usize> = 3..=32;
pub const MAX_PROFILE_CLASSES: usize = 1000;
pub const MAX_CLASS_NAME: usize = 128;
pub const ROI_TOLERANCE: f64 = 1e-9;
pub const MAX_ZOOM_STEPS: usize = 64;
pub const QUATERNION_NORM_TOLERANCE: f64 = 1e-6;
pub const MAX_IMAGE_SIDE: u32 = 16384;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesiredConfig {
    #[serde(default = "schema_version")]
    pub schema_version: u32,
    #[serde(default, deserialize_with = "null_as_default")]
    pub revision: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub digest: String,
    #[serde(default)]
    pub vehicle: VehicleSection,
    #[serde(default)]
    pub fc: FcSection,
    #[serde(default)]
    pub network: NetworkSection,
    #[serde(default)]
    pub gcs: GcsSection,
    #[serde(default)]
    pub video: VideoSection,
    #[serde(default)]
    pub rtk: RtkSection,
    #[serde(default)]
    pub agent: AgentSection,
    #[serde(default)]
    pub setup: SetupSection,
    #[serde(default, skip_serializing_if = "no_task_profile")]
    pub ai: Option<AiSection>,
    #[serde(default, skip_serializing_if = "no_signing")]
    pub mavlink: Option<MavlinkSection>,
    #[serde(default, skip_serializing_if = "no_camera")]
    pub payload: Option<PayloadSection>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VehicleSection {
    #[serde(default = "default_sysid")]
    pub sysid: u8,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub autopilot: Option<Autopilot>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Autopilot {
    Px4,
    Ardupilot,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FcSection {
    #[serde(default)]
    pub device: Option<String>,
    #[serde(default = "default_baud")]
    pub baud: u32,
    /// A second flight controller port for the high-rate collector. With none, `collect_device` and
    /// `collect_baud` both leave the dump, so the document hashes as a config_schema 3 document.
    #[serde(default)]
    pub collect_device: Option<String>,
    #[serde(default = "default_baud")]
    pub collect_baud: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkSection {
    #[serde(default)]
    pub kind: NetworkKind,
    #[serde(default)]
    pub interface: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkKind {
    Lan,
    Lte,
    Ethernet,
    Vpn,
    #[default]
    Later,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GcsSection {
    #[serde(default)]
    pub mode: GcsMode,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default = "default_link_port")]
    pub link_port: u16,
    #[serde(default = "default_discovery_port")]
    pub discovery_port: u16,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GcsMode {
    /// The vehicle broadcasts its beacon and the GCS dials back.
    #[default]
    Discovered,
    /// The vehicle dials the GCS at `host`.
    Manual,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VideoSection {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub camera: CameraKind,
    #[serde(default)]
    pub camera_host: Option<String>,
    #[serde(default)]
    pub rtsp_ingest_base: Option<String>,
    /// Onboard recording. Off leaves the dump, so the document hashes as a config_schema 5 document.
    #[serde(default)]
    pub record: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CameraKind {
    Siyi,
    Testsrc,
    #[default]
    None,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NtripSection {
    pub host: String,
    #[serde(default = "default_ntrip_port")]
    pub port: u16,
    pub mount: String,
    #[serde(default)]
    pub user: String,
    /// A `secret://` name. The caster password itself never enters the document.
    #[serde(default)]
    pub credential_ref: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RtkSection {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub ntrip: Option<NtripSection>,
    #[serde(default)]
    pub profile_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSection {
    #[serde(default = "default_agent_port")]
    pub port: u16,
    #[serde(default = "default_agent_bind")]
    pub bind: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupSection {
    #[serde(default)]
    pub mode: SetupMode,
    #[serde(default)]
    pub completed_steps: Vec<String>,
    #[serde(default)]
    pub completed_at: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SetupMode {
    #[default]
    Simple,
    Advanced,
    Profile,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiSection {
    #[serde(default)]
    pub task_profile: Option<TaskProfile>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskProfile {
    pub profile_id: String,
    pub revision: u64,
    pub body: TaskProfileBody,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskProfileBody {
    /// `None` keeps every class. The key itself is required.
    #[serde(deserialize_with = "Option::deserialize")]
    pub classes: Option<Vec<String>>,
    pub score_threshold: f64,
    pub top_k: u32,
    pub nms_iou: f64,
    pub max_hz: f64,
    #[serde(deserialize_with = "Option::deserialize")]
    pub roi: Option<TaskRoi>,
    pub outputs: TaskOutputs,
    /// `None` and an empty list are one document: neither appears in the dump (config_schema 3).
    #[serde(default, skip_serializing_if = "no_regions")]
    pub regions: Option<Vec<TaskRegion>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskRoi {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskRegion {
    pub mode: RegionMode,
    pub points: Vec<[f64; 2]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RegionMode {
    Include,
    Exclude,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskOutputs {
    pub overlay: bool,
    pub record: bool,
    /// Must be false: the vehicle has no tracker yet.
    pub tracking: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MavlinkSection {
    #[serde(default)]
    pub signing: Option<MavlinkSigningSection>,
}

/// The MAVLink signing key's name and version. The key travels in the secret envelope, never here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MavlinkSigningSection {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub credential_ref: Option<String>,
    #[serde(default)]
    pub key_version: u64,
    #[serde(default)]
    pub enforce_gcs_inbound: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PayloadSection {
    #[serde(default)]
    pub camera: Option<CameraProfile>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraProfile {
    #[serde(default)]
    pub calibration_id: Option<String>,
    pub quality: CalibrationQuality,
    #[serde(default)]
    pub hfov_deg: Option<f64>,
    #[serde(default)]
    pub optics: Option<CameraOptics>,
    #[serde(default)]
    pub mount_rotation: Option<CameraMountRotation>,
    #[serde(default)]
    pub lever_arm: Option<CameraLeverArm>,
    #[serde(default)]
    pub delays: Option<CameraDelays>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CalibrationQuality {
    Measured,
    Nominal,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraOptics {
    pub width: u32,
    pub height: u32,
    pub fx: f64,
    pub fy: f64,
    pub cx: f64,
    pub cy: f64,
    pub k1: f64,
    pub k2: f64,
    pub p1: f64,
    pub p2: f64,
    #[serde(default)]
    pub zoom_table: Option<Vec<CameraZoomStep>>,
    #[serde(default)]
    pub readout_ns: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraZoomStep {
    pub zoom: f64,
    pub fx: f64,
    pub fy: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraMountRotation {
    pub w: f64,
    pub x: f64,
    pub y: f64,
    pub z: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraLeverArm {
    pub forward_m: f64,
    pub right_m: f64,
    pub down_m: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraDelays {
    #[serde(default)]
    pub exposure_to_arrival: Option<CameraDelay>,
    #[serde(default)]
    pub gimbal_device: Option<CameraDelay>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraDelay {
    pub value_ms: f64,
    pub sigma_ms: f64,
}

/// sha256 of the canonical JSON of a valid [`DesiredConfig`] without [`DIGEST_EXCLUDES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConfigDigest(ContentHash);

impl ConfigDigest {
    pub fn of(config: &DesiredConfig) -> Result<Self, ConfigError> {
        Ok(Self(ContentHash::of(&config.digest_payload()?)?))
    }
}

impl fmt::Display for ConfigDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for ConfigDigest {
    type Err = crate::ParseDigestError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        text.parse().map(Self)
    }
}

/// Why a document is not one the vehicle accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// The text is not strict JSON ([`strict_text`]).
    Text(StrictJsonError),
    /// The JSON does not have the document's shape: an unknown key, a missing required key, or a value
    /// of the wrong type.
    Shape(String),
    /// A value breaks a rule the drone's model enforces. `field` is the dotted path.
    Invalid {
        field: String,
        problem: &'static str,
    },
    Canonical(CanonicalError),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(error) => write!(f, "config document: {error}"),
            Self::Shape(message) => write!(f, "config document shape: {message}"),
            Self::Invalid { field, problem } => write!(f, "config {field}: {problem}"),
            Self::Canonical(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ConfigError {}

impl From<CanonicalError> for ConfigError {
    fn from(error: CanonicalError) -> Self {
        Self::Canonical(error)
    }
}

impl DesiredConfig {
    /// Reads and validates a document, as the drone's `VehicleConfig.model_validate` does.
    pub fn from_json(document: &Value) -> Result<Self, ConfigError> {
        let config =
            Self::deserialize(document).map_err(|error| ConfigError::Shape(error.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    /// [`Self::from_json`] over JSON text, read with [`strict_text::parse`]. Use it for any document
    /// that arrives as text, so a big integer or a repeated key is refused rather than read one way here
    /// and another on the vehicle.
    pub fn from_json_text(text: &[u8]) -> Result<Self, ConfigError> {
        Self::from_json(&strict_text::parse(text).map_err(ConfigError::Text)?)
    }

    /// The bytes the digest hashes.
    pub fn canonical_json(&self) -> Result<String, ConfigError> {
        Ok(to_canonical(&self.digest_payload()?)?)
    }

    fn digest_payload(&self) -> Result<Value, ConfigError> {
        self.validate()?;
        let mut payload = crate::strict::to_value(self)?;
        let object = payload
            .as_object_mut()
            .expect("a struct serializes to an object");
        for name in DIGEST_EXCLUDES {
            object.remove(name);
        }
        Ok(payload)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.schema_version != SCHEMA_VERSION {
            return invalid("schema_version", "this build reads schema_version 1 only");
        }
        let digest = self.digest.as_bytes();
        if !(digest.is_empty()
            || digest.len() == 64
                && digest
                    .iter()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        {
            return invalid("digest", "empty or 64 lowercase hex digits");
        }
        self.vehicle.validate()?;
        self.fc.validate()?;
        self.network.validate()?;
        self.gcs.validate()?;
        self.video.validate()?;
        self.rtk.validate()?;
        self.agent.validate()?;
        self.setup.validate()?;
        if let Some(profile) = self.ai.as_ref().and_then(|ai| ai.task_profile.as_ref()) {
            profile.validate()?;
        }
        if let Some(signing) = self.mavlink.as_ref().and_then(|link| link.signing.as_ref()) {
            signing.validate()?;
        }
        if let Some(camera) = self
            .payload
            .as_ref()
            .and_then(|payload| payload.camera.as_ref())
        {
            camera.validate()?;
        }
        Ok(())
    }
}

impl Default for DesiredConfig {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            revision: 0,
            digest: String::new(),
            vehicle: VehicleSection::default(),
            fc: FcSection::default(),
            network: NetworkSection::default(),
            gcs: GcsSection::default(),
            video: VideoSection::default(),
            rtk: RtkSection::default(),
            agent: AgentSection::default(),
            setup: SetupSection::default(),
            ai: None,
            mavlink: None,
            payload: None,
        }
    }
}

impl Default for VehicleSection {
    fn default() -> Self {
        Self {
            sysid: default_sysid(),
            name: String::new(),
            autopilot: None,
        }
    }
}

impl VehicleSection {
    fn validate(&self) -> Result<(), ConfigError> {
        if self.sysid == 0 {
            return invalid("vehicle.sysid", "between 1 and 255");
        }
        vehicle_name("vehicle.name", &self.name, 64)
    }
}

impl Default for FcSection {
    fn default() -> Self {
        Self {
            device: None,
            baud: default_baud(),
            collect_device: None,
            collect_baud: default_baud(),
        }
    }
}

impl FcSection {
    fn validate(&self) -> Result<(), ConfigError> {
        optional(token, "fc.device", self.device.as_deref(), 0, 256)?;
        optional(
            token,
            "fc.collect_device",
            self.collect_device.as_deref(),
            0,
            256,
        )?;
        baud("fc.baud", self.baud)?;
        baud("fc.collect_baud", self.collect_baud)?;
        match (&self.collect_device, &self.device) {
            (None, _) => Ok(()),
            (Some(_), None) => invalid("fc.collect_device", "a collection port needs fc.device"),
            (Some(collect), Some(device)) if collect == device => invalid(
                "fc.collect_device",
                "one serial port opens in one router only",
            ),
            (Some(_), Some(_)) => Ok(()),
        }
    }
}

impl Serialize for FcSection {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let collect = self.collect_device.is_some();
        let mut section = serializer.serialize_struct("FcSection", if collect { 4 } else { 2 })?;
        section.serialize_field("device", &self.device)?;
        section.serialize_field("baud", &self.baud)?;
        if collect {
            section.serialize_field("collect_device", &self.collect_device)?;
            section.serialize_field("collect_baud", &self.collect_baud)?;
        }
        section.end()
    }
}

impl Default for NetworkSection {
    fn default() -> Self {
        Self {
            kind: NetworkKind::Later,
            interface: None,
        }
    }
}

impl NetworkSection {
    fn validate(&self) -> Result<(), ConfigError> {
        optional(token, "network.interface", self.interface.as_deref(), 0, 64)
    }
}

impl Default for GcsSection {
    fn default() -> Self {
        Self {
            mode: GcsMode::Discovered,
            host: None,
            link_port: default_link_port(),
            discovery_port: default_discovery_port(),
        }
    }
}

impl GcsSection {
    fn validate(&self) -> Result<(), ConfigError> {
        optional(hostname, "gcs.host", self.host.as_deref(), 0, 253)?;
        port("gcs.link_port", self.link_port)?;
        port("gcs.discovery_port", self.discovery_port)?;
        if self.mode == GcsMode::Manual && self.host.as_deref().unwrap_or_default().is_empty() {
            return invalid("gcs.host", "mode 'manual' needs the ground station address");
        }
        Ok(())
    }
}

impl Default for VideoSection {
    fn default() -> Self {
        Self {
            enabled: false,
            camera: CameraKind::None,
            camera_host: None,
            rtsp_ingest_base: None,
            record: false,
        }
    }
}

impl VideoSection {
    fn validate(&self) -> Result<(), ConfigError> {
        optional(
            hostname,
            "video.camera_host",
            self.camera_host.as_deref(),
            0,
            253,
        )?;
        optional(
            ingest_url,
            "video.rtsp_ingest_base",
            self.rtsp_ingest_base.as_deref(),
            0,
            512,
        )?;
        if self.enabled && self.camera == CameraKind::None {
            return invalid("video.camera", "video is enabled but no camera was chosen");
        }
        if !self.enabled && self.camera != CameraKind::None {
            return invalid(
                "video.camera",
                "a camera was chosen but video is not enabled",
            );
        }
        if self.camera == CameraKind::Siyi
            && self.camera_host.as_deref().unwrap_or_default().is_empty()
        {
            return invalid("video.camera_host", "a SIYI camera needs its address");
        }
        if self.record && self.camera != CameraKind::Siyi {
            return invalid("video.record", "recording copies a SIYI camera");
        }
        Ok(())
    }
}

impl Serialize for VideoSection {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut section =
            serializer.serialize_struct("VideoSection", 4 + usize::from(self.record))?;
        section.serialize_field("enabled", &self.enabled)?;
        section.serialize_field("camera", &self.camera)?;
        section.serialize_field("camera_host", &self.camera_host)?;
        section.serialize_field("rtsp_ingest_base", &self.rtsp_ingest_base)?;
        if self.record {
            section.serialize_field("record", &true)?;
        }
        section.end()
    }
}

impl NtripSection {
    fn validate(&self) -> Result<(), ConfigError> {
        hostname("rtk.ntrip.host", &self.host, 1, 253)?;
        port("rtk.ntrip.port", self.port)?;
        token("rtk.ntrip.mount", &self.mount, 1, 100)?;
        token("rtk.ntrip.user", &self.user, 0, 128)?;
        optional(
            plain,
            "rtk.ntrip.credential_ref",
            self.credential_ref.as_deref(),
            0,
            256,
        )?;
        if let Some(reference) = &self.credential_ref
            && !is_credential_ref(reference)
        {
            return invalid(
                "rtk.ntrip.credential_ref",
                "a secret:// reference, never the password",
            );
        }
        Ok(())
    }
}

impl RtkSection {
    fn validate(&self) -> Result<(), ConfigError> {
        if let Some(ntrip) = &self.ntrip {
            ntrip.validate()?;
        }
        optional(
            plain,
            "rtk.profile_name",
            self.profile_name.as_deref(),
            0,
            64,
        )?;
        if self.enabled && self.ntrip.is_none() {
            return invalid("rtk.ntrip", "RTK is enabled but no NTRIP caster was given");
        }
        Ok(())
    }
}

impl Default for AgentSection {
    fn default() -> Self {
        Self {
            port: default_agent_port(),
            bind: default_agent_bind(),
        }
    }
}

impl AgentSection {
    fn validate(&self) -> Result<(), ConfigError> {
        port("agent.port", self.port)?;
        hostname("agent.bind", &self.bind, 0, 64)
    }
}

impl SetupSection {
    fn validate(&self) -> Result<(), ConfigError> {
        if self.completed_steps.len() > 32 {
            return invalid("setup.completed_steps", "at most 32 steps");
        }
        for step in &self.completed_steps {
            token("setup.completed_steps", step, 0, 32)?;
        }
        optional(
            plain,
            "setup.completed_at",
            self.completed_at.as_deref(),
            0,
            64,
        )
    }
}

impl TaskProfile {
    fn validate(&self) -> Result<(), ConfigError> {
        if self.profile_id.chars().count() > 36 || !is_uuid(&self.profile_id) {
            return invalid("ai.task_profile.profile_id", "a UUID");
        }
        if self.revision < 1 {
            return invalid("ai.task_profile.revision", "at least 1");
        }
        self.body.validate()
    }
}

impl TaskProfileBody {
    fn validate(&self) -> Result<(), ConfigError> {
        const BODY: &str = "ai.task_profile.body";
        if let Some(classes) = &self.classes {
            if !(1..=MAX_PROFILE_CLASSES).contains(&classes.len()) {
                return invalid(BODY, "classes names 1 to 1000 classes, or is null for all");
            }
            for class in classes {
                plain("ai.task_profile.body.classes", class, 1, MAX_CLASS_NAME)?;
            }
        }
        within(
            "ai.task_profile.body.score_threshold",
            self.score_threshold,
            0.0,
            1.0,
        )?;
        if !(1..=300).contains(&self.top_k) {
            return invalid("ai.task_profile.body.top_k", "between 1 and 300");
        }
        within("ai.task_profile.body.nms_iou", self.nms_iou, 0.0, 1.0)?;
        within("ai.task_profile.body.max_hz", self.max_hz, 0.2, 30.0)?;
        if let Some(roi) = &self.roi {
            roi.validate()?;
        }
        if self.outputs.tracking {
            return invalid(
                "ai.task_profile.body.outputs.tracking",
                "the vehicle has no tracker yet",
            );
        }
        if let Some(regions) = &self.regions {
            if regions.len() > MAX_REGIONS {
                return invalid("ai.task_profile.body.regions", "at most 8 regions");
            }
            for region in regions {
                if !REGION_POINTS.contains(&region.points.len()) {
                    return invalid("ai.task_profile.body.regions", "3 to 32 points per region");
                }
                for &coordinate in region.points.iter().flatten() {
                    within("ai.task_profile.body.regions", coordinate, 0.0, 1.0)?;
                }
            }
        }
        if self.roi.is_some() && !no_regions(&self.regions) {
            return invalid(BODY, "roi and regions cannot both be given");
        }
        Ok(())
    }
}

impl TaskRoi {
    fn validate(&self) -> Result<(), ConfigError> {
        const ROI: &str = "ai.task_profile.body.roi";
        within(ROI, self.x, 0.0, 1.0)?;
        within(ROI, self.y, 0.0, 1.0)?;
        above(ROI, self.w, 0.0, 1.0)?;
        above(ROI, self.h, 0.0, 1.0)?;
        // 0.1 + 0.9 is not exactly 1.0 in binary.
        if self.x + self.w > 1.0 + ROI_TOLERANCE || self.y + self.h > 1.0 + ROI_TOLERANCE {
            return invalid(ROI, "x + w and y + h stay inside the frame");
        }
        Ok(())
    }
}

impl MavlinkSigningSection {
    fn validate(&self) -> Result<(), ConfigError> {
        const SIGNING: &str = "mavlink.signing";
        optional(
            plain,
            "mavlink.signing.credential_ref",
            self.credential_ref.as_deref(),
            0,
            256,
        )?;
        if let Some(reference) = &self.credential_ref
            && !(is_credential_ref(reference) && reference.starts_with(MAVLINK_SECRET_PREFIX))
        {
            return invalid(
                "mavlink.signing.credential_ref",
                "a secret://mavlink/ reference, never the key",
            );
        }
        if self.enabled && (self.credential_ref.is_none() || self.key_version < 1) {
            return invalid(
                SIGNING,
                "enabled signing names a key: credential_ref and key_version >= 1",
            );
        }
        if self.enforce_gcs_inbound && !self.enabled {
            return invalid(SIGNING, "enforce_gcs_inbound needs signing enabled");
        }
        Ok(())
    }
}

impl CameraProfile {
    fn validate(&self) -> Result<(), ConfigError> {
        const CAMERA: &str = "payload.camera";
        if let Some(id) = &self.calibration_id
            && (id.chars().count() > 36 || !is_uuid(id))
        {
            return invalid("payload.camera.calibration_id", "a UUID");
        }
        if let Some(hfov) = self.hfov_deg
            && !(hfov > 0.0 && hfov < 180.0)
        {
            return invalid(
                "payload.camera.hfov_deg",
                "between 0 and 180, both excluded",
            );
        }
        if let Some(optics) = &self.optics {
            optics.validate()?;
        }
        if let Some(rotation) = &self.mount_rotation {
            rotation.validate()?;
        }
        if let Some(arm) = &self.lever_arm {
            for value in [arm.forward_m, arm.right_m, arm.down_m] {
                within("payload.camera.lever_arm", value, -10.0, 10.0)?;
            }
        }
        if let Some(delays) = &self.delays {
            for delay in [delays.exposure_to_arrival, delays.gimbal_device]
                .into_iter()
                .flatten()
            {
                within("payload.camera.delays", delay.value_ms, 0.0, 5000.0)?;
                within("payload.camera.delays", delay.sigma_ms, 0.0, 5000.0)?;
            }
        }
        let measured = self.optics.is_some()
            || self.mount_rotation.is_some()
            || self.lever_arm.is_some()
            || self.delays.is_some();
        match self.quality {
            CalibrationQuality::Unknown if measured => {
                return invalid(CAMERA, "quality 'unknown' cannot carry measured values");
            }
            CalibrationQuality::Measured | CalibrationQuality::Nominal
                if self.calibration_id.is_none() || !measured =>
            {
                return invalid(
                    CAMERA,
                    "a measured or nominal profile needs a calibration_id and a value",
                );
            }
            _ => {}
        }
        if self.hfov_deg.is_none() && self.optics.is_none() {
            return invalid(CAMERA, "names no lens: neither hfov_deg nor optics");
        }
        Ok(())
    }
}

impl CameraOptics {
    fn validate(&self) -> Result<(), ConfigError> {
        const OPTICS: &str = "payload.camera.optics";
        let side = 1..=MAX_IMAGE_SIDE;
        if !side.contains(&self.width) || !side.contains(&self.height) {
            return invalid(OPTICS, "width and height between 1 and 16384");
        }
        above(OPTICS, self.fx, 0.0, 1e6)?;
        above(OPTICS, self.fy, 0.0, 1e6)?;
        within(OPTICS, self.cx, 0.0, f64::from(MAX_IMAGE_SIDE))?;
        within(OPTICS, self.cy, 0.0, f64::from(MAX_IMAGE_SIDE))?;
        within(OPTICS, self.k1, -10.0, 10.0)?;
        within(OPTICS, self.k2, -10.0, 10.0)?;
        within(OPTICS, self.p1, -1.0, 1.0)?;
        within(OPTICS, self.p2, -1.0, 1.0)?;
        if let Some(table) = &self.zoom_table {
            if !(1..=MAX_ZOOM_STEPS).contains(&table.len()) {
                return invalid("payload.camera.optics.zoom_table", "1 to 64 steps, or null");
            }
            for step in table {
                within("payload.camera.optics.zoom_table", step.zoom, 1.0, 1000.0)?;
                above("payload.camera.optics.zoom_table", step.fx, 0.0, 1e6)?;
                above("payload.camera.optics.zoom_table", step.fy, 0.0, 1e6)?;
            }
            if table.windows(2).any(|pair| pair[1].zoom <= pair[0].zoom) {
                return invalid(
                    "payload.camera.optics.zoom_table",
                    "zoom strictly increases",
                );
            }
        }
        if self.readout_ns.is_some_and(|ns| ns > 1_000_000_000) {
            return invalid("payload.camera.optics.readout_ns", "at most one second");
        }
        if self.cx > f64::from(self.width) || self.cy > f64::from(self.height) {
            return invalid(OPTICS, "the principal point lies outside the frame");
        }
        Ok(())
    }
}

impl CameraMountRotation {
    fn validate(&self) -> Result<(), ConfigError> {
        const ROTATION: &str = "payload.camera.mount_rotation";
        for value in [self.w, self.x, self.y, self.z] {
            within(ROTATION, value, -1.0, 1.0)?;
        }
        let norm = (self.w.powi(2) + self.x.powi(2) + self.y.powi(2) + self.z.powi(2)).sqrt();
        if (norm - 1.0).abs() > QUATERNION_NORM_TOLERANCE {
            return invalid(ROTATION, "not a unit quaternion");
        }
        Ok(())
    }
}

fn schema_version() -> u32 {
    SCHEMA_VERSION
}

fn default_sysid() -> u8 {
    1
}

fn default_baud() -> u32 {
    921_600
}

fn default_link_port() -> u16 {
    14550
}

fn default_discovery_port() -> u16 {
    14549
}

fn default_ntrip_port() -> u16 {
    2101
}

fn default_agent_port() -> u16 {
    8765
}

fn default_agent_bind() -> String {
    "127.0.0.1".to_owned()
}

/// The drone reads an explicit `null` revision or digest as the field's default.
fn null_as_default<'de, D: Deserializer<'de>, T: Default + Deserialize<'de>>(
    deserializer: D,
) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

fn no_task_profile(section: &Option<AiSection>) -> bool {
    section.as_ref().is_none_or(|ai| ai.task_profile.is_none())
}

fn no_signing(section: &Option<MavlinkSection>) -> bool {
    section.as_ref().is_none_or(|link| link.signing.is_none())
}

fn no_camera(section: &Option<PayloadSection>) -> bool {
    section
        .as_ref()
        .is_none_or(|payload| payload.camera.is_none())
}

fn no_regions(regions: &Option<Vec<TaskRegion>>) -> bool {
    regions.as_ref().is_none_or(Vec::is_empty)
}

fn invalid(field: &str, problem: &'static str) -> Result<(), ConfigError> {
    Err(ConfigError::Invalid {
        field: field.to_owned(),
        problem,
    })
}

type StringRule = fn(&str, &str, usize, usize) -> Result<(), ConfigError>;

fn optional(
    rule: StringRule,
    field: &str,
    value: Option<&str>,
    min: usize,
    max: usize,
) -> Result<(), ConfigError> {
    value.map_or(Ok(()), |value| rule(field, value, min, max))
}

/// Newline, carriage return, and NUL would forge a line in the env files the vehicle renders.
fn plain(field: &str, value: &str, min: usize, max: usize) -> Result<(), ConfigError> {
    if value.contains(['\n', '\r', '\0']) {
        return invalid(field, "line breaks and NUL are refused");
    }
    if !(min..=max).contains(&value.chars().count()) {
        return invalid(field, "too short or too long");
    }
    Ok(())
}

/// A host, device path, mountpoint, or account name.
fn token(field: &str, value: &str, min: usize, max: usize) -> Result<(), ConfigError> {
    plain(field, value, min, max)?;
    if !value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "._:/@%+=~-".contains(c))
    {
        return invalid(field, "letters, digits, and . _ : / @ % + = ~ - only");
    }
    Ok(())
}

fn hostname(field: &str, value: &str, min: usize, max: usize) -> Result<(), ConfigError> {
    plain(field, value, min, max)?;
    if !value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "._:[]-".contains(c))
    {
        return invalid(field, "a bare host: letters, digits, and . _ : [ ] - only");
    }
    Ok(())
}

fn vehicle_name(field: &str, value: &str, max: usize) -> Result<(), ConfigError> {
    plain(field, value, 0, max)?;
    if value.chars().any(python_isspace) {
        return invalid(field, "no whitespace; use - or _");
    }
    if value.chars().any(|c| "\"'`$\\<>|&;".contains(c)) {
        return invalid(field, "no shell or JSON punctuation");
    }
    Ok(())
}

fn ingest_url(field: &str, value: &str, min: usize, max: usize) -> Result<(), ConfigError> {
    plain(field, value, min, max)?;
    if value.chars().any(python_isspace) {
        return invalid(field, "no whitespace");
    }
    let Some((scheme, rest)) = value.split_once("://") else {
        return invalid(field, "an rtsp:// or rtsps:// URL");
    };
    if !matches!(scheme.to_lowercase().as_str(), "rtsp" | "rtsps") {
        return invalid(field, "an rtsp:// or rtsps:// URL");
    }
    if rest.split('/').next().unwrap_or_default().contains('@') {
        return invalid(field, "credentials do not go in the ingest URL");
    }
    Ok(())
}

/// `^secret://[a-z0-9]+/[A-Za-z0-9._@-]+$`
fn is_credential_ref(value: &str) -> bool {
    let Some((kind, name)) = value
        .strip_prefix("secret://")
        .and_then(|rest| rest.split_once('/'))
    else {
        return false;
    };
    !kind.is_empty()
        && kind
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._@-".contains(&b))
}

fn is_uuid(value: &str) -> bool {
    let groups: Vec<&str> = value.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(group, len)| group.len() == len && group.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn baud(field: &str, value: u32) -> Result<(), ConfigError> {
    if (9600..=4_000_000).contains(&value) {
        Ok(())
    } else {
        invalid(field, "between 9600 and 4000000")
    }
}

fn port(field: &str, value: u16) -> Result<(), ConfigError> {
    if value == 0 {
        invalid(field, "between 1 and 65535")
    } else {
        Ok(())
    }
}

/// `lo <= value <= hi`. NaN fails, as `allow_inf_nan=False` refuses it.
fn within(field: &str, value: f64, lo: f64, hi: f64) -> Result<(), ConfigError> {
    if (lo..=hi).contains(&value) {
        Ok(())
    } else {
        invalid(field, "out of range")
    }
}

/// `lo < value <= hi`.
fn above(field: &str, value: f64, lo: f64, hi: f64) -> Result<(), ConfigError> {
    if value > lo && value <= hi {
        Ok(())
    } else {
        invalid(field, "out of range")
    }
}
