//! Per-photo capture records (REC-28): the join of a held sortie's shutter log, channels and
//! photos with the GCS's cameras and clock anchors, and the log that keeps one clock anchor per
//! vehicle and minute.
//!
//! The join is a pure function of the sortie directory and the context it is handed. A value is
//! interpolated only between two samples at most [`POSE_MAX_GAP_NS`] apart that bracket the
//! shutter, on one clock and one FC boot; anything it cannot place is null with a reason, and a
//! missing input never scores above its cap.

mod anchor_log;
mod exif;
mod geoid;
mod samples;
pub(crate) mod table;

use std::collections::BTreeMap;
use std::path::PathBuf;

use catalog_api::{CameraSpec, PartDetail, PartSpec, Shutter};
use record_api::archive::{
    self, ArchivedCamera, MAX_CAPTURE_LINE_BYTES, MAX_CAPTURES_BYTES, ManifestSortie,
};
use record_api::capture::{
    CalibrationBasis, CalibrationFile, CameraModel, CameraRef, CaptureConfidence, CaptureRecord,
    CaptureSet, CaptureTime, ConfidenceReason, DistanceBasis, Exposure, GimbalFrame, GimbalQ,
    ImageRef, MeasuredAttitude, MeasuredPosition, Motion, PlanPointRef, PositionFix, ShutterKind,
    TimeSource, TriggerSource,
};

pub use anchor_log::{ANCHOR_WINDOW, AnchorLog, EPOCH_JUMP_NS};
pub use geoid::geoid_undulation_m;

use crate::index::IndexedSortie;
use samples::{Bracket, Clock, Domain, Samples, ShutterStamp, SortieFiles};
use table::table;

/// Two samples further apart than this are not interpolated between (the old GCS's
/// `POSE_MAX_GAP_S`; channels run at 10 Hz or more).
pub const POSE_MAX_GAP_NS: u64 = 500_000_000;
/// GNSS quality older than this at the shutter is unknown.
pub const GNSS_STALE_NS: u64 = 2_000_000_000;
/// An anchor is used only when its FC boot time lies this close to the channel window.
pub const ANCHOR_MARGIN_NS: u64 = 600_000_000_000;

/// What [`join`] reads.
#[derive(Debug, Clone)]
pub struct JoinInput {
    pub sortie: IndexedSortie,
    /// The sortie's generation directory.
    pub dir: PathBuf,
    /// The cameras mounted on the vehicle at export.
    pub cameras: Vec<ArchivedCamera>,
    /// The `clock_anchor` events of the sortie's sysid.
    pub anchors: Vec<Anchor>,
    /// The upload record of the plan the sortie flew.
    pub flown_upload_id: Option<i64>,
}

/// One `clock_anchor` event's params.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Anchor {
    pub fc_boot_ns: u64,
    pub utc_ns: i64,
    pub sigma_ns: u64,
}

/// Why [`join`] made no records. The export then marks captures `unavailable`.
#[derive(Debug)]
pub enum JoinError {
    /// A sortie file could not be read.
    Unreadable { path: String, error: std::io::Error },
    /// The records would pass `captures.jsonl`'s caps.
    TooLarge,
}

/// The one camera the records name, with its catalog spec.
struct Camera<'a> {
    mounted: &'a ArchivedCamera,
    spec: CameraSpec,
}

/// What the mounted cameras say about every photo of the sortie.
enum Cameras<'a> {
    One(Camera<'a>),
    Ambiguous,
    Unknown,
}

fn camera_spec(mounted: &ArchivedCamera) -> Option<CameraSpec> {
    let detail: PartDetail = serde_json::from_value(mounted.spec.clone()).ok()?;
    match detail.summary.spec {
        PartSpec::Camera { camera } | PartSpec::GimbalCamera { camera, .. } => Some(camera),
        _ => None,
    }
}

fn cameras(mounted: &[ArchivedCamera]) -> Cameras<'_> {
    let mut found = mounted
        .iter()
        .filter_map(|mounted| camera_spec(mounted).map(|spec| Camera { mounted, spec }));
    match (found.next(), found.next()) {
        (Some(camera), None) => Cameras::One(camera),
        (Some(_), Some(_)) => Cameras::Ambiguous,
        (None, _) => Cameras::Unknown,
    }
}

