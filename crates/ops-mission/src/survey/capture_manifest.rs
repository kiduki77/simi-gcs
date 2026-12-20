//! The capture manifest (spec MIS-34): what a world capture's photos were planned to be. Upload
//! puts it on `MissionUploadRecord.capture`, and the sortie archive (G6-11) carries it to Studio
//! (S2-06). Each photo's position, RTK state, gimbal attitude, time and exposure come with the
//! sortie from the companion computer's capture log and the photos' EXIF, not from here.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use utoipa::ToSchema;

use super::capture_quality::CaptureQuality;
use super::world_capture::{CaptureTrigger, ExposureHint, WorldCaptureIntent};
use crate::plan::{PlanPoint, SurveyCamera};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CaptureManifest {
    /// SHA-256 of the intent's JSON, hex.
    pub intent_digest: String,
    pub camera: SurveyCamera,
    pub trigger: CaptureTrigger,
    pub exposure: ExposureHint,
    pub expected_photos: u32,
    pub ground_checks: Vec<PlanPoint>,
    /// Always true: a world is rebuilt from RTK positions. Without an RTK fix the world is
    /// less accurate, not refused.
    pub rtk_expected: bool,
    pub quality: CaptureQuality,
}

/// Names the intent a manifest was planned for. The same intent always gives the same digest.
pub fn intent_digest(intent: &WorldCaptureIntent) -> String {
    let json = serde_json::to_vec(intent).expect("an intent is plain data and always serializes");
    hex::encode(Sha256::digest(json))
}
