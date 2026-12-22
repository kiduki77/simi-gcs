//! Each photo's ground quad (home plane) and whether it is usable, and which line photos the
//! regulation metrics exclude.
//!
//! A photo is excluded only on a certain measure (the whole range past the limit). A metric that
//! leans one way over a whole sortie or line is systematic and excludes nothing. A photo of unknown
//! pose is not excluded: it paints its surroundings cannot-judge instead.
//!
//! The old engine's photo quality step (blur, sharpness, brightness) and the exclusion of photos
//! the quick 3D reconstruction did not register are not here: Simi has neither input yet.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::geometry::{
    CameraAxes, CaptureCamera, LocalMetricFrame, PlanLine, PlanLines, Region, Xy, camera_axes,
    footprint_offsets, py_hypot,
};
use super::ground_photos::{FootprintGround, PhotoKey};
use super::ground_surface::median;
use super::material::{GnssFix, PathSample, Shutter, SortieMaterial};
use super::thresholds::{
    LARGE_PHOTO_SCALE, LARGE_SCALE_ALTITUDE_LIMIT_PCT, LINE_SYSTEMATIC_MIN_PHOTOS,
    RTK_UNFIXED_MAX_SHARE, SYSTEMATIC_EXCLUDED_SHARE, SYSTEMATIC_SAME_SIGN_SHARE, rule_of,
};
use super::vocabulary::{CameraPointing, Georeferencing, GnssFixType, Metric, PhotoIssueReason};

/// Shutters below this height are ground tests before take-off or after landing: out of the
/// judgment and the area.
pub const MIN_SHUTTER_ALT_M: f64 = 2.0;
/// How far in time a photo of unknown pose may be from a path sample to take its place.
pub const PATH_MATCH_S: f64 = 1.0;
/// A photo whose travel differs from its line by more than this was taken in a turn: out of the
/// line metrics, still an observation.
pub const TURN_DEG: f64 = 30.0;
/// The heading at a shutter comes from the path samples this close before and after it, when the
/// vehicle moved more than `HEADING_MIN_M` between them.
const HEADING_WINDOW_S: f64 = 1.5;
const HEADING_GAP_S: f64 = 0.3;
const HEADING_MIN_M: f64 = 1.0;

/// The regulation metrics of a line photo, in the old engine's order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PhotoMetric {
    AltitudeDeviation,
    AdjacentScaleDiff,
    CameraTilt,
    DriftAngle,
}

impl PhotoMetric {
    pub const ALL: [PhotoMetric; 4] = [
        Self::AltitudeDeviation,
        Self::AdjacentScaleDiff,
        Self::CameraTilt,
        Self::DriftAngle,
    ];

    pub fn metric(self) -> Metric {
        match self {
            Self::AltitudeDeviation => Metric::AltitudeDeviation,
            Self::AdjacentScaleDiff => Metric::AdjacentScaleDiff,
            Self::CameraTilt => Metric::CameraTilt,
            Self::DriftAngle => Metric::DriftAngle,
        }
    }

    pub fn issue(self) -> PhotoIssueReason {
        match self {
            Self::AltitudeDeviation => PhotoIssueReason::AltitudeDeviation,
            Self::AdjacentScaleDiff => PhotoIssueReason::AdjacentScaleDiff,
            Self::CameraTilt => PhotoIssueReason::CameraTilt,
            Self::DriftAngle => PhotoIssueReason::DriftAngle,
        }
    }

    /// Only the altitude deviation's sign means something: a tilt is an angle between axes, and a
    /// drift or scale difference leaning one way says nothing about a wrong reference.
    fn signed(self) -> bool {
        self == Self::AltitudeDeviation
    }
}

/// One value per [`PhotoMetric`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PerMetric<T>(pub [T; 4]);

impl<T> PerMetric<T> {
    pub fn get(&self, metric: PhotoMetric) -> &T {
        &self.0[metric as usize]
    }

