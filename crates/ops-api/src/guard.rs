//! Spec appendix B: maintenance and write operations refuse a vehicle that is armed or whose armed
//! state is not known. Every call site names itself with a [`GuardSite`], and the site alone picks
//! the policy, so a caller cannot pair a site with a looser rule.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::link::LinkState;
use crate::time::{Clock, Freshness};
use crate::vehicle::{Armed, ArmedBasis, Sysid, VehicleSnapshot, VehicleStates};

/// Config paths a push may change while armed, when every changed path is under one of them.
pub const CONFIG_LIVE_PREFIXES: &[&str] = &["ai.", "payload.camera."];

/// AI task profile paths that may change while armed.
pub const AI_PROFILE_LIVE_PREFIXES: &[&str] = &["ai."];

/// How long flight log retrieval trusts the last disarm while telemetry is silent. Kept from the
/// old GCS by name until the G6 demo decides (plan decision 4).
pub const GROUND_RETRIEVAL_TRUST: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GuardPolicy {
    /// Refuse armed, armed unknown, stale, link lost, and untrusted identity.
    Maintenance,
    /// `Maintenance`, except a change confined to these path prefixes is always allowed.
    AirborneKeys(&'static [&'static str]),
    /// The old flight log retrieval rule: trust a disarm for 120 s, and allow a vehicle whose link
    /// is lost and whose armed sample is no longer fresh, unless that sample came from an arm ACK.
    /// An untrusted identity still refuses.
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
    ListenerLostHold => GuardPolicy::Maintenance,
    BackgroundDefer => GuardPolicy::Maintenance,
    LinkRemoveSoleRoute => GuardPolicy::Maintenance,
    OnboardFenceUpload => GuardPolicy::Maintenance,
    OnboardFenceClear => GuardPolicy::Maintenance,
    MissionSafetyPush => GuardPolicy::Maintenance,
    Unpair => GuardPolicy::Maintenance,
    RegistryDelete => GuardPolicy::Maintenance,
    ConfigPush => GuardPolicy::AirborneKeys(CONFIG_LIVE_PREFIXES),
    ProfileFanOut => GuardPolicy::Maintenance,
    SigningStage => GuardPolicy::Maintenance,
    SigningEnforce => GuardPolicy::Maintenance,
    SigningRelax => GuardPolicy::Maintenance,
    SigningRotate => GuardPolicy::Maintenance,
    SigningRotateResume => GuardPolicy::Maintenance,
    CompanionProvisioning => GuardPolicy::Maintenance,
    ParamWrite => GuardPolicy::Maintenance,
    EscCalibration => GuardPolicy::Maintenance,
    CalibrationStart => GuardPolicy::Maintenance,
    CalibrationRcApply => GuardPolicy::Maintenance,
    AutopilotReboot => GuardPolicy::Maintenance,
    SetupWizardApply => GuardPolicy::Maintenance,
    BaselineApply => GuardPolicy::Maintenance,
    AiProfileApply => GuardPolicy::AirborneKeys(AI_PROFILE_LIVE_PREFIXES),
    AiActivate => GuardPolicy::Maintenance,
    Ota => GuardPolicy::Maintenance,
    FlightLogRetrieval => GuardPolicy::GroundRetrieval,
    FieldAnalysis => GuardPolicy::Maintenance,
    SortieRelease => GuardPolicy::Maintenance,
    AssistantCardExecute => GuardPolicy::Maintenance,
    BackupRun => GuardPolicy::Maintenance,
    RestoreRestart => GuardPolicy::Maintenance,
    ShellQuit => GuardPolicy::Maintenance,
    Upgrade => GuardPolicy::Maintenance,
}

/// A dotted config path such as `ai.model`. Never empty, every segment non-empty with no
/// leading or trailing whitespace, no `/` and no NUL.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConfigPath(String);