/// The nominal pinhole of a catalog camera: no distortion, the principal point at the centre.
fn calibration(camera: &Camera<'_>) -> CalibrationFile {
    let spec = &camera.spec;
    let (width, height) = (
        f64::from(spec.image_width_px),
        f64::from(spec.image_height_px),
    );
    CalibrationFile {
        name: archive::calibration_name(&camera.mounted.part_id, camera.mounted.revision),
        part_id: camera.mounted.part_id.clone(),
        revision: camera.mounted.revision,
        basis: CalibrationBasis::CatalogNominal,
        model: CameraModel::Pinhole,
        image_width_px: spec.image_width_px,
        image_height_px: spec.image_height_px,
        fx_px: spec.focal_length_m / spec.sensor_width_m * width,
        fy_px: spec.focal_length_m / spec.sensor_height_m * height,
        cx_px: width / 2.0,
        cy_px: height / 2.0,
        k: [0.0; 3],
        p: [0.0; 2],
        shutter: match spec.shutter {
            Shutter::Global => ShutterKind::Global,
            Shutter::Mechanical => ShutterKind::Mechanical,
            Shutter::Rolling => ShutterKind::Rolling,
        },
    }
}

/// The reasons of one record, kept once each in the order the contract lists them.
#[derive(Default)]
struct Reasons(Vec<ConfidenceReason>);

impl Reasons {
    fn add(&mut self, reason: ConfidenceReason) {
        if !self.0.contains(&reason) {
            self.0.push(reason);
        }
    }

    fn into_sorted(mut self) -> Vec<ConfidenceReason> {
        self.0.sort_by_key(|reason| *reason as u8);
        self.0
    }
}

/// The sortie's window and boot epoch, and the anchors that may place its FC boot times.
struct Timing<'a> {
    epoch: Option<i64>,
    anchors: Vec<&'a Anchor>,
}