    pub fn get_mut(&mut self, metric: PhotoMetric) -> &mut T {
        &mut self.0[metric as usize]
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct JudgedPhoto {
    pub number: u32,
    pub at_us: i64,
    pub issue: Option<PhotoIssueReason>,
    /// The issue's raw value (the metric's unit, % or °).
    pub value: Option<f64>,
    pub excluded: bool,
    pub alt_rel_m: Option<f64>,
    /// Frame metres. Only a usable photo becomes an observation.
    pub footprint: Option<[Xy; 4]>,
    /// The point under the camera; from the path when the pose is unknown.
    pub nadir: Option<Xy>,
    pub gnss: Option<GnssFix>,
    /// `companion_cmd` is the command time, not the exposure.
    pub time_method: Option<String>,
    /// The camera's look below horizontal from the gimbal channel (straight down is -90). `None`
    /// when the sortie measured no gimbal.
    pub gimbal_pitch_deg: Option<f64>,
    /// Past the limit for certain but kept, because the whole sortie leans that way.
    pub held: bool,
}

impl JudgedPhoto {
    pub fn usable(&self) -> bool {
        self.footprint.is_some() && !self.excluded
    }
}

/// A signed deviation and the half width of its uncertainty, in the metric's unit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Deviation {
    pub signed: f64,
    pub margin: f64,
}

impl Deviation {
    pub fn size(self) -> f64 {
        self.signed.abs()
    }

    pub fn lower(self) -> f64 {
        (self.signed.abs() - self.margin).max(0.0)
    }

    pub fn upper(self) -> f64 {
        self.signed.abs() + self.margin
    }
}

/// A photo attached to a plan line. H is above the mean ground under the photo, or above the home
/// plane without terrain.
#[derive(Debug, Clone, PartialEq)]
pub struct PhotoReading {
    pub sortie: usize,
    pub number: u32,
    /// Index into [`PlanLines::lines`].
    pub line: usize,
    pub x: f64,
    pub y: f64,
    pub height_m: f64,
    pub sigma_h_m: f64,
    pub h_acc_m: f64,
    pub sigma_att_deg: f64,
    /// Measured over terrain, with an interpolated pose and no nadir assumption. Only then is a
    /// photo whose range is past the limit excluded.
    pub certain: bool,
    pub deviations: PerMetric<Option<Deviation>>,
}

/// One metric of one line photo past the limit, or with its range across the limit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PhotoFlag {
    pub sortie: usize,
    pub number: u32,
    pub line: usize,
    pub metric: PhotoMetric,
    pub value: f64,
    pub limit: f64,
    pub excluded: bool,
    /// The value itself is past the limit. A range that only crosses it is not a photo issue.
    pub violates: bool,
    /// Not systematic, so the cells the photo saw are painted warn.
    pub painted: bool,
    /// Past the limit for certain but kept, because the whole sortie leans that way.
    pub held: bool,
}

/// A metric that most photos of a line miss the same way: the line band is painted warn and none
/// of its photos is excluded.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LineSkew {
    pub line: usize,
    pub metric: PhotoMetric,
    pub value: f64,
    pub limit: f64,
}

/// A metric that leans one way over a whole sortie, so no photo was excluded
/// (`altitude_frame_inconsistent`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Systematic {
    pub metric: PhotoMetric,
    /// Some photo would have been excluded without the lean: the whole sortie cannot be judged.
    /// Otherwise the lean is within the limit and the whole sortie is a warning.
    pub blocks: bool,
    /// The median deviation size, and the limit.
    pub value: f64,
    pub limit: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PhotoRulings {
    pub flags: Vec<PhotoFlag>,
    /// A resumed group is ruled per sortie and merged per metric: it blocks when any sortie would
    /// have excluded a photo.
    pub systematic: Vec<Systematic>,
    pub skewed: Vec<LineSkew>,
}

impl PhotoRulings {
    pub fn excluded(&self) -> BTreeSet<PhotoKey> {
        self.flags
            .iter()
            .filter(|f| f.excluded)
            .map(|f| (f.sortie, f.number))
            .collect()
    }

    pub fn held(&self) -> BTreeSet<PhotoKey> {
        self.flags
            .iter()
            .filter(|f| f.held)
            .map(|f| (f.sortie, f.number))
            .collect()
    }
}

/// Why GCP-free RTK work cannot use the photo positions as its reference (the whole sortie cannot
/// be judged).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtkBlock {
    NoRtkFix,
    RtkPartialFix,
}

