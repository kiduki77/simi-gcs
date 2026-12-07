//! Spec appendix B: maintenance and write operations refuse a vehicle that is armed or whose armed
//! state is not known. Every call site names itself with a [`GuardSite`], and the site alone picks
//! the policy, so a caller cannot pair a site with a looser rule.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::link::LinkState;
use crate::time::{Clock, Fresh};
use crate::vehicle::{Armed, ArmedBasis, IdentityState, Sysid, VehicleSnapshot, VehicleStates};

/// Config paths a push may change while armed, when every changed path is under one of them.
pub const CONFIG_LIVE_PREFIXES: &[&str] = &["ai.", "payload.camera."];

/// AI task profile paths that may change while armed.
pub const AI_PROFILE_LIVE_PREFIXES: &[&str] = &["ai."];

/// How long flight log retrieval trusts the last disarm while telemetry is silent. Kept from the
/// old GCS by name until the G6 demo decides (plan decision 4).
pub const GROUND_RETRIEVAL_TRUST: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GuardPolicy {
    /// Refuse armed, armed unknown, stale, link lost, and identity conflict.
    Maintenance,
    /// `Maintenance`, except a change confined to these path prefixes is always allowed.
    AirborneKeys(&'static [&'static str]),
    /// The old flight log retrieval rule: trust a disarm for 120 s, and allow a vehicle whose link
    /// is lost unless the last armed value came from an arm ACK.
    GroundRetrieval,
}

macro_rules! guard_sites {
    ($($site:ident => $policy:expr,)+) => {
        /// Every place that must pass the guard (plan, appendix B site table). Adding a site here
        /// is the only way to give it a policy.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum GuardSite {
            $($site,)+
        }

        impl GuardSite {
            pub const ALL: &'static [GuardSite] = &[$(GuardSite::$site,)+];

            pub const fn policy(self) -> GuardPolicy {
                match self {
                    $(GuardSite::$site => $policy,)+
                }
            }
        }
    };
}