impl<'a> Timing<'a> {
    /// An anchor places this sortie's FC boot times only when its `fc_boot_ns` lies near the
    /// channel window and its implied epoch (UTC minus FC boot time) is this boot's: the arm
    /// time in UTC minus the window's start, the FC boot time at arming. An earlier boot's
    /// anchors, logged before a battery swap, fail the second test.
    fn new(files: &SortieFiles, armed_at_ms: Option<i64>, anchors: &'a [Anchor]) -> Timing<'a> {
        let usable = |anchor: &&Anchor| match (files.window, armed_at_ms) {
            (Some((start, end)), Some(armed_at_ms)) => {
                let low = start.saturating_sub(ANCHOR_MARGIN_NS);
                let high = end.saturating_add(ANCHOR_MARGIN_NS);
                let boot_epoch = i128::from(armed_at_ms) * 1_000_000 - i128::from(start);
                let implied = i128::from(anchor.utc_ns) - i128::from(anchor.fc_boot_ns);
                (low..=high).contains(&anchor.fc_boot_ns)
                    && (implied - boot_epoch).unsigned_abs() <= EPOCH_JUMP_NS.unsigned_abs().into()
            }
            _ => false,
        };
        Timing {
            epoch: files.epoch,
            anchors: anchors.iter().filter(usable).collect(),
        }
    }
}

/// The shutter's time in UTC from the highest source available, and why it is not better.
fn capture_time(
    timing: &Timing<'_>,
    stamp: Option<&ShutterStamp>,
    exif_utc_ns: Option<i64>,
    reasons: &mut Reasons,
) -> Option<CaptureTime> {
    let t = &table().time;
    let ms = |ns: u64| ns as f64 / 1e6;
    let stamp_sigma_ms = |stamp: &ShutterStamp, reasons: &mut Reasons| match stamp.sigma_ns {
        Some(sigma) => ms(sigma),
        None => {
            reasons.add(ConfidenceReason::SigmaFromTable);
            t.unknown_stamp_sigma_ms
        }
    };
    let time = |utc_ns, source, sigma_ms: f64| CaptureTime {
        utc_ns,
        source,
        sigma_ms: sigma_ms as f32,
    };
    if let Some(stamp) = stamp {
        match stamp.domain {
            Domain::GpsUtc => {
                let sigma = stamp_sigma_ms(stamp, reasons);
                return Some(time(stamp.t_ns, TimeSource::GnssPps, sigma));
            }
            Domain::CompanionRealtime => {
                let sigma = stamp_sigma_ms(stamp, reasons);
                return Some(time(stamp.t_ns, TimeSource::CompanionNtp, sigma));
            }
            Domain::FcBoot => {
                let fc = u64::try_from(stamp.t_ns).ok();
                if let (Some(epoch), Some(fc)) = (timing.epoch, fc)
                    && let Some(utc) = epoch.checked_add(stamp.t_ns)
                {
                    let sigma = stamp_sigma_ms(stamp, reasons)
                        + t.epoch_sigma_ms
                        + t.drift_ppm * 1e-6 * ms(fc);
                    return Some(time(utc, TimeSource::GnssPps, sigma));
                }
                if let Some(fc) = fc
                    && let Some((anchor, sigma)) = timing
                        .anchors
                        .iter()
                        .map(|anchor| {
                            let drift = t.drift_ppm * 1e-6 * ms(anchor.fc_boot_ns.abs_diff(fc));
                            (*anchor, ms(anchor.sigma_ns) + drift)
                        })
                        .min_by(|a, b| a.1.total_cmp(&b.1))
                {
                    let since = i128::from(fc) - i128::from(anchor.fc_boot_ns);
                    let utc = i64::try_from(i128::from(anchor.utc_ns) + since).ok();
                    if let Some(utc) = utc {
                        let sigma = sigma + stamp_sigma_ms(stamp, reasons);
                        reasons.add(ConfidenceReason::TimeFromAnchor);
                        return Some(time(utc, TimeSource::SystemTimeAnchor, sigma));
                    }
                }
            }
            Domain::Other => {}
        }
    }
    let utc = exif_utc_ns?;
    reasons.add(ConfidenceReason::TimeFromExif);
    Some(time(utc, TimeSource::ExifClock, t.exif_sigma_ms))
}

fn fix_of(text: &str) -> PositionFix {
    match text {
        "rtk_fixed" => PositionFix::RtkFixed,
        "rtk_float" => PositionFix::RtkFloat,
        "dgps" | "ppp" => PositionFix::Dgps,
        "3d" | "static" => PositionFix::Gnss3d,
        "2d" => PositionFix::Degraded,
        _ => PositionFix::Unknown,
    }
}

/// `q` rotated `[1, 0, 0]`'s down component, as the angle below the horizon in degrees.
pub(crate) fn pitch_below_deg(q: [f64; 4]) -> f64 {
    let [w, x, y, z] = q;
    let down = 2.0 * (x * z - w * y);
    down.clamp(-1.0, 1.0).asin().to_degrees()
}

pub(crate) fn multiply(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    let [aw, ax, ay, az] = a;
    let [bw, bx, by, bz] = b;
    [
        aw * bw - ax * bx - ay * by - az * bz,
        aw * bx + ax * bw + ay * bz - az * by,
        aw * by - ax * bz + ay * bw + az * bx,
        aw * bz + ax * by - ay * bx + az * bw,
    ]
}

/// One photo's pose, as far as the channels place it.
struct Pose {
    position: Option<MeasuredPosition>,
    alt_rel_m: Option<f64>,
    attitude: Option<MeasuredAttitude>,
    /// The camera's attitude in the earth frame, for its pitch.
    camera_earth_q: Option<[f64; 4]>,
    speed_mps: Option<f64>,
    mission_seq: Option<u16>,
}

fn pose(samples: &Samples, at: Option<Clock>, reasons: &mut Reasons) -> Pose {
    let p = &table().pose;
    let Some(at) = at else {
        reasons.add(ConfidenceReason::PositionMissing);
        reasons.add(ConfidenceReason::AttitudeMissing);
        return Pose {
            position: None,
            alt_rel_m: None,
            attitude: None,
            camera_earth_q: None,
            speed_mps: None,
            mission_seq: None,
        };
    };
    let missing = |bracket: &Bracket<'_>, missing, reasons: &mut Reasons| match bracket {
        Bracket::Gap => reasons.add(ConfidenceReason::PoseGap),
        Bracket::None => reasons.add(missing),
        Bracket::At(..) => {}
    };

