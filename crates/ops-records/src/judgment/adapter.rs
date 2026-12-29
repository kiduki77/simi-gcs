//! The judgment's inputs from a held sortie (G6-09c): the shutters of `events.jsonl` with the pose
//! the capture records place at each, the flown path, battery and GNSS channels, the plan the
//! sortie flew and the camera it carried, and the terrain under it.
//!
//! Every shutter is placed the way the capture join places a photo's shutter. An imported sortie's
//! capture records then lay what the exporter's join decided over their shutters, verbatim: the
//! time, position and attitude. The channels stay the source of every raw measurement no record
//! holds, such as the height above home and the GNSS quality. A value the files do not hold stays
//! unknown: no default camera, no pose at 0/0, no number that is not finite.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use catalog_api::{CameraSpec, PartDetail, PartSpec};
use record_api::capture::{
    CaptureProfileTag, CaptureRecord, GimbalFrame as RecordGimbalFrame, MeasuredAttitude,
    MeasuredPosition, TriggerSource,
};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::geometry::{
    CameraMount, CaptureCamera, CapturePlan, GimbalAttitude, GimbalFrame, PlanStep, RegistrySource,
};
use super::ground_surface::{GroundRaster, GroundSurface};
use super::inputs::{FlownPlan, SortieRef};
use super::material::{
    BatterySample, GnssFix, PairingBasis, PathSample, PhotoPairing, ReachedItem, Shutter,
    ShutterPose, ShuttersUnavailable, SortieMaterial,
};
use super::vocabulary::GnssFixType;
use crate::archive_io::{
    ArchivedCamera, Firmware, FlownPlan as ArchivedPlan, FlownPlanAnswer, FlownUpload, MissionItem,
};
use crate::capture_join::{self, Anchor, JoinInput, PlacedShutter};
use crate::clearance::{Ground, SortieTerrain, TrackBox};
use crate::index::IndexedSortie;
use crate::series::{self, CHANNEL_INDEX_FILE, EVENTS_FILE};

/// Grid points a side the terrain is read with.
pub const GROUND_CELLS: u32 = 128;
/// How far the terrain reaches past the flown path and the photos.
pub const GROUND_MARGIN_M: f64 = 150.0;
/// The vertical sigma of terrain heights, which the sources do not report.
pub const GROUND_SIGMA_M: f64 = 1.0;
const M_PER_DEG_LAT: f64 = 111_320.0;

/// What this GCS knows of a sortie beside its files, read in one snapshot.
#[derive(Debug, Clone)]
pub(crate) enum Source {
    /// A sortie of this GCS's own vehicles: the mount and upload records now.
    Own {
        cameras: Option<Vec<ArchivedCamera>>,
        upload: FlownUpload,
        anchors: Vec<Anchor>,
    },
    /// What the import kept. This GCS's own records are not asked about it.
    Imported(Stored),
}

#[derive(Debug, Clone)]
pub(crate) struct Stored {
    pub cameras: Option<Vec<ArchivedCamera>>,
    pub plan: Option<ArchivedPlan>,
    /// sha256 of the kept `flown_plan` and `captures` texts.
    pub plan_digest: Option<String>,
    pub captures_digest: Option<String>,
    pub captures: StoredCaptures,
}

#[derive(Debug, Clone)]
pub(crate) enum StoredCaptures {
    Absent,
    Records(Vec<CaptureRecord>),
    /// A line does not parse: every pose of the sortie is unknown.
    Unreadable,
}

impl StoredCaptures {
    pub(crate) fn parse(text: Option<&str>) -> StoredCaptures {
        let Some(text) = text else {
            return StoredCaptures::Absent;
        };
        let records: Option<Vec<CaptureRecord>> = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).ok())
            .collect();
        records.map_or(StoredCaptures::Unreadable, StoredCaptures::Records)
    }
}