guard_sites! {
    FirstRunRestart => GuardPolicy::Maintenance,
    FirstRunReset => GuardPolicy::Maintenance,
    FixedEndpointRemove => GuardPolicy::Maintenance,
    LinkRemoveSoleRoute => GuardPolicy::Maintenance,
    OnboardFenceClear => GuardPolicy::Maintenance,
    Unpair => GuardPolicy::Maintenance,
    RegistryDelete => GuardPolicy::Maintenance,
    ConfigPush => GuardPolicy::AirborneKeys(CONFIG_LIVE_PREFIXES),
    ProfileFanOut => GuardPolicy::Maintenance,
    SigningStage => GuardPolicy::Maintenance,
    SigningEnforce => GuardPolicy::Maintenance,
    CompanionProvisioning => GuardPolicy::Maintenance,
    ParamWrite => GuardPolicy::Maintenance,
    EscCalibration => GuardPolicy::Maintenance,
    CalibrationStart => GuardPolicy::Maintenance,
    CalibrationRcApply => GuardPolicy::Maintenance,
    AutopilotReboot => GuardPolicy::Maintenance,
    SetupWizardApply => GuardPolicy::Maintenance,
    SetupWizardReset => GuardPolicy::Maintenance,
    BaselineApply => GuardPolicy::Maintenance,
    AiProfileApply => GuardPolicy::AirborneKeys(AI_PROFILE_LIVE_PREFIXES),
    AiRollout => GuardPolicy::Maintenance,
    Ota => GuardPolicy::Maintenance,
    FlightLogRetrieval => GuardPolicy::GroundRetrieval,
    AssistantCardExecute => GuardPolicy::Maintenance,
    BackupRun => GuardPolicy::Maintenance,
    RestoreRestart => GuardPolicy::Maintenance,
    ShellQuit => GuardPolicy::Maintenance,
    Upgrade => GuardPolicy::Maintenance,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GuardScope {
    Vehicles(BTreeSet<Sysid>),
    /// Every vehicle the core knows at the moment of the check.
    AllVehicles,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockReason {
    /// Last seen armed, however old that observation is.
    Armed,
    /// Never observed, not known to the core, or observed through a sysid identity conflict.
    ArmedUnknown,
    /// Last seen disarmed, but too long ago to trust.
    Stale,
    /// No live route: lost, or never seen.
    LinkLost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Blocker {
    pub sysid: Sysid,
    pub reason: BlockReason,
}

/// `Blocked` lists every refused vehicle in sysid order, never empty.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GuardDecision {
    Clear,
    Blocked(Vec<Blocker>),
}

#[derive(Clone)]
pub struct ArmedGuard {
    states: Arc<dyn VehicleStates>,
    clock: Arc<dyn Clock>,
}

impl ArmedGuard {
    pub fn new(states: Arc<dyn VehicleStates>, clock: Arc<dyn Clock>) -> Self {
        Self { states, clock }
    }

    pub fn check(&self, site: GuardSite, scope: &GuardScope) -> GuardDecision {
        let rule = match site.policy() {
            GuardPolicy::Maintenance | GuardPolicy::AirborneKeys(_) => maintenance,
            GuardPolicy::GroundRetrieval => ground_retrieval,
        };
        let fleet = self.states.subscribe().borrow().clone();
        let now = self.clock.now().mono;
        let block = |sysid: Sysid| {
            rule(fleet.get(&sysid).map(Arc::as_ref), now).map(|reason| Blocker { sysid, reason })
        };
        let blockers: Vec<Blocker> = match scope {
            GuardScope::Vehicles(sysids) => sysids.iter().copied().filter_map(block).collect(),
            GuardScope::AllVehicles => fleet.keys().copied().filter_map(block).collect(),
        };
        if blockers.is_empty() {
            GuardDecision::Clear
        } else {
            GuardDecision::Blocked(blockers)
        }
    }

    /// [`ArmedGuard::check`] for a change described by the config paths it touches. A site with an
    /// `AirborneKeys` policy is clear when there is at least one path and every path is under its
    /// prefixes. Any other change, or any other site, gets the plain check.
    pub fn check_changed_keys<S: AsRef<str>>(
        &self,
        site: GuardSite,
        scope: &GuardScope,
        changed: &[S],
    ) -> GuardDecision {
        if let GuardPolicy::AirborneKeys(prefixes) = site.policy()
            && !changed.is_empty()
            && changed.iter().all(|path| {
                prefixes
                    .iter()
                    .any(|prefix| path.as_ref().starts_with(prefix))
            })
        {
            return GuardDecision::Clear;
        }
        self.check(site, scope)
    }
}

fn maintenance(vehicle: Option<&VehicleSnapshot>, now: Instant) -> Option<BlockReason> {
    let Some(vehicle) = vehicle else {
        return Some(BlockReason::ArmedUnknown);
    };
    let armed = vehicle.armed.as_of(now);
    if let Fresh::Fresh {
        value: (Armed::Armed, _),
        ..
    }
    | Fresh::Stale {
        value: (Armed::Armed, _),
        ..
    } = armed
    {
        return Some(BlockReason::Armed);
    }
    if !matches!(vehicle.link, LinkState::Alive { .. }) {
        return Some(BlockReason::LinkLost);
    }
    if let IdentityState::Conflict { .. } = vehicle.identity {
        return Some(BlockReason::ArmedUnknown);
    }
    match armed {
        Fresh::Unknown => Some(BlockReason::ArmedUnknown),
        Fresh::Stale { .. } => Some(BlockReason::Stale),
        Fresh::Fresh { .. } => None,
    }
}

fn ground_retrieval(vehicle: Option<&VehicleSnapshot>, now: Instant) -> Option<BlockReason> {
    let Some(vehicle) = vehicle else {
        return Some(BlockReason::ArmedUnknown);
    };
    let observed = vehicle.armed.value().copied();
    if observed == Some((Armed::Armed, ArmedBasis::CommandAck)) {
        return Some(BlockReason::Armed);
    }
    if let LinkState::Lost { .. } = vehicle.link {
        return None;
    }
    match observed {
        None => Some(BlockReason::ArmedUnknown),
        Some((Armed::Armed, _)) => Some(BlockReason::Armed),
        Some((Armed::Disarmed, _)) => {
            let too_old = vehicle
                .armed
                .age(now)
                .is_some_and(|age| age > GROUND_RETRIEVAL_TRUST);
            too_old.then_some(BlockReason::Stale)
        }
    }
}