    let position_bracket = samples.position.bracket(at);
    missing(
        &position_bracket,
        ConfidenceReason::PositionMissing,
        reasons,
    );
    let place = position_bracket.lerp(&["lat", "lon", "alt_amsl_m", "alt_rel_m"]);
    let alt_rel_m = place.as_ref().map(|values| values[3]);
    let position = place.and_then(|values| {
        let [lat, lon, amsl] = [values[0], values[1], values[2]];
        let Some(n) = geoid_undulation_m(lat, lon) else {
            reasons.add(ConfidenceReason::GeoidOutOfCoverage);
            return None;
        };
        let quality = samples.gnss.latest(at, GNSS_STALE_NS).and_then(|values| {
            let fix = fix_of(values.get("fix_type")?.as_str()?);
            let accuracy = |key: &str| {
                values
                    .get(key)
                    .and_then(serde_json::Value::as_f64)
                    .filter(|value| value.is_finite() && *value > 0.0)
            };
            Some((fix, accuracy("h_acc_m"), accuracy("v_acc_m")))
        });
        let (fix, h_acc, v_acc) = quality.unwrap_or((PositionFix::Unknown, None, None));
        let (h_acc, v_acc) = if fix == PositionFix::Unknown {
            (None, None)
        } else {
            (h_acc, v_acc)
        };
        if h_acc.is_none() || v_acc.is_none() {
            reasons.add(ConfidenceReason::SigmaFromTable);
        }
        Some(MeasuredPosition {
            lat_deg: lat,
            lon_deg: lon,
            h_ellipsoid_m: amsl + n,
            alt_amsl_m: amsl,
            sigma_h_m: h_acc.unwrap_or_else(|| p.table_sigma_h_m.get(fix)) as f32,
            sigma_v_m: (v_acc.unwrap_or_else(|| p.table_sigma_v_m.get(fix)) + p.geoid_sigma_v_m)
                as f32,
            fix,
        })
    });

    let vehicle_bracket = samples.attitude.bracket(at);
    missing(&vehicle_bracket, ConfidenceReason::AttitudeMissing, reasons);
    let vehicle_q = vehicle_bracket.slerp("q");
    let gimbal_bracket = samples.gimbal.bracket(at);
    let gimbal = gimbal_bracket.slerp("q").and_then(|q| {
        let frame = match gimbal_bracket.text("frame")? {
            "body" => GimbalFrame::Body,
            "earth" => GimbalFrame::Earth,
            "mixed" => GimbalFrame::Mixed,
            _ => return None,
        };
        Some(GimbalQ { q, frame })
    });
    if gimbal.is_none() {
        reasons.add(ConfidenceReason::GimbalMissing);
    }
    let camera_earth_q = gimbal.and_then(|gimbal| match gimbal.frame {
        GimbalFrame::Earth | GimbalFrame::Mixed => Some(gimbal.q),
        GimbalFrame::Body => vehicle_q.map(|vehicle| multiply(vehicle, gimbal.q)),
    });
    let attitude = vehicle_q.map(|vehicle_q| MeasuredAttitude {
        vehicle_q,
        gimbal,
        sigma_deg: p.attitude_sigma_deg as f32,
    });

