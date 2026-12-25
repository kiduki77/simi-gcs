//! One vehicle's live telemetry on its FC boot clock, and the capture record of a shutter placed
//! in it the way the landed join places one: interpolated only between two samples at most
//! [`POSE_MAX_GAP_NS`] apart that bracket the shutter, scored with the same confidence table.

use std::collections::VecDeque;

use ops_api::{ClockAnchor, FixType};
use record_api::archive::{self, ManifestSortie};
use record_api::capture::{
    CalibrationBasis, CalibrationFile, CameraModel, CameraRef, CaptureConfidence, CaptureRecord,
    CaptureTime, ConfidenceReason, Exposure, GimbalFrame, GimbalQ, ImageRef, MeasuredAttitude,
    MeasuredPosition, Motion, PlanPointRef, PositionFix, ShutterKind, TimeSource, TriggerSource,
};
use world_api::reshoot::ReshootCamera;

use crate::capture_join::table::table;
use crate::capture_join::{
    EPOCH_JUMP_NS, GNSS_STALE_NS, POSE_MAX_GAP_NS, geoid_undulation_m, multiply, pitch_below_deg,
    score_f32,
};

/// Samples older than this behind the newest are dropped.
const RING_US: u64 = 30_000_000;
const POSE_MAX_GAP_US: u64 = POSE_MAX_GAP_NS / 1000;
const GNSS_STALE_US: u64 = GNSS_STALE_NS / 1000;
/// GIMBAL_DEVICE_FLAGS.
const YAW_LOCK: u16 = 16;
const YAW_IN_VEHICLE_FRAME: u16 = 32;
const YAW_IN_EARTH_FRAME: u16 = 64;
/// The anchors kept per vehicle; the newest win.
const MAX_ANCHORS: usize = 64;

#[derive(Debug, Clone, Copy)]
struct PositionSample {
    t_us: u64,
    lat: f64,
    lon: f64,
    amsl_m: f64,
    rel_m: f64,
    /// NED, m/s.
    velocity: [f64; 3],
}

#[derive(Debug, Clone, Copy)]
struct QSample {
    t_us: u64,
    q: [f64; 4],
    frame: GimbalFrame,
}

#[derive(Debug, Clone, Copy)]
struct GnssSample {
    /// The FC time of the newest position when it arrived.
    t_us: u64,
    fix: PositionFix,
    h_acc_m: Option<f64>,
    v_acc_m: Option<f64>,
    /// Sea level above the ellipsoid there, from `alt_ellipsoid` and the position at the time.
    undulation_m: Option<f64>,
}

/// What one vehicle's feed said lately.
#[derive(Debug, Default)]
pub(super) struct Telemetry {
    positions: VecDeque<PositionSample>,
    attitudes: VecDeque<QSample>,
    gimbals: VecDeque<QSample>,
    gnss: VecDeque<GnssSample>,
    anchors: VecDeque<ClockAnchor>,
    /// The newest FC boot time a frame carried.
    pub(super) feed_us: Option<u64>,
}

/// Keeps `ring` in FC time order. A vehicle heard on two links sends each sample twice, and the
/// slower link's copy lands after newer ones: a sample at most [`POSE_MAX_GAP_US`] behind the
/// newest goes in its place, and one at a time the ring holds is that same sample. A sample
/// further back is another FC boot, and the ring starts again.
fn push<T>(ring: &mut VecDeque<T>, sample: T, t: impl Fn(&T) -> u64) {
    let at = t(&sample);
    if let Some(last) = ring.back().map(&t)
        && last >= at
    {
        if last - at > POSE_MAX_GAP_US {
            ring.clear();
        } else {
            let place = ring.partition_point(|s| t(s) < at);
            if ring.get(place).is_none_or(|s| t(s) != at) {
                ring.insert(place, sample);
            }
            return;
        }
    }
    ring.push_back(sample);
    while ring.front().is_some_and(|first| t(first) + RING_US < at) {
        ring.pop_front();
    }
}

/// `[w, x, y, z]`, body to NED, of roll, pitch and yaw (ZYX), radians.
pub(super) fn euler_q(roll: f64, pitch: f64, yaw: f64) -> [f64; 4] {
    let (cr, sr) = ((roll / 2.0).cos(), (roll / 2.0).sin());
    let (cp, sp) = ((pitch / 2.0).cos(), (pitch / 2.0).sin());
    let (cy, sy) = ((yaw / 2.0).cos(), (yaw / 2.0).sin());
    [
        cr * cp * cy + sr * sp * sy,
        sr * cp * cy - cr * sp * sy,
        cr * sp * cy + sr * cp * sy,
        cr * cp * sy - sr * sp * cy,
    ]
}

