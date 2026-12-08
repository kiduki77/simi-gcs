use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Value, json};
use simi_wire::StrictJsonError;
use simi_wire::config_digest::{
    ConfigDigest, ConfigError, DIGEST_EXCLUDES, DesiredConfig, LIVE_APPLY_PREFIXES, MAX_REGIONS,
    OPTIONAL_SECTIONS, PUBLIC_FIELDS, REGION_POINTS, SCHEMA_VERSION,
};

fn config_vectors() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("vectors/contract-vectors.json");
    let contract: Value =
        serde_json::from_slice(&std::fs::read(path).expect("contract-vectors.json")).expect("json");
    contract["config"].clone()
}

fn text<'a>(value: &'a Value, pointer: &str) -> &'a str {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("{pointer} is not a string"))
}

fn strings(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .expect("array")
        .iter()
        .map(|item| item.as_str().expect("string"))
        .collect()
}

fn cases<'a>(value: &'a Value, name: &str) -> &'a [Value] {
    value[name]
        .as_array()
        .unwrap_or_else(|| panic!("{name} is not a list"))
}

fn digest(input: &Value, why: &str) -> String {
    let config = DesiredConfig::from_json(input).unwrap_or_else(|error| panic!("{why}: {error}"));
    ConfigDigest::of(&config)
        .unwrap_or_else(|error| panic!("{why}: {error}"))
        .to_string()
}

/// A `{input, canonical_json, digest}` document: the bytes and the digest match the drone's.
fn assert_document(document: &Value, why: &str) -> String {
    let config = DesiredConfig::from_json(&document["input"])
        .unwrap_or_else(|error| panic!("{why}: {error}"));
    assert_eq!(
        config.canonical_json().as_deref(),
        Ok(text(document, "/canonical_json")),
        "{why}"
    );
    let digest = ConfigDigest::of(&config).expect(why).to_string();
    assert_eq!(digest, text(document, "/digest"), "{why}");
    digest
}

fn assert_same_digest(list: &[Value], expected: &str, section: &str) -> usize {
    for case in list {
        let why = format!("{section}.{}", text(case, "/why"));
        assert_eq!(digest(&case["input"], &why), expected, "{why}");
    }
    list.len()
}

fn assert_accepted(list: &[Value], section: &str) -> usize {
    for case in list {
        let why = format!("{section}.{}", text(case, "/why"));
        let config = DesiredConfig::from_json(&case["input"])
            .unwrap_or_else(|error| panic!("{why}: {error}"));
        assert!(ConfigDigest::of(&config).is_ok(), "{why}");
    }
    list.len()
}

fn assert_rejected(list: &[Value], section: &str) -> usize {
    for case in list {
        let why = format!("{section}.{}", text(case, "/why"));
        assert!(
            DesiredConfig::from_json(&case["input"]).is_err(),
            "{why} was accepted"
        );
    }
    list.len()
}

#[test]
fn config_digest_vectors() {
    let config = config_vectors();
    let mut checked = 0;

    let document = assert_document(&config["document"], "document");
    assert_document(&config["signed_document"], "signed_document");
    checked += 2;
    checked += assert_same_digest(cases(&config, "same_digest"), &document, "same_digest");
    checked += assert_rejected(cases(&config, "invalid"), "invalid");

    let signing = &config["mavlink_signing"];
    checked += assert_accepted(cases(signing, "accepted"), "mavlink_signing.accepted");
    checked += assert_rejected(cases(signing, "rejected"), "mavlink_signing.rejected");

    let regions = &config["task_profile_regions"];
    let without = assert_document(&regions["without_regions"], "without_regions");
    assert_document(&regions["with_regions"], "with_regions");
    checked += 2;
    checked += assert_same_digest(
        cases(regions, "same_digest_as_without"),
        &without,
        "task_profile_regions",
    );
    checked += assert_accepted(cases(regions, "accepted"), "task_profile_regions.accepted");
    checked += assert_rejected(cases(regions, "rejected"), "task_profile_regions.rejected");

    let collect = &config["fc_collect"];
    assert_document(&collect["with_collect"], "with_collect");
    checked += 1;
    checked += assert_same_digest(
        cases(collect, "same_digest_as_document"),
        &document,
        "fc_collect",
    );
    checked += assert_rejected(cases(collect, "rejected"), "fc_collect.rejected");

    let camera = &config["payload_camera"];
    assert_document(&camera["with_camera"], "with_camera");
    assert_document(&camera["hfov_only"], "hfov_only");
    checked += 2;
    checked += assert_same_digest(
        cases(camera, "same_digest_as_document"),
        &document,
        "payload_camera",
    );
    checked += assert_accepted(cases(camera, "accepted"), "payload_camera.accepted");
    checked += assert_rejected(cases(camera, "rejected"), "payload_camera.rejected");

    let record = &config["video_record"];
    assert_document(&record["with_record"], "with_record");
    assert_document(&record["off_is_absent"], "off_is_absent");
    checked += 2;
    checked += assert_rejected(cases(record, "rejected"), "video_record.rejected");

    assert_eq!(checked, 84);
}

