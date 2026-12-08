use std::path::Path;

use serde_json::{Value, json};
use simi_wire::contract::{
    AI_DEPLOY_CONTRACTS, Contract, ContractVerdict, Feature, PUSH_CONTRACTS, ReportedContracts,
    verdict,
};

fn contract() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("vectors/contract-vectors.json");
    serde_json::from_slice(&std::fs::read(path).expect("contract-vectors.json")).expect("json")
}

fn names(contracts: &[Contract]) -> Vec<&'static str> {
    let mut names: Vec<&str> = contracts.iter().map(|contract| contract.name()).collect();
    names.sort_unstable();
    names
}

fn strings(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .expect("array")
        .iter()
        .map(|item| item.as_str().expect("string"))
        .collect()
}

fn current_versions() -> Value {
    Value::Object(
        Contract::ALL
            .iter()
            .map(|contract| {
                (
                    contract.name().to_owned(),
                    json!(contract.version().current),
                )
            })
            .collect(),
    )
}

#[test]
fn contract_version_vectors() {
    let contract = contract();
    assert_eq!(contract["contract_versions"], current_versions());

    let negotiation = &contract["contract_negotiation"];
    for name in Contract::ALL {
        let range = name.version();
        let older: Vec<u64> = (u64::from(range.oldest)..u64::from(range.current)).collect();
        let expected: Vec<u64> = negotiation["readable_older"]
            .get(name.name())
            .map(|list| {
                list.as_array()
                    .expect("list")
                    .iter()
                    .map(|v| v.as_u64().expect("int"))
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(older, expected, "{}", name.name());
    }
    for (feature, field) in [
        (Feature::MavlinkSigning, "mavlink_signing_config_schema"),
        (Feature::AiTaskRegions, "ai_task_regions_config_schema"),
        (Feature::CameraProfile, "camera_profile_config_schema"),
        (Feature::VideoRecord, "video_record_config_schema"),
    ] {
        let (contract, minimum) = feature.floor();
        assert_eq!(contract, Contract::ConfigSchema);
        assert_eq!(
            negotiation[field].as_u64(),
            Some(u64::from(minimum)),
            "{field}"
        );
    }
    assert_eq!(
        names(&PUSH_CONTRACTS),
        strings(&negotiation["push_contracts"])
    );
    assert_eq!(
        names(&AI_DEPLOY_CONTRACTS),
        strings(&negotiation["ai_deploy_contracts"])
    );
}

#[test]
fn verdicts_follow_the_reported_block() {
    let reported =
        |block: Value| ReportedContracts::from_capabilities(&json!({ "contracts": block }));
    let current = reported(current_versions());
    assert_eq!(
        verdict(current.as_ref(), &PUSH_CONTRACTS),
        ContractVerdict::Compatible
    );
    assert_eq!(verdict(None, &PUSH_CONTRACTS), ContractVerdict::Unknown);
    assert_eq!(
        ReportedContracts::from_capabilities(&json!({"contracts": [6]})),
        None
    );

    let older = reported(json!({"config_schema": 1, "digest_rule": 1, "error_envelope": 1}));
    assert_eq!(
        verdict(older.as_ref(), &PUSH_CONTRACTS),
        ContractVerdict::Compatible
    );
    let partial = reported(json!({"config_schema": 6, "digest_rule": "1"}));
    assert_eq!(
        verdict(partial.as_ref(), &PUSH_CONTRACTS),
        ContractVerdict::Unknown
    );
    let newer = reported(json!({"config_schema": 7, "digest_rule": 1, "error_envelope": 0}));
    assert_eq!(
        verdict(newer.as_ref(), &PUSH_CONTRACTS),
        ContractVerdict::Mismatch(vec![
            (Contract::ConfigSchema, 7),
            (Contract::ErrorEnvelope, 0)
        ])
    );

    let at = |version: i64| ReportedContracts::from_iter([("config_schema".to_owned(), version)]);
    assert_eq!(at(1).supports(Feature::MavlinkSigning), Some(false));
    assert_eq!(at(2).supports(Feature::MavlinkSigning), Some(true));
    assert_eq!(at(5).supports(Feature::VideoRecord), Some(false));
    assert_eq!(at(6).supports(Feature::VideoRecord), Some(true));
    assert_eq!(at(7).supports(Feature::MavlinkSigning), Some(false));
    assert_eq!(
        ReportedContracts::default().supports(Feature::CameraProfile),
        None
    );
}
