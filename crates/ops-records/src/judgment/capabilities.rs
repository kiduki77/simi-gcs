//! What the vehicle really did in this group (its capabilities), read from the records; the
//! profile requirements it misses and the things to check later. With sorties of different
//! states the worse one counts. The record wins over the registry.

use super::exposure::ExposureState;
use super::geometry::{CaptureCamera, PlanIntent};
use super::ground_surface::TerrainReading;
use super::material::{BatterySample, SortieMaterial};
use super::py::py_sum;
use super::vocabulary::{
    Capability, CapabilityReason, CapabilityState, CapabilityUnit, LaterItem, LaterWhy, Relevance,
    Requirement,
};

/// Interpolating the gimbal inside a 0.5 s window needs two samples a second.
pub const GIMBAL_MIN_RATE_HZ: f64 = 2.0;
pub const RTK_FIXED_SHARE: f64 = 0.95;
/// Flat stretches over 30 s covering more than half the airborne time mean the remaining charge
/// is not real (SITL stops at 50 %).
pub const BATTERY_FLAT_S: f64 = 30.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CapabilityReading {
    pub capability: Capability,
    pub state: CapabilityState,
    pub reason: Option<CapabilityReason>,
    pub measure: Option<f64>,
    pub unit: Option<CapabilityUnit>,
}

impl CapabilityReading {
    fn new(
        capability: Capability,
        state: CapabilityState,
        reason: Option<CapabilityReason>,
    ) -> Self {
        Self {
            capability,
            state,
            reason,
            measure: None,
            unit: None,
        }
    }