/// `[w, x, y, z]` of a camera turned `yaw_deg` from the nose, then pitched `pitch_deg`.
pub(super) fn gimbal_q(pitch_deg: f64, yaw_deg: f64) -> [f64; 4] {
    let (p, y) = (pitch_deg.to_radians() / 2.0, yaw_deg.to_radians() / 2.0);
    [
        p.cos() * y.cos(),
        -p.sin() * y.sin(),
        p.sin() * y.cos(),
        p.cos() * y.sin(),
    ]
}

fn normalized(q: [f64; 4]) -> Option<[f64; 4]> {
    let n = q.iter().map(|v| v * v).sum::<f64>().sqrt();
    (n.is_finite() && n > 1e-6).then(|| q.map(|v| v / n))
}

fn slerp(a: [f64; 4], b: [f64; 4], k: f64) -> [f64; 4] {
    let mut dot: f64 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let b = if dot < 0.0 {
        dot = -dot;
        b.map(|v| -v)
    } else {
        b
    };
    if dot > 0.9995 {
        let q = [0, 1, 2, 3].map(|i| a[i] + (b[i] - a[i]) * k);
        return normalized(q).unwrap_or(a);
    }
    let theta = dot.clamp(-1.0, 1.0).acos();
    let (wa, wb) = (
        ((1.0 - k) * theta).sin() / theta.sin(),
        (k * theta).sin() / theta.sin(),
    );
    [0, 1, 2, 3].map(|i| a[i] * wa + b[i] * wb)
}

fn position_fix(fix: FixType) -> PositionFix {
    match fix {
        FixType::RtkFixed => PositionFix::RtkFixed,
        FixType::RtkFloat => PositionFix::RtkFloat,
        FixType::Dgps | FixType::Ppp => PositionFix::Dgps,
        FixType::Fix3d | FixType::Static => PositionFix::Gnss3d,
        FixType::Fix2d => PositionFix::Degraded,
        FixType::NoGps | FixType::NoFix | FixType::Other(_) => PositionFix::Unknown,
    }
}

/// The frame a GIMBAL_DEVICE_ATTITUDE_STATUS quaternion is in, by its flags.
fn gimbal_frame(flags: u16) -> GimbalFrame {
    if flags & YAW_IN_EARTH_FRAME != 0 {
        GimbalFrame::Earth
    } else if flags & YAW_IN_VEHICLE_FRAME != 0 || flags & YAW_LOCK == 0 {
        GimbalFrame::Mixed
    } else {
        GimbalFrame::Earth
    }
}

/// Two samples either side of `t`, at most [`POSE_MAX_GAP_US`] apart, and where `t` falls.
enum Bracket<T> {
    At(T, T, f64),
    Gap,
    None,
}

fn bracket<T: Copy>(ring: &VecDeque<T>, t_us: u64, t: impl Fn(&T) -> u64) -> Bracket<T> {
    let after = ring.partition_point(|s| t(s) <= t_us);
    if after == 0 {
        return Bracket::None;
    }
    let before = ring[after - 1];
    if t(&before) == t_us {
        return Bracket::At(before, before, 0.0);
    }
    let Some(next) = ring.get(after).copied() else {
        return Bracket::None;
    };
    let span = t(&next) - t(&before);
    if span > POSE_MAX_GAP_US {
        return Bracket::Gap;
    }
    let k = (t_us - t(&before)) as f64 / span as f64;
    Bracket::At(before, next, k)
}

impl<T> Bracket<T> {
    fn ends(&self, t: impl Fn(&T) -> u64) -> Option<(u64, u64)> {
        match self {
            Bracket::At(a, b, _) => Some((t(a), t(b))),
            _ => None,
        }
    }
}

impl Telemetry {
    fn saw(&mut self, t_us: u64) {
        self.feed_us = Some(self.feed_us.map_or(t_us, |feed| feed.max(t_us)));
    }