/// Each photo's ground quad. Only a photo looking past the horizon drops out here; the tilt and
/// altitude rules are [`rule_photos`]'s.
pub fn judge_photos(
    shutters: &[Shutter],
    camera: Option<&CaptureCamera>,
    pointing: CameraPointing,
    frame: &LocalMetricFrame,
    path: &[PathSample],
) -> Vec<JudgedPhoto> {
    shutters
        .iter()
        .map(|shutter| {
            let base = JudgedPhoto {
                number: shutter.number,
                at_us: shutter.at_us,
                issue: None,
                value: None,
                excluded: false,
                alt_rel_m: None,
                footprint: None,
                nadir: None,
                gnss: shutter.gnss,
                time_method: shutter.time_method.clone(),
                gimbal_pitch_deg: None,
                held: false,
            };
            let axes = shutter
                .pose
                .and_then(|pose| camera_axes(&pose.camera(), pointing));
            let (Some(pose), Some(axes)) = (shutter.pose, axes) else {
                return JudgedPhoto {
                    issue: Some(PhotoIssueReason::PoseUnknown),
                    nadir: match shutter.pose {
                        Some(pose) => Some(frame.xy(pose.lat, pose.lon)),
                        None => path_position(shutter.at_us, path, frame),
                    },
                    ..base
                };
            };
            let nadir = frame.xy(pose.lat, pose.lon);
            let pitch =
                (pointing == CameraPointing::MeasuredGimbal).then(|| gimbal_pitch_deg(&axes));
            let base = JudgedPhoto {
                alt_rel_m: Some(pose.alt_rel_m),
                nadir: Some(nadir),
                gimbal_pitch_deg: pitch,
                ..base
            };
            if pose.alt_rel_m < MIN_SHUTTER_ALT_M {
                return base;
            }
            let footprint = camera
                .and_then(|camera| footprint_offsets(&axes, camera, pose.alt_rel_m))
                .map(|offsets| offsets.map(|[east, north]| [nadir[0] + east, nadir[1] + north]));
            let horizon = camera.is_some() && footprint.is_none();
            JudgedPhoto {
                issue: horizon.then_some(PhotoIssueReason::Horizon),
                excluded: horizon,
                footprint,
                ..base
            }
        })
        .collect()
}

/// How far below horizontal the camera looks; straight down is -90.
fn gimbal_pitch_deg(axes: &CameraAxes) -> f64 {
    py_round(-axes.boresight[2].clamp(-1.0, 1.0).asin().to_degrees(), 1)
}

/// The inputs of [`read_photos`] that are per sortie of the group.
#[derive(Debug, Clone, Copy)]
pub struct SortieReading<'a> {
    pub material: &'a SortieMaterial,
    pub photos: &'a [JudgedPhoto],
    pub pointing: CameraPointing,
    /// The plan unit the sortie flies.
    pub unit: usize,
    pub sigma_deg: f64,
    /// The pose sigma is the 1° of an interpolated gimbal or a body-fixed camera.
    pub pose_measured: bool,
}

/// Per line photo the altitude deviation, the scale difference to the previous photo, the tilt
/// from the plan and the drift from the line. Without `grounds` heights stand on the home plane.
/// A photo attaches only to a line of its own sortie's plan unit.
pub fn read_photos(
    sorties: &[SortieReading],
    lines: &PlanLines,
    frame: &LocalMetricFrame,
    grounds: Option<&BTreeMap<PhotoKey, FootprintGround>>,
    yaw_unknown: bool,
) -> Vec<PhotoReading> {
    let mut first: Vec<(PhotoReading, Option<f64>)> = Vec::new();
    for (sortie, s) in sorties.iter().enumerate() {
        let Some(shutters) = &s.material.shutters else {
            continue;
        };
        let track = track(&s.material.path, frame);
        for (shutter, photo) in shutters.iter().zip(s.photos) {
            let Some(pose) = shutter.pose else {
                continue;
            };
            let (Some(axes), Some(_), Some(nadir)) = (
                camera_axes(&pose.camera(), s.pointing),
                photo.footprint,
                photo.nadir,
            ) else {
                continue;
            };
            let Some(index) = attached_line(
                lines,
                s.unit,
                nadir,
                &headings(&track, shutter.at_us, nadir),
            ) else {
                continue;
            };
            let line = &lines.lines[index];
            let ground = grounds.and_then(|g| g.get(&(sortie, photo.number)));
            let base = ground.map_or(0.0, |g| g.arm_m - g.mean_m);
            let height = base + pose.alt_rel_m;
            let planned = base + line.altitude_at(line.along(nadir));
            let sigma_h = ground.map_or(0.0, |g| g.sigma_h_m);
            let interpolated = s.pointing != CameraPointing::MeasuredGimbal
                || pose.gimbal.is_some_and(|g| g.rate_rad_s.is_some());
            let mut deviations = PerMetric::<Option<Deviation>>::default();
            if planned > 1.0 {
                let signed = 100.0 * (height - planned) / planned;
                // Flown and planned altitudes share the arm reference, so the ground error cancels
                // in the numerator and stays only in the denominator.
                *deviations.get_mut(PhotoMetric::AltitudeDeviation) = Some(Deviation {
                    signed,
                    margin: signed.abs() * sigma_h / planned,
                });
            }
            if s.pointing != CameraPointing::AssumedNadir {
                *deviations.get_mut(PhotoMetric::CameraTilt) = Some(Deviation {
                    signed: tilt_from_plan(
                        &axes,
                        line,
                        lines.unit_of(line).off_nadir_deg,
                        yaw_unknown,
                    ),
                    margin: s.sigma_deg,
                });
            }
            // The bearing of the image's up. No drift without a trusted yaw or with a nadir guess.
            let up_azimuth = (s.pointing != CameraPointing::AssumedNadir
                && !yaw_unknown
                && py_hypot(&[axes.up[0], axes.up[1]]) > 0.1)
                .then(|| axes.up[1].atan2(axes.up[0]).to_degrees());
            let h_acc = shutter.gnss.and_then(|g| g.h_acc_m).unwrap_or(0.0);
            let certain = ground.is_some_and(|g| g.known)
                && s.pointing != CameraPointing::AssumedNadir
                && s.pose_measured
                && interpolated;
            let reading = PhotoReading {
                sortie,
                number: photo.number,
                line: index,
                x: nadir[0],
                y: nadir[1],
                height_m: height,
                sigma_h_m: sigma_h,
                h_acc_m: h_acc,
                sigma_att_deg: s.sigma_deg,
                certain,
                deviations,
            };
            first.push((reading, up_azimuth));
        }
    }
    with_line_metrics(&first)
}