    fn measured(self, measure: Option<f64>, unit: Option<CapabilityUnit>) -> Self {
        Self {
            measure,
            unit,
            ..self
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaterCheck {
    pub item: LaterItem,
    pub relevant: Relevance,
    pub why: Option<LaterWhy>,
}

fn worse_rank(state: CapabilityState) -> u8 {
    match state {
        CapabilityState::Available => 0,
        CapabilityState::Degraded => 1,
        CapabilityState::Unknown => 2,
        CapabilityState::Unavailable => 3,
    }
}

/// `cameras` holds each sortie's camera, in sortie order. Thumbnails come from the quick 3D
/// reconstruction, which Simi does not build: they read as not counted.
pub fn read_capabilities(
    materials: &[&SortieMaterial],
    cameras: &[Option<CaptureCamera>],
    exposure: &ExposureState,
    yaw_conflict: bool,
    terrain: &TerrainReading,
) -> Vec<CapabilityReading> {
    let per_sortie: Vec<Vec<CapabilityReading>> = materials
        .iter()
        .zip(cameras)
        .map(|(material, camera)| one_sortie(material, camera.as_ref(), yaw_conflict))
        .collect();
    Capability::ALL
        .iter()
        .enumerate()
        .map(|(index, &capability)| match capability {
            Capability::CaptureFiles if exposure.capture_files.is_some() => {
                CapabilityReading::new(capability, CapabilityState::Available, None).measured(
                    exposure.capture_files.map(f64::from),
                    Some(CapabilityUnit::Count),
                )
            }
            // The terrain is a fact of the extent, not of a sortie.
            Capability::Terrain => {
                CapabilityReading::new(capability, terrain.state, terrain.reason)
            }
            Capability::Thumbnails => CapabilityReading::new(
                capability,
                CapabilityState::Unknown,
                Some(CapabilityReason::ThumbnailsNotCounted),
            ),
            _ => {
                let mut worst = per_sortie[0][index];
                for rows in &per_sortie[1..] {
                    if worse_rank(rows[index].state) > worse_rank(worst.state) {
                        worst = rows[index];
                    }
                }
                worst
            }
        })
        .collect()
}

/// The fitted slope of the remaining charge while airborne (%/min), the fastest of the sorties.
pub fn battery_rate_pct_per_min(materials: &[&SortieMaterial]) -> Result<f64, CapabilityReason> {
    if materials.iter().map(|m| m.battery.len()).sum::<usize>() < 2 {
        return Err(CapabilityReason::NoBatteryChannel);
    }
    let rates: Vec<Result<f64, CapabilityReason>> = materials
        .iter()
        .filter(|m| m.battery.len() >= 2)
        .map(|m| rate(&m.battery))
        .collect();
    if rates.is_empty() || rates.iter().any(Result::is_err) {
        return Err(CapabilityReason::BatteryRateUnreliable);
    }
    Ok(rates
        .into_iter()
        .flatten()
        .fold(f64::NEG_INFINITY, f64::max))
}

/// Taking camera positions as the reference without GCPs fails the same way on a reshoot.
pub fn requirement_gaps(
    rtk_blocked: bool,
    capabilities: &[CapabilityReading],
) -> Vec<(Requirement, CapabilityReading)> {
    let rtk = capabilities
        .iter()
        .find(|r| r.capability == Capability::Rtk)
        .copied()
        .expect("every capability is read");
    if rtk_blocked {
        vec![(Requirement::RtkCameraPositions, rtk)]
    } else {
        Vec::new()
    }
}

/// `seam_closed` says whether a group of several plan units covers its surveys' line ranges.
/// Without it the intent's own line range answers.
pub fn later_checks(
    intent: Option<&PlanIntent>,
    exposure: &ExposureState,
    seam_closed: Option<bool>,
) -> [LaterCheck; 5] {
    let check = |item, relevant, why| LaterCheck {
        item,
        relevant,
        why,
    };
    let seam = match intent {
        None => check(
            LaterItem::FleetSeam,
            Relevance::Unknown,
            Some(LaterWhy::PlanHasNoSurveyIntent),
        ),
        Some(intent)
            if seam_closed
                .unwrap_or(intent.line_first == 1 && intent.line_last == intent.line_total) =>
        {
            check(
                LaterItem::FleetSeam,
                Relevance::No,
                Some(LaterWhy::SingleSortieSurvey),
            )
        }
        Some(_) => check(
            LaterItem::FleetSeam,
            Relevance::Yes,
            Some(LaterWhy::NeedsSiblingSorties),
        ),
    };
    let order = if exposure.order_only {
        check(
            LaterItem::CaptureLinkOrderOnly,
            Relevance::Yes,
            Some(LaterWhy::FilesMatchedByOrder),
        )
    } else {
        check(LaterItem::CaptureLinkOrderOnly, Relevance::No, None)
    };
    [
        check(
            LaterItem::AbsoluteAccuracy,
            Relevance::Yes,
            Some(LaterWhy::NeedsCheckPoints),
        ),
        seam,
        order,
        check(
            LaterItem::TexturelessSurface,
            Relevance::Unknown,
            Some(LaterWhy::NeedsImageMetrics),
        ),
        check(
            LaterItem::Occlusion,
            Relevance::Unknown,
            Some(LaterWhy::Needs3dModel),
        ),
    ]
}

fn one_sortie(
    material: &SortieMaterial,
    camera: Option<&CaptureCamera>,
    yaw_conflict: bool,
) -> Vec<CapabilityReading> {
    use CapabilityReason as R;
    use CapabilityState as S;
    Capability::ALL
        .iter()
        .map(|&capability| {
            let reading = |state, reason| CapabilityReading::new(capability, state, reason);
            match capability {
                Capability::Rtk => rtk(material.gnss_rtk_fixed_share),
                Capability::PpkRaw => reading(S::Unavailable, Some(R::NoRawObservationFile)),
                Capability::ShutterFeedback => feedback(material),
                Capability::ShutterSeq if material.shutter_seq_reported => {
                    reading(S::Available, None)
                }
                Capability::ShutterSeq => reading(S::Unavailable, Some(R::NoShutterSeq)),
                // Exposure times and image metrics come from the photo metrics file.
                Capability::ExposureTime => reading(S::Unavailable, Some(R::NoExposureRecord)),
                Capability::ImageMetrics => reading(S::Unavailable, Some(R::NoImageMetrics)),
                Capability::GimbalAttitude => gimbal(material, yaw_conflict),
                Capability::Thumbnails => reading(S::Unknown, Some(R::ThumbnailsNotCounted)),
                Capability::Terrain => reading(S::Unavailable, Some(R::TerrainNotLoaded)),
                Capability::CameraSensor => match camera {
                    None => reading(S::Unavailable, Some(R::CameraUnregistered)),
                    Some(c) if c.vfov_assumed => reading(S::Degraded, Some(R::CameraVfovAssumed)),
                    Some(_) => reading(S::Available, None),
                },
                Capability::CaptureFiles => reading(S::Unavailable, Some(R::CaptureFilesAbsent)),
                Capability::BatteryRate => {
                    let found = if material.battery.len() >= 2 {
                        rate(&material.battery)
                    } else {
                        Err(R::NoBatteryChannel)
                    };
                    match found {
                        Ok(rate) => reading(S::Available, None)
                            .measured(Some(rate), Some(CapabilityUnit::PctPerMin)),
                        Err(reason) => reading(S::Unavailable, Some(reason)),
                    }
                }
            }
        })
        .collect()
}

fn rtk(share: Option<f64>) -> CapabilityReading {
    use CapabilityState as S;
    let reading = |state, reason| {
        CapabilityReading::new(Capability::Rtk, state, reason)
            .measured(share, share.map(|_| CapabilityUnit::Share))
    };
    match share {
        None => CapabilityReading::new(
            Capability::Rtk,
            S::Unavailable,
            Some(CapabilityReason::NoGnssQualityChannel),
        ),
        Some(0.0) => reading(S::Unavailable, Some(CapabilityReason::NoRtkFix)),
        Some(share) if share < RTK_FIXED_SHARE => {
            reading(S::Degraded, Some(CapabilityReason::RtkPartialFix))
        }
        Some(_) => reading(S::Available, None),
    }
}

fn feedback(material: &SortieMaterial) -> CapabilityReading {
    let methods = &material.shutter_time_methods;
    // The record carries no closed-loop feedback flag, so whether it was on is unknown.
    let (state, reason) = if methods.contains("px4_camera_trigger") {
        (
            CapabilityState::Unknown,
            CapabilityReason::Px4FeedbackSettingUnrecorded,
        )
    } else if methods.contains("ap_camera_feedback") {
        (CapabilityState::Unknown, CapabilityReason::NoFeedbackRecord)
    } else {
        (
            CapabilityState::Unavailable,
            CapabilityReason::NoFeedbackRecord,
        )
    };
    CapabilityReading::new(Capability::ShutterFeedback, state, Some(reason))
}

fn gimbal(material: &SortieMaterial, yaw_conflict: bool) -> CapabilityReading {
    use CapabilityState as S;
    let reading = |state, reason| CapabilityReading::new(Capability::GimbalAttitude, state, reason);
    if !material.gimbal_measured {
        return reading(S::Unavailable, Some(CapabilityReason::NoGimbalChannel));
    }
    let rate = material.gimbal_observed_rate_hz;
    let hz = rate.map(|_| CapabilityUnit::Hz);
    if yaw_conflict {
        return reading(
            S::Degraded,
            Some(CapabilityReason::GimbalYawFrameInconsistent),
        )
        .measured(rate, hz);
    }
    match rate {
        None => reading(S::Degraded, Some(CapabilityReason::GimbalRateUnknown)),
        Some(r) if r < GIMBAL_MIN_RATE_HZ => {
            reading(S::Degraded, Some(CapabilityReason::GimbalRateLow)).measured(rate, hz)
        }
        Some(_) => reading(S::Available, None).measured(rate, hz),
    }
}

fn seconds_between(a_us: i64, b_us: i64) -> f64 {
    (b_us - a_us) as f64 / 1e6
}

/// The straight-line slope of the remaining charge while airborne (%/min), as a drop.
fn rate(samples: &[BatterySample]) -> Result<f64, CapabilityReason> {
    let (first, last) = (samples[0], samples[samples.len() - 1]);
    let span = seconds_between(first.at_us, last.at_us);
    if span <= 0.0 {
        return Err(CapabilityReason::BatteryRateUnreliable);
    }
    let mut flat = 0.0;
    let mut run_start = first;
    for pair in samples.windows(2) {
        let (previous, sample) = (pair[0], pair[1]);
        if sample.remaining_pct != run_start.remaining_pct {
            let run = seconds_between(run_start.at_us, previous.at_us);
            flat += if run > BATTERY_FLAT_S { run } else { 0.0 };
            run_start = sample;
        }
    }
    let tail = seconds_between(run_start.at_us, last.at_us);
    flat += if tail > BATTERY_FLAT_S { tail } else { 0.0 };
    if flat > span / 2.0 {
        return Err(CapabilityReason::BatteryRateUnreliable);
    }
    let t: Vec<f64> = samples
        .iter()
        .map(|s| seconds_between(first.at_us, s.at_us) / 60.0)
        .collect();
    let p: Vec<f64> = samples.iter().map(|s| s.remaining_pct).collect();
    let n = t.len() as f64;
    let mean_t = py_sum(t.iter().copied()) / n;
    let mean_p = py_sum(p.iter().copied()) / n;
    let var = py_sum(t.iter().map(|x| (x - mean_t).powi(2)));
    let slope = if var > 0.0 {
        py_sum(t.iter().zip(&p).map(|(x, y)| (x - mean_t) * (y - mean_p))) / var
    } else {
        0.0
    };
    if slope < 0.0 {
        Ok(-slope)
    } else {
        Err(CapabilityReason::BatteryRateUnreliable)
    }
}