/// One held sortie as one judgment reads it.
#[derive(Debug, Clone)]
pub(crate) struct Member {
    pub held: IndexedSortie,
    pub indexed_at_ms: i64,
    /// Its generation directory.
    pub dir: PathBuf,
    pub source: Source,
    /// The source sortie of the reinspection mission it flew.
    pub root: Option<SortieRef>,
}

impl Member {
    pub(crate) fn sortie(&self) -> SortieRef {
        SortieRef {
            device_id: self.held.row.key.device.as_str().to_owned(),
            sortie_id: self.held.row.key.sortie.as_str().to_owned(),
        }
    }

    pub(crate) fn cameras(&self) -> Option<&[ArchivedCamera]> {
        match &self.source {
            Source::Own { cameras, .. } => cameras.as_deref(),
            Source::Imported(stored) => stored.cameras.as_deref(),
        }
    }

    pub(crate) fn archived_plan(&self) -> Option<&ArchivedPlan> {
        match &self.source {
            Source::Own { upload, .. } => match &upload.plan {
                FlownPlanAnswer::Flown(plan) => Some(plan),
                FlownPlanAnswer::NoPlan | FlownPlanAnswer::Unavailable => None,
            },
            Source::Imported(stored) => stored.plan.as_ref(),
        }
    }

    pub(crate) fn plan(&self) -> Option<FlownPlan> {
        self.archived_plan()
            .map(|plan| capture_plan(plan, self.root.clone()))
    }

    pub(crate) fn camera(&self) -> Option<CaptureCamera> {
        self.cameras().and_then(capture_camera)
    }

    /// The upload an own sortie flew its plan from. Battery-resume sorties share it.
    pub(crate) fn upload_id(&self) -> Option<i64> {
        match &self.source {
            Source::Own {
                upload:
                    FlownUpload {
                        plan: FlownPlanAnswer::Flown(_),
                        upload_id,
                    },
                ..
            } => *upload_id,
            Source::Own { .. } | Source::Imported(_) => None,
        }
    }

    /// A live port could not answer: an answer that read it is not stored.
    pub(crate) fn transient(&self) -> bool {
        matches!(
            &self.source,
            Source::Own {
                upload: FlownUpload {
                    plan: FlownPlanAnswer::Unavailable,
                    ..
                },
                ..
            }
        )
    }

    /// The member's part of an input key: everything above that can change what it reads.
    pub(crate) fn key_fields(&self) -> Value {
        let row = &self.held.row;
        let cameras = match self.cameras() {
            Some(cameras) => Value::from(
                cameras
                    .iter()
                    .map(|camera| format!("{}@{}", camera.part_id, camera.revision))
                    .collect::<Vec<_>>(),
            ),
            None => Value::from("none"),
        };
        let context = match &self.source {
            Source::Own {
                upload, anchors, ..
            } => {
                let plan = match &upload.plan {
                    FlownPlanAnswer::Flown(plan) => serde_json::json!({
                        "source": plan.source.as_ref().map(|s| format!("{}@{}", s.library_key, s.revision)),
                        "sha256": plan_digest(plan),
                    }),
                    FlownPlanAnswer::NoPlan => Value::from("no_plan"),
                    FlownPlanAnswer::Unavailable => Value::from("unavailable"),
                };
                let anchors: Vec<String> = anchors
                    .iter()
                    .map(|a| format!("{}:{}:{}", a.fc_boot_ns, a.utc_ns, a.sigma_ns))
                    .collect();
                serde_json::json!({
                    "own": {
                        "upload_id": upload.upload_id,
                        "plan": plan,
                        "anchors": digest(anchors.join(",").as_bytes()),
                    }
                })
            }
            Source::Imported(stored) => serde_json::json!({
                "imported": {
                    "plan": stored.plan_digest,
                    "captures": stored.captures_digest,
                }
            }),
        };
        serde_json::json!({
            "device_id": row.key.device.as_str(),
            "sortie_id": row.key.sortie.as_str(),
            "generation": row.generation.get(),
            "indexed_at_ms": self.indexed_at_ms,
            "holding": row.holding.as_str(),
            "cameras": cameras,
            "context": context,
            "root": self.root.as_ref().map(|r| format!("{}/{}", r.device_id, r.sortie_id)),
        })
    }
}

