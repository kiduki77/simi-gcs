//! The detection task profile the GCS pushes in the vehicle config's `ai.task_profile` section, after
//! `backend/contracts/vehicle_config.py`, the old GCS's copy of the agent's schema. Unknown keys are
//! refused, and deserializing checks every range, so a parsed profile is one the agent accepts.

use std::fmt;
use std::ops::RangeInclusive;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The config path of the task profile, which only the GCS writes.
pub const TASK_PROFILE_PATH: &str = "ai.task_profile";
/// A config change under this prefix alone may be applied while the vehicle is armed.
pub const ARMED_APPLY_EXCEPTION_PREFIX: &str = "ai.";

pub const SCORE_THRESHOLD: RangeInclusive<f64> = 0.0..=1.0;
pub const TOP_K: RangeInclusive<u32> = 1..=300;
pub const NMS_IOU: RangeInclusive<f64> = 0.0..=1.0;
pub const MAX_HZ: RangeInclusive<f64> = 0.2..=30.0;
pub const FRAME_COORDINATE: RangeInclusive<f64> = 0.0..=1.0;
pub const REVISION_MIN: u32 = 1;
pub const MAX_REGIONS: usize = 8;
pub const REGION_POINTS: RangeInclusive<usize> = 3..=32;
const MAX_CLASSES: usize = 1000;
const MAX_CLASS_NAME: usize = 128;
/// `0.1 + 0.9` is not exactly 1.0 in binary. The agent allows the same slack.
const ROI_TOLERANCE: f64 = 1e-9;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskProfileError {
    /// Not the profile's shape: a missing or unknown key, a wrong type, or an unknown region mode.
    Shape(String),
    /// An empty list, more than 1000 names, or a name that is empty, over 128 characters, or holds a
    /// newline, carriage return, or NUL.
    Classes,
    ScoreThreshold,
    TopK,
    NmsIou,
    MaxHz,
    /// A component outside the frame, a zero size, or a box that leaves the frame.
    Roi,
    /// `outputs.tracking` must stay false until tracking ships.
    Tracking,
    RoiAndRegions,
    TooManyRegions,
    RegionPoints,
    RegionCoordinate,
    /// Not a hyphenated UUID.
    ProfileId,
    Revision,
}

impl fmt::Display for TaskProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Shape(message) => write!(f, "not a task profile: {message}"),
            Self::Classes => f.write_str("classes must be null or 1 to 1000 plain names"),
            Self::ScoreThreshold => f.write_str("score_threshold is outside [0, 1]"),
            Self::TopK => f.write_str("top_k is outside [1, 300]"),
            Self::NmsIou => f.write_str("nms_iou is outside [0, 1]"),
            Self::MaxHz => f.write_str("max_hz is outside [0.2, 30]"),
            Self::Roi => f.write_str("roi leaves the frame"),
            Self::Tracking => f.write_str("outputs.tracking must be false until tracking ships"),
            Self::RoiAndRegions => f.write_str("roi and regions cannot both be given"),
            Self::TooManyRegions => write!(f, "at most {MAX_REGIONS} regions"),
            Self::RegionPoints => f.write_str("a region has 3 to 32 points"),
            Self::RegionCoordinate => f.write_str("a region point is outside [0, 1]"),
            Self::ProfileId => f.write_str("profile_id is not a UUID"),
            Self::Revision => f.write_str("revision is at least 1"),
        }
    }
}

impl std::error::Error for TaskProfileError {}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiSection {
    #[serde(default)]
    pub task_profile: Option<TaskProfile>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "ProfileFields")]
pub struct TaskProfile {
    pub profile_id: String,
    pub revision: u32,
    pub body: TaskProfileBody,
}

impl TaskProfile {
    pub fn parse(value: Value) -> Result<Self, TaskProfileError> {
        serde_json::from_value::<ProfileFields>(value)
            .map_err(|error| TaskProfileError::Shape(error.to_string()))?
            .try_into()
    }

    pub fn check(&self) -> Result<(), TaskProfileError> {
        if !is_uuid(&self.profile_id) {
            return Err(TaskProfileError::ProfileId);
        }
        if self.revision < REVISION_MIN {
            return Err(TaskProfileError::Revision);
        }
        self.body.check()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "BodyFields")]
pub struct TaskProfileBody {
    /// `None` detects every class the model knows.
    pub classes: Option<Vec<String>>,
    pub score_threshold: f64,
    pub top_k: u32,
    pub nms_iou: f64,
    pub max_hz: f64,
    pub roi: Option<TaskProfileRoi>,
    pub outputs: TaskProfileOutputs,
    /// Never `Some` of an empty list: no regions leaves the key out, so the rendered file and its
    /// digest stay as they were before regions existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub regions: Option<Vec<Region>>,
}

