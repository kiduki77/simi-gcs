//! The companion config the GCS wants on a vehicle (spec FLT-21). The GCS owns a few fields of
//! the vehicle's config document: its sysid and name from the registry, and video and RTK from
//! the site the vehicle works at. Every other field belongs to the vehicle, so the desired
//! document is the agent's own report with the owned fields replaced. Without a report there is
//! nothing to compose on: filling unknown fields with defaults would push a document that loses
//! the vehicle's serial ports.
//!
//! The document carries `credential_ref` names only. Passwords travel sealed beside it, and only
//! for references the GCS put there itself. A reference the vehicle's own document names is the
//! vehicle's: the GCS never looks it up, so a vehicle cannot name another site's secret and get it.

use std::collections::BTreeMap;

use ops_api::{GcsHost, GcsHostRefusal, Sysid};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use simi_wire::ai::TASK_PROFILE_PATH;
use simi_wire::config_digest::{
    AiSection, CameraKind, ConfigDigest, DIGEST_EXCLUDES, DesiredConfig, GcsMode,
    LIVE_APPLY_PREFIXES, MavlinkSection, MavlinkSigningSection, NetworkKind, NtripSection,
    RTK_SECRET_PREFIX, TaskProfile,
};
use utoipa::ToSchema;

use crate::{RtkProfile, SiteProfile};

/// What a push restarts on a vehicle unless only live paths change: the drone's
/// `PUSH_RESTART_UNITS`, in its order.
pub const VEHICLE_RESTART_UNITS: [&str; 7] = [
    "dxsky-link",
    "dxsky-sysid",
    "dxsky-agent",
    "dxsky-camera",
    "dxsky-record",
    "dxsky-rtk",
    "dxsky-video",
];
/// What a push restarts in a simulator container.
pub const CONTAINER_RESTART_UNITS: [&str; 2] = ["dxsky-agent", "dxsky-record"];

/// `GET /api/v1/config` as the agent answers it.
#[derive(Debug, Clone, Deserialize)]
pub struct AgentReport {
    /// What the vehicle says its document hashes to. Empty when it has none.
    pub digest: String,
    /// The public fields of the document, `None` when there is none or it does not validate.
    pub document: Option<Value>,
    pub document_error: Option<String>,
    /// The installed secrets by reference: versions and digests, never values.
    #[serde(default, rename = "secrets_meta")]
    pub secrets: BTreeMap<String, InstalledSecret>,
    pub push_enabled: bool,
    pub runtime: Option<AgentRuntime>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct InstalledSecret {
    pub version: u64,
    pub installed_digest: String,
}

/// Set when the companion runs as a simulator container, which takes only `mutable_paths`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AgentRuntime {
    pub kind: String,
    #[serde(default)]
    pub mutable_paths: Vec<String>,
}

impl AgentRuntime {
    fn is_container(&self) -> bool {
        self.kind == "container"
    }
}

/// What the GCS owns of one vehicle's config.
#[derive(Debug, Clone)]
pub struct Owned {
    pub sysid: Sysid,
    pub name: String,
    /// The site the vehicle works at and its RTK profile, if the site names one.
    pub site: Option<(SiteProfile, Option<RtkProfile>)>,
    /// The vehicle's own MAVLink signing key, when its companion is how it gets the key.
    pub signing: Option<OwnedSigning>,
    /// Link fields one preview and its push change, as the connection wizard proposed them.
    pub link: Option<LinkSettings>,
    /// The vehicle's work profile, when the GCS has one to set or one to clear.
    pub ai: Option<OwnedAi>,
}

/// The task profile the GCS wants on a vehicle, and whether its agent takes one.
#[derive(Debug, Clone)]
pub struct OwnedAi {
    /// `None` clears the vehicle's profile.
    pub profile: Option<TaskProfile>,
    /// The agent says it takes task profiles. `None` is unknown.
    pub profiles_supported: Option<bool>,
    /// The agent says it takes regions in them.
    pub regions_supported: Option<bool>,
}

