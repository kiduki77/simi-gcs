//! Fleet configuration the GCS owns: site and RTK profiles (spec FLT-17, FLT-18), the site each
//! vehicle works at, and each vehicle's companion config with its approval and push (FLT-21,
//! FLT-22), and runs that change many vehicles one at a time (FLT-20), companion provisioning
//! among them (FLT-26), and detection work profiles with each vehicle's assignment (DEP-07,
//! DEP-09).

mod approval;
pub mod desired;
mod error;
mod fan_out;
mod job;
mod profiles;
mod provisioning;
mod push;
mod routes;
mod run;
mod signing;
mod work_profile;

pub use approval::ApprovalView;
pub use error::{ConfigPushError, ProfileError, RunError, WorkProfileError};
pub use job::{ConfigJob, ConfigJobs, JobState, NotApplied, UnknownReason};
pub use profiles::{
    DEFAULT_NTRIP_PORT, NAMING_PLACEHOLDER, Profiles, RtkDeleted, RtkPasswordChange, RtkProfile,
    RtkProfileDraft, RtkProfileId, SiteDeleted, SiteProfile, SiteProfileDraft, SiteProfileId,
    VehicleSite, VehiclesGo, WorkProfileId, release_vehicle,
};
pub use push::{
    AgentAnswer, ApproveRequest, Companion, Companions, ConfigPreview, ConfigPreviewRequest,
    ConfigState, ConfigStatus, DocumentView, GuardReason, GuardView, OutgoingJob, PushRequest,
    SecretSync, SendFailure, Timing, Unreachable, VehicleConfigs, config_push_guard,
};

pub use desired::LinkSettings;
pub use provisioning::{
    Provisioners, ProvisioningFailure, ProvisioningJobState, ProvisioningOrder, ProvisioningTiming,
};
pub use run::{
    Exclusion, KEPT_RUNS, MAX_PLANS, MAX_STEPS, PLAN_TTL, Run, RunKind, RunList, RunPreview,
    RunState, RunStep, Runs, StartRun, StepOutcome, Target, Verdict,
};
pub use signing::{
    ALERT_KEY_MISSING, ALERT_ROTATION_NEEDS_ACK, Delivery, LinkRefused, SigningAction,
    SigningLinks, SigningRoute, SigningState, SigningTiming, SigningView, Stage, VehicleSignings,
    next_stage, signing_table,
};
pub use simi_wire::ai::TASK_PROFILE_PATH;
pub use work_profile::{
    Applied, ApplyRefusal, ApplyVerdict, AssignRequest, AssignedProfile, Assignment,
    DEFAULT_WORKLOAD, ModelLabels, ModelsUnavailable, PROFILE_APPLY_WINDOW, RegionMode, RoiBox,
    RoiRegion, RunningProfile, TargetRevision, WorkProfile, WorkProfileBody, WorkProfileDraft,
    WorkProfileOutputs, WorkProfileRevision, WorkProfileUpdate, WorkProfiles, judge,
};

pub const MIGRATIONS: simi_store::MigrationSet = simi_store::migrations!(
    "fleet_config",
    [
        "0001_profiles",
        "0002_vehicle_config",
        "0003_runs",
        "0004_vehicle_signing",
        "0005_work_profiles"
    ]
);

/// Every error type of this crate with its `parity/error_semantics/table.tsv` claims.
pub fn error_situations() -> Vec<simi_http::ErrorSituations> {
    vec![
        simi_http::situations_of::<crate::error::ConfigPushError>(),
        simi_http::situations_of::<crate::error::ProfileError>(),
        simi_http::situations_of::<crate::error::RunError>(),
        simi_http::situations_of::<crate::error::WorkProfileError>(),
    ]
}
