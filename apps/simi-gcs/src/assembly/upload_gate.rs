//! The pre-upload gate of spec appendix C-1 to C-5 (G5-30): the planned survey camera against
//! the camera on the `primary` station, the companion's capture capabilities asked during this
//! upload, and PX4's trigger parameters read live. A refusal is 409 before anything is sent.
//!
//! The file names no `crate::` or `super::` path, so `tests/appendix_c.rs` includes it as is.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use catalog_api::CameraSpec;
use fleet_models::{Asked, Observed};
use ops_api::link::BoxFuture;
use ops_api::{Firmware, ParamName, Sysid};
use ops_mission::OrderedMission;
use ops_mission::plan::SurveyCamera;
use ops_mission::safety::{SafetyReader, read_names};
use ops_mission::upload::{GateRefusal, UploadGate};
use serde_json::{Map, Value};
use simi_mavlink::ParamValue;
use simi_mavlink::mavlink::dialects::ardupilotmega::MavCmd;
use tokio::time::Instant;

/// How long the companion has to answer, per vehicle and overall (spec C-2).
pub const CAPABILITY_ASK: Duration = Duration::from_secs(5);

/// Each trigger parameter's own deadline: three tries of 3 s and 1 s for in-flight waits.
const TRIGGER_READ: Duration = Duration::from_secs(10);

/// The old gate's `_CAMERA_MM_TOLERANCE`, inclusive.
const CAMERA_MM_TOLERANCE: f64 = 0.01;

const PRIMARY_STATION: &str = "primary";

const PHOTO: &str = "mission_photo";
const VIDEO: &str = "mission_video";

/// PX4 takes distance photos only with these values, read in this order.
const TRIGGER: [(&str, i64); 2] = [("TRIG_MODE", 4), ("TRIG_INTERFACE", 3)];

pub struct CaptureGate {
    pub mounts: Arc<dyn Mounts>,
    pub companions: Arc<dyn Companions>,
    pub reader: Arc<dyn SafetyReader>,
}

