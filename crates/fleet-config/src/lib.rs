//! Fleet configuration the GCS owns. For now, site and RTK profiles (spec FLT-17, FLT-18) and
//! the site each vehicle works at.

mod error;
mod profiles;
mod routes;

pub use error::ProfileError;
pub use profiles::{
    DEFAULT_NTRIP_PORT, NAMING_PLACEHOLDER, Profiles, RtkDeleted, RtkPasswordChange, RtkProfile,
    RtkProfileDraft, RtkProfileId, SiteDeleted, SiteProfile, SiteProfileDraft, SiteProfileId,
    VehicleSite, VehiclesGo, release_vehicle,
};

pub const MIGRATIONS: simi_store::MigrationSet =
    simi_store::migrations!("fleet_config", ["0001_profiles"]);