    pub(super) fn position(
        &mut self,
        time_boot_ms: u32,
        lat_e7: i32,
        lon_e7: i32,
        alt_mm: i32,
        relative_alt_mm: i32,
        velocity_cm_s: [i16; 3],
    ) {
        let t_us = u64::from(time_boot_ms) * 1000;
        self.saw(t_us);
        let sample = PositionSample {
            t_us,
            lat: f64::from(lat_e7) / 1e7,
            lon: f64::from(lon_e7) / 1e7,
            amsl_m: f64::from(alt_mm) / 1000.0,
            rel_m: f64::from(relative_alt_mm) / 1000.0,
            velocity: velocity_cm_s.map(|v| f64::from(v) / 100.0),
        };
        push(&mut self.positions, sample, |s| s.t_us);
    }

    pub(super) fn attitude(&mut self, time_boot_ms: u32, roll: f32, pitch: f32, yaw: f32) {
        let t_us = u64::from(time_boot_ms) * 1000;
        self.saw(t_us);
        let q = euler_q(f64::from(roll), f64::from(pitch), f64::from(yaw));
        let sample = QSample {
            t_us,
            q,
            frame: GimbalFrame::Body,
        };
        push(&mut self.attitudes, sample, |s| s.t_us);
    }

    pub(super) fn gimbal(&mut self, time_boot_ms: u32, q: [f32; 4], flags: u16) {
        let t_us = u64::from(time_boot_ms) * 1000;
        self.saw(t_us);
        let Some(q) = normalized(q.map(f64::from)) else {
            return;
        };
        let sample = QSample {
            t_us,
            q,
            frame: gimbal_frame(flags),
        };
        push(&mut self.gimbals, sample, |s| s.t_us);
    }

    pub(super) fn gnss(
        &mut self,
        fix: FixType,
        alt_ellipsoid_mm: Option<i32>,
        h_acc_mm: Option<u32>,
        v_acc_mm: Option<u32>,
    ) {
        let Some(newest) = self.positions.back().copied() else {
            return;
        };
        let metres = |mm: Option<u32>| {
            mm.map(|mm| f64::from(mm) / 1000.0)
                .filter(|m| m.is_finite() && *m > 0.0)
        };
        let sample = GnssSample {
            t_us: newest.t_us,
            fix: position_fix(fix),
            h_acc_m: metres(h_acc_mm),
            v_acc_m: metres(v_acc_mm),
            undulation_m: alt_ellipsoid_mm.map(|mm| f64::from(mm) / 1000.0 - newest.amsl_m),
        };
        push(&mut self.gnss, sample, |s| s.t_us);
    }

    /// A TIMESYNC anchor. One whose boot epoch (UTC minus FC time) jumps from the newest kept
    /// one's is another boot: the kept ones go.
    pub(super) fn anchor(&mut self, anchor: ClockAnchor) {
        let epoch = |a: &ClockAnchor| i128::from(a.utc_ns) - i128::from(a.fc_boot_ns);
        if self.anchors.back().is_some_and(|last| {
            (epoch(last) - epoch(&anchor)).unsigned_abs() > EPOCH_JUMP_NS.unsigned_abs().into()
        }) {
            self.anchors.clear();
        }
        self.anchors.push_back(anchor);
        while self.anchors.len() > MAX_ANCHORS {
            self.anchors.pop_front();
        }
    }

    pub(super) fn forget_anchors(&mut self) {
        self.anchors.clear();
    }

    /// The camera's pitch, degrees below the horizon negative, from the newest gimbal status at
    /// most [`POSE_MAX_GAP_US`] old.
    pub(super) fn measured_pitch_deg(&self) -> Option<f64> {
        let gimbal = self.gimbals.back()?;
        let feed = self.feed_us?;
        if gimbal.t_us + POSE_MAX_GAP_US < feed {
            return None;
        }
        let earth = match gimbal.frame {
            GimbalFrame::Body => multiply(self.attitudes.back()?.q, gimbal.q),
            GimbalFrame::Earth | GimbalFrame::Mixed => gimbal.q,
        };
        Some(-pitch_below_deg(earth))
    }
}

/// A shutter the analyser heard, as it stood when it arrived.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Shutter {
    pub fc_seq: u32,
    pub t_us: u64,
    /// MISSION_CURRENT when it arrived.
    pub mission_seq: Option<u16>,
    /// The last DO_MOUNT_CONTROL before that item: pitch and yaw, degrees.
    pub commanded: Option<(f64, f64)>,
}