/// The limit past which each metric excludes a photo. The altitude deviation allows 10 % when the
/// photo scale f/H is 1:5,000 or larger (5 % without a focal length).
pub fn photo_limits(camera: &CaptureCamera, plan_altitude_m: f64) -> PerMetric<f64> {
    let mut limits = PerMetric(PhotoMetric::ALL.map(|metric| {
        rule_of(metric.metric())
            .and_then(|rule| rule.exclude_line)
            .unwrap_or_else(|| panic!("{metric:?} has an exclude line"))
            .value
    }));
    if let Some(focal) = camera.focal_length_mm
        && plan_altitude_m > 0.0
        && focal / 1000.0 / plan_altitude_m >= LARGE_PHOTO_SCALE
    {
        *limits.get_mut(PhotoMetric::AltitudeDeviation) = LARGE_SCALE_ALTITUDE_LIMIT_PCT;
    }
    limits
}

/// Per sortie and metric, the systematic checks (line, then sortie) and then the exclusions. A
/// resumed sortie has its own pad and barometer reference, so the group is not ruled as one.
/// `limits` holds each sortie's limits from its own plan altitude and camera. With `exclude_held`
/// a photo past the limit for certain is excluded even in a systematic sortie: that is how a
/// reinspection flight is checked against the original reshoot cells.
pub fn rule_photos(
    readings: &[PhotoReading],
    limits: &[PerMetric<f64>],
    exclude_held: bool,
) -> PhotoRulings {
    let mut by_sortie: BTreeMap<usize, Vec<&PhotoReading>> = BTreeMap::new();
    for r in readings {
        by_sortie.entry(r.sortie).or_default().push(r);
    }
    let mut rulings = PhotoRulings::default();
    for metric in PhotoMetric::ALL {
        let mut merged: Option<Systematic> = None;
        for (&sortie, members) in &by_sortie {
            let measured: Vec<(&PhotoReading, Deviation)> = members
                .iter()
                .filter_map(|r| r.deviations.get(metric).map(|d| (*r, d)))
                .collect();
            if measured.is_empty() {
                continue;
            }
            let (flags, skews, whole) =
                rule_sortie(metric, &measured, *limits[sortie].get(metric), exclude_held);
            rulings.flags.extend(flags);
            rulings.skewed.extend(skews);
            if let Some(whole) = whole {
                merged = Some(match merged {
                    None => whole,
                    Some(prior) => {
                        // With different limits keep the value and limit that went further past.
                        let worse = if whole.value / whole.limit > prior.value / prior.limit {
                            whole
                        } else {
                            prior
                        };
                        Systematic {
                            blocks: prior.blocks || whole.blocks,
                            ..worse
                        }
                    }
                });
            }
        }
        rulings.systematic.extend(merged);
    }
    rulings
}