/// Link fields of the vehicle's own config to change in one push (spec FLT-25). The fields stay
/// the vehicle's: the GCS does not keep them, so the next preview without them leaves the values
/// the push set. `None` leaves a field as the vehicle has it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LinkSettings {
    /// `lan`, `lte`, `ethernet` or `vpn`.
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub network_kind: Option<NetworkKind>,
    /// `discovered`, or `manual` with `gcs_host`.
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub gcs_mode: Option<GcsMode>,
    #[serde(default)]
    pub gcs_host: Option<String>,
}

/// One vehicle's signing key as its config names it. Never another vehicle's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedSigning {
    pub reference: String,
    pub version: u32,
}

/// What the caller should know before a push: a part of the owned config the composition left
/// as the vehicle has it, or a change that can cut the GCS off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConfigWarning {
    /// The site uses video and the vehicle has no camera. Only the vehicle picks its camera.
    VideoCameraMissing,
    /// The site uses no video and the vehicle has a camera, which the GCS does not remove.
    VideoCameraLocal,
    /// The site records onboard and the vehicle's camera cannot.
    VideoRecordUnsupported,
    /// The site needs RTK, names no caster, and the vehicle has none.
    RtkCasterMissing,
    /// The push changes `gcs.*` or `network.kind`. If the new link does not reach the GCS, the
    /// vehicle drops out and appendix B refuses every push that could undo it, so the change is
    /// fixed on site. The push must confirm it with `confirm_link_change`.
    LinkChangeMayDisconnect,
    /// The vehicle is assigned a work profile and its agent does not take one, or has not said
    /// it does. The profile is left as the vehicle has it.
    AiTaskProfileUnsupported,
    /// The assigned profile has regions and the vehicle's agent does not take them.
    AiTaskRegionsUnsupported,
}

/// Why no desired document exists for a vehicle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum NoDesired {
    /// The composed document breaks a rule of the vehicle's model.
    DesiredInvalid { field: String, problem: String },
    /// A simulator container takes only some paths, and the GCS wants others changed.
    ContainerUnsupported { paths: Vec<String> },
}

