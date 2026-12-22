//! The threshold table of the capture judgment: per metric the pass line, the reshoot line (or,
//! for a photo metric, the line past which the photo leaves the observations), the basis and the
//! source key. The profile's required checks, the scale grades and the judgment constants.
//!
//! A reshoot line's basis is a [`ReshootBasis`], so vendor practice or an estimate can never call
//! for a reshoot.

use super::vocabulary::{Basis, Comparison, Metric, Profile, ReshootBasis, SourceId, Unit};

use Basis as B;
use Comparison::{Max, Min};
use ReshootBasis as R;
use SourceId as S;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Line {
    pub value: f64,
    pub basis: Basis,
    pub source: SourceId,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReshootLine {
    pub value: f64,
    pub basis: ReshootBasis,
    pub source: SourceId,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MetricRule {
    pub metric: Metric,
    pub unit: Unit,
    pub comparison: Comparison,
    /// Past it a cell or photo is no longer a pass (a warning).
    pub pass_line: Option<Line>,
    /// Past it a cell is a reshoot.
    pub reshoot_line: Option<ReshootLine>,
    /// Past it a photo leaves the observations. Photo metrics have this instead of a reshoot line.
    pub exclude_line: Option<Line>,
    /// The pass line on a rugged site.
    pub rugged_pass_value: Option<f64>,
}

impl MetricRule {
    /// The rule of a check on a site: a rugged site swaps in the rugged pass line (overlap 85/80).
    /// The reshoot line stays the regulation's.
    pub fn on_site(self, rugged: bool) -> Self {
        match (rugged, self.rugged_pass_value, self.pass_line) {
            (true, Some(value), Some(line)) => Self {
                pass_line: Some(Line { value, ..line }),
                ..self
            },
            _ => self,
        }
    }

    /// The rule with both lines at `value`, as the GSD lines are set from the scale grade.
    pub fn with_limit(self, value: f64) -> Self {
        Self {
            pass_line: self.pass_line.map(|line| Line { value, ..line }),
            reshoot_line: self.reshoot_line.map(|line| ReshootLine { value, ..line }),
            ..self
        }
    }
}

const fn line(value: f64, basis: Basis, source: SourceId) -> Option<Line> {
    Some(Line {
        value,
        basis,
        source,
    })
}

const fn reshoot(value: f64, basis: ReshootBasis, source: SourceId) -> Option<ReshootLine> {
    Some(ReshootLine {
        value,
        basis,
        source,
    })
}

const fn rule(
    metric: Metric,
    unit: Unit,
    comparison: Comparison,
    pass_line: Option<Line>,
) -> MetricRule {
    MetricRule {
        metric,
        unit,
        comparison,
        pass_line,
        reshoot_line: None,
        exclude_line: None,
        rugged_pass_value: None,
    }
}

/// In the old table's order.
pub const RULES: [MetricRule; 25] = [
    MetricRule {
        reshoot_line: reshoot(2.0, R::Paper, S::Smith2018Koch2019),
        ..rule(
            Metric::ObservationCount,
            Unit::Count,
            Min,
            line(5.0, B::VendorPractice, S::Pix4dColmapMin5),
        )
    },
    // The scale grade sets the GSD lines (`scale_grade`).
    MetricRule {
        reshoot_line: reshoot(0.0, R::RegulationDirect, S::AerialRule63),
        ..rule(
            Metric::Gsd,
            Unit::CmPerPx,
            Max,
            line(0.0, B::RegulationDirect, S::AerialRule63),
        )
    },
    MetricRule {
        reshoot_line: reshoot(65.0, R::RegulationDirect, S::UavRule132),
        rugged_pass_value: Some(85.0),
        ..rule(
            Metric::ForwardOverlap,
            Unit::Pct,
            Min,
            line(65.0, B::RegulationDirect, S::UavRule132),
        )
    },
    MetricRule {
        reshoot_line: reshoot(60.0, R::RegulationDirect, S::UavRule132),
        rugged_pass_value: Some(80.0),
        ..rule(
            Metric::SideOverlap,
            Unit::Pct,
            Min,
            line(60.0, B::RegulationDirect, S::UavRule132),
        )
    },
    MetricRule {
        reshoot_line: reshoot(10.0, R::RegulationByAnalogy, S::AerialRule252),
        ..rule(
            Metric::ForwardOverlapVsPlan,
            Unit::PctPoints,
            Max,
            line(10.0, B::RegulationByAnalogy, S::AerialRule252),
        )
    },
    MetricRule {
        reshoot_line: reshoot(10.0, R::RegulationByAnalogy, S::AerialRule2512),
        ..rule(
            Metric::CourseGsdVsPlan,
            Unit::Pct,
            Max,
            line(10.0, B::RegulationByAnalogy, S::AerialRule2512),
        )
    },
    MetricRule {
        exclude_line: line(5.0, B::RegulationByAnalogy, S::AerialRule251),
        ..rule(
            Metric::AltitudeDeviation,
            Unit::Pct,
            Max,
            line(5.0, B::RegulationByAnalogy, S::AerialRule251),
        )
    },
    MetricRule {
        exclude_line: line(10.0, B::RegulationByAnalogy, S::AerialRule253),
        ..rule(
            Metric::AdjacentScaleDiff,
            Unit::Pct,
            Max,
            line(10.0, B::RegulationByAnalogy, S::AerialRule253),
        )
    },
    MetricRule {
        exclude_line: line(4.5, B::RegulationByAnalogy, S::AerialRule2513),
        ..rule(
            Metric::CameraTilt,
            Unit::Deg,
            Max,
            line(4.5, B::RegulationByAnalogy, S::AerialRule2513),
        )
    },
    MetricRule {
        exclude_line: line(9.0, B::RegulationByAnalogy, S::AerialRule2513),
        ..rule(
            Metric::DriftAngle,
            Unit::Deg,
            Max,
            line(9.0, B::RegulationByAnalogy, S::AerialRule2513),
        )
    },
    MetricRule {
        rugged_pass_value: Some(30.0),
        ..rule(
            Metric::SunElevation,
            Unit::Deg,
            Min,
            line(25.0, B::RegulationByAnalogy, S::AerialRule18),
        )
    },
    rule(
        Metric::Observed5plusShare,
        Unit::Pct,
        Min,
        line(95.0, B::VendorPractice, S::Decision20261023A2),
    ),
    // The `rtk` capability's available share. Only a sortie that never used its registered RTK
    // gets this warning (estimate).
    rule(
        Metric::RtkFixedShare,
        Unit::Pct,
        Min,
        line(95.0, B::Estimate, S::OurEstimate),
    ),
    rule(
        Metric::GnssSatellites,
        Unit::Count,
        Min,
        line(6.0, B::RegulationByAnalogy, S::AerialRule31),
    ),
    rule(
        Metric::GnssHdop,
        Unit::Count,
        Max,
        line(3.0, B::RegulationByAnalogy, S::AerialRule31),
    ),
    MetricRule {
        exclude_line: line(0.05, B::RegulationByAnalogy, S::AerialRule31),
        ..rule(
            Metric::GnssHAcc,
            Unit::M,
            Max,
            line(0.05, B::RegulationByAnalogy, S::AerialRule31),
        )
    },
    MetricRule {
        exclude_line: line(0.10, B::RegulationByAnalogy, S::AerialRule31),
        ..rule(
            Metric::GnssVAcc,
            Unit::M,
            Max,
            line(0.10, B::RegulationByAnalogy, S::AerialRule31),
        )
    },
    // A shutter time that is the command time is off by the trigger-to-exposure delay (0.42 s,
    // Ioli 2021). Ground any such photo saw is a warning.
    rule(
        Metric::ShutterTimeSource,
        Unit::Count,
        Max,
        line(0.0, B::Paper, S::Ioli2021),
    ),
    // The line becomes the attempted line count. More than one missing shot a line warns the
    // whole sortie (estimate).
    rule(
        Metric::ShutterCount,
        Unit::Count,
        Max,
        line(0.0, B::Estimate, S::OurEstimate),
    ),
    rule(
        Metric::ShutterSeq,
        Unit::Count,
        Max,
        line(0.0, B::RegulationByAnalogy, S::AerialRule21),
    ),
    MetricRule {
        exclude_line: line(1.5, B::Paper, S::Sieberth2014),
        ..rule(
            Metric::Blur,
            Unit::Px,
            Max,
            line(1.0, B::Paper, S::Oconnor2017),
        )
    },
    // No published sharpness ratio. Warn only, never exclude.
    rule(
        Metric::ImageSharpness,
        Unit::Ratio,
        Min,
        line(0.6, B::Estimate, S::OurEstimate),
    ),
    rule(
        Metric::ImageBrightness,
        Unit::GreyLevel,
        Min,
        line(50.0, B::Paper, S::Burdziakowski2021),
    ),
    rule(
        Metric::TiePoints,
        Unit::Count,
        Min,
        line(100.0, B::VendorPractice, S::Pix4dQualityReport),
    ),
    // The sparse point density around a cell over the extent block's median. No published value
    // (estimate, warn only).
    rule(
        Metric::PointDensity,
        Unit::Ratio,
        Min,
        line(0.3, B::Estimate, S::OurEstimate),
    ),
];

/// The rule of a metric. `None` for a metric judged only as cannot-judge.
pub fn rule_of(metric: Metric) -> Option<MetricRule> {
    RULES.iter().find(|rule| rule.metric == metric).copied()
}

/// Aerial rule 6③: a map scale denominator and the GSD (cm) that scale allows at most.
pub const SCALE_GRADES: [(u32, f64); 6] = [
    (500, 8.0),
    (1000, 12.0),
    (2500, 25.0),
    (5000, 42.0),
    (10000, 65.0),
    (25000, 80.0),
];

/// The finest scale grade the target GSD meets. `None` when the target is coarser than every grade.
pub fn scale_grade(target_gsd_cm: f64) -> Option<(u32, f64)> {
    SCALE_GRADES
        .into_iter()
        .find(|&(_, limit)| target_gsd_cm <= limit)
}

impl Profile {
    /// The checks that must all run on a cell before it can pass.
    pub fn required(self) -> &'static [Metric] {
        match self {
            Self::PublicSurvey => &[
                Metric::ObservationCount,
                Metric::Gsd,
                Metric::ForwardOverlap,
                Metric::SideOverlap,
                Metric::ForwardOverlapVsPlan,
                Metric::CourseGsdVsPlan,
                Metric::ExposureConfirmation,
                Metric::Terrain,
                Metric::Blur,
            ],
        }
    }
}

/// With the relief unknown, the ground may lie this share of the height lower or higher (estimate).
pub const UNKNOWN_RELIEF_RATIO: f64 = 0.3;
/// The p95 - p5 ground elevation over the plan AGL from which a site is rugged (estimate).
pub const RUGGED_RELIEF_RATIO: f64 = 0.1;
/// A reshoot piece smaller than this is a warning (estimate).
pub const SMALL_PATCH_M2: f64 = 25.0;
/// Cells of one grade this close join into one area (estimate).
pub const JOIN_M: f64 = 10.0;
/// Aerial rule 25-1: from a photo scale f/H of 1/5,000 the altitude limit is 10 %, not 5 %.
pub const LARGE_PHOTO_SCALE: f64 = 1.0 / 5000.0;
pub const LARGE_SCALE_ALTITUDE_LIMIT_PCT: f64 = 10.0;
/// A metric is systematic over a sortie when more than this share of the line photos is
/// excluded, or this share has the same sign with the median past half the limit (estimate). Line
/// systematics need this many photos on the line.
pub const SYSTEMATIC_EXCLUDED_SHARE: f64 = 0.2;
pub const SYSTEMATIC_SAME_SIGN_SHARE: f64 = 0.8;
pub const LINE_SYSTEMATIC_MIN_PHOTOS: usize = 3;
/// In RTK work without GCPs, more than this share of the photos off the position bar makes the
/// whole sortie cannot-judge instead of excluding them (estimate).
pub const RTK_UNFIXED_MAX_SHARE: f64 = 0.2;
/// The sharpness ratio is to the median of this many neighbours each side in shutter order, and
/// needs at least the minimum measured neighbours (estimate).
pub const SHARPNESS_NEIGHBOURS: usize = 10;
pub const SHARPNESS_MIN_NEIGHBOURS: usize = 4;
/// When the quick 3D reconstruction is trusted (estimate).
pub const RECONSTRUCTION_MIN_REGISTERED_SHARE: f64 = 0.5;
pub const RECONSTRUCTION_MAX_RMS_ALL_M: f64 = 15.0;
pub const RECONSTRUCTION_MIN_ANCHORED: usize = 10;
pub const RECONSTRUCTION_MIN_ANCHORED_SHARE: f64 = 0.3;
pub const RECONSTRUCTION_MIN_SUBMITTED_SHARE: f64 = 0.9;
/// The point density window (m) and the share of its cells inside the extent it needs (estimate).
pub const POINT_DENSITY_WINDOW_M: f64 = 20.0;
pub const POINT_DENSITY_MIN_INSIDE_SHARE: f64 = 0.5;

/// The old engine's digest of this table, part of every analysis id. Change it with the table.
pub const THRESHOLD_SET_DIGEST: &str = "fe993d1d7427e09f";