/// One sortie and one metric. Systematic lines (signed metric, 3 photos or more) go first, and
/// their photos do not count toward the sortie's would-be exclusions.
fn rule_sortie(
    metric: PhotoMetric,
    measured: &[(&PhotoReading, Deviation)],
    limit: f64,
    exclude_held: bool,
) -> (Vec<PhotoFlag>, Vec<LineSkew>, Option<Systematic>) {
    let mut by_line: BTreeMap<usize, Vec<(&PhotoReading, Deviation)>> = BTreeMap::new();
    for &(r, d) in measured {
        by_line.entry(r.line).or_default().push((r, d));
    }
    let skewed_lines: BTreeSet<usize> = by_line
        .iter()
        .filter(|(_, members)| {
            metric.signed()
                && members.len() >= LINE_SYSTEMATIC_MIN_PHOTOS
                && one_sided(
                    &members.iter().map(|(_, d)| d.signed).collect::<Vec<_>>(),
                    limit,
                )
        })
        .map(|(&line, _)| line)
        .collect();
    let removable: Vec<&PhotoReading> = measured
        .iter()
        .filter(|(r, d)| r.certain && d.lower() > limit)
        .map(|(r, _)| *r)
        .collect();
    let free = removable
        .iter()
        .filter(|r| !skewed_lines.contains(&r.line))
        .count();
    let all_signed: Vec<f64> = measured.iter().map(|(_, d)| d.signed).collect();
    if free as f64 > SYSTEMATIC_EXCLUDED_SHARE * measured.len() as f64
        || (metric.signed() && one_sided(&all_signed, limit))
    {
        let kept = measured
            .iter()
            .filter(|(_, d)| d.size() > limit)
            .map(|&(r, d)| {
                let certain_out = r.certain && d.lower() > limit;
                flag(
                    r,
                    metric,
                    d,
                    limit,
                    exclude_held && certain_out,
                    false,
                    !exclude_held,
                )
            })
            .collect();
        let sizes = measured.iter().map(|(_, d)| d.size()).collect();
        let whole = Systematic {
            metric,
            blocks: !removable.is_empty(),
            value: median(sizes).unwrap_or(0.0),
            limit,
        };
        return (kept, Vec::new(), Some(whole));
    }
    let (mut flags, mut skews) = (Vec::new(), Vec::new());
    for (&line, members) in &by_line {
        if skewed_lines.contains(&line) {
            let signed = members.iter().map(|(_, d)| d.signed).collect();
            skews.push(LineSkew {
                line,
                metric,
                value: median(signed).unwrap_or(0.0).abs(),
                limit,
            });
            flags.extend(
                members
                    .iter()
                    .filter(|(_, d)| d.size() > limit)
                    .map(|&(r, d)| flag(r, metric, d, limit, false, false, false)),
            );
            continue;
        }
        for &(r, d) in members {
            if d.upper() <= limit {
                continue;
            }
            let excluded = r.certain && d.lower() > limit;
            flags.push(flag(r, metric, d, limit, excluded, !excluded, false));
        }
    }
    (flags, skews, None)
}

fn flag(
    reading: &PhotoReading,
    metric: PhotoMetric,
    deviation: Deviation,
    limit: f64,
    excluded: bool,
    painted: bool,
    held: bool,
) -> PhotoFlag {
    PhotoFlag {
        sortie: reading.sortie,
        number: reading.number,
        line: reading.line,
        metric,
        value: deviation.size(),
        limit,
        excluded,
        violates: deviation.size() > limit,
        painted,
        held: held && reading.certain && deviation.lower() > limit,
    }
}

/// At least 80 % of the deviations share the median's sign, and the median is past half the limit.
fn one_sided(signed: &[f64], limit: f64) -> bool {
    let Some(middle) = median(signed.to_vec()) else {
        return false;
    };
    if middle.abs() <= limit / 2.0 {
        return false;
    }
    let same = signed
        .iter()
        .filter(|&&v| 1f64.copysign(v) == 1f64.copysign(middle) && v != 0.0)
        .count();
    same as f64 >= SYSTEMATIC_SAME_SIGN_SHARE * signed.len() as f64
}

/// Marks excluded photos and unexcluded violations as photo issues, one per photo: an exclusion
/// first, then the first metric past its limit.
pub fn flag_photos(group: &[Vec<JudgedPhoto>], rulings: &PhotoRulings) -> Vec<Vec<JudgedPhoto>> {
    let mut ordered: Vec<&PhotoFlag> = rulings.flags.iter().collect();
    ordered.sort_by_key(|f| (!f.excluded, f.metric));
    let mut picked: HashMap<PhotoKey, &PhotoFlag> = HashMap::new();
    for flag in ordered {
        if flag.excluded || flag.violates {
            picked.entry((flag.sortie, flag.number)).or_insert(flag);
        }
    }
    let held = rulings.held();
    group
        .iter()
        .enumerate()
        .map(|(sortie, photos)| {
            photos
                .iter()
                .map(|photo| {
                    let mut marked = photo.clone();
                    if let Some(chosen) = picked.get(&(sortie, photo.number))
                        && photo.issue.is_none()
                    {
                        marked.issue = Some(chosen.metric.issue());
                        marked.value = Some(py_round(chosen.value, 2));
                        marked.excluded = chosen.excluded;
                    }
                    if held.contains(&(sortie, photo.number)) && !marked.excluded {
                        marked.held = true;
                    }
                    marked
                })
                .collect()
        })
        .collect()
}