/// The desired document and the owned fields it could not set.
#[derive(Debug, Clone)]
pub struct Composed {
    pub document: DesiredConfig,
    pub digest: ConfigDigest,
    pub warnings: Vec<ConfigWarning>,
    /// The secret references this composition wrote into the document. The only ones a push may
    /// deliver.
    pub secrets: Vec<ComposedSecret>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposedSecret {
    /// The path of the field naming the secret.
    pub path: &'static str,
    pub reference: String,
}

/// The agent's document with every owned field the GCS knows put in place.
pub fn compose(
    actual: &DesiredConfig,
    runtime: Option<&AgentRuntime>,
    owned: &Owned,
) -> Result<Composed, NoDesired> {
    let mut document = actual.clone();
    let mut warnings = Vec::new();
    let mut secrets = Vec::new();
    document.vehicle.sysid = owned.sysid.get();
    document.vehicle.name.clone_from(&owned.name);
    if let Some(link) = &owned.link {
        apply_link(&mut document, link)?;
    }
    if let Some((site, rtk)) = &owned.site {
        warnings.extend(apply_video(&mut document, site));
        match apply_rtk(&mut document, site, rtk.as_ref()) {
            Rtk::Warning(warning) => warnings.push(warning),
            Rtk::Secret(reference) => secrets.push(ComposedSecret {
                path: "rtk.ntrip.credential_ref",
                reference,
            }),
            Rtk::Unchanged => {}
        }
    }
    if let Some(ai) = &owned.ai {
        warnings.extend(apply_ai(&mut document, ai));
    }
    if let Some(signing) = &owned.signing {
        let section = document
            .mavlink
            .get_or_insert(MavlinkSection { signing: None });
        let enforce = section
            .signing
            .as_ref()
            .is_some_and(|signing| signing.enforce_gcs_inbound);
        section.signing = Some(MavlinkSigningSection {
            enabled: true,
            credential_ref: Some(signing.reference.clone()),
            key_version: u64::from(signing.version),
            enforce_gcs_inbound: enforce,
        });
        secrets.push(ComposedSecret {
            path: "mavlink.signing.credential_ref",
            reference: signing.reference.clone(),
        });
    }
    if let Some(runtime) = runtime.filter(|runtime| runtime.is_container()) {
        let refused: Vec<String> = changes(actual, &document)
            .into_iter()
            .map(|change| change.path)
            .filter(|path| !runtime.mutable_paths.contains(path) && !is_task_profile(path))
            .collect();
        if !refused.is_empty() {
            return Err(NoDesired::ContainerUnsupported { paths: refused });
        }
    }
    let digest = ConfigDigest::of(&document).map_err(|error| invalid(&error))?;
    Ok(Composed {
        document,
        digest,
        warnings,
        secrets,
    })
}

/// Sets or clears `ai.task_profile`, only on an agent that says it takes one. A container takes
/// it too: the capability opens it, not `mutable_paths`.
fn apply_ai(document: &mut DesiredConfig, ai: &OwnedAi) -> Option<ConfigWarning> {
    if ai.profiles_supported != Some(true) {
        return ai
            .profile
            .is_some()
            .then_some(ConfigWarning::AiTaskProfileUnsupported);
    }
    match &ai.profile {
        Some(profile) => {
            let has_regions = profile.body.regions.as_ref().is_some_and(|r| !r.is_empty());
            if has_regions && ai.regions_supported != Some(true) {
                return Some(ConfigWarning::AiTaskRegionsUnsupported);
            }
            document.ai = Some(AiSection {
                task_profile: Some(profile.clone()),
            });
        }
        None => {
            if let Some(section) = &mut document.ai {
                section.task_profile = None;
            }
        }
    }
    None
}

fn is_task_profile(path: &str) -> bool {
    path == TASK_PROFILE_PATH
        || path
            .strip_prefix(TASK_PROFILE_PATH)
            .is_some_and(|rest| rest.starts_with('.'))
}

fn invalid(error: &simi_wire::config_digest::ConfigError) -> NoDesired {
    match error {
        simi_wire::config_digest::ConfigError::Invalid { field, problem } => {
            NoDesired::DesiredInvalid {
                field: field.clone(),
                problem: (*problem).to_owned(),
            }
        }
        other => NoDesired::DesiredInvalid {
            field: String::new(),
            problem: other.to_string(),
        },
    }
}

fn apply_link(document: &mut DesiredConfig, link: &LinkSettings) -> Result<(), NoDesired> {
    if let Some(kind) = link.network_kind {
        document.network.kind = kind;
    }
    if let Some(mode) = link.gcs_mode {
        document.gcs.mode = mode;
    }
    if let Some(host) = &link.gcs_host {
        let host = GcsHost::parse(host).map_err(|refusal| {
            let problem = match refusal {
                GcsHostRefusal::Malformed => "a host name or an IPv4 address only",
                GcsHostRefusal::NotCanonical => "not a canonical address",
                GcsHostRefusal::TheVehicle => "the address is the vehicle itself",
                GcsHostRefusal::Ipv6 => "the vehicle dials IPv4 only",
                GcsHostRefusal::NotUnicast => "not one host: broadcast, multicast, or 0.0.0.0/8",
            };
            NoDesired::DesiredInvalid {
                field: "gcs.host".to_owned(),
                problem: problem.to_owned(),
            }
        })?;
        document.gcs.host = Some(host.to_string());
    }
    Ok(())
}

/// The changed paths that decide how the vehicle reaches the GCS.
pub fn link_paths(paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .filter(|path| path.starts_with("gcs.") || *path == "network.kind")
        .cloned()
        .collect()
}

/// `video.enabled` and `video.record` only. The camera and the stream address are the vehicle's.
fn apply_video(document: &mut DesiredConfig, site: &SiteProfile) -> Option<ConfigWarning> {
    let video = &mut document.video;
    if !site.video_enabled {
        if video.camera != CameraKind::None {
            return Some(ConfigWarning::VideoCameraLocal);
        }
        video.enabled = false;
        video.record = false;
        return None;
    }
    if video.camera == CameraKind::None {
        return Some(ConfigWarning::VideoCameraMissing);
    }
    video.enabled = true;
    if site.video_record && video.camera != CameraKind::Siyi {
        return Some(ConfigWarning::VideoRecordUnsupported);
    }
    video.record = site.video_record;
    None
}

enum Rtk {
    Unchanged,
    Warning(ConfigWarning),
    /// The site's caster, whose password is this reference.
    Secret(String),
}

/// A site naming a caster sets the whole NTRIP block. One that names none keeps the vehicle's.
fn apply_rtk(document: &mut DesiredConfig, site: &SiteProfile, rtk: Option<&RtkProfile>) -> Rtk {
    let section = &mut document.rtk;
    if !site.rtk_required {
        section.enabled = false;
        return Rtk::Unchanged;
    }
    let Some(profile) = rtk else {
        if section.ntrip.is_none() {
            return Rtk::Warning(ConfigWarning::RtkCasterMissing);
        }
        section.enabled = true;
        return Rtk::Unchanged;
    };
    // The id, not the name, so renaming the profile does not orphan the vehicle's secret.
    let reference = format!("{RTK_SECRET_PREFIX}{}", profile.id.as_str());
    section.enabled = true;
    section.profile_name = Some(profile.name.clone());
    section.ntrip = Some(NtripSection {
        host: profile.caster.clone(),
        port: profile.port,
        mount: profile.mountpoint.clone(),
        user: profile.username.clone(),
        credential_ref: Some(reference.clone()),
    });
    Rtk::Secret(reference)
}

/// One path whose value differs. A section on one side only shows as its leaf paths.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct Change {
    pub path: String,
    #[schema(value_type = Object)]
    pub actual: Value,
    #[schema(value_type = Object)]
    pub desired: Value,
}

