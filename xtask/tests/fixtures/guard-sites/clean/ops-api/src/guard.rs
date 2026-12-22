#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardPolicy {
    Maintenance,
}

macro_rules! guard_sites {
    ($($site:ident => $policy:expr,)+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum GuardSite {
            $($site,)+
        }

        impl GuardSite {
            pub const ALL: &'static [GuardSite] = &[$(GuardSite::$site,)+];
        }
    };
}

guard_sites! {
    FenceUpload => GuardPolicy::Maintenance,
    ParamWrite => GuardPolicy::Maintenance,
    AssistantCardExecute => GuardPolicy::Maintenance,
    ShellQuit => GuardPolicy::Maintenance,
    Upgrade => GuardPolicy::Maintenance,
}

pub struct ArmedGuard;

impl ArmedGuard {
    pub fn check(&self, site: GuardSite) -> bool {
        GuardSite::ALL.contains(&site)
    }
}