/// Why GCP-free RTK work cannot use the photo positions, judged on the GNSS-sampled photos taken
/// airborne inside the judgment extent (all of them without an extent).
///
/// `None` means only the unfixed photos are dropped. The same vehicle would fly the same share
/// again, so dropping many would make reshoots that cannot succeed.
pub fn rtk_block(
    georeferencing: Georeferencing,
    group: &[Vec<JudgedPhoto>],
    area: Option<&Region>,
) -> Option<RtkBlock> {
    if georeferencing != Georeferencing::RtkNoGcp {
        return None;
    }
    let sampled: Vec<GnssFix> = group
        .iter()
        .flatten()
        .filter(|p| {
            p.alt_rel_m.is_none_or(|alt| alt >= MIN_SHUTTER_ALT_M)
                && p.nadir.is_some_and(|n| area.is_none_or(|a| a.covers(n)))
        })
        .filter_map(|p| p.gnss)
        .collect();
    if !sampled
        .iter()
        .any(|g| g.fix_type == Some(GnssFixType::RtkFixed))
    {
        return Some(RtkBlock::NoRtkFix);
    }
    let unfixed = sampled.iter().filter(|g| rtk_unfixed(g)).count();
    (unfixed as f64 > RTK_UNFIXED_MAX_SHARE * sampled.len() as f64)
        .then_some(RtkBlock::RtkPartialFix)
}

/// Drops the usable photos without a fixed solution or with a position accuracy past the limit. A
/// photo without a GNSS sample, or with unknown values, stays.
pub fn exclude_rtk_unfixed(group: &[Vec<JudgedPhoto>]) -> Vec<Vec<JudgedPhoto>> {
    group
        .iter()
        .map(|photos| {
            photos
                .iter()
                .map(|p| {
                    if p.usable() && p.gnss.is_some_and(|g| rtk_unfixed(&g)) {
                        JudgedPhoto {
                            issue: Some(PhotoIssueReason::RtkNotFixed),
                            value: None,
                            excluded: true,
                            ..p.clone()
                        }
                    } else {
                        p.clone()
                    }
                })
                .collect()
        })
        .collect()
}

fn rtk_unfixed(gnss: &GnssFix) -> bool {
    let limit = |metric| {
        rule_of(metric)
            .and_then(|rule| rule.exclude_line)
            .unwrap_or_else(|| panic!("{metric:?} has an exclude line"))
            .value
    };
    gnss.fix_type.is_some_and(|f| f != GnssFixType::RtkFixed)
        || gnss.h_acc_m.is_some_and(|h| h > limit(Metric::GnssHAcc))
        || gnss.v_acc_m.is_some_and(|v| v > limit(Metric::GnssVAcc))
}

/// Per sortie the photos in the original shutter order (the flight controller's numbers when every
/// shutter has one, else time). Ground shutters before take-off and after landing drop out.
pub fn shutter_chains(
    materials: &[SortieMaterial],
    group: &[Vec<JudgedPhoto>],
) -> Vec<Vec<JudgedPhoto>> {
    materials
        .iter()
        .zip(group)
        .map(|(material, photos)| {
            let Some(shutters) = &material.shutters else {
                return Vec::new();
            };
            let mut paired: Vec<(&Shutter, &JudgedPhoto)> = shutters.iter().zip(photos).collect();
            if paired.iter().all(|(s, _)| s.seq.is_some()) {
                paired.sort_by_key(|(s, _)| (s.seq, s.number));
            } else {
                paired.sort_by_key(|(s, _)| (s.at_us, s.number));
            }
            paired
                .into_iter()
                .filter(|(_, p)| p.alt_rel_m.is_none_or(|alt| alt >= MIN_SHUTTER_ALT_M))
                .map(|(_, p)| p.clone())
                .collect()
        })
        .collect()
}

/// What a photo of unknown pose could have seen: the nadir quad widened by the tilt margin.
pub fn widened_nadir_footprint(
    nadir: Xy,
    camera: &CaptureCamera,
    altitude_m: f64,
    margin_deg: f64,
) -> [Xy; 4] {
    let half_w = altitude_m * (camera.hfov_deg / 2.0 + margin_deg).to_radians().tan();
    let half_l = altitude_m * (camera.vfov_deg / 2.0 + margin_deg).to_radians().tan();
    let half = half_w.max(half_l);
    let [x, y] = nadir;
    [
        [x - half, y - half],
        [x + half, y - half],
        [x + half, y + half],
        [x - half, y + half],
    ]
}

