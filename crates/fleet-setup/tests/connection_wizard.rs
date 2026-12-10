use std::collections::BTreeMap;

use fleet_setup::connection_wizard::{WizardAnswers, WizardPreview, preview};
use serde_json::{Value, json};

fn ask(answers: &[(&str, &str)], gcs_host: Option<&str>) -> Value {
    let request = WizardAnswers {
        answers: answers
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect::<BTreeMap<_, _>>(),
        gcs_host: gcs_host.map(str::to_owned),
    };
    let shown: WizardPreview = preview(7, &request);
    serde_json::to_value(shown).unwrap()
}

fn keys(plan: &Value, field: &str) -> Vec<String> {
    plan[field]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| {
            step["key"]
                .as_str()
                .unwrap_or_else(|| step.as_str().unwrap())
                .to_owned()
        })
        .collect()
}

#[test]
fn no_answers_show_the_unconditional_questions_and_only_a_heartbeat_check() {
    let plan = ask(&[], None);
    assert_eq!(plan["bank_count"], 10);
    assert_eq!(plan["visible_count"], 6);
    assert_eq!(plan["complete"], false);
    assert_eq!(
        plan["unanswered"],
        json!([
            "connection_goal",
            "bootstrap",
            "autopilot",
            "integration",
            "bearer",
            "rtk_source"
        ])
    );
    assert_eq!(keys(&plan, "steps"), ["verify_heartbeat"]);
    assert_eq!(
        plan["link"],
        json!({"network_kind": null, "gcs_mode": null, "gcs_host": null})
    );
    assert_eq!(
        plan["provisioning"],
        json!({"profiles": [], "services": []})
    );
}

#[test]
fn wifi_on_the_same_lan_is_found_by_its_beacon() {
    let plan = ask(
        &[
            ("connection_goal", "connect"),
            ("bootstrap", "usb"),
            ("autopilot", "ardupilot"),
            ("integration", "mavlink"),
            ("bearer", "wifi"),
            ("topology", "same_lan"),
            ("rtk_source", "none"),
        ],
        None,
    );
    assert_eq!(plan["complete"], true, "{plan}");
    assert_eq!(plan["recommended_endpoint"], "udp_listener");
    assert_eq!(
        keys(&plan, "steps"),
        ["usb_bootstrap", "endpoint_udp_listener", "verify_heartbeat"]
    );
    assert_eq!(
        plan["link"],
        json!({"network_kind": "lan", "gcs_mode": "discovered", "gcs_host": null})
    );
    assert_eq!(
        plan["provisioning"],
        json!({"profiles": ["wifi_profile"], "services": ["link"]})
    );
}

#[test]
fn lte_over_a_vpn_dials_the_gcs_address() {
    let answers = [("bearer", "lte"), ("topology", "vpn")];
    let plan = ask(&answers, Some(" 10.8.0.1 "));
    assert_eq!(
        plan["link"],
        json!({"network_kind": "vpn", "gcs_mode": "manual", "gcs_host": "10.8.0.1"})
    );
    assert_eq!(
        plan["provisioning"],
        json!({"profiles": ["lte_apn", "vpn"], "services": ["link"]})
    );
    assert!(!keys(&plan, "warnings").contains(&"lte_needs_overlay".to_owned()));

    let plan = ask(&answers, None);
    assert_eq!(
        plan["link"]["gcs_mode"],
        Value::Null,
        "no address, no manual mode"
    );
    assert!(keys(&plan, "warnings").contains(&"gcs_host_required".to_owned()));
}

/// A loopback or unspecified address makes the vehicle dial itself: once pushed, the link is
/// gone and no corrective push can reach it. The wizard never proposes one.
#[test]
fn loopback_gcs_host_refused() {
    let answers = [("bearer", "lte"), ("topology", "vpn")];
    for host in [
        "127.0.0.1",
        "127.8.9.10",
        "localhost",
        "LocalHost.",
        "::1",
        "::ffff:127.0.0.1",
        "0.0.0.0",
        "::",
        "[::1]",
        "127.0.0.1.",
        "ip6-localhost",
        "IP6-Loopback",
        "drone.localhost",
        "localhost.localdomain",
        "localhost6",
        "127.0.1.1",
    ] {
        let plan = ask(&answers, Some(host));
        assert_eq!(
            plan["link"],
            json!({"network_kind": "vpn", "gcs_mode": null, "gcs_host": null}),
            "{host} is not proposed"
        );
        assert!(
            keys(&plan, "warnings").contains(&"gcs_host_loopback".to_owned()),
            "{host}: {plan}"
        );
    }

    // The resolver on the vehicle reads these as 127.0.0.1 or 0.0.0.0.
    for host in [
        "2130706433",
        "0x7f000001",
        "0X7F.1",
        "127.1",
        "017700000001",
        "127.0.0.01",
        "0",
        "0.",
    ] {
        let plan = ask(&answers, Some(host));
        assert_eq!(
            plan["link"],
            json!({"network_kind": "vpn", "gcs_mode": null, "gcs_host": null}),
            "{host} is not proposed"
        );
        assert!(
            keys(&plan, "warnings").contains(&"gcs_host_not_canonical".to_owned()),
            "{host}: {plan}"
        );
    }

    // The vehicle dials with an IPv4-only client, and a broadcast or multicast address is no
    // one host. A host outside the vehicle config's host characters would never be pushed.
    for (host, warning) in [
        ("fe80::1", "gcs_host_ipv6"),
        ("[2001:db8::1]", "gcs_host_ipv6"),
        ("255.255.255.255", "gcs_host_not_unicast"),
        ("224.0.0.1", "gcs_host_not_unicast"),
        ("0.1.2.3", "gcs_host_not_unicast"),
        (".", "gcs_host_malformed"),
        ("gcs 1", "gcs_host_malformed"),
        ("gcs\0", "gcs_host_malformed"),
        ("\u{ff11}\u{ff10}.8.0.1", "gcs_host_malformed"),
        ("fe80::1%eth0", "gcs_host_malformed"),
    ] {
        let plan = ask(&answers, Some(host));
        assert_eq!(
            plan["link"],
            json!({"network_kind": "vpn", "gcs_mode": null, "gcs_host": null}),
            "{host:?} is not proposed"
        );
        assert!(
            keys(&plan, "warnings").contains(&warning.to_owned()),
            "{host:?}: {plan}"
        );
    }

    let plan = ask(&answers, Some("169.254.10.1"));
    assert_eq!(
        plan["link"]["gcs_host"], "169.254.10.1",
        "a link-local host may be right"
    );
    assert!(
        keys(&plan, "warnings").contains(&"gcs_host_link_local".to_owned()),
        "{plan}"
    );

    for (host, proposed) in [
        ("10.8.0.1", "10.8.0.1"),
        ("10.8.0.1.", "10.8.0.1"),
        ("::ffff:10.8.0.1", "10.8.0.1"),
        ("GCS-1.vpn.", "gcs-1.vpn"),
        ("cafe", "cafe"),
        ("1e100.net", "1e100.net"),
    ] {
        let plan = ask(&answers, Some(host));
        assert_eq!(plan["link"]["gcs_host"], proposed, "{host:?}");
        let warnings = keys(&plan, "warnings");
        assert!(
            warnings
                .iter()
                .all(|warning| !warning.starts_with("gcs_host")),
            "{host}: {plan}"
        );
    }
}

