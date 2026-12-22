//! The closed words of the capture judgment: grades, bases, metrics, reasons, capabilities,
//! actions, source keys and their fixed orders, word for word the old engine's
//! `sortie_capture_vocabulary`. Declaration order is the old `Literal` order, so `ALL` is the
//! order the old engine listed and ranked them in.

use serde::{Deserialize, Serialize};

macro_rules! words {
    ($(#[$meta:meta])* $name:ident { $($variant:ident = $word:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        pub enum $name {
            $(#[serde(rename = $word)] $variant),+
        }

        impl $name {
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];

            pub fn word(self) -> &'static str {
                match self {
                    $(Self::$variant => $word),+
                }
            }

            pub fn from_word(word: &str) -> Option<Self> {
                match word {
                    $($word => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }
    };
}

words! {
    Verdict {
        Pass = "pass",
        Warn = "warn",
        CannotJudge = "cannot_judge",
        Reshoot = "reshoot",
    }
}

words! {
    JudgedGrade {
        Pass = "pass",
        Warn = "warn",
        Reshoot = "reshoot",
    }
}

words! {
    HeadVerdict {
        Pass = "pass",
        Warn = "warn",
        CannotJudge = "cannot_judge",
        Incomplete = "incomplete",
        Reshoot = "reshoot",
    }
}

words! {
    Basis {
        RegulationDirect = "regulation_direct",
        RegulationByAnalogy = "regulation_by_analogy",
        Paper = "paper",
        VendorPractice = "vendor_practice",
        OurCalculation = "our_calculation",
        Estimate = "estimate",
    }
}

words! {
    ReshootBasis {
        RegulationDirect = "regulation_direct",
        RegulationByAnalogy = "regulation_by_analogy",
        Paper = "paper",
    }
}

words! {
    Metric {
        ObservationCount = "observation_count",
        Gsd = "gsd",
        ForwardOverlap = "forward_overlap",
        SideOverlap = "side_overlap",
        ForwardOverlapVsPlan = "forward_overlap_vs_plan",
        CourseGsdVsPlan = "course_gsd_vs_plan",
        AltitudeDeviation = "altitude_deviation",
        AdjacentScaleDiff = "adjacent_scale_diff",
        CameraTilt = "camera_tilt",
        DriftAngle = "drift_angle",
        SunElevation = "sun_elevation",
        Observed5plusShare = "observed_5plus_share",
        GnssFixType = "gnss_fix_type",
        RtkFixedShare = "rtk_fixed_share",
        GnssHAcc = "gnss_h_acc",
        GnssVAcc = "gnss_v_acc",
        GnssSatellites = "gnss_satellites",
        GnssHdop = "gnss_hdop",
        ShutterTimeSource = "shutter_time_source",
        ShutterCount = "shutter_count",
        ShutterSeq = "shutter_seq",
        Blur = "blur",
        ImageSharpness = "image_sharpness",
        ImageBrightness = "image_brightness",
        ExposureConfirmation = "exposure_confirmation",
        Terrain = "terrain",
        TiePoints = "tie_points",
        PointDensity = "point_density",
    }
}

words! {
    Unit {
        Count = "count",
        CmPerPx = "cm_per_px",
        Pct = "pct",
        PctPoints = "pct_points",
        Deg = "deg",
        M = "m",
        Px = "px",
        M2 = "m2",
        Ratio = "ratio",
        GreyLevel = "grey_level",
    }
}

words! {
    Comparison {
        Min = "min",
        Max = "max",
    }
}

words! {
    MeasuredReason {
        BelowMinimum = "below_minimum",
        AboveMaximum = "above_maximum",
        WithinLimit = "within_limit",
    }
}

words! {
    WarnReason {
        BelowMinimum = "below_minimum",
        AboveMaximum = "above_maximum",
        WithinUncertainty = "within_uncertainty",
        WeakBasisLimit = "weak_basis_limit",
        RuggedSiteDerived = "rugged_site_derived",
        CameraVfovAssumed = "camera_vfov_assumed",
        PointingAssumed = "pointing_assumed",
        SmallPatch = "small_patch",
        PhotoExcludedNearby = "photo_excluded_nearby",
        RegisteredRtkUnused = "registered_rtk_unused",
        CountMismatch = "count_mismatch",
        LineSystematicDeviation = "line_systematic_deviation",
        ReflightSeam = "reflight_seam",
        ReflightNotReconstructed = "reflight_not_reconstructed",
        AltitudeFrameInconsistent = "altitude_frame_inconsistent",
    }
}

words! {
    UnjudgedReason {
        CheckNotRun = "check_not_run",
        TerrainUnknown = "terrain_unknown",
        ExposureUnknown = "exposure_unknown",
        ExposureUnconfirmed = "exposure_unconfirmed",
        PhotoFilesMissingUnmapped = "photo_files_missing_unmapped",
        CaptureLinkMissing = "capture_link_missing",
        ShutterEventsMissing = "shutter_events_missing",
        CameraUnknown = "camera_unknown",
        ExtentUnknown = "extent_unknown",
        SingleLine = "single_line",
        SeamWithOtherSortie = "seam_with_other_sortie",
        ProfileNotSupported = "profile_not_supported",
        PoseUnknown = "pose_unknown",
        ShutterSeqMissing = "shutter_seq_missing",
        GimbalYawFrameInconsistent = "gimbal_yaw_frame_inconsistent",
        AltitudeFrameInconsistent = "altitude_frame_inconsistent",
        RateUnknown = "rate_unknown",
        SpeedUnknown = "speed_unknown",
        SurveyPolygonUnknown = "survey_polygon_unknown",
        NoRtkFix = "no_rtk_fix",
        RtkPartialFix = "rtk_partial_fix",
        ImageMetricsUnlinked = "image_metrics_unlinked",
        BlurRateSystematic = "blur_rate_systematic",
        ImagesUnregistered = "images_unregistered",
    }
}

words! {
    ReshootCause {
        Threshold = "threshold",
        NoImages = "no_images",
        ImagesUnusable = "images_unusable",
        ImagesUnregistered = "images_unregistered",
    }
}

words! {
    Capability {
        Rtk = "rtk",
        PpkRaw = "ppk_raw",
        ShutterFeedback = "shutter_feedback",
        ShutterSeq = "shutter_seq",
        ExposureTime = "exposure_time",
        GimbalAttitude = "gimbal_attitude",
        ImageMetrics = "image_metrics",
        Thumbnails = "thumbnails",
        Terrain = "terrain",
        CameraSensor = "camera_sensor",
        CaptureFiles = "capture_files",
        BatteryRate = "battery_rate",
    }
}

words! {
    CapabilityState {
        Available = "available",
        Degraded = "degraded",
        Unavailable = "unavailable",
        Unknown = "unknown",
    }
}

words! {
    CapabilityReason {
        NoRtkFix = "no_rtk_fix",
        RtkPartialFix = "rtk_partial_fix",
        NoGnssQualityChannel = "no_gnss_quality_channel",
        NoRawObservationFile = "no_raw_observation_file",
        Px4FeedbackSettingUnrecorded = "px4_feedback_setting_unrecorded",
        NoFeedbackRecord = "no_feedback_record",
        NoShutterSeq = "no_shutter_seq",
        NoExposureRecord = "no_exposure_record",
        NoGimbalChannel = "no_gimbal_channel",
        GimbalRateLow = "gimbal_rate_low",
        GimbalRateUnknown = "gimbal_rate_unknown",
        GimbalYawFrameInconsistent = "gimbal_yaw_frame_inconsistent",
        NoImageMetrics = "no_image_metrics",
        ImageMetricsUnlinked = "image_metrics_unlinked",
        ImageMetricsNotMeasured = "image_metrics_not_measured",
        NoThumbnails = "no_thumbnails",
        ThumbnailsNotCounted = "thumbnails_not_counted",
        TerrainNotLoaded = "terrain_not_loaded",
        TerrainCoarse = "terrain_coarse",
        ArmElevationInconsistent = "arm_elevation_inconsistent",
        ArmElevationUnknown = "arm_elevation_unknown",
        TerrainNodataFilled = "terrain_nodata_filled",
        CameraUnregistered = "camera_unregistered",
        CameraVfovAssumed = "camera_vfov_assumed",
        CaptureFilesAbsent = "capture_files_absent",
        BatteryRateUnreliable = "battery_rate_unreliable",
        NoBatteryChannel = "no_battery_channel",
    }
}

words! {
    CapabilityUnit {
        Hz = "hz",
        Share = "share",
        Count = "count",
        PctPerMin = "pct_per_min",
    }
}

words! {
    Requirement {
        RtkCameraPositions = "rtk_camera_positions",
        ExposureTime = "exposure_time",
        CaptureFiles = "capture_files",
    }
}

words! {
    Action {
        ReflightArea = "reflight_area",
        OperatorDecides = "operator_decides",
        ResumeMission = "resume_mission",
        JudgeWithSiblingSorties = "judge_with_sibling_sorties",
        GetTerrainPackage = "get_terrain_package",
        RegisterCamera = "register_camera",
        UpgradeOnboardSoftware = "upgrade_onboard_software",
        PlaceGcpOrRunPpk = "place_gcp_or_run_ppk",
        None = "none",
    }
}

words! {
    SourceId {
        UavRule132 = "uav_rule_13_2",
        UavRule133 = "uav_rule_13_3",
        UavRule14 = "uav_rule_14",
        UavRule15 = "uav_rule_15",
        AerialRule63 = "aerial_rule_6_3",
        AerialRule18 = "aerial_rule_18",
        AerialRule21 = "aerial_rule_21",
        AerialRule251 = "aerial_rule_25_1",
        AerialRule252 = "aerial_rule_25_2",
        AerialRule253 = "aerial_rule_25_3",
        AerialRule2512 = "aerial_rule_25_12",
        AerialRule2513 = "aerial_rule_25_13",
        AerialRule31 = "aerial_rule_31",
        Pix4dColmapMin5 = "pix4d_colmap_min5",
        Smith2018Koch2019 = "smith2018_koch2019",
        Decision20261023A2 = "decision_2026_10_23_a2",
        Ioli2021 = "ioli2021",
        Gerke2016 = "gerke2016",
        Oconnor2017 = "oconnor2017",
        Sieberth2014 = "sieberth2014",
        Burdziakowski2021 = "burdziakowski2021",
        Pix4dQualityReport = "pix4d_quality_report",
        OurEstimate = "our_estimate",
    }
}

words! {
    CheckName {
        Extent = "extent",
        Footprints = "footprints",
        Terrain = "terrain",
        Exposure = "exposure",
        Geometry = "geometry",
        Completeness = "completeness",
        Gnss = "gnss",
        PhotoQuality = "photo_quality",
        Reconstruction = "reconstruction",
        CourseEnds = "course_ends",
        Video = "video",
        Detections = "detections",
    }
}

words! {
    CheckState {
        Checked = "checked",
        Partial = "partial",
        Pending = "pending",
        NotAvailable = "not_available",
    }
}

words! {
    CheckReason {
        NoEventsFile = "no_events_file",
        NoShutterEvents = "no_shutter_events",
        NoClock = "no_clock",
        NoChannels = "no_channels",
        NoGnssQualityChannel = "no_gnss_quality_channel",
        CameraUnknown = "camera_unknown",
        CameraVfovAssumed = "camera_vfov_assumed",
        ReflightUnreadable = "reflight_unreadable",
        JudgmentFailed = "judgment_failed",
        GimbalYawFrameConflict = "gimbal_yaw_frame_conflict",
        PhotosWithoutShutter = "photos_without_shutter",
        ShuttersWithoutPhoto = "shutters_without_photo",
        NoPlan = "no_plan",
        PlanUnusable = "plan_unusable",
        PlanWithoutCapture = "plan_without_capture",
        PlanAltitudeNotHomeRelative = "plan_altitude_not_home_relative",
        ExtentUnknown = "extent_unknown",
        SingleLine = "single_line",
        SeamWithOtherSortie = "seam_with_other_sortie",
        ObliquePlan = "oblique_plan",
        TerrainNotLoaded = "terrain_not_loaded",
        TerrainCoarse = "terrain_coarse",
        ArmElevationInconsistent = "arm_elevation_inconsistent",
        ArmElevationUnknown = "arm_elevation_unknown",
        TerrainNodataFilled = "terrain_nodata_filled",
        AltitudeFrameInconsistent = "altitude_frame_inconsistent",
        BlurRateSystematic = "blur_rate_systematic",
        ExposureUnconfirmed = "exposure_unconfirmed",
        ShutterSeqMissing = "shutter_seq_missing",
        CheckNotRun = "check_not_run",
        ExposureUnknown = "exposure_unknown",
        SpeedUnknown = "speed_unknown",
        RateUnknown = "rate_unknown",
        TooFewPhotosForSharpness = "too_few_photos_for_sharpness",
        SurveyPolygonUnknown = "survey_polygon_unknown",
        NoImageMetrics = "no_image_metrics",
        ImageMetricsUnlinked = "image_metrics_unlinked",
        ImageMetricsNotMeasured = "image_metrics_not_measured",
        NoVideoFile = "no_video_file",
        VideoDecoderMissing = "video_decoder_missing",
        VideoUnreadable = "video_unreadable",
        VideoNotDownloaded = "video_not_downloaded",
        VideoStillComputing = "video_still_computing",
        FeaturelessVideo = "featureless_video",
        NoDetectionFile = "no_detection_file",
        TooManyDetectionFrames = "too_many_detection_frames",
        ReconstructionStillComputing = "reconstruction_still_computing",
        ReconstructionEngineMissing = "reconstruction_engine_missing",
        NoThumbnails = "no_thumbnails",
        TooFewThumbnails = "too_few_thumbnails",
        ReconstructionTimeout = "reconstruction_timeout",
        ReconstructionFailed = "reconstruction_failed",
        ReconstructionFewRegistered = "reconstruction_few_registered",
        ReconstructionSplit = "reconstruction_split",
        ReconstructionNotAligned = "reconstruction_not_aligned",
        ReconstructionFewAnchored = "reconstruction_few_anchored",
        ReconstructionAlignmentOff = "reconstruction_alignment_off",
        ThumbnailsPartial = "thumbnails_partial",
        SparseCloudEmpty = "sparse_cloud_empty",
        ReconstructionSeveralModels = "reconstruction_several_models",
    }
}

words! {
    ExposureConfirmation {
        Confirmed = "confirmed",
        UpperBound = "upper_bound",
    }
}

words! {
    ExposureSource {
        Feedback = "feedback",
        File = "file",
        TriggerOnly = "trigger_only",
    }
}

words! {
    GnssFixType {
        NoGps = "no_gps",
        NoFix = "no_fix",
        TwoD = "2d",
        ThreeD = "3d",
        Dgps = "dgps",
        RtkFloat = "rtk_float",
        RtkFixed = "rtk_fixed",
        Static = "static",
        Ppp = "ppp",
    }
}

words! {
    LaterItem {
        AbsoluteAccuracy = "absolute_accuracy",
        FleetSeam = "fleet_seam",
        CaptureLinkOrderOnly = "capture_link_order_only",
        TexturelessSurface = "textureless_surface",
        Occlusion = "occlusion",
    }
}

words! {
    Relevance {
        Yes = "yes",
        No = "no",
        Unknown = "unknown",
    }
}

words! {
    LaterWhy {
        NeedsCheckPoints = "needs_check_points",
        NeedsSiblingSorties = "needs_sibling_sorties",
        PlanHasNoSurveyIntent = "plan_has_no_survey_intent",
        SingleSortieSurvey = "single_sortie_survey",
        FilesMatchedByOrder = "files_matched_by_order",
        FilesNotMatched = "files_not_matched",
        NeedsImageMetrics = "needs_image_metrics",
        Needs3dModel = "needs_3d_model",
    }
}

words! {
    Profile {
        PublicSurvey = "public_survey",
    }
}

words! {
    TargetGsdSource {
        PlanIntent = "plan_intent",
        PlanAltitude = "plan_altitude",
    }
}

words! {
    Site {
        Normal = "normal",
        Rugged = "rugged",
    }
}

words! {
    Georeferencing {
        Gcp = "gcp",
        RtkNoGcp = "rtk_no_gcp",
    }
}

words! {
    SurfaceKind {
        Dem = "dem",
        Dsm = "dsm",
        HomePlane = "home_plane",
    }
}

words! {
    TimeBasis {
        FcUtcFit = "fc_utc_fit",
        FirstEpoch = "first_epoch",
    }
}

words! {
    FlightTimeReason {
        HomeUnknown = "home_unknown",
        PlannerRejected = "planner_rejected",
    }
}

words! {
    BatteryReason {
        BatteryRateUnreliable = "battery_rate_unreliable",
        NoBatteryChannel = "no_battery_channel",
        FlightTimeUnknown = "flight_time_unknown",
    }
}

words! {
    ReinspectionPlanReason {
        PlannerRejected = "planner_rejected",
        TooFewZones = "too_few_zones",
        TransitLayersShort = "transit_layers_short",
        MissionTooLarge = "mission_too_large",
        SeparationUnmet = "separation_unmet",
        PlanningTimeout = "planning_timeout",
        HomesTooClose = "homes_too_close",
        HomeElevationUnknown = "home_elevation_unknown",
        TerrainIncomplete = "terrain_incomplete",
        TerrainClearance = "terrain_clearance",
    }
}

words! {
    CameraSource {
        Registry = "registry",
        RegistryAfterFlight = "registry_after_flight",
        Unknown = "unknown",
    }
}

words! {
    CameraPointing {
        MeasuredGimbal = "measured_gimbal",
        BodyFixed = "body_fixed",
        AssumedNadir = "assumed_nadir",
    }
}

words! {
    PhotoIssueReason {
        PoseUnknown = "pose_unknown",
        Horizon = "horizon",
        AltitudeDeviation = "altitude_deviation",
        AdjacentScaleDiff = "adjacent_scale_diff",
        CameraTilt = "camera_tilt",
        DriftAngle = "drift_angle",
        RtkNotFixed = "rtk_not_fixed",
        Blur = "blur",
        ImageSharpness = "image_sharpness",
        ImageBrightness = "image_brightness",
        Unregistered = "unregistered",
    }
}

words! {
    VideoIssueKind {
        Black = "black",
        Frozen = "frozen",
        Missing = "missing",
        UnreadableFile = "unreadable_file",
    }
}

words! {
    VideoTimeBasis {
        SegmentEvent = "segment_event",
        SortieOpen = "sortie_open",
        ArmedAt = "armed_at",
    }
}

words! {
    CellReason {
        BelowMinimum = "below_minimum",
        AboveMaximum = "above_maximum",
        WithinUncertainty = "within_uncertainty",
        WeakBasisLimit = "weak_basis_limit",
        RuggedSiteDerived = "rugged_site_derived",
        CameraVfovAssumed = "camera_vfov_assumed",
        PointingAssumed = "pointing_assumed",
        SmallPatch = "small_patch",
        PhotoExcludedNearby = "photo_excluded_nearby",
        RegisteredRtkUnused = "registered_rtk_unused",
        CountMismatch = "count_mismatch",
        LineSystematicDeviation = "line_systematic_deviation",
        ReflightSeam = "reflight_seam",
        ReflightNotReconstructed = "reflight_not_reconstructed",
        AltitudeFrameInconsistent = "altitude_frame_inconsistent",
        CheckNotRun = "check_not_run",
        TerrainUnknown = "terrain_unknown",
        ExposureUnknown = "exposure_unknown",
        ExposureUnconfirmed = "exposure_unconfirmed",
        PhotoFilesMissingUnmapped = "photo_files_missing_unmapped",
        CaptureLinkMissing = "capture_link_missing",
        ShutterEventsMissing = "shutter_events_missing",
        CameraUnknown = "camera_unknown",
        ExtentUnknown = "extent_unknown",
        SingleLine = "single_line",
        SeamWithOtherSortie = "seam_with_other_sortie",
        ProfileNotSupported = "profile_not_supported",
        PoseUnknown = "pose_unknown",
        ShutterSeqMissing = "shutter_seq_missing",
        GimbalYawFrameInconsistent = "gimbal_yaw_frame_inconsistent",
        RateUnknown = "rate_unknown",
        SpeedUnknown = "speed_unknown",
        SurveyPolygonUnknown = "survey_polygon_unknown",
        NoRtkFix = "no_rtk_fix",
        RtkPartialFix = "rtk_partial_fix",
        ImageMetricsUnlinked = "image_metrics_unlinked",
        BlurRateSystematic = "blur_rate_systematic",
        ImagesUnregistered = "images_unregistered",
        Threshold = "threshold",
        NoImages = "no_images",
        ImagesUnusable = "images_unusable",
    }
}

impl From<WarnReason> for CellReason {
    fn from(reason: WarnReason) -> Self {
        match reason {
            WarnReason::BelowMinimum => Self::BelowMinimum,
            WarnReason::AboveMaximum => Self::AboveMaximum,
            WarnReason::WithinUncertainty => Self::WithinUncertainty,
            WarnReason::WeakBasisLimit => Self::WeakBasisLimit,
            WarnReason::RuggedSiteDerived => Self::RuggedSiteDerived,
            WarnReason::CameraVfovAssumed => Self::CameraVfovAssumed,
            WarnReason::PointingAssumed => Self::PointingAssumed,
            WarnReason::SmallPatch => Self::SmallPatch,
            WarnReason::PhotoExcludedNearby => Self::PhotoExcludedNearby,
            WarnReason::RegisteredRtkUnused => Self::RegisteredRtkUnused,
            WarnReason::CountMismatch => Self::CountMismatch,
            WarnReason::LineSystematicDeviation => Self::LineSystematicDeviation,
            WarnReason::ReflightSeam => Self::ReflightSeam,
            WarnReason::ReflightNotReconstructed => Self::ReflightNotReconstructed,
            WarnReason::AltitudeFrameInconsistent => Self::AltitudeFrameInconsistent,
        }
    }
}

impl From<UnjudgedReason> for CellReason {
    fn from(reason: UnjudgedReason) -> Self {
        match reason {
            UnjudgedReason::CheckNotRun => Self::CheckNotRun,
            UnjudgedReason::TerrainUnknown => Self::TerrainUnknown,
            UnjudgedReason::ExposureUnknown => Self::ExposureUnknown,
            UnjudgedReason::ExposureUnconfirmed => Self::ExposureUnconfirmed,
            UnjudgedReason::PhotoFilesMissingUnmapped => Self::PhotoFilesMissingUnmapped,
            UnjudgedReason::CaptureLinkMissing => Self::CaptureLinkMissing,
            UnjudgedReason::ShutterEventsMissing => Self::ShutterEventsMissing,
            UnjudgedReason::CameraUnknown => Self::CameraUnknown,
            UnjudgedReason::ExtentUnknown => Self::ExtentUnknown,
            UnjudgedReason::SingleLine => Self::SingleLine,
            UnjudgedReason::SeamWithOtherSortie => Self::SeamWithOtherSortie,
            UnjudgedReason::ProfileNotSupported => Self::ProfileNotSupported,
            UnjudgedReason::PoseUnknown => Self::PoseUnknown,
            UnjudgedReason::ShutterSeqMissing => Self::ShutterSeqMissing,
            UnjudgedReason::GimbalYawFrameInconsistent => Self::GimbalYawFrameInconsistent,
            UnjudgedReason::AltitudeFrameInconsistent => Self::AltitudeFrameInconsistent,
            UnjudgedReason::RateUnknown => Self::RateUnknown,
            UnjudgedReason::SpeedUnknown => Self::SpeedUnknown,
            UnjudgedReason::SurveyPolygonUnknown => Self::SurveyPolygonUnknown,
            UnjudgedReason::NoRtkFix => Self::NoRtkFix,
            UnjudgedReason::RtkPartialFix => Self::RtkPartialFix,
            UnjudgedReason::ImageMetricsUnlinked => Self::ImageMetricsUnlinked,
            UnjudgedReason::BlurRateSystematic => Self::BlurRateSystematic,
            UnjudgedReason::ImagesUnregistered => Self::ImagesUnregistered,
        }
    }
}

impl From<ReshootCause> for CellReason {
    fn from(reason: ReshootCause) -> Self {
        match reason {
            ReshootCause::Threshold => Self::Threshold,
            ReshootCause::NoImages => Self::NoImages,
            ReshootCause::ImagesUnusable => Self::ImagesUnusable,
            ReshootCause::ImagesUnregistered => Self::ImagesUnregistered,
        }
    }
}

impl SourceId {
    /// Each source has one basis: the drone rules and aerial rule 6③ apply directly, the other
    /// aerial rules by analogy.
    pub fn basis(self) -> Basis {
        match self {
            Self::UavRule132
            | Self::UavRule133
            | Self::UavRule14
            | Self::UavRule15
            | Self::AerialRule63 => Basis::RegulationDirect,
            Self::AerialRule18
            | Self::AerialRule21
            | Self::AerialRule251
            | Self::AerialRule252
            | Self::AerialRule253
            | Self::AerialRule2512
            | Self::AerialRule2513
            | Self::AerialRule31 => Basis::RegulationByAnalogy,
            Self::Pix4dColmapMin5 | Self::Decision20261023A2 | Self::Pix4dQualityReport => {
                Basis::VendorPractice
            }
            Self::Smith2018Koch2019
            | Self::Ioli2021
            | Self::Gerke2016
            | Self::Oconnor2017
            | Self::Sieberth2014
            | Self::Burdziakowski2021 => Basis::Paper,
            Self::OurEstimate => Basis::Estimate,
        }
    }
}

impl Metric {
    /// The unit of a metric that carries a value and a threshold. `None` for a metric that only
    /// comes as a cannot-judge row.
    pub fn unit(self) -> Option<Unit> {
        Some(match self {
            Self::ObservationCount
            | Self::GnssSatellites
            | Self::GnssHdop
            | Self::ShutterTimeSource
            | Self::ShutterCount
            | Self::ShutterSeq
            | Self::TiePoints => Unit::Count,
            Self::Gsd => Unit::CmPerPx,
            Self::ForwardOverlap
            | Self::SideOverlap
            | Self::CourseGsdVsPlan
            | Self::AltitudeDeviation
            | Self::AdjacentScaleDiff
            | Self::Observed5plusShare
            | Self::RtkFixedShare => Unit::Pct,
            Self::ForwardOverlapVsPlan => Unit::PctPoints,
            Self::CameraTilt | Self::DriftAngle | Self::SunElevation => Unit::Deg,
            Self::GnssHAcc | Self::GnssVAcc => Unit::M,
            Self::Blur => Unit::Px,
            Self::ImageSharpness | Self::PointDensity => Unit::Ratio,
            Self::ImageBrightness => Unit::GreyLevel,
            Self::GnssFixType | Self::ExposureConfirmation | Self::Terrain => return None,
        })
    }
}

impl Verdict {
    /// The action a measured grade asks for. A cannot-judge cell takes its action from the
    /// reason instead ([`UnjudgedReason::action`]).
    pub fn measured_action(self) -> Option<Action> {
        match self {
            Self::Pass => Some(Action::None),
            Self::Warn => Some(Action::OperatorDecides),
            Self::Reshoot => Some(Action::ReflightArea),
            Self::CannotJudge => None,
        }
    }
}

impl UnjudgedReason {
    pub fn action(self) -> Action {
        match self {
            Self::TerrainUnknown => Action::GetTerrainPackage,
            Self::ExposureUnknown
            | Self::ExposureUnconfirmed
            | Self::PhotoFilesMissingUnmapped
            | Self::CaptureLinkMissing
            | Self::ShutterEventsMissing
            | Self::ShutterSeqMissing
            | Self::GimbalYawFrameInconsistent
            | Self::RateUnknown
            | Self::SpeedUnknown => Action::UpgradeOnboardSoftware,
            Self::CameraUnknown => Action::RegisterCamera,
            Self::SeamWithOtherSortie => Action::JudgeWithSiblingSorties,
            Self::PoseUnknown
            | Self::AltitudeFrameInconsistent
            | Self::BlurRateSystematic
            | Self::ImagesUnregistered => Action::OperatorDecides,
            Self::NoRtkFix | Self::RtkPartialFix => Action::PlaceGcpOrRunPpk,
            Self::CheckNotRun
            | Self::ExtentUnknown
            | Self::SingleLine
            | Self::ProfileNotSupported
            | Self::SurveyPolygonUnknown
            | Self::ImageMetricsUnlinked => Action::None,
        }
    }
}