impl TaskProfileBody {
    pub fn parse(value: Value) -> Result<Self, TaskProfileError> {
        serde_json::from_value::<BodyFields>(value)
            .map_err(|error| TaskProfileError::Shape(error.to_string()))?
            .try_into()
    }

    pub fn check(&self) -> Result<(), TaskProfileError> {
        if let Some(classes) = &self.classes {
            let plain = |name: &String| {
                (1..=MAX_CLASS_NAME).contains(&name.chars().count())
                    && !name.contains(['\n', '\r', '\0'])
            };
            if !(1..=MAX_CLASSES).contains(&classes.len()) || !classes.iter().all(plain) {
                return Err(TaskProfileError::Classes);
            }
        }
        if !SCORE_THRESHOLD.contains(&self.score_threshold) {
            return Err(TaskProfileError::ScoreThreshold);
        }
        if !TOP_K.contains(&self.top_k) {
            return Err(TaskProfileError::TopK);
        }
        if !NMS_IOU.contains(&self.nms_iou) {
            return Err(TaskProfileError::NmsIou);
        }
        if !MAX_HZ.contains(&self.max_hz) {
            return Err(TaskProfileError::MaxHz);
        }
        if let Some(roi) = &self.roi {
            roi.check()?;
        }
        if self.outputs.tracking {
            return Err(TaskProfileError::Tracking);
        }
        if let Some(regions) = &self.regions {
            if regions.len() > MAX_REGIONS {
                return Err(TaskProfileError::TooManyRegions);
            }
            regions.iter().try_for_each(Region::check)?;
            if self.roi.is_some() {
                return Err(TaskProfileError::RoiAndRegions);
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskProfileRoi {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl TaskProfileRoi {
    fn check(&self) -> Result<(), TaskProfileError> {
        let size = |side: f64| side > 0.0 && side <= 1.0;
        let inside = FRAME_COORDINATE.contains(&self.x)
            && FRAME_COORDINATE.contains(&self.y)
            && size(self.w)
            && size(self.h)
            && self.x + self.w <= 1.0 + ROI_TOLERANCE
            && self.y + self.h <= 1.0 + ROI_TOLERANCE;
        if inside {
            Ok(())
        } else {
            Err(TaskProfileError::Roi)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskProfileOutputs {
    pub overlay: bool,
    pub record: bool,
    pub tracking: bool,
}

vocabulary! {
    pub enum RegionMode {
        Include = "include",
        Exclude = "exclude",
    }
}

/// A polygon in frame coordinates. The agent keeps a box whose centre is inside the union of the
/// includes (the whole frame when there are none) and outside every exclude.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Region {
    pub mode: RegionMode,
    pub points: Vec<[f64; 2]>,
}

impl Region {
    fn check(&self) -> Result<(), TaskProfileError> {
        if !REGION_POINTS.contains(&self.points.len()) {
            return Err(TaskProfileError::RegionPoints);
        }
        if !self
            .points
            .iter()
            .flatten()
            .all(|c| FRAME_COORDINATE.contains(c))
        {
            return Err(TaskProfileError::RegionCoordinate);
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileFields {
    profile_id: String,
    revision: u32,
    body: BodyFields,
}

impl TryFrom<ProfileFields> for TaskProfile {
    type Error = TaskProfileError;

    fn try_from(fields: ProfileFields) -> Result<Self, TaskProfileError> {
        let profile = Self {
            profile_id: fields.profile_id,
            revision: fields.revision,
            body: fields.body.into_unchecked(),
        };
        profile.check()?;
        Ok(profile)
    }
}

/// `classes` and `roi` are required even when null: a `deserialize_with` keeps serde from treating a
/// missing `Option` as `None`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BodyFields {
    #[serde(deserialize_with = "Option::deserialize")]
    classes: Option<Vec<String>>,
    score_threshold: f64,
    top_k: u32,
    nms_iou: f64,
    max_hz: f64,
    #[serde(deserialize_with = "Option::deserialize")]
    roi: Option<TaskProfileRoi>,
    outputs: TaskProfileOutputs,
    #[serde(default)]
    regions: Option<Vec<Region>>,
}

impl BodyFields {
    fn into_unchecked(self) -> TaskProfileBody {
        TaskProfileBody {
            classes: self.classes,
            score_threshold: self.score_threshold,
            top_k: self.top_k,
            nms_iou: self.nms_iou,
            max_hz: self.max_hz,
            roi: self.roi,
            outputs: self.outputs,
            regions: self.regions.filter(|regions| !regions.is_empty()),
        }
    }
}

impl TryFrom<BodyFields> for TaskProfileBody {
    type Error = TaskProfileError;

    fn try_from(fields: BodyFields) -> Result<Self, TaskProfileError> {
        let body = fields.into_unchecked();
        body.check()?;
        Ok(body)
    }
}

fn is_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, &byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}