#[test]
fn config_rules_agree() {
    let config = config_vectors();
    assert_eq!(
        config["schema_version"].as_u64(),
        Some(u64::from(SCHEMA_VERSION))
    );
    assert_eq!(strings(&config["digest_excludes"]), DIGEST_EXCLUDES);
    assert_eq!(strings(&config["optional_sections"]), OPTIONAL_SECTIONS);
    assert_eq!(strings(&config["live_apply_prefixes"]), LIVE_APPLY_PREFIXES);
    assert_eq!(
        text(&config, "/mavlink_signing/credential_ref_prefix"),
        simi_wire::config_digest::MAVLINK_SECRET_PREFIX
    );
    let regions = &config["task_profile_regions"];
    assert_eq!(regions["max_regions"].as_u64(), Some(MAX_REGIONS as u64));
    assert_eq!(
        regions["points_per_region"],
        serde_json::json!([REGION_POINTS.start(), REGION_POINTS.end()])
    );

    let public: BTreeMap<&str, Vec<&str>> = config["public_fields"]
        .as_object()
        .expect("public_fields")
        .iter()
        .map(|(section, fields)| (section.as_str(), strings(fields)))
        .collect();
    let ours: BTreeMap<&str, Vec<&str>> = PUBLIC_FIELDS
        .iter()
        .map(|&(section, fields)| {
            let mut fields = fields.to_vec();
            fields.sort_unstable();
            (section, fields)
        })
        .collect();
    assert_eq!(public, ours);
}

/// Every field the document can carry is a public field and every public field is in the document,
/// with sections one level down (`rtk.ntrip`, `mavlink.signing`) named by their dotted path.
#[test]
fn a_full_document_dumps_exactly_the_public_fields() {
    let config = config_vectors();
    let mut document = config["payload_camera"]["with_camera"]["input"].clone();
    let extra = [
        &config["fc_collect"]["with_collect"]["input"],
        &config["video_record"]["with_record"]["input"],
        &config["signed_document"]["input"],
        &config["task_profile_regions"]["with_regions"]["input"],
    ];
    for source in extra {
        for (key, value) in source.as_object().expect("object") {
            document[key] = value.clone();
        }
    }
    let config = DesiredConfig::from_json(&document).expect("the merged document is valid");
    let dumped = serde_json::to_value(&config).expect("dump");
    let mut sections: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let nested = ["rtk.ntrip", "mavlink.signing"];
    for (key, value) in dumped.as_object().expect("object") {
        match value.as_object() {
            Some(fields) => {
                for (field, inner) in fields {
                    let path = format!("{key}.{field}");
                    if nested.contains(&path.as_str()) {
                        let inner: Vec<String> = inner
                            .as_object()
                            .expect("section")
                            .keys()
                            .cloned()
                            .collect();
                        sections.insert(path, inner);
                    } else {
                        sections.entry(key.clone()).or_default().push(field.clone());
                    }
                }
                sections.entry(key.clone()).or_default();
            }
            None => sections.entry(String::new()).or_default().push(key.clone()),
        }
    }
    let public: BTreeMap<String, Vec<String>> = PUBLIC_FIELDS
        .iter()
        .map(|&(section, fields)| {
            let mut fields: Vec<String> = fields.iter().map(|&field| field.to_owned()).collect();
            fields.sort_unstable();
            (section.to_owned(), fields)
        })
        .collect();
    for fields in sections.values_mut() {
        fields.sort_unstable();
    }
    assert_eq!(sections, public);
}