/// Adds the scale difference to the previous photo of the same line and sortie, and the drift from
/// the line photos' median direction.
fn with_line_metrics(first: &[(PhotoReading, Option<f64>)]) -> Vec<PhotoReading> {
    let mut courses: Vec<((usize, usize), Vec<usize>)> = Vec::new();
    let mut azimuths: Vec<(usize, Vec<(usize, f64)>)> = Vec::new();
    for (k, (reading, up_azimuth)) in first.iter().enumerate() {
        let course = (reading.sortie, reading.line);
        match courses.iter_mut().find(|(c, _)| *c == course) {
            Some((_, members)) => members.push(k),
            None => courses.push((course, vec![k])),
        }
        if let Some(azimuth) = up_azimuth {
            match azimuths.iter_mut().find(|(l, _)| *l == reading.line) {
                Some((_, members)) => members.push((k, *azimuth)),
                None => azimuths.push((reading.line, vec![(k, *azimuth)])),
            }
        }
    }
    let mut out: Vec<PhotoReading> = first.iter().map(|(r, _)| r.clone()).collect();
    let adjacent = PhotoMetric::AdjacentScaleDiff;
    for (_, mut members) in courses {
        members.sort_by_key(|&k| first[k].0.number);
        let middle = median(members.iter().map(|&k| first[k].0.height_m).collect()).unwrap_or(0.0);
        for pair in members.windows(2) {
            let (before, after) = (&first[pair[0]].0, &first[pair[1]].0);
            if before.height_m <= 1.0 {
                continue;
            }
            let signed = 100.0 * (after.height_m - before.height_m) / before.height_m;
            // Both heights share the arm reference: the ground error stays only in the ratio.
            let deviation = Deviation {
                signed,
                margin: signed.abs() * before.sigma_h_m.max(after.sigma_h_m) / before.height_m,
            };
            // The photo further from the line's median height takes it, so one outlier does not
            // also exclude the normal photo after it.
            let far = if (after.height_m - middle).abs() >= (before.height_m - middle).abs() {
                pair[1]
            } else {
                pair[0]
            };
            let slot = out[far].deviations.get_mut(adjacent);
            if slot.is_none_or(|known| deviation.size() > known.size()) {
                *slot = Some(deviation);
            }
        }
    }
    for (_, members) in azimuths {
        let centre = median_direction(&members.iter().map(|(_, a)| *a).collect::<Vec<_>>());
        for (k, azimuth) in members {
            *out[k].deviations.get_mut(PhotoMetric::DriftAngle) = Some(Deviation {
                signed: wrapped(azimuth - centre),
                margin: first[k].0.sigma_att_deg,
            });
        }
    }
    out
}

/// The angle between the camera axis and the planned axis (the planned pitch tipped along the
/// line). With an untrusted yaw, the difference of the angles from vertical (its lower bound).
fn tilt_from_plan(
    axes: &CameraAxes,
    line: &PlanLine,
    planned_off_nadir_deg: f64,
    yaw_unknown: bool,
) -> f64 {
    if yaw_unknown {
        return (axes.off_nadir_deg() - planned_off_nadir_deg).abs();
    }
    let heading = (line.end[0] - line.start[0]).atan2(line.end[1] - line.start[1]);
    let tilt = planned_off_nadir_deg.to_radians();
    let planned = [
        tilt.sin() * heading.cos(),
        tilt.sin() * heading.sin(),
        tilt.cos(),
    ];
    let b = axes.boresight;
    let norm = (b[0] * b[0] + b[1] * b[1] + b[2] * b[2]).sqrt();
    let cosine = (b[0] * planned[0] + b[1] * planned[1] + b[2] * planned[2]) / norm;
    cosine.clamp(-1.0, 1.0).acos().to_degrees()
}

fn median_direction(degrees: &[f64]) -> f64 {
    let radians: Vec<f64> = degrees.iter().map(|d| d.to_radians()).collect();
    let sin: Vec<f64> = radians.iter().map(|r| r.sin()).collect();
    let cos: Vec<f64> = radians.iter().map(|r| r.cos()).collect();
    let reference = numpy_sum(&sin).atan2(numpy_sum(&cos)).to_degrees();
    let offsets = degrees.iter().map(|d| wrapped(d - reference)).collect();
    reference + median(offsets).unwrap_or(0.0)
}