    let speed_mps = samples
        .velocity
        .bracket(at)
        .lerp(&["vn", "ve", "vd"])
        .map(|v| (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt());
    let mission_seq = samples
        .mission
        .latest(at, u64::MAX)
        .and_then(|values| values.get("seq")?.as_u64())
        .and_then(|seq| u16::try_from(seq).ok());
    Pose {
        position,
        alt_rel_m,
        attitude,
        camera_earth_q,
        speed_mps,
        mission_seq,
    }
}

/// A score as the record carries it: the nearest `f32` at or below it, so rounding never lifts
/// a score past its cap.
pub(crate) fn score_f32(score: f64) -> f32 {
    let near = score as f32;
    if f64::from(near) > score {
        near.next_down()
    } else {
        near
    }
}

/// The clock a shutter stamp counts on, `None` when no channel shares it.
fn clock_of(stamp: &ShutterStamp) -> Option<Clock> {
    match stamp.domain {
        Domain::FcBoot => u64::try_from(stamp.t_ns).ok().map(Clock::Fc),
        Domain::GpsUtc | Domain::CompanionRealtime => Some(Clock::Utc(stamp.t_ns)),
        Domain::Other => None,
    }
}

/// One record before its `seq` is known.
fn record(
    input: &JoinInput,
    files: &SortieFiles,
    samples: &Samples,
    timing: &Timing<'_>,
    camera: &Cameras<'_>,
    photo: &crate::index::SortieFile,
) -> CaptureRecord {
    let (p, t, i) = (&table().pose, &table().time, &table().image);
    let mut reasons = Reasons::default();
    let adopted = files.photos.get(&photo.path);
    let shutter_seq = adopted.and_then(|adopted| adopted.seq);
    let stamp = shutter_seq.and_then(|seq| files.shutters.get(&seq));
    let trigger = match (shutter_seq, stamp) {
        (Some(seq), Some(stamp)) if stamp.camera_feedback => {
            TriggerSource::CameraFeedback { fc_seq: seq }
        }
        (Some(seq), _) => TriggerSource::CompanionLog { fc_seq: Some(seq) },
        (None, _) => TriggerSource::ExifOnly,
    };

    let photo_exif = match exif::read(&input.dir.join(&photo.path)) {
        Ok(read) => read,
        Err(exif::Unreadable) => {
            reasons.add(ConfidenceReason::ExifUnreadable);
            exif::PhotoExif::default()
        }
    };
    let camera_clock = adopted
        .and_then(|adopted| adopted.photo_time_utc_us)
        .and_then(|us| us.checked_mul(1_000))
        .or(photo_exif.taken_utc_ns);
    let time = capture_time(timing, stamp, camera_clock, &mut reasons);

    let clock = stamp.and_then(clock_of);
    let pose = pose(samples, clock, &mut reasons);

    let camera_ref = match camera {
        Cameras::One(camera) => Some(CameraRef {
            part_id: camera.mounted.part_id.clone(),
            revision: camera.mounted.revision,
            serial: None,
            calibration: archive::calibration_name(
                &camera.mounted.part_id,
                camera.mounted.revision,
            ),
        }),
        Cameras::Ambiguous => {
            reasons.add(ConfidenceReason::CameraAmbiguous);
            None
        }
        Cameras::Unknown => {
            reasons.add(ConfidenceReason::CameraUnknown);
            None
        }
    };

    let (distance_m, distance_basis) = match photo_exif.focus_m {
        Some(focus) => (Some(focus), Some(DistanceBasis::Focus)),
        None => {
            let above = pose.alt_rel_m.filter(|alt| *alt > 0.0);
            let pitch = pose
                .camera_earth_q
                .map(|q| pitch_below_deg(q).max(i.pitch_floor_deg));
            match (above, pitch) {
                (Some(above), Some(pitch)) => (
                    Some(above / pitch.to_radians().sin()),
                    Some(DistanceBasis::AboveHome),
                ),
                _ => (None, None),
            }
        }
    };
    let est_blur_px = match (camera, pose.speed_mps, photo_exif.shutter_s, distance_m) {
        (Cameras::One(camera), Some(speed), Some(shutter), Some(distance)) => {
            let spec = &camera.spec;
            let gsd = distance * spec.sensor_width_m
                / (spec.focal_length_m * f64::from(spec.image_width_px));
            (gsd.is_finite() && gsd > 0.0).then(|| speed * shutter / gsd)
        }
        _ => None,
    };

    // Pose: the position, then caps for what is missing beside it.
    let pose_score = match &pose.position {
        None => 0.0,
        Some(position) => {
            match position.fix {
                PositionFix::RtkFixed => {}
                PositionFix::RtkFloat => reasons.add(ConfidenceReason::RtkFloat),
                _ => reasons.add(ConfidenceReason::NoRtk),
            }
            let mut score = p
                .fix_cap
                .get(position.fix)
                .min(p.sigma_h_m.score(f64::from(position.sigma_h_m)));
            if pose.attitude.is_none() {
                score = score.min(p.attitude_missing_cap);
            }
            if pose
                .attitude
                .is_some_and(|attitude| attitude.gimbal.is_none())
            {
                score = score.min(p.gimbal_missing_cap);
            }
            score
        }
    };
    // Time: the position error the time sigma makes at the photo's speed.
    let speed = pose.speed_mps.unwrap_or_else(|| {
        reasons.add(ConfidenceReason::SpeedUnknown);
        t.unknown_speed_mps
    });
    let time_score = match &time {
        None => {
            reasons.add(ConfidenceReason::TimeUnknown);
            0.0
        }
        Some(time) => {
            let error_m = f64::from(time.sigma_ms) / 1e3 * speed;
            t.source_cap.get(time.source).min(t.error_m.score(error_m))
        }
    };
    // Image: blur and exposure.
    let mut image_score = match est_blur_px {
        Some(blur) => {
            if blur > i.blur_high_px {
                reasons.add(ConfidenceReason::BlurHigh);
            }
            i.blur_px.score(blur)
        }
        None => {
            reasons.add(ConfidenceReason::BlurUnknown);
            i.blur_unknown_cap
        }
    };
    if photo_exif.iso.is_some_and(|iso| iso >= i.high_iso) {
        reasons.add(ConfidenceReason::HighIso);
        image_score = image_score.min(i.high_iso_cap);
    }
    if reasons.0.contains(&ConfidenceReason::ExifUnreadable) {
        image_score = image_score.min(i.exif_unreadable_cap);
    }
    let (pose_score, time_score, image_score) = (
        score_f32(pose_score),
        score_f32(time_score),
        score_f32(image_score),
    );

    CaptureRecord {
        image: ImageRef {
            name: photo.path.clone(),
            sha256: photo.sha256.clone(),
        },
        sortie: ManifestSortie {
            device_id: input.sortie.row.key.device.to_string(),
            sortie_id: input.sortie.row.key.sortie.to_string(),
            generation: input.sortie.row.generation.get(),
        },
        seq: 0,
        trigger,
        time,
        position: pose.position,
        attitude: pose.attitude,
        camera: camera_ref,
        exposure: Exposure {
            shutter_s: photo_exif.shutter_s,
            iso: photo_exif.iso,
            aperture: photo_exif.aperture,
            focus_m: photo_exif.focus_m,
        },
        motion: Motion {
            speed_mps: pose.speed_mps,
            est_blur_px,
            distance_m,
            distance_basis,
        },
        profile: None,
        plan_point: pose.mission_seq.map(|mission_seq| PlanPointRef {
            upload_id: input.flown_upload_id,
            mission_seq,
        }),
        confidence: CaptureConfidence {
            table: table().table,
            pose: pose_score,
            time: time_score,
            image: image_score,
            overall: pose_score.min(time_score).min(image_score),
            reasons: reasons.into_sorted(),
        },
    }
}

/// One record per `capture` file of the sortie, and the calibration of each camera they name.
/// Blocking; run it on a blocking thread.
pub fn join(input: &JoinInput) -> Result<CaptureSet, JoinError> {
    let photos: Vec<_> = input
        .sortie
        .files
        .iter()
        .filter(|file| file.role == "capture")
        .collect();
    if photos.is_empty() {
        return Ok(CaptureSet {
            records: Vec::new(),
            calibrations: Vec::new(),
        });
    }
    let files = SortieFiles::read(&input.dir, &input.sortie)?;
    let samples = Samples::read(&input.dir, &input.sortie, files.epoch)?;
    let timing = Timing::new(&files, input.sortie.row.armed_at_ms, &input.anchors);
    let camera = cameras(&input.cameras);
    let mut records: Vec<CaptureRecord> = photos
        .into_iter()
        .map(|photo| record(input, &files, &samples, &timing, &camera, photo))
        .collect();
    records.sort_by(|a, b| {
        let at = |record: &CaptureRecord| record.time.map(|time| time.utc_ns);
        match (at(a), at(b)) {
            (Some(x), Some(y)) => x.cmp(&y),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        }
        .then_with(|| a.image.name.as_bytes().cmp(b.image.name.as_bytes()))
    });
    number(&mut records, MAX_CAPTURES_BYTES)?;
    let calibrations = match &camera {
        Cameras::One(camera) if records.iter().any(|record| record.camera.is_some()) => {
            vec![calibration(camera)]
        }
        _ => Vec::new(),
    };
    Ok(CaptureSet {
        records,
        calibrations,
    })
}

/// Where the channels place one shutter of the log, as [`join`] places a photo's shutter.
#[derive(Debug, Clone)]
pub(crate) struct PlacedShutter {
    pub time: Option<CaptureTime>,
    pub position: Option<MeasuredPosition>,
    pub alt_rel_m: Option<f64>,
    pub attitude: Option<MeasuredAttitude>,
    /// The GNSS quality sample at or before the shutter, no older than [`GNSS_STALE_NS`].
    pub gnss: Option<serde_json::Map<String, serde_json::Value>>,
}

/// Every shutter of the log by its number, placed with the clock anchors and channels [`join`]
/// reads, and whether the sortie holds gimbal samples. Blocking; run it on a blocking thread.
pub(crate) fn place_shutters(
    input: &JoinInput,
) -> Result<(BTreeMap<u32, PlacedShutter>, bool), JoinError> {
    let files = SortieFiles::read(&input.dir, &input.sortie)?;
    let samples = Samples::read(&input.dir, &input.sortie, files.epoch)?;
    let timing = Timing::new(&files, input.sortie.row.armed_at_ms, &input.anchors);
    let placed = files
        .shutters
        .iter()
        .map(|(seq, stamp)| {
            let mut reasons = Reasons::default();
            let time = capture_time(&timing, Some(stamp), None, &mut reasons);
            let clock = clock_of(stamp);
            let pose = pose(&samples, clock, &mut reasons);
            let gnss = clock.and_then(|at| samples.gnss.latest(at, GNSS_STALE_NS).cloned());
            let shutter = PlacedShutter {
                time,
                position: pose.position,
                alt_rel_m: pose.alt_rel_m,
                attitude: pose.attitude,
                gnss,
            };
            (*seq, shutter)
        })
        .collect();
    Ok((placed, !samples.gimbal.is_empty()))
}

/// Numbers the records in their order, and refuses lines that would pass `captures.jsonl`'s
/// caps: [`MAX_CAPTURE_LINE_BYTES`] a line, `max_bytes` in all.
fn number(records: &mut [CaptureRecord], max_bytes: u64) -> Result<(), JoinError> {
    let mut total = 0u64;
    for (seq, record) in records.iter_mut().enumerate() {
        record.seq = u32::try_from(seq).map_err(|_| JoinError::TooLarge)?;
        let line = serde_json::to_vec(record)
            .map_err(|_| JoinError::TooLarge)?
            .len() as u64
            + 1;
        total = total.saturating_add(line);
        if line > MAX_CAPTURE_LINE_BYTES || total > max_bytes {
            return Err(JoinError::TooLarge);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scores_never_round_up() {
        for score in [0.0, 0.1, 0.3, 0.4, 0.75, 0.9, 1.0] {
            assert!(f64::from(score_f32(score)) <= score, "{score}");
        }
        assert_eq!(score_f32(1.0), 1.0);
        assert_eq!(score_f32(0.0), 0.0);
    }

    #[test]
    fn pitch_reads_down_from_the_camera_axis() {
        let pitch = |deg: f64| {
            let half = deg.to_radians() / 2.0;
            [half.cos(), 0.0, half.sin(), 0.0]
        };
        assert!((pitch_below_deg(pitch(-90.0)) - 90.0).abs() < 1e-9);
        assert!((pitch_below_deg(pitch(-30.0)) - 30.0).abs() < 1e-9);
        assert!(pitch_below_deg([1.0, 0.0, 0.0, 0.0]).abs() < 1e-12);
    }

    #[test]
    fn a_body_frame_gimbal_turns_with_the_vehicle() {
        let half = (-90f64).to_radians() / 2.0;
        let down = [half.cos(), 0.0, half.sin(), 0.0];
        let yaw = [(0.3f64).cos(), 0.0, 0.0, (0.3f64).sin()];
        assert!((pitch_below_deg(multiply(yaw, down)) - 90.0).abs() < 1e-9);
    }

    #[test]
    fn every_fix_type_maps() {
        let fixes: Vec<PositionFix> = [
            "no_gps",
            "no_fix",
            "2d",
            "3d",
            "dgps",
            "rtk_float",
            "rtk_fixed",
            "static",
            "ppp",
            "something_new",
        ]
        .into_iter()
        .map(fix_of)
        .collect();
        assert_eq!(
            fixes,
            [
                PositionFix::Unknown,
                PositionFix::Unknown,
                PositionFix::Degraded,
                PositionFix::Gnss3d,
                PositionFix::Dgps,
                PositionFix::RtkFloat,
                PositionFix::RtkFixed,
                PositionFix::Gnss3d,
                PositionFix::Dgps,
                PositionFix::Unknown,
            ]
        );
    }

    fn sample_record(name: &str) -> CaptureRecord {
        CaptureRecord {
            image: ImageRef {
                name: name.to_owned(),
                sha256: "0".repeat(64),
            },
            sortie: ManifestSortie {
                device_id: "dx-0123456789ABCDEF".to_owned(),
                sortie_id: "3-20261208T101500Z".to_owned(),
                generation: 1,
            },
            seq: 9,
            trigger: TriggerSource::ExifOnly,
            time: None,
            position: None,
            attitude: None,
            camera: None,
            exposure: Exposure {
                shutter_s: None,
                iso: None,
                aperture: None,
                focus_m: None,
            },
            motion: Motion {
                speed_mps: None,
                est_blur_px: None,
                distance_m: None,
                distance_basis: None,
            },
            profile: None,
            plan_point: None,
            confidence: CaptureConfidence {
                table: 1,
                pose: 0.0,
                time: 0.0,
                image: 0.0,
                overall: 0.0,
                reasons: Vec::new(),
            },
        }
    }

    #[test]
    fn output_over_the_file_cap_is_refused_whole() {
        let mut records = vec![sample_record("photos/a.jpg"), sample_record("photos/b.jpg")];
        let one = serde_json::to_vec(&records[0]).unwrap().len() as u64 + 1;
        assert!(number(&mut records, 2 * one).is_ok());
        assert_eq!(
            records.iter().map(|record| record.seq).collect::<Vec<_>>(),
            [0, 1]
        );
        assert!(matches!(
            number(&mut records, 2 * one - 1),
            Err(JoinError::TooLarge)
        ));
    }

    #[test]
    fn a_line_over_four_kib_is_refused() {
        let mut records = vec![sample_record(&format!("photos/{}.jpg", "x".repeat(5_000)))];
        assert!(matches!(
            number(&mut records, MAX_CAPTURES_BYTES),
            Err(JoinError::TooLarge)
        ));
    }

    /// Every key set, the longest path, every reason: the size the 128 MiB cap budgets 2 KiB for.
    #[test]
    fn a_full_record_fits_the_two_kib_the_file_cap_assumes() {
        use ConfidenceReason::*;
        let mut record = sample_record(&format!("photos/{}.jpg", "x".repeat(229)));
        let q = [0.123_456_789_012_345_6; 4];
        record.trigger = TriggerSource::CompanionLog {
            fc_seq: Some(u32::MAX),
        };
        record.time = Some(CaptureTime {
            utc_ns: i64::MAX,
            source: TimeSource::SystemTimeAnchor,
            sigma_ms: 123.456_79,
        });
        record.position = Some(MeasuredPosition {
            lat_deg: -37.123_456_789_012_34,
            lon_deg: -127.123_456_789_012_34,
            h_ellipsoid_m: -1_234.567_890_123_4,
            alt_amsl_m: -1_234.567_890_123_4,
            sigma_h_m: 0.123_456_7,
            sigma_v_m: 0.123_456_7,
            fix: PositionFix::RtkFloat,
        });
        record.attitude = Some(MeasuredAttitude {
            vehicle_q: q,
            gimbal: Some(GimbalQ {
                q,
                frame: GimbalFrame::Mixed,
            }),
            sigma_deg: 0.123_456_7,
        });
        record.camera = Some(CameraRef {
            part_id: "x".repeat(100),
            revision: u32::MAX,
            serial: None,
            calibration: format!("{}@{}", "x".repeat(100), u32::MAX),
        });
        record.exposure = Exposure {
            shutter_s: Some(0.000_123_456_789_012_3),
            iso: Some(u32::MAX),
            aperture: Some(5.678_901_234_567_8),
            focus_m: Some(123.456_789_012_345_6),
        };
        record.motion = Motion {
            speed_mps: Some(12.345_678_901_234_5),
            est_blur_px: Some(1.234_567_890_123_4),
            distance_m: Some(123.456_789_012_345_6),
            distance_basis: Some(DistanceBasis::AboveHome),
        };
        record.plan_point = Some(PlanPointRef {
            upload_id: Some(i64::MAX),
            mission_seq: u16::MAX,
        });
        record.confidence.reasons = vec![
            RtkFloat,
            NoRtk,
            PositionMissing,
            SigmaFromTable,
            PoseGap,
            AttitudeMissing,
            GimbalMissing,
            GeoidOutOfCoverage,
            TimeFromAnchor,
            TimeFromExif,
            TimeUnknown,
            SpeedUnknown,
            BlurHigh,
            BlurUnknown,
            HighIso,
            ExifUnreadable,
            CameraUnknown,
            CameraAmbiguous,
        ];
        let bytes = serde_json::to_vec(&record).unwrap().len();
        assert!(bytes < 2 * 1024, "{bytes} bytes");
    }
}