fn verdict(document: &Value) -> Result<(), String> {
    DesiredConfig::from_json(document)
        .map(drop)
        .map_err(|error| error.to_string())
}

#[test]
fn tolerances_and_whitespace_match_the_drone() {
    let config = config_vectors();

    // x + w may pass 1.0 by ROI_TOLERANCE (1e-9), the slack 0.1 + 0.9 needs in binary.
    let mut roi = config["task_profile_regions"]["with_regions"]["input"].clone();
    roi["ai"]["task_profile"]["body"]["regions"] = Value::Null;
    for (w, accepted) in [(0.500_000_000_5, true), (0.500_000_002, false)] {
        roi["ai"]["task_profile"]["body"]["roi"] = json!({"x": 0.5, "y": 0.0, "w": w, "h": 1.0});
        assert_eq!(verdict(&roi).is_ok(), accepted, "w = {w}");
    }

    // A mount rotation's norm may miss 1.0 by QUATERNION_NORM_TOLERANCE (1e-6).
    let mut camera = config["payload_camera"]["with_camera"]["input"].clone();
    for (x, accepted) in [(0.001, true), (0.0015, false)] {
        camera["payload"]["camera"]["mount_rotation"] =
            json!({"w": 1.0, "x": x, "y": 0.0, "z": 0.0});
        assert_eq!(verdict(&camera).is_ok(), accepted, "x = {x}");
    }

    // str.isspace counts the information separators U+001C to U+001F.
    let mut named = config["document"]["input"].clone();
    for separator in ['\u{1c}', '\u{1f}'] {
        named["vehicle"]["name"] = json!(format!("a{separator}b"));
        assert!(verdict(&named).is_err(), "{separator:?}");
    }
    named["vehicle"]["name"] = json!("a-b");
    assert!(verdict(&named).is_ok());
}

#[test]
fn a_config_text_reads_one_way_or_is_refused() {
    let config = config_vectors();
    let mut document = config["task_profile_regions"]["with_regions"]["input"].clone();
    document["ai"]["task_profile"]["body"]["regions"] = Value::Null;
    document["ai"]["task_profile"]["body"]["roi"] = json!({"x": 0, "y": 0.0, "w": 0.5, "h": 0.5});
    let document = document.to_string();
    assert!(DesiredConfig::from_json_text(document.as_bytes()).is_ok());

    // Python reads `-0` as the int 0, which pydantic dumps as 0.0; serde_json reads it as -0.0.
    let negative_zero = document.replacen(r#""x":0,"#, r#""x":-0,"#, 1);
    assert_ne!(negative_zero, document);
    assert_eq!(
        DesiredConfig::from_json_text(negative_zero.as_bytes()),
        Err(ConfigError::Text(StrictJsonError::NegativeZeroInteger))
    );

    let repeated = document.replacen(
        r#""schema_version":1"#,
        r#""schema_version":1,"schema_version":1"#,
        1,
    );
    assert_eq!(
        DesiredConfig::from_json_text(repeated.as_bytes()),
        Err(ConfigError::Text(StrictJsonError::DuplicateKey(
            "schema_version".to_owned()
        )))
    );
}

#[test]
fn an_invalid_document_has_no_digest() {
    let config = config_vectors();
    let mut document = DesiredConfig::from_json(&config["document"]["input"]).expect("valid");
    document.vehicle.name = "a b".to_owned();
    assert!(ConfigDigest::of(&document).is_err());
    assert!(document.canonical_json().is_err());
}