#[test]
fn lte_on_a_plain_lan_warns_of_carrier_nat() {
    let plan = ask(&[("bearer", "lte"), ("topology", "same_lan")], None);
    assert_eq!(keys(&plan, "warnings"), ["lte_cgnat", "lte_needs_overlay"]);
    assert_eq!(plan["recommended_endpoint"], Value::Null);
    assert_eq!(plan["link"]["gcs_mode"], Value::Null);
}

#[test]
fn a_radio_or_cable_leaves_the_companion_config_alone() {
    for bearer in ["radio", "usb"] {
        let plan = ask(&[("bearer", bearer)], None);
        assert_eq!(plan["link"]["network_kind"], Value::Null, "{bearer}");
        assert_eq!(plan["provisioning"]["services"], json!([]), "{bearer}");
    }
}

#[test]
fn native_dds_names_the_autopilot_parameters() {
    let plan = ask(
        &[
            ("integration", "native_dds"),
            ("autopilot", "px4"),
            ("companion", "none"),
        ],
        None,
    );
    assert_eq!(
        plan["fc_parameter_candidates"],
        json!([
            "UXRCE_DDS_CFG",
            "UXRCE_DDS_DOM_ID",
            "UXRCE_DDS_KEY",
            "UXRCE_DDS_PRT"
        ])
    );
    assert_eq!(
        keys(&plan, "steps"),
        [
            "configure_px4_uxrce",
            "start_xrce_agent",
            "verify_ros_topics",
            "verify_heartbeat"
        ]
    );
    assert_eq!(keys(&plan, "warnings"), ["companion_required"]);

    let plan = ask(
        &[("integration", "native_dds"), ("autopilot", "unknown")],
        None,
    );
    assert!(keys(&plan, "warnings").contains(&"autopilot_required_for_dds".to_owned()));
}

#[test]
fn rtk_on_the_companion_asks_for_the_ntrip_service() {
    let plan = ask(
        &[
            ("rtk_source", "ntrip"),
            ("rtk_owner", "companion"),
            ("bearer", "ethernet"),
            ("topology", "same_lan"),
        ],
        None,
    );
    assert_eq!(
        keys(&plan, "steps"),
        [
            "endpoint_tcp_client",
            "configure_ntrip",
            "forward_gps_rtcm_data",
            "verify_rtk_fix",
            "verify_heartbeat"
        ]
    );
    assert_eq!(plan["provisioning"]["services"], json!(["link", "ntrip"]));
    assert_eq!(keys(&plan, "warnings"), ["rtk_companion_missing"]);
}

#[test]
fn hidden_unknown_or_wrong_answers_are_invalid() {
    let plan = ask(
        &[
            ("bearer", "usb"),
            ("topology", "vpn"),
            ("autopilot", "inav"),
            ("favourite_colour", "blue"),
        ],
        None,
    );
    assert_eq!(
        plan["invalid_answers"],
        json!(["autopilot", "favourite_colour", "topology"])
    );
    assert_eq!(plan["complete"], false);
}

#[test]
fn sections_count_the_shown_questions() {
    let plan = ask(
        &[("integration", "mavros"), ("companion", "installed")],
        None,
    );
    let sections: Vec<(String, u64, u64)> = plan["sections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["key"].as_str().unwrap().to_owned(),
                s["answered"].as_u64().unwrap(),
                s["total"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        sections,
        [
            ("start".to_owned(), 0, 2),
            ("aircraft".to_owned(), 1, 2),
            ("network".to_owned(), 0, 1),
            ("companion".to_owned(), 1, 1),
            ("ros2".to_owned(), 0, 1),
            ("rtk".to_owned(), 0, 1),
        ]
    );
}
