use ops_api::guard::{ArmedGuard, GuardSite};

pub fn upload(guard: &ArmedGuard) -> bool {
    guard.check(GuardSite::FenceUpload)
}