impl ConfigPath {
    pub fn new(value: &str) -> Option<Self> {
        let valid = !value.contains(['/', '\0'])
            && value
                .split('.')
                .all(|segment| !segment.is_empty() && segment.trim() == segment);
        valid.then(|| Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A set of vehicles that is never empty, so a scope always names at least one vehicle.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SysidSet(BTreeSet<Sysid>);

impl SysidSet {
    pub fn one(sysid: Sysid) -> Self {
        Self(BTreeSet::from([sysid]))
    }

    pub fn new(sysids: impl IntoIterator<Item = Sysid>) -> Option<Self> {
        let set: BTreeSet<Sysid> = sysids.into_iter().collect();
        (!set.is_empty()).then_some(Self(set))
    }

    pub fn iter(&self) -> impl Iterator<Item = Sysid> + '_ {
        self.0.iter().copied()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GuardScope {
    Vehicles(SysidSet),
    /// Every vehicle the core knows at the moment of the check.
    AllVehicles,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockReason {
    /// Last seen armed, however old that observation is.
    Armed,
    /// Never observed, not known to the core, or observed through an identity state that does not
    /// trust it (conflict, or a kept board heard on no trusted link).
    ArmedUnknown,
    /// Last seen disarmed, but too long ago to trust.
    Stale,
    /// No live route: lost, or never seen.
    LinkLost,
}

impl BlockReason {
    pub fn as_str(self) -> &'static str {
        match self {
            BlockReason::Armed => "armed",
            BlockReason::ArmedUnknown => "armed_unknown",
            BlockReason::Stale => "stale",
            BlockReason::LinkLost => "link_lost",
        }
    }
}

/// A blocked vehicle a site lets the operator act on by typing its name. It is what a 409
/// `confirm_required { vehicle_name, reason }` asks for, and what the audit row of the confirmed
/// operation records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirmation {
    pub vehicle_name: String,
    pub reason: BlockReason,
}

impl Confirmation {
    /// `Ok` when `confirm` is exactly the vehicle's name; otherwise `Err` with the confirmation to
    /// ask for.
    pub fn given(self, confirm: Option<&str>) -> Result<Confirmation, Confirmation> {
        if confirm == Some(self.vehicle_name.as_str()) {
            Ok(self)
        } else {
            Err(self)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Blocker {
    pub sysid: Sysid,
    pub reason: BlockReason,
}

/// `Blocked` lists every refused vehicle in sysid order, never empty.
///
/// A decision is not a permit. It describes the fleet at the moment of the check, and a vehicle
/// can arm before the write lands. Check right before each write, and re-check during a long
/// operation (OTA re-checks before every step that touches the vehicle).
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
        let policy = site.policy();
        let fleet = self.states.subscribe().borrow().clone();
        let now = self.clock.now().mono;
        let block = |sysid: Sysid| {
            refusal(policy, fleet.get(&sysid).map(Arc::as_ref), now)
                .map(|reason| Blocker { sysid, reason })
        };
        let blockers: Vec<Blocker> = match scope {
            GuardScope::Vehicles(sysids) => sysids.iter().filter_map(block).collect(),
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
    ///
    /// A live-only change does not read vehicle state at all. Armed, unknown, stale, lost and
    /// conflicted vehicles all pass, on purpose. Those paths are the ones appendix B allows to
    /// change in flight.
    pub fn check_changed_keys(
        &self,
        site: GuardSite,
        scope: &GuardScope,
        changed: &[ConfigPath],
    ) -> GuardDecision {
        if let GuardPolicy::AirborneKeys(prefixes) = site.policy()
            && !changed.is_empty()
            && changed.iter().all(|path| {
                prefixes
                    .iter()
                    .any(|prefix| path.as_str().starts_with(prefix))
            })
        {
            return GuardDecision::Clear;
        }
        self.check(site, scope)
    }
}

/// Why `policy` refuses `vehicle` at `now`, or `None` when it may proceed. A vehicle the core does
/// not know, and one whose observations its identity state does not trust, are unknown under every
/// policy.
fn refusal(
    policy: GuardPolicy,
    vehicle: Option<&VehicleSnapshot>,
    now: Instant,
) -> Option<BlockReason> {
    let Some(vehicle) = vehicle else {
        return Some(BlockReason::ArmedUnknown);
    };
    if !vehicle.identity.observations_trusted() {
        return Some(BlockReason::ArmedUnknown);
    }
    match policy {
        GuardPolicy::Maintenance | GuardPolicy::AirborneKeys(_) => maintenance(vehicle, now),
        GuardPolicy::GroundRetrieval => ground_retrieval(vehicle, now),
    }
}

fn maintenance(vehicle: &VehicleSnapshot, now: Instant) -> Option<BlockReason> {
    let armed = vehicle.armed.as_of(now);
    if let Freshness::Fresh {
        value: (Armed::Armed, _),
        ..
    }
    | Freshness::Stale {
        value: (Armed::Armed, _),
        ..
    } = armed
    {
        return Some(BlockReason::Armed);
    }
    if !matches!(vehicle.link, LinkState::Alive { .. }) {
        return Some(BlockReason::LinkLost);
    }
    match armed {
        Freshness::Unknown => Some(BlockReason::ArmedUnknown),
        Freshness::Stale { .. } => Some(BlockReason::Stale),
        Freshness::Fresh { .. } => None,
    }
}

/// A lost link counts as down only once the armed sample has gone stale too, as in the old GCS, so
/// a vehicle still reporting armed is never cleared by a link drop.
fn ground_retrieval(vehicle: &VehicleSnapshot, now: Instant) -> Option<BlockReason> {
    let observed = vehicle.armed.value().copied();
    if observed == Some((Armed::Armed, ArmedBasis::CommandAck)) {
        return Some(BlockReason::Armed);
    }
    let link_down = matches!(vehicle.link, LinkState::Lost { .. })
        && !matches!(vehicle.armed.as_of(now), Freshness::Fresh { .. });
    if link_down {
        return None;
    }
    match observed {
        None => Some(BlockReason::ArmedUnknown),
        Some((Armed::Armed, _)) => Some(BlockReason::Armed),
        Some((Armed::Disarmed, _)) => match vehicle.armed.age(now) {
            Some(age) if age <= GROUND_RETRIEVAL_TRUST => None,
            _ => Some(BlockReason::Stale),
        },
    }
}
