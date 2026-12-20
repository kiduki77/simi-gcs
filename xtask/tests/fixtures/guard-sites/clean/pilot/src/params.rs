use ops_api::guard::{ArmedGuard, GuardSite};

const SITE: GuardSite = GuardSite::ParamWrite;

pub fn write(guard: &ArmedGuard) -> bool {
    guard.check(SITE)
}

#[cfg(test)]
mod tests {
    #[test]
    fn b_site_param_write() {
        assert!(super::write(&ops_api::guard::ArmedGuard));
    }
}