/// NumPy's pairwise sum.
fn numpy_sum(values: &[f64]) -> f64 {
    let n = values.len();
    if n < 8 {
        values.iter().fold(0.0, |acc, v| acc + v)
    } else if n <= 128 {
        let mut r: [f64; 8] = std::array::from_fn(|k| values[k]);
        let mut i = 8;
        while i < n - n % 8 {
            for (k, slot) in r.iter_mut().enumerate() {
                *slot += values[i + k];
            }
            i += 8;
        }
        let mut res = ((r[0] + r[1]) + (r[2] + r[3])) + ((r[4] + r[5]) + (r[6] + r[7]));
        for v in &values[i..] {
            res += v;
        }
        res
    } else {
        let mut half = n / 2;
        half -= half % 8;
        numpy_sum(&values[..half]) + numpy_sum(&values[half..])
    }
}

/// Python's `(d + 180) % 360 - 180`.
fn wrapped(degrees: f64) -> f64 {
    (degrees + 180.0).rem_euclid(360.0) - 180.0
}

/// Python's `round(x, digits)`: the decimal nearest the exact binary value.
fn py_round(x: f64, digits: usize) -> f64 {
    if !x.is_finite() {
        return x;
    }
    format!("{x:.digits$}").parse().unwrap_or(x)
}

/// A time-ordered path: seconds (epoch) and frame metres.
struct Track {
    seconds: Vec<f64>,
    points: Vec<Xy>,
}

fn track(path: &[PathSample], frame: &LocalMetricFrame) -> Track {
    let mut ordered: Vec<&PathSample> = path.iter().collect();
    ordered.sort_by_key(|s| s.at_us);
    Track {
        seconds: ordered.iter().map(|s| seconds(s.at_us)).collect(),
        points: ordered.iter().map(|s| frame.xy(s.lat, s.lon)).collect(),
    }
}

fn seconds(at_us: i64) -> f64 {
    at_us as f64 / 1e6
}

/// The moves from the sample before the shutter to it and from it to the sample after, when longer
/// than a metre.
fn headings(track: &Track, at_us: i64, nadir: Xy) -> Vec<Xy> {
    let t = seconds(at_us);
    let mut moves = Vec::new();
    let before = track.seconds.partition_point(|&s| s <= t - HEADING_GAP_S);
    if before > 0 && track.seconds[before - 1] >= t - HEADING_WINDOW_S {
        let [x, y] = track.points[before - 1];
        moves.push([nadir[0] - x, nadir[1] - y]);
    }
    let after = track.seconds.partition_point(|&s| s < t + HEADING_GAP_S);
    if after < track.seconds.len() && track.seconds[after] <= t + HEADING_WINDOW_S {
        let [x, y] = track.points[after];
        moves.push([x - nadir[0], y - nadir[1]]);
    }
    moves.retain(|m| py_hypot(m) > HEADING_MIN_M);
    moves
}

/// The line of the unit closest across. None outside the line band, or when the travel differs
/// from the line by more than 30° (a turn).
fn attached_line(lines: &PlanLines, unit: usize, point: Xy, moves: &[Xy]) -> Option<usize> {
    let mut best: Option<(usize, f64)> = None;
    for (index, line) in lines.lines.iter().enumerate() {
        let along = line.along(point);
        if line.unit != unit || along < -0.1 * line.length_m() || along > 1.1 * line.length_m() {
            continue;
        }
        let across = line.across(point).abs();
        if best.is_none_or(|(_, b)| across < b) {
            best = Some((index, across));
        }
    }
    let (index, across) = best?;
    let line = &lines.lines[index];
    if across > lines.unit_of(line).band_m() / 2.0 {
        return None;
    }
    if moves.is_empty() {
        return Some(index);
    }
    let direction = (line.end[1] - line.start[1]).atan2(line.end[0] - line.start[0]);
    moves
        .iter()
        .any(|[dx, dy]| {
            let off = wrapped((dy.atan2(*dx) - direction).to_degrees()).abs();
            off.min(180.0 - off) <= TURN_DEG
        })
        .then_some(index)
}

fn path_position(at_us: i64, path: &[PathSample], frame: &LocalMetricFrame) -> Option<Xy> {
    let mut near: Option<(&PathSample, i64)> = None;
    for sample in path {
        let gap = (sample.at_us - at_us).abs();
        if near.is_none_or(|(_, g)| gap < g) {
            near = Some((sample, gap));
        }
    }
    let (sample, gap) = near?;
    (gap as f64 / 1e6 <= PATH_MATCH_S).then(|| frame.xy(sample.lat, sample.lon))
}
