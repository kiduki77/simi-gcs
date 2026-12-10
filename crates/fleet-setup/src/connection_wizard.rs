//! The connection setup wizard (spec FLT-25, `fleet/connection_setup_wizard_service.py`). Answers
//! to a fixed question bank become a setup plan without secrets: the steps, the warnings, the
//! flight controller parameters to look at, the link fields of the vehicle's config, and the
//! companion provisioning to ask for. The plan is a pure function of the answers, so the vehicle
//! need not be online. Nothing here applies anything: the link fields go to the config push
//! (FLT-21) and the provisioning to the companion's provisioning run (FLT-26).

use std::collections::BTreeMap;

use ops_api::{GcsHost, GcsHostRefusal};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WizardSection {
    Start,
    Aircraft,
    Network,
    Companion,
    Ros2,
    Rtk,
}

const SECTIONS: [WizardSection; 6] = [
    WizardSection::Start,
    WizardSection::Aircraft,
    WizardSection::Network,
    WizardSection::Companion,
    WizardSection::Ros2,
    WizardSection::Rtk,
];

/// One question of the bank. It is shown only when every condition holds.
struct Question {
    key: &'static str,
    section: WizardSection,
    options: &'static [&'static str],
    /// A question key and the answers to it that show this question.
    shown_when: Option<(&'static str, &'static [&'static str])>,
}

const ROS: &[&str] = &["mavros", "native_dds"];

const QUESTIONS: [Question; 10] = [
    Question {
        key: "connection_goal",
        section: WizardSection::Start,
        options: &["connect", "configure", "diagnose"],
        shown_when: None,
    },
    Question {
        key: "bootstrap",
        section: WizardSection::Start,
        options: &["usb", "existing_network", "none", "unknown"],
        shown_when: None,
    },
    Question {
        key: "autopilot",
        section: WizardSection::Aircraft,
        options: &["px4", "ardupilot", "unknown"],
        shown_when: None,
    },
    Question {
        key: "integration",
        section: WizardSection::Aircraft,
        options: &["mavlink", "mavros", "native_dds", "unknown"],
        shown_when: None,
    },
    Question {
        key: "bearer",
        section: WizardSection::Network,
        options: &[
            "usb", "radio", "wifi", "lte", "ethernet", "mixed", "unknown",
        ],
        shown_when: None,
    },
    Question {
        key: "topology",
        section: WizardSection::Network,
        options: &["same_lan", "vpn", "relay", "unknown"],
        shown_when: Some(("bearer", &["wifi", "lte", "ethernet", "mixed"])),
    },
    Question {
        key: "companion",
        section: WizardSection::Companion,
        options: &["installed", "planned", "none", "unknown"],
        shown_when: Some(("integration", ROS)),
    },
    Question {
        key: "ros_discovery",
        section: WizardSection::Ros2,
        options: &[
            "local",
            "multicast_lan",
            "discovery_server",
            "static_peers",
            "unknown",
        ],
        shown_when: Some(("integration", ROS)),
    },
    Question {
        key: "rtk_source",
        section: WizardSection::Rtk,
        options: &["none", "local_base", "ntrip", "unknown"],
        shown_when: None,
    },
    Question {
        key: "rtk_owner",
        section: WizardSection::Rtk,
        options: &["gcs", "companion", "external", "unknown"],
        shown_when: Some(("rtk_source", &["local_base", "ntrip"])),
    },
];

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct WizardAnswers {
    /// Question key to the chosen option.
    #[serde(default)]
    pub answers: BTreeMap<String, String>,
    /// The address the vehicle dials when it cannot find the GCS by its beacon (VPN or relay).
    #[serde(default)]
    pub gcs_host: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct WizardPreview {
    pub sysid: u8,
    pub bank_count: usize,
    pub visible_count: usize,
    /// Every shown question has a valid answer.
    pub complete: bool,
    /// Shown questions without an answer, in bank order.
    pub unanswered: Vec<String>,
    /// Answered keys that are not shown or whose option is not one of theirs, sorted.
    pub invalid_answers: Vec<String>,
    pub sections: Vec<WizardSectionProgress>,
    pub questions: Vec<WizardQuestion>,
    pub recommended_endpoint: Option<WizardEndpoint>,
    pub steps: Vec<WizardStep>,
    pub warnings: Vec<WizardWarning>,
    pub fc_parameter_candidates: Vec<String>,
    /// The vehicle config link fields the answers imply. Send them with the config preview.
    pub link: WizardLink,
    /// What to ask the companion for. Its offered profiles and services decide which exist.
    pub provisioning: WizardProvisioning,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct WizardSectionProgress {
    pub key: WizardSection,
    pub answered: usize,
    pub total: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct WizardQuestion {
    pub key: String,
    pub section: WizardSection,
    pub options: Vec<String>,
}

/// The GCS link endpoint kind the vehicle is reached through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WizardEndpoint {
    Serial,
    UdpListener,
    TcpClient,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WizardStepKind {
    Automatic,
    Companion,
    Fc,
    Rtk,
    Verify,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WizardStepKey {
    UsbBootstrap,
    EndpointSerial,
    EndpointUdpListener,
    EndpointTcpClient,
    InstallMavros,
    ConfigurePx4Uxrce,
    ConfigureArdupilotDds,
    StartXrceAgent,
    VerifyRosTopics,
    ConnectRtkBase,
    ConfigureNtrip,
    ForwardGpsRtcmData,
    VerifyRtkFix,
    VerifyHeartbeat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct WizardStep {
    pub kind: WizardStepKind,
    pub key: WizardStepKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WizardWarning {
    RecoveryLinkMissing,
    LteCgnat,
    LteNeedsOverlay,
    AutopilotRequiredForDds,
    CompanionRequired,
    DdsDiscoveryOverWan,
    RtkCompanionMissing,
    /// The vehicle must dial the GCS and no address was given, so `gcs.mode` stays as it is.
    GcsHostRequired,
    /// The address given is the vehicle itself (loopback or unspecified). Pushed, it would cut
    /// the GCS off with no push left to undo it, so `gcs.mode` stays as it is.
    GcsHostLoopback,
    /// The address is digits and dots, or hex, but not a dotted quad (`127.1`, `2130706433`,
    /// `0x7f000001`). The vehicle's resolver may read it as itself, so `gcs.mode` stays as it is.
    GcsHostNotCanonical,
    /// The address has a character the vehicle config refuses in a host (a space, a zone id,
    /// a non-ASCII letter), so `gcs.mode` stays as it is.
    GcsHostMalformed,
    /// The address is IPv6. The vehicle dials the GCS over IPv4 only, so `gcs.mode` stays as
    /// it is.
    GcsHostIpv6,
    /// The address is broadcast, multicast, or in `0.0.0.0/8`, which no one host answers, so
    /// `gcs.mode` stays as it is.
    GcsHostNotUnicast,
    /// The address given is link-local: it reaches the GCS only on one segment, never over a VPN
    /// or a relay.
    GcsHostLinkLocal,
}

/// `network.kind` as the vehicle config names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum WizardNetworkKind {
    Lan,
    Lte,
    Ethernet,
    Vpn,
}

/// `gcs.mode` as the vehicle config names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum WizardGcsMode {
    Discovered,
    Manual,
}

/// The link fields of the vehicle's config. `None` leaves the vehicle's value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, ToSchema)]
pub struct WizardLink {
    pub network_kind: Option<WizardNetworkKind>,
    pub gcs_mode: Option<WizardGcsMode>,
    /// Set with `gcs_mode` `manual` only.
    pub gcs_host: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, ToSchema)]
pub struct WizardProvisioning {
    /// Profile capabilities to bring up, in the agent's words.
    pub profiles: Vec<String>,
    /// Services to restart, in the agent's words.
    pub services: Vec<String>,
}

pub fn preview(sysid: u8, request: &WizardAnswers) -> WizardPreview {
    let answers = &request.answers;
    let visible: Vec<&Question> = QUESTIONS
        .iter()
        .filter(|question| {
            question.shown_when.is_none_or(|(key, shown)| {
                answers
                    .get(key)
                    .is_some_and(|answer| shown.contains(&answer.as_str()))
            })
        })
        .collect();
    let invalid_answers: Vec<String> = answers
        .iter()
        .filter(|(key, answer)| {
            !visible
                .iter()
                .any(|question| question.key == *key && question.options.contains(&answer.as_str()))
        })
        .map(|(key, _)| key.clone())
        .collect();
    let unanswered: Vec<String> = visible
        .iter()
        .filter(|question| !answers.contains_key(question.key))
        .map(|question| question.key.to_owned())
        .collect();
    let sections = SECTIONS
        .iter()
        .filter_map(|&section| {
            let members: Vec<&&Question> = visible
                .iter()
                .filter(|question| question.section == section)
                .collect();
            (!members.is_empty()).then(|| WizardSectionProgress {
                key: section,
                answered: members
                    .iter()
                    .filter(|question| answers.contains_key(question.key))
                    .count(),
                total: members.len(),
            })
        })
        .collect();
    let plan = plan(answers, request.gcs_host.as_deref());
    WizardPreview {
        sysid,
        bank_count: QUESTIONS.len(),
        visible_count: visible.len(),
        complete: unanswered.is_empty() && invalid_answers.is_empty(),
        unanswered,
        invalid_answers,
        sections,
        questions: visible
            .iter()
            .map(|question| WizardQuestion {
                key: question.key.to_owned(),
                section: question.section,
                options: question.options.iter().map(|&o| o.to_owned()).collect(),
            })
            .collect(),
        recommended_endpoint: plan.endpoint,
        steps: plan.steps,
        warnings: plan.warnings,
        fc_parameter_candidates: plan.parameters.iter().map(|&p| p.to_owned()).collect(),
        link: plan.link,
        provisioning: plan.provisioning,
    }
}

const PX4_DDS: [&str; 4] = [
    "UXRCE_DDS_CFG",
    "UXRCE_DDS_DOM_ID",
    "UXRCE_DDS_KEY",
    "UXRCE_DDS_PRT",
];
const ARDUPILOT_DDS: [&str; 7] = [
    "DDS_ENABLE",
    "DDS_DOMAIN_ID",
    "DDS_IP0",
    "DDS_IP1",
    "DDS_IP2",
    "DDS_IP3",
    "DDS_UDP_PORT",
];

#[derive(Default)]
struct Plan {
    endpoint: Option<WizardEndpoint>,
    steps: Vec<WizardStep>,
    warnings: Vec<WizardWarning>,
    parameters: Vec<&'static str>,
    link: WizardLink,
    provisioning: WizardProvisioning,
}

impl Plan {
    fn step(&mut self, kind: WizardStepKind, key: WizardStepKey) {
        self.steps.push(WizardStep { kind, key });
    }

    fn warn(&mut self, warning: WizardWarning) {
        if !self.warnings.contains(&warning) {
            self.warnings.push(warning);
        }
    }
}

fn plan(answers: &BTreeMap<String, String>, gcs_host: Option<&str>) -> Plan {
    let answer = |key: &str| answers.get(key).map(String::as_str);
    let is = |key: &str, options: &[&str]| answer(key).is_some_and(|a| options.contains(&a));
    let bearer = answer("bearer");
    let overlay = is("topology", &["vpn", "relay"]);
    let ros = is("integration", ROS);
    let rtk = is("rtk_source", &["local_base", "ntrip"]);
    let mut plan = Plan::default();

    match answer("bootstrap") {
        Some("usb") => plan.step(WizardStepKind::Automatic, WizardStepKey::UsbBootstrap),
        Some("none" | "unknown") => plan.warn(WizardWarning::RecoveryLinkMissing),
        _ => {}
    }

    plan.endpoint = match bearer {
        Some("usb") => Some(WizardEndpoint::Serial),
        Some("radio" | "wifi" | "mixed") => Some(WizardEndpoint::UdpListener),
        Some("ethernet") => Some(WizardEndpoint::TcpClient),
        Some("lte") if overlay => Some(WizardEndpoint::UdpListener),
        _ => None,
    };
    if let Some(endpoint) = plan.endpoint {
        let key = match endpoint {
            WizardEndpoint::Serial => WizardStepKey::EndpointSerial,
            WizardEndpoint::UdpListener => WizardStepKey::EndpointUdpListener,
            WizardEndpoint::TcpClient => WizardStepKey::EndpointTcpClient,
        };
        plan.step(WizardStepKind::Automatic, key);
    }
    if bearer == Some("lte") {
        if is("topology", &["same_lan"]) {
            plan.warn(WizardWarning::LteCgnat);
        }
        if !overlay {
            plan.warn(WizardWarning::LteNeedsOverlay);
        }
    }

    match answer("integration") {
        Some("mavros") => plan.step(WizardStepKind::Companion, WizardStepKey::InstallMavros),
        Some("native_dds") => {
            match answer("autopilot") {
                Some("px4") => {
                    plan.step(WizardStepKind::Fc, WizardStepKey::ConfigurePx4Uxrce);
                    plan.parameters.extend(PX4_DDS);
                }
                Some("ardupilot") => {
                    plan.step(WizardStepKind::Fc, WizardStepKey::ConfigureArdupilotDds);
                    plan.parameters.extend(ARDUPILOT_DDS);
                }
                _ => plan.warn(WizardWarning::AutopilotRequiredForDds),
            }
            plan.step(WizardStepKind::Companion, WizardStepKey::StartXrceAgent);
        }
        _ => {}
    }
    if ros {
        if is("companion", &["none", "unknown"]) {
            plan.warn(WizardWarning::CompanionRequired);
        }
        if bearer == Some("lte") && !is("ros_discovery", &["discovery_server", "static_peers"]) {
            plan.warn(WizardWarning::DdsDiscoveryOverWan);
        }
        plan.step(WizardStepKind::Verify, WizardStepKey::VerifyRosTopics);
    }

    match answer("rtk_source") {
        Some("local_base") => plan.step(WizardStepKind::Rtk, WizardStepKey::ConnectRtkBase),
        Some("ntrip") => plan.step(WizardStepKind::Rtk, WizardStepKey::ConfigureNtrip),
        _ => {}
    }
    if rtk {
        plan.step(WizardStepKind::Rtk, WizardStepKey::ForwardGpsRtcmData);
        plan.step(WizardStepKind::Verify, WizardStepKey::VerifyRtkFix);
        if is("rtk_owner", &["companion"]) && !is("companion", &["installed", "planned"]) {
            plan.warn(WizardWarning::RtkCompanionMissing);
        }
    }
    plan.step(WizardStepKind::Verify, WizardStepKey::VerifyHeartbeat);

    link(&mut plan, answers, gcs_host);
    provisioning(&mut plan, answers);
    plan
}

/// Over the companion's network only: a USB cable or a telemetry radio reaches the flight
/// controller without the companion's link, so it changes nothing of the vehicle's config.
fn link(plan: &mut Plan, answers: &BTreeMap<String, String>, gcs_host: Option<&str>) {
    let answer = |key: &str| answers.get(key).map(String::as_str);
    let topology = answer("topology");
    plan.link.network_kind = match (answer("bearer"), topology) {
        (Some("wifi" | "lte" | "ethernet" | "mixed"), Some("vpn")) => Some(WizardNetworkKind::Vpn),
        (Some("wifi"), _) => Some(WizardNetworkKind::Lan),
        (Some("lte"), _) => Some(WizardNetworkKind::Lte),
        (Some("ethernet"), _) => Some(WizardNetworkKind::Ethernet),
        _ => None,
    };
    if plan.link.network_kind.is_none() {
        return;
    }
    match topology {
        // The beacon is a LAN broadcast and does not cross a VPN or a relay.
        Some("vpn" | "relay") => match gcs_host.map(str::trim).filter(|host| !host.is_empty()) {
            None => plan.warn(WizardWarning::GcsHostRequired),
            Some(host) => match GcsHost::parse(host) {
                Err(refusal) => plan.warn(match refusal {
                    GcsHostRefusal::Malformed => WizardWarning::GcsHostMalformed,
                    GcsHostRefusal::NotCanonical => WizardWarning::GcsHostNotCanonical,
                    GcsHostRefusal::TheVehicle => WizardWarning::GcsHostLoopback,
                    GcsHostRefusal::Ipv6 => WizardWarning::GcsHostIpv6,
                    GcsHostRefusal::NotUnicast => WizardWarning::GcsHostNotUnicast,
                }),
                Ok(parsed) => {
                    if matches!(parsed, GcsHost::Ip(ip) if ip.is_link_local()) {
                        plan.warn(WizardWarning::GcsHostLinkLocal);
                    }
                    plan.link.gcs_mode = Some(WizardGcsMode::Manual);
                    plan.link.gcs_host = Some(parsed.to_string());
                }
            },
        },
        Some("same_lan") if answer("bearer") != Some("lte") => {
            plan.link.gcs_mode = Some(WizardGcsMode::Discovered);
        }
        _ => {}
    }
}

fn provisioning(plan: &mut Plan, answers: &BTreeMap<String, String>) {
    let answer = |key: &str| answers.get(key).map(String::as_str);
    let profile = match answer("bearer") {
        Some("wifi") => Some("wifi_profile"),
        Some("lte") => Some("lte_apn"),
        _ => None,
    };
    let profiles = &mut plan.provisioning.profiles;
    profiles.extend(profile.map(str::to_owned));
    if answer("topology") == Some("vpn") {
        profiles.push("vpn".to_owned());
    }
    let services = &mut plan.provisioning.services;
    if plan.link.network_kind.is_some() {
        services.push("link".to_owned());
    }
    if answer("rtk_owner") == Some("companion")
        && matches!(answer("rtk_source"), Some("local_base" | "ntrip"))
    {
        services.push("ntrip".to_owned());
    }
}