/// What differs between two documents over the fields the digest covers, sorted by path. Lists
/// compare whole, as the drone's `changed_paths` does.
pub fn changes(actual: &DesiredConfig, desired: &DesiredConfig) -> Vec<Change> {
    fn walk(left: &Value, right: &Value, prefix: &str, found: &mut Vec<Change>) {
        if left == right {
            return;
        }
        if left.is_object() || right.is_object() {
            let empty = serde_json::Map::new();
            let left_map = left.as_object().unwrap_or(&empty);
            let right_map = right.as_object().unwrap_or(&empty);
            let keys: std::collections::BTreeSet<&String> =
                left_map.keys().chain(right_map.keys()).collect();
            for key in keys {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                walk(
                    left_map.get(key).unwrap_or(&Value::Null),
                    right_map.get(key).unwrap_or(&Value::Null),
                    &path,
                    found,
                );
            }
            return;
        }
        found.push(Change {
            path: prefix.to_owned(),
            actual: left.clone(),
            desired: right.clone(),
        });
    }
    let mut found = Vec::new();
    walk(&payload(actual), &payload(desired), "", &mut found);
    found
}

fn payload(config: &DesiredConfig) -> Value {
    let mut value = serde_json::to_value(config).expect("a config serializes");
    if let Some(object) = value.as_object_mut() {
        for name in DIGEST_EXCLUDES {
            object.remove(name);
        }
    }
    value
}

/// Whether every path is one the vehicle applies at once, armed or not, without a restart.
pub fn live_only(paths: &[String]) -> bool {
    !paths.is_empty()
        && paths.iter().all(|path| {
            LIVE_APPLY_PREFIXES
                .iter()
                .any(|prefix| path.starts_with(prefix))
        })
}