pub(crate) fn digest(bytes: &[u8]) -> String {
    let hash = Sha256::digest(bytes);
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

fn plan_digest(plan: &ArchivedPlan) -> String {
    digest(&serde_json::to_vec(&plan.items).unwrap_or_default())
}

/// The plan the judgment reads from the items the vehicle was sent. ArduPilot's home item is not
/// a plan step.
pub(crate) fn capture_plan(plan: &ArchivedPlan, reinspects: Option<SortieRef>) -> FlownPlan {
    let ardupilot = plan.firmware == Firmware::Ardupilot;
    let steps = plan
        .items
        .iter()
        .filter(|item| !(ardupilot && item.seq == 0))
        .map(step)
        .collect();
    FlownPlan::new(
        CapturePlan {
            steps,
            intent: None,
            reinspection: false,
        },
        ardupilot,
        plan_digest(plan),
        reinspects,
    )
}

fn finite(value: f64) -> Option<f64> {
    value.is_finite().then_some(value)
}

/// MAVLink commands as the old plan steps name them.
fn step(item: &MissionItem) -> PlanStep {
    const NAV_WAYPOINT: u16 = 16;
    const DO_JUMP: u16 = 177;
    const DO_CHANGE_SPEED: u16 = 178;
    const DO_MOUNT_CONTROL: u16 = 205;
    const DO_SET_CAM_TRIGG_DIST: u16 = 206;
    const DO_GIMBAL_MANAGER_PITCHYAW: u16 = 1000;
    const GLOBAL: [u8; 2] = [0, 5];
    const RELATIVE: [u8; 2] = [3, 6];
    match item.command {
        NAV_WAYPOINT if (item.x, item.y) != (0, 0) => {
            let home_relative = RELATIVE.contains(&item.frame);
            match finite(item.z) {
                Some(alt_m) if home_relative || GLOBAL.contains(&item.frame) => {
                    PlanStep::Waypoint {
                        lat: f64::from(item.x) / 1e7,
                        lon: f64::from(item.y) / 1e7,
                        alt_m,
                        home_relative,
                    }
                }
                _ => PlanStep::Other,
            }
        }
        DO_SET_CAM_TRIGG_DIST => PlanStep::TriggerDistance {
            distance_m: finite(item.param1).unwrap_or(0.0),
        },
        DO_MOUNT_CONTROL | DO_GIMBAL_MANAGER_PITCHYAW => PlanStep::GimbalPitch {
            pitch_deg: finite(item.param1),
        },
        DO_CHANGE_SPEED => PlanStep::ChangeSpeed {
            speed_m_s: finite(item.param2).filter(|speed| *speed > 0.0),
        },
        DO_JUMP => PlanStep::DoJump,
        _ => PlanStep::Other,
    }
}

/// The one camera among the mounted parts, from its catalog spec. Two cameras or none: unknown.
pub(crate) fn capture_camera(cameras: &[ArchivedCamera]) -> Option<CaptureCamera> {
    let mut found = cameras.iter().filter_map(camera_of);
    match (found.next(), found.next()) {
        (Some(camera), None) => Some(camera),
        _ => None,
    }
}

fn camera_of(mounted: &ArchivedCamera) -> Option<CaptureCamera> {
    let detail: PartDetail = serde_json::from_value(mounted.spec.clone()).ok()?;
    let (spec, mount): (CameraSpec, _) = match detail.summary.spec {
        PartSpec::Camera { camera } => (camera, CameraMount::Fixed),
        PartSpec::GimbalCamera { camera, .. } => (camera, CameraMount::Gimbal),
        _ => return None,
    };
    let focal = finite(spec.focal_length_m).filter(|f| *f > 0.0)?;
    let fov = |sensor: f64| {
        finite(sensor)
            .filter(|s| *s > 0.0)
            .map(|s| 2.0 * (s / 2.0 / focal).atan().to_degrees())
    };
    let hfov_deg = spec
        .hfov_rad
        .and_then(finite)
        .filter(|h| *h > 0.0)
        .map(f64::to_degrees)
        .or_else(|| fov(spec.sensor_width_m))?;
    let vfov_deg = fov(spec.sensor_height_m)?;
    Some(CaptureCamera {
        hfov_deg,
        vfov_deg,
        image_width_px: (spec.image_width_px > 0).then_some(spec.image_width_px),
        focal_length_mm: Some(focal * 1000.0),
        mount,
        source: RegistrySource::Registry,
        vfov_assumed: false,
    })
}

/// The material and whether its records name a world-capture profile.
pub(crate) struct Read {
    pub material: SortieMaterial,
    pub world_capture: bool,
}

/// What the event file says: each shutter's first stamp, each photo's shutter, the reached items.
#[derive(Default)]
struct Events {
    /// By shutter number: the time method and the stamp in UTC nanoseconds, when it has one.
    shutters: BTreeMap<u32, (Option<String>, Option<i64>)>,
    /// By photo path: the shutter number it was linked to.
    adopted: BTreeMap<String, Option<u32>>,
    reached: Vec<ReachedItem>,
}

fn read_events(path: &Path, epoch: Option<i64>) -> Option<Events> {
    let file = File::open(path).ok()?;
    let mut events = Events::default();
    let seq_of = |detail: Option<&Value>| {
        detail
            .and_then(|d| d.get("seq"))
            .and_then(Value::as_u64)
            .and_then(|seq| u32::try_from(seq).ok())
    };
    series::each_line(BufReader::new(file), |line| {
        let detail = line.get("detail");
        let at = series::utc_ns(line.get("at"), None, epoch);
        match line.get("name").and_then(Value::as_str) {
            Some("capture.recorded") => {
                if let Some(seq) = seq_of(detail) {
                    let method = line
                        .get("at")
                        .and_then(|at| at.get("method"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    events.shutters.entry(seq).or_insert((method, at));
                }
            }
            Some("capture.photo_adopted") => {
                if let Some(file) = detail.and_then(|d| d.get("file")).and_then(Value::as_str) {
                    events
                        .adopted
                        .entry(file.to_owned())
                        .or_insert(seq_of(detail));
                }
            }
            Some("mission.item_reached") => {
                let seq = detail.and_then(|d| d.get("seq")).and_then(Value::as_i64);
                if let (Some(seq), Some(at)) = (seq, at)
                    && events.reached.last().is_none_or(|last| last.seq != seq)
                {
                    events.reached.push(ReachedItem {
                        at_us: at.div_euclid(1000),
                        seq,
                    });
                }
            }
            _ => {}
        }
    })
    .ok()?;
    Some(events)
}

/// Each sample of a channel file the epoch can place, as `(UTC ns, values)`, in time order.
fn read_channel(
    dir: &Path,
    held: &IndexedSortie,
    path: &str,
    epoch: Option<i64>,
) -> Vec<(i64, Map<String, Value>)> {
    if !held.files.iter().any(|file| file.path == path) {
        return Vec::new();
    }
    let Ok(file) = File::open(dir.join(path)) else {
        return Vec::new();
    };
    let mut samples = Vec::new();
    let read = series::each_line(BufReader::new(file), |line| {
        if let (Some(Value::Object(values)), Some(at)) = (
            line.get("v"),
            series::utc_ns(line.get("t"), line.get("fc_boot_ns"), epoch),
        ) {
            samples.push((at, values.clone()));
        }
    });
    if read.is_err() {
        return Vec::new();
    }
    samples.sort_by_key(|(at, _)| *at);
    samples
}

fn number(values: &Map<String, Value>, key: &str) -> Option<f64> {
    values.get(key).and_then(Value::as_f64).and_then(finite)
}

fn located(lat: f64, lon: f64) -> bool {
    lat.is_finite() && lon.is_finite() && (lat, lon) != (0.0, 0.0)
}

fn quaternion_finite(q: [f64; 4]) -> bool {
    q.iter().all(|part| part.is_finite())
}

/// A shutter pose where every value is known and finite.
fn shutter_pose(
    position: &MeasuredPosition,
    alt_rel_m: Option<f64>,
    attitude: Option<&MeasuredAttitude>,
) -> Option<ShutterPose> {
    let alt_rel_m = alt_rel_m.and_then(finite)?;
    let attitude = attitude?;
    if !located(position.lat_deg, position.lon_deg) || !quaternion_finite(attitude.vehicle_q) {
        return None;
    }
    let gimbal = attitude.gimbal.and_then(|gimbal| {
        let (q, frame) = match gimbal.frame {
            RecordGimbalFrame::Body => (
                capture_join::multiply(attitude.vehicle_q, gimbal.q),
                GimbalFrame::Earth,
            ),
            RecordGimbalFrame::Earth => (gimbal.q, GimbalFrame::Earth),
            RecordGimbalFrame::Mixed => (gimbal.q, GimbalFrame::Mixed),
        };
        quaternion_finite(q).then_some(GimbalAttitude {
            q,
            frame,
            rate_rad_s: None,
        })
    });
    Some(ShutterPose {
        lat: position.lat_deg,
        lon: position.lon_deg,
        alt_rel_m,
        vehicle_q: attitude.vehicle_q,
        gimbal,
    })
}

fn gnss_of(values: &Map<String, Value>) -> GnssFix {
    let positive = |key: &str| number(values, key).filter(|v| *v > 0.0);
    GnssFix {
        fix_type: values
            .get("fix_type")
            .and_then(Value::as_str)
            .and_then(GnssFixType::from_word),
        h_acc_m: positive("h_acc_m"),
        v_acc_m: positive("v_acc_m"),
        satellites: values
            .get("satellites")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok()),
        hdop: positive("hdop"),
    }
}

/// Where a shutter was and when, as the source places it.
struct Placed {
    at_ns: Option<i64>,
    pose: Option<ShutterPose>,
    gnss: Option<GnssFix>,
}

/// The material of one held sortie. Blocking: it reads the sortie's files.
pub(crate) fn material(member: &Member) -> Read {
    let held = &member.held;
    let dir = &member.dir;
    let holds = |path: &str| held.files.iter().any(|file| file.path == path);
    let epoch = if holds(CHANNEL_INDEX_FILE) {
        File::open(dir.join(CHANNEL_INDEX_FILE))
            .ok()
            .and_then(|file| series::boot_epoch(file).ok().flatten())
    } else {
        None
    };
    let events = if holds(EVENTS_FILE) {
        read_events(&dir.join(EVENTS_FILE), epoch)
    } else {
        None
    };

    let positions = read_channel(dir, held, "channels/vehicle.position.jsonl", epoch);
    let speeds: BTreeMap<i64, f64> =
        read_channel(dir, held, "channels/vehicle.velocity.jsonl", epoch)
            .into_iter()
            .filter_map(|(at, v)| {
                let (vn, ve) = (number(&v, "vn")?, number(&v, "ve")?);
                Some((at, vn.hypot(ve)))
            })
            .collect();
    let path: Vec<PathSample> = positions
        .iter()
        .filter_map(|(at, v)| {
            let (lat, lon) = (number(v, "lat")?, number(v, "lon")?);
            located(lat, lon).then(|| PathSample {
                at_us: at.div_euclid(1000),
                lat,
                lon,
                speed_m_s: speeds.get(at).copied(),
            })
        })
        .collect();
    let arm_alt_amsl_m = positions.first().and_then(|(_, v)| number(v, "alt_amsl_m"));
    let battery = read_channel(dir, held, "channels/battery.0.jsonl", epoch)
        .into_iter()
        .filter_map(|(at, v)| {
            Some(BatterySample {
                at_us: at.div_euclid(1000),
                remaining_pct: number(&v, "remaining_pct")?,
            })
        })
        .collect();
    let fixes: Vec<String> = read_channel(dir, held, "channels/gnss.0.quality.jsonl", epoch)
        .into_iter()
        .filter_map(|(_, v)| v.get("fix_type")?.as_str().map(str::to_owned))
        .collect();
    let gnss_rtk_fixed_share = (!fixes.is_empty()).then(|| {
        fixes.iter().filter(|fix| *fix == "rtk_fixed").count() as f64 / fixes.len() as f64
    });
    let gimbal_file = held.files.iter().any(|file| {
        file.bytes > 0
            && file.path.starts_with("channels/gimbal.")
            && file.path.ends_with(".attitude.jsonl")
    });

    let captures: Vec<&str> = held
        .files
        .iter()
        .filter(|file| file.role == "capture")
        .map(|file| file.path.as_str())
        .collect();
    let events = events.unwrap_or_default();
    let mut world_capture = false;
    let mut gimbal_measured = gimbal_file;
    let (anchors, flown_upload_id) = match &member.source {
        Source::Own {
            anchors, upload, ..
        } => (anchors.clone(), upload.upload_id),
        Source::Imported(_) => (Vec::new(), None),
    };
    let input = JoinInput {
        sortie: held.clone(),
        dir: dir.clone(),
        cameras: Vec::new(),
        anchors,
        flown_upload_id,
    };
    let channel = match capture_join::place_shutters(&input) {
        Ok((shutters, gimbal)) => {
            gimbal_measured = gimbal;
            shutters
        }
        Err(_) => BTreeMap::new(),
    };
    let mut placed: BTreeMap<u32, Placed> = channel
        .iter()
        .map(|(seq, shutter)| (*seq, own_placed(shutter)))
        .collect();
    if let Source::Imported(stored) = &member.source {
        match &stored.captures {
            StoredCaptures::Absent => {}
            StoredCaptures::Unreadable => {
                for place in placed.values_mut() {
                    place.pose = None;
                }
            }
            StoredCaptures::Records(records) => {
                world_capture = records.iter().any(|record| {
                    matches!(
                        record.profile,
                        Some(CaptureProfileTag::Orbit | CaptureProfileTag::Facade)
                    )
                });
                let mut laid = BTreeSet::new();
                for record in records {
                    let seq = match record.trigger {
                        TriggerSource::CameraFeedback { fc_seq } => Some(fc_seq),
                        TriggerSource::CompanionLog { fc_seq } => fc_seq,
                        TriggerSource::ExifOnly => None,
                    }
                    .or_else(|| events.adopted.get(&record.image.name).copied().flatten());
                    let Some(seq) = seq else {
                        continue;
                    };
                    if !laid.insert(seq) {
                        continue;
                    }
                    let alt_rel_m = channel.get(&seq).and_then(|shutter| shutter.alt_rel_m);
                    let place = placed.entry(seq).or_insert(Placed {
                        at_ns: None,
                        pose: None,
                        gnss: None,
                    });
                    lay_record(place, record, alt_rel_m);
                }
            }
        }
    }

    let shutters = shutters(&events, holds(EVENTS_FILE), &mut placed);
    let numbers: BTreeMap<u32, u32> = shutters
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter_map(|s| Some((u32::try_from(s.seq?).ok()?, s.number)))
        .collect();
    let photo_pairing = (!captures.is_empty()).then(|| pairing(&events, &captures, &numbers));
    let shutter_time_methods: BTreeSet<String> = events
        .shutters
        .values()
        .filter_map(|(method, _)| method.clone())
        .collect();
    let armed_at_us = held
        .row
        .armed_at_ms
        .map(|ms| ms.saturating_mul(1000))
        .or_else(|| path.first().map(|p| p.at_us))
        .or_else(|| shutters.as_deref().ok()?.first().map(|s| s.at_us))
        .unwrap_or_default();
    let material = SortieMaterial {
        bundle_digest: bundle_digest(held),
        sysid: held.row.sysid.map(|sysid| u32::from(sysid.get())),
        armed_at_us,
        utc_fit: epoch.is_some(),
        shutter_seq_reported: !events.shutters.is_empty(),
        shutters,
        path,
        gimbal_measured,
        gimbal_observed_rate_hz: None,
        shutter_time_methods,
        photo_pairing,
        gnss_rtk_fixed_share,
        battery,
        capture_file_total: u32::try_from(captures.len()).ok().filter(|n| *n > 0),
        reached: events.reached,
        arm_alt_amsl_m,
    };
    Read {
        material,
        world_capture,
    }
}

fn own_placed(shutter: &PlacedShutter) -> Placed {
    Placed {
        at_ns: shutter.time.map(|time| time.utc_ns),
        pose: shutter
            .position
            .as_ref()
            .and_then(|p| shutter_pose(p, shutter.alt_rel_m, shutter.attitude.as_ref())),
        gnss: shutter.gnss.as_ref().map(gnss_of),
    }
}

/// Lays a record over its shutter's channel placement. The record holds the time, position and
/// attitude the exporter's join decided, but no height above home and no GNSS quality, so those
/// stay the channels'.
fn lay_record(place: &mut Placed, record: &CaptureRecord, alt_rel_m: Option<f64>) {
    if let Some(time) = record.time {
        place.at_ns = Some(time.utc_ns);
    }
    place.pose = record
        .position
        .as_ref()
        .and_then(|position| shutter_pose(position, alt_rel_m, record.attitude.as_ref()));
}

/// Every shutter of the log, in shutter number order, numbered from 1. A shutter no clock places
/// cannot be judged and is left out; none placed at all is `no_clock`.
fn shutters(
    events: &Events,
    has_events: bool,
    placed: &mut BTreeMap<u32, Placed>,
) -> Result<Vec<Shutter>, ShuttersUnavailable> {
    if !has_events {
        return Err(ShuttersUnavailable::NoEventsFile);
    }
    if events.shutters.is_empty() {
        return Err(ShuttersUnavailable::NoShutterEvents);
    }
    let mut found = Vec::with_capacity(events.shutters.len());
    for (seq, (method, stamp_ns)) in &events.shutters {
        let place = placed.remove(seq);
        let at_ns = place.as_ref().and_then(|p| p.at_ns).or(*stamp_ns);
        let Some(at_ns) = at_ns else {
            continue;
        };
        found.push(Shutter {
            number: u32::try_from(found.len() + 1).unwrap_or(u32::MAX),
            at_us: at_ns.div_euclid(1000),
            time_method: method.clone(),
            seq: Some(i64::from(*seq)),
            pose: place.as_ref().and_then(|p| p.pose),
            gnss: place.and_then(|p| p.gnss),
        });
    }
    if found.is_empty() {
        return Err(ShuttersUnavailable::NoClock);
    }
    Ok(found)
}

/// Which held photo each shutter took, by the link the companion logged.
fn pairing(events: &Events, captures: &[&str], numbers: &BTreeMap<u32, u32>) -> PhotoPairing {
    let mut paired = Vec::new();
    let mut unpaired_photos = Vec::new();
    for path in captures {
        let number = events
            .adopted
            .get(*path)
            .copied()
            .flatten()
            .and_then(|seq| numbers.get(&seq).copied());
        match number {
            Some(number) => paired.push((number, (*path).to_owned())),
            None => unpaired_photos.push((*path).to_owned()),
        }
    }
    paired.sort();
    let taken: BTreeSet<u32> = paired.iter().map(|(number, _)| *number).collect();
    let shutters_without_photo = numbers
        .values()
        .copied()
        .filter(|number| !taken.contains(number))
        .collect();
    PhotoPairing {
        basis: if paired.is_empty() {
            PairingBasis::None
        } else {
            PairingBasis::OnboardLink
        },
        paired,
        unpaired_photos,
        shutters_without_photo,
    }
}

fn bundle_digest(held: &IndexedSortie) -> String {
    let mut text = String::new();
    for file in &held.files {
        text.push_str(&file.path);
        text.push('\t');
        text.push_str(&file.sha256);
        text.push('\n');
    }
    digest(text.as_bytes())
}

/// The box around the flown path and the photos, with [`GROUND_MARGIN_M`] around it.
pub(crate) fn ground_bounds<'a>(
    materials: impl IntoIterator<Item = &'a SortieMaterial>,
) -> Option<TrackBox> {
    let mut points = Vec::new();
    for material in materials {
        points.extend(material.path.iter().map(|p| (p.lat, p.lon)));
        points.extend(
            material
                .shutters()
                .iter()
                .filter_map(|s| s.pose.map(|p| (p.lat, p.lon))),
        );
    }
    let (&(lat, lon), rest) = points.split_first()?;
    let (mut south, mut north, mut west, mut east) = (lat, lat, lon, lon);
    for &(lat, lon) in rest {
        south = south.min(lat);
        north = north.max(lat);
        west = west.min(lon);
        east = east.max(lon);
    }
    let pad_lat = GROUND_MARGIN_M / M_PER_DEG_LAT;
    let cos_lat = ((south + north) / 2.0).to_radians().cos().max(1e-6);
    let pad_lon = GROUND_MARGIN_M / (M_PER_DEG_LAT * cos_lat);
    Some(TrackBox {
        west: west - pad_lon,
        south: south - pad_lat,
        east: east + pad_lon,
        north: north + pad_lat,
    })
}

/// The terrain a judgment stands on.
#[derive(Debug, Clone)]
pub(crate) enum GroundRead {
    Known(Box<GroundSurface>),
    /// No source covers it, or it is too large to read: the same for the same sources.
    Absent,
    /// Part of it could not be read now. The answer is not stored.
    Transient,
}

impl GroundRead {
    pub(crate) fn surface(&self) -> Option<GroundSurface> {
        match self {
            GroundRead::Known(surface) => Some(GroundSurface::clone(surface)),
            GroundRead::Absent | GroundRead::Transient => None,
        }
    }
}

pub(crate) async fn read_ground(
    terrain: &Arc<dyn SortieTerrain>,
    sources_key: &str,
    bounds: Option<TrackBox>,
) -> GroundRead {
    let Some(bounds) = bounds else {
        return GroundRead::Absent;
    };
    let Ok(grid) = terrain.grid(bounds, GROUND_CELLS).await else {
        return GroundRead::Absent;
    };
    if grid.heights.iter().any(Ground::transient) {
        return GroundRead::Transient;
    }
    let source = grid.heights.iter().find_map(|ground| match ground {
        Ground::Known { source, .. } => Some(Arc::clone(source)),
        _ => None,
    });
    let Some(source) = source else {
        return GroundRead::Absent;
    };
    let heights: Vec<f32> = grid
        .heights
        .iter()
        .map(|ground| match ground {
            Ground::Known { amsl_m, .. } => *amsl_m as f32,
            _ => f32::NAN,
        })
        .collect();
    let (rows, cols) = (grid.rows as usize, grid.cols as usize);
    let spacing_m = (grid.bounds.north - grid.bounds.south) * M_PER_DEG_LAT
        / rows.saturating_sub(1).max(1) as f64;
    let raster = GroundRaster::new(
        source.id.clone(),
        sources_key.to_owned(),
        source.resolution_m.and_then(finite).unwrap_or(spacing_m),
        GROUND_SIGMA_M,
        [
            grid.bounds.south,
            grid.bounds.west,
            grid.bounds.north,
            grid.bounds.east,
        ],
        rows,
        cols,
        heights,
    );
    match raster
        .ok()
        .and_then(|dem| GroundSurface::new(Some(dem), None))
    {
        Some(surface) => GroundRead::Known(Box::new(surface)),
        None => GroundRead::Absent,
    }
}