/// What every record of a flight shares.
pub(super) struct RecordContext<'a> {
    pub sortie: &'a ManifestSortie,
    pub camera: &'a CameraRef,
    pub upload_id: Option<i64>,
    /// FC time windows the feed lost frames in.
    pub lags: &'a [(u64, u64)],
}

/// The one calibration of the manifest camera: nominal pinhole, principal point at the centre,
/// no distortion.
pub(super) fn calibration(camera: &ReshootCamera, name: &CameraRef) -> CalibrationFile {
    let (width, height) = (
        f64::from(camera.image_width_px),
        f64::from(camera.image_height_px),
    );
    CalibrationFile {
        name: name.calibration.clone(),
        part_id: name.part_id.clone(),
        revision: name.revision,
        basis: CalibrationBasis::CatalogNominal,
        model: CameraModel::Pinhole,
        image_width_px: camera.image_width_px,
        image_height_px: camera.image_height_px,
        fx_px: camera.focal_length_mm / camera.sensor_width_mm * width,
        fy_px: camera.focal_length_mm / camera.sensor_height_mm * height,
        cx_px: width / 2.0,
        cy_px: height / 2.0,
        k: [0.0; 3],
        p: [0.0; 2],
        // The manifest does not say; rolling is the weakest assumption.
        shutter: ShutterKind::Rolling,
    }
}

/// The manifest camera as records name it: `<label>@0`.
pub(super) fn camera_ref(camera: &ReshootCamera) -> CameraRef {
    CameraRef {
        part_id: camera.label.clone(),
        revision: 0,
        serial: None,
        calibration: archive::calibration_name(&camera.label, 0),
    }
}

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

impl Telemetry {
    /// Whether the samples either side of `t_us` span a window the feed lost frames in.
    fn straddles(ends: Option<(u64, u64)>, lags: &[(u64, u64)]) -> bool {
        ends.is_some_and(|(before, after)| {
            lags.iter()
                .any(|&(start, end)| before <= start && after >= end)
        })
    }

    fn time(&self, t_us: u64, reasons: &mut Reasons) -> Option<CaptureTime> {
        let t = &table().time;
        let ms = |ns: u64| ns as f64 / 1e6;
        let fc_ns = t_us * 1000;
        let (anchor, sigma) = self
            .anchors
            .iter()
            .map(|anchor| {
                let drift = t.drift_ppm * 1e-6 * ms(anchor.fc_boot_ns.abs_diff(fc_ns));
                (anchor, ms(anchor.sigma_ns) + drift)
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))?;
        let since = i128::from(fc_ns) - i128::from(anchor.fc_boot_ns);
        let utc_ns = i64::try_from(i128::from(anchor.utc_ns) + since).ok()?;
        reasons.add(ConfidenceReason::TimeFromAnchor);
        reasons.add(ConfidenceReason::SigmaFromTable);
        Some(CaptureTime {
            utc_ns,
            source: TimeSource::SystemTimeAnchor,
            sigma_ms: (sigma + t.unknown_stamp_sigma_ms) as f32,
        })
    }