/// What is mounted on a vehicle now, by station.
pub trait Mounts: Send + Sync {
    fn mounted(&self, sysid: Sysid) -> BoxFuture<'_, Result<Vec<Mounted>, MountsUnreadable>>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct Mounted {
    pub station: String,
    /// `None` when the mounted part's revision does not resolve to a camera.
    pub camera: Option<MountedCamera>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MountedCamera {
    /// "Vendor Model", as the refusal shows it.
    pub name: String,
    pub spec: CameraSpec,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MountsUnreadable;

/// The companion asked for its capabilities now.
pub trait Companions: Send + Sync {
    fn ask(&self, sysid: Sysid, within: Duration) -> BoxFuture<'_, CapabilityAsk>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapabilityAsk {
    NoCompanion,
    /// The words of a report received during this ask; `None` when it carried no list.
    Report(Option<BTreeSet<String>>),
    Unknown(UnknownReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownReason {
    TimedOut,
    Unreachable,
    Unreadable,
    AgentTooOld,
}

impl UnknownReason {
    fn wire(self) -> &'static str {
        match self {
            UnknownReason::TimedOut => "timed_out",
            UnknownReason::Unreachable => "unreachable",
            UnknownReason::Unreadable => "unreadable",
            UnknownReason::AgentTooOld => "agent_too_old",
        }
    }
}

/// One `RegistryFacts::refresh_where` row read as an ask that began `asked_for` ago. Words come
/// only from a report that arrived after the ask began, so a row paired with another vehicle's
/// ask outcome never passes on a cached report.
pub fn capability_ask(
    observed: &Observed,
    asked: Option<Asked>,
    asked_for: Duration,
) -> CapabilityAsk {
    match (observed, asked) {
        (Observed::NoCompanion, _) => CapabilityAsk::NoCompanion,
        (_, Some(Asked::TimedOut | Asked::NotAsked)) => {
            CapabilityAsk::Unknown(UnknownReason::TimedOut)
        }
        (_, Some(Asked::Unreachable)) => CapabilityAsk::Unknown(UnknownReason::Unreachable),
        (Observed::AgentTooOld { .. }, _) => CapabilityAsk::Unknown(UnknownReason::AgentTooOld),
        (Observed::Unreadable { .. }, _) => CapabilityAsk::Unknown(UnknownReason::Unreadable),
        (Observed::Seen { report, age, .. }, Some(Asked::Reached)) if *age <= asked_for => {
            CapabilityAsk::Report(
                report
                    .words
                    .as_ref()
                    .map(|words| words.iter().cloned().collect()),
            )
        }
        _ => CapabilityAsk::Unknown(UnknownReason::Unreachable),
    }
}

/// What the mission's items ask of the vehicle.
#[derive(Debug, Default)]
struct Needs {
    photo: bool,
    /// A distance trigger with a distance above zero; PX4 then needs its trigger set.
    distance_photo: bool,
    video: bool,
}

impl Needs {
    fn of(mission: &OrderedMission) -> Needs {
        mission
            .items
            .iter()
            .fold(Needs::default(), |mut needs, expanded| {
                let item = &expanded.item;
                match item.command {
                    MavCmd::MAV_CMD_DO_SET_CAM_TRIGG_DIST if item.params[0] > 0.0 => {
                        needs.photo = true;
                        needs.distance_photo = true;
                    }
                    MavCmd::MAV_CMD_IMAGE_START_CAPTURE => needs.photo = true,
                    MavCmd::MAV_CMD_VIDEO_START_CAPTURE | MavCmd::MAV_CMD_VIDEO_STOP_CAPTURE => {
                        needs.video = true;
                    }
                    _ => {}
                }
                needs
            })
    }

    /// The capability words, sorted.
    fn words(&self) -> BTreeSet<&'static str> {
        let mut words = BTreeSet::new();
        if self.photo {
            words.insert(PHOTO);
        }
        if self.video {
            words.insert(VIDEO);
        }
        words
    }
}

fn refusal(
    code: &'static str,
    params: impl IntoIterator<Item = (&'static str, Value)>,
) -> GateRefusal {
    GateRefusal {
        code,
        params: params
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect::<Map<String, Value>>(),
    }
}

fn same_camera(planned: &SurveyCamera, mounted: &CameraSpec) -> bool {
    let close = |mm: f64, m: f64| (mm - m * 1000.0).abs() <= CAMERA_MM_TOLERANCE;
    close(planned.sensor_width_mm, mounted.sensor_width_m)
        && close(planned.sensor_height_mm, mounted.sensor_height_m)
        && close(planned.focal_length_mm, mounted.focal_length_m)
        && planned.image_width_px == mounted.image_width_px
        && planned.image_height_px == mounted.image_height_px
}

/// The value a refusal shows: an integer, a finite real, or `null`.
fn shown(value: ParamValue) -> Value {
    match value {
        ParamValue::Int(value) => Value::from(value),
        ParamValue::Real(value) if value.is_finite() => Value::from(f64::from(value)),
        ParamValue::Real(_) => Value::Null,
    }
}

impl CaptureGate {
    /// The first camera on the `primary` station; `None` when nothing can be compared.
    async fn primary_camera(&self, sysid: Sysid) -> Option<MountedCamera> {
        self.mounts
            .mounted(sysid)
            .await
            .ok()?
            .into_iter()
            .filter(|mounted| mounted.station == PRIMARY_STATION)
            .find_map(|mounted| mounted.camera)
    }

    /// C-1. An unknown camera never refuses.
    async fn survey_camera(
        &self,
        sysid: Sysid,
        mission: &OrderedMission,
    ) -> Result<(), GateRefusal> {
        let Some(planned) = mission
            .survey
            .as_ref()
            .and_then(|survey| survey.camera.as_ref())
        else {
            return Ok(());
        };
        match self.primary_camera(sysid).await {
            Some(mounted) if !same_camera(planned, &mounted.spec) => Err(refusal(
                "survey_camera_mismatch",
                [
                    ("planned", Value::from(planned.label.clone())),
                    ("mounted", Value::from(mounted.name)),
                ],
            )),
            _ => Ok(()),
        }
    }

    /// C-2. The companion is asked now; what an earlier ask saw never counts.
    async fn capabilities(
        &self,
        sysid: Sysid,
        needed: &BTreeSet<&'static str>,
    ) -> Result<(), GateRefusal> {
        let vehicle_id = ("vehicle_id", Value::from(sysid.get()));
        let missing: Vec<&str> = match self.companions.ask(sysid, CAPABILITY_ASK).await {
            CapabilityAsk::Unknown(reason) => {
                return Err(refusal(
                    "capture_capability_unknown",
                    [vehicle_id, ("reason", Value::from(reason.wire()))],
                ));
            }
            CapabilityAsk::NoCompanion | CapabilityAsk::Report(None) => {
                needed.iter().copied().collect()
            }
            CapabilityAsk::Report(Some(words)) => needed
                .iter()
                .copied()
                .filter(|word| !words.contains(*word))
                .collect(),
        };
        if missing.is_empty() {
            return Ok(());
        }
        Err(refusal(
            "capture_unsupported",
            [vehicle_id, ("missing", Value::from(missing))],
        ))
    }

    /// C-3 and C-4. Each name is read live with its own deadline, in turn, and the first one that
    /// cannot be read or is set wrong refuses.
    async fn px4_trigger(&self, sysid: Sysid) -> Result<(), GateRefusal> {
        for (name, wanted) in TRIGGER {
            let param = ParamName::new(name).expect("a trigger name is a valid parameter name");
            let until = Instant::now() + TRIGGER_READ;
            let value = read_names(
                self.reader.as_ref(),
                sysid,
                std::slice::from_ref(&param),
                Some(until),
            )
            .await
            .ok()
            .and_then(|read| read.0.get(&param).copied());
            let Some(value) = value else {
                return Err(refusal(
                    "capture_trigger_unreadable",
                    [("param", Value::from(name))],
                ));
            };
            if value != ParamValue::Int(wanted) {
                return Err(refusal(
                    "capture_trigger_unconfigured",
                    [
                        ("param", Value::from(name)),
                        ("wanted", Value::from(wanted)),
                        ("current", shown(value)),
                    ],
                ));
            }
        }
        Ok(())
    }
}

impl UploadGate for CaptureGate {
    fn check<'a>(
        &'a self,
        sysid: Sysid,
        mission: &'a OrderedMission,
    ) -> BoxFuture<'a, Result<(), GateRefusal>> {
        Box::pin(async move {
            self.survey_camera(sysid, mission).await?;
            let needs = Needs::of(mission);
            let needed = needs.words();
            if needed.is_empty() {
                return Ok(());
            }
            self.capabilities(sysid, &needed).await?;
            if needs.distance_photo && mission.firmware == Firmware::Px4 {
                self.px4_trigger(sysid).await?;
            }
            Ok(())
        })
    }
}