    /// The record of `shutter`, numbered `seq`. Blocking-free; the telemetry must already hold
    /// the samples after it.
    pub(super) fn record(
        &self,
        seq: u32,
        shutter: &Shutter,
        context: &RecordContext<'_>,
    ) -> CaptureRecord {
        let (p, t, i) = (&table().pose, &table().time, &table().image);
        let mut reasons = Reasons::default();
        let at = shutter.t_us;
        let time = self.time(at, &mut reasons);

        let positions = bracket(&self.positions, at, |s| s.t_us);
        let lagged = Self::straddles(positions.ends(|s| s.t_us), context.lags);
        let place = match (&positions, lagged) {
            (Bracket::At(a, b, k), false) => {
                let lerp = |x: f64, y: f64| x + (y - x) * k;
                Some(PositionSample {
                    t_us: at,
                    lat: lerp(a.lat, b.lat),
                    lon: lerp(a.lon, b.lon),
                    amsl_m: lerp(a.amsl_m, b.amsl_m),
                    rel_m: lerp(a.rel_m, b.rel_m),
                    velocity: [0, 1, 2].map(|n| lerp(a.velocity[n], b.velocity[n])),
                })
            }
            (Bracket::None, false) => {
                reasons.add(ConfidenceReason::PositionMissing);
                None
            }
            _ => {
                reasons.add(ConfidenceReason::PoseGap);
                None
            }
        };
        let position = place.and_then(|place| {
            let gnss = self
                .gnss
                .iter()
                .rev()
                .find(|g| g.t_us <= at)
                .filter(|g| g.t_us + GNSS_STALE_US >= at);
            let (fix, h_acc, v_acc, undulation) = gnss
                .map_or((PositionFix::Unknown, None, None, None), |g| {
                    (g.fix, g.h_acc_m, g.v_acc_m, g.undulation_m)
                });
            let (h_acc, v_acc) = if fix == PositionFix::Unknown {
                (None, None)
            } else {
                (h_acc, v_acc)
            };
            if h_acc.is_none() || v_acc.is_none() {
                reasons.add(ConfidenceReason::SigmaFromTable);
            }
            let (n, geoid_sigma) = match undulation {
                Some(n) => (n, 0.0),
                None => match geoid_undulation_m(place.lat, place.lon) {
                    Some(n) => (n, p.geoid_sigma_v_m),
                    None => {
                        reasons.add(ConfidenceReason::GeoidOutOfCoverage);
                        return None;
                    }
                },
            };
            Some(MeasuredPosition {
                lat_deg: place.lat,
                lon_deg: place.lon,
                h_ellipsoid_m: place.amsl_m + n,
                alt_amsl_m: place.amsl_m,
                sigma_h_m: h_acc.unwrap_or_else(|| p.table_sigma_h_m.get(fix)) as f32,
                sigma_v_m: (v_acc.unwrap_or_else(|| p.table_sigma_v_m.get(fix)) + geoid_sigma)
                    as f32,
                fix,
            })
        });

        let vehicle_q = match bracket(&self.attitudes, at, |s| s.t_us) {
            Bracket::At(a, b, k) => Some(slerp(a.q, b.q, k)),
            Bracket::Gap => {
                reasons.add(ConfidenceReason::PoseGap);
                None
            }
            Bracket::None => {
                reasons.add(ConfidenceReason::AttitudeMissing);
                None
            }
        };
        let measured = match bracket(&self.gimbals, at, |s| s.t_us) {
            Bracket::At(a, b, k) => Some(GimbalQ {
                q: slerp(a.q, b.q, k),
                frame: a.frame,
            }),
            _ => self
                .gimbals
                .iter()
                .rev()
                .find(|g| g.t_us <= at && g.t_us + POSE_MAX_GAP_US >= at)
                .map(|g| GimbalQ {
                    q: g.q,
                    frame: g.frame,
                }),
        };
        if measured.is_none() {
            reasons.add(ConfidenceReason::GimbalMissing);
        }
        let gimbal = measured.or_else(|| {
            shutter.commanded.map(|(pitch, yaw)| GimbalQ {
                q: gimbal_q(pitch, yaw),
                frame: GimbalFrame::Mixed,
            })
        });
        let attitude = vehicle_q.map(|vehicle_q| MeasuredAttitude {
            vehicle_q,
            gimbal,
            sigma_deg: p.attitude_sigma_deg as f32,
        });
        let speed_mps = place.map(|place| {
            let [n, e, d] = place.velocity;
            (n * n + e * e + d * d).sqrt()
        });

        let pose_score = match &position {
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
                if attitude.is_none() {
                    score = score.min(p.attitude_missing_cap);
                }
                if measured.is_none() {
                    score = score.min(p.gimbal_missing_cap);
                }
                score
            }
        };
        let speed = speed_mps.unwrap_or_else(|| {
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
        reasons.add(ConfidenceReason::BlurUnknown);
        let image_score = i.blur_unknown_cap;
        let (pose_score, time_score, image_score) = (
            score_f32(pose_score),
            score_f32(time_score),
            score_f32(image_score),
        );

        CaptureRecord {
            image: ImageRef {
                name: format!("shutter/{:010}", shutter.fc_seq),
                sha256: String::new(),
            },
            sortie: context.sortie.clone(),
            seq,
            trigger: TriggerSource::CameraFeedback {
                fc_seq: shutter.fc_seq,
            },
            time,
            position,
            attitude,
            camera: Some(context.camera.clone()),
            exposure: Exposure {
                shutter_s: None,
                iso: None,
                aperture: None,
                focus_m: None,
            },
            motion: Motion {
                speed_mps,
                est_blur_px: None,
                distance_m: None,
                distance_basis: None,
            },
            profile: None,
            plan_point: shutter.mission_seq.map(|mission_seq| PlanPointRef {
                upload_id: context.upload_id,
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
}
