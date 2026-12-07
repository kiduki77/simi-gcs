use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Value, json};
use simi_wire::{CanonicalError, ContentHash, JcsError, PayloadHash, to_canonical, to_jcs};

const DRONE_RULE: &str = "json.dumps(value, sort_keys=True, separators=(',', ':'), ensure_ascii=False, allow_nan=False) -> UTF-8 -> sha256 hex";

fn crate_file(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(relative)
}

fn read_json(path: &Path) -> Value {
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn vector(name: &str) -> Value {
    read_json(&crate_file(&format!("vectors/{name}")))
}

fn fixture(name: &str) -> Value {
    read_json(&crate_file(&format!("../../parity/fixtures/wire/{name}")))
}

fn str_at<'a>(value: &'a Value, pointer: &str) -> &'a str {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("{pointer} is not a string"))
}

fn float_from_bits(case: &Value) -> f64 {
    f64::from_bits(u64::from_str_radix(str_at(case, "/bits"), 16).expect("bits are hex"))
}

#[test]
fn canonical_matches_python_vectors() {
    let contract = vector("contract-vectors.json");
    let section = &contract["canonical_json"];
    assert_eq!(str_at(section, "/rule"), DRONE_RULE);

    let cases = section["cases"].as_array().expect("cases");
    assert_eq!(cases.len(), 14);
    for case in cases {
        let why = str_at(case, "/why");
        let input: Value = serde_json::from_str(str_at(case, "/input_json")).expect(why);
        assert_eq!(
            to_canonical(&input).as_deref(),
            Ok(str_at(case, "/canonical")),
            "{why}"
        );
        assert_eq!(
            ContentHash::of(&input)
                .map(|hash| hash.to_string())
                .as_deref(),
            Ok(str_at(case, "/sha256")),
            "{why}"
        );
    }

    // Digests elsewhere in the vectors that hash a sibling document with the same rule.
    let ai = vector("vectors-ai.json");
    let documents = [
        (&contract["config"], "public_fields", "public_fields_sha256"),
        (&contract["config"], "json_schema", "json_schema_sha256"),
        (&ai["release"], "input", "release_digest"),
    ];
    for (parent, document, digest) in documents {
        assert_eq!(
            ContentHash::of(&parent[document])
                .map(|hash| hash.to_string())
                .as_deref(),
            Ok(str_at(parent, &format!("/{digest}"))),
            "{document}"
        );
    }
}

#[test]
fn nested_arrays_and_non_ascii_keep_python_bytes() {
    let value = json!({
        "이름": [[1, [2.5, {"b": "é\u{2028}", "a": []}]], "😀", [[[]]]],
        "Z": {"y": -0.0, "x": 1e16},
    });
    let expected = "{\"Z\":{\"x\":1e+16,\"y\":-0.0},\"이름\":[[1,[2.5,{\"a\":[],\"b\":\"é\u{2028}\"}]],\"😀\",[[[]]]]}";
    assert_eq!(to_canonical(&value).as_deref(), Ok(expected));
    assert_eq!(
        ContentHash::of(&value)
            .map(|hash| hash.to_string())
            .as_deref(),
        Ok("85e1e65d4ed111215a2d49d573e0002ebbcc9ebc7dbac467fa293a2362fe2d9a")
    );
}

#[test]
fn integers_and_floats_stay_apart() {
    assert_eq!(
        to_canonical(&json!([1, 1.0, u64::MAX, i64::MIN])).as_deref(),
        Ok("[1,1.0,18446744073709551615,-9223372036854775808]")
    );
}

#[test]
fn float_repr_matches_python() {
    let file = fixture("float_repr.json");
    let cases = file["cases"].as_array().expect("cases");
    assert_eq!(cases.len(), 2000);
    let mut mismatches = Vec::new();
    for case in cases {
        let value = float_from_bits(case);
        let python = str_at(case, "/repr");
        let ours = to_canonical(&Value::from(value)).expect("finite");
        if ours != python {
            mismatches.push(format!(
                "{}: python {python}, ours {ours}",
                str_at(case, "/bits")
            ));
        }
        // Parsing Python's text must give the same bits back, or a re-canonicalized float drifts.
        let parsed: Value = serde_json::from_str(python).expect("repr parses");
        assert_eq!(
            parsed.as_f64().map(f64::to_bits),
            Some(value.to_bits()),
            "{python}"
        );
    }
    assert!(
        mismatches.is_empty(),
        "{} mismatches:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

#[derive(Serialize)]
struct Telemetry {
    altitude: f64,
    heading: Option<f32>,
}

#[test]
fn nan_rejected() {
    let contract = vector("contract-vectors.json");
    assert_eq!(
        contract["canonical_json"]["rejects"],
        json!(["nan", "inf", "-inf"])
    );

    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert_eq!(ContentHash::of(&bad), Err(CanonicalError::NonFiniteFloat));
        let nested = Telemetry {
            altitude: bad,
            heading: None,
        };
        assert_eq!(
            ContentHash::of(&nested),
            Err(CanonicalError::NonFiniteFloat)
        );
        let in_map = BTreeMap::from([("altitude", vec![1.0, bad])]);
        assert_eq!(
            ContentHash::of(&in_map),
            Err(CanonicalError::NonFiniteFloat)
        );
        assert_eq!(
            PayloadHash::of(&in_map),
            Err(JcsError::Value(CanonicalError::NonFiniteFloat))
        );
    }
    let f32_nan = Telemetry {
        altitude: 1.0,
        heading: Some(f32::NAN),
    };
    assert_eq!(
        ContentHash::of(&f32_nan),
        Err(CanonicalError::NonFiniteFloat)
    );

    // Python reads these as nan or inf and then refuses to dump them. serde_json refuses to read them.
    for text in ["NaN", "Infinity", "-Infinity", "1e400", "-1e400"] {
        assert!(serde_json::from_str::<Value>(text).is_err(), "{text}");
    }
}

#[derive(Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
enum Axis {
    Pitch,
    Yaw,
}

#[test]
fn map_keys_must_be_strings() {
    let by_number = BTreeMap::from([(2u8, "two"), (10u8, "ten")]);
    assert_eq!(
        ContentHash::of(&by_number),
        Err(CanonicalError::NonStringKey)
    );
    assert_eq!(
        PayloadHash::of(&by_number),
        Err(JcsError::Value(CanonicalError::NonStringKey))
    );

    let by_axis = BTreeMap::from([(Axis::Yaw, 1), (Axis::Pitch, 2)]);
    assert_eq!(
        ContentHash::of(&by_axis),
        ContentHash::of(&json!({"pitch": 2, "yaw": 1}))
    );
}

#[test]
fn jcs_mission_payload_hash() {
    let file = fixture("jcs.json");
    assert_eq!(
        file["source"],
        json!(["backend.platform.storage.canonical_json.canonical_bytes"])
    );
    let cases = file["cases"].as_array().expect("cases");
    let (documents, floats): (Vec<_>, Vec<_>) = cases
        .iter()
        .partition(|case| case.get("document").is_some());
    assert_eq!(documents.len(), 27);
    assert_eq!(floats.len(), 2000);

    for case in documents {
        let document = &case["document"];
        match case.get("error").and_then(Value::as_str) {
            Some(error) => {
                assert_eq!(error, "IntegerDomainError");
                assert!(
                    matches!(to_jcs(document), Err(JcsError::UnsafeInteger(_))),
                    "{document}"
                );
            }
            None => {
                assert_eq!(
                    to_jcs(document).as_deref(),
                    Ok(str_at(case, "/jcs")),
                    "{document}"
                );
                assert_eq!(
                    PayloadHash::of(document)
                        .map(|hash| hash.to_string())
                        .as_deref(),
                    Ok(str_at(case, "/sha256")),
                    "{document}"
                );
            }
        }
    }

    let mut mismatches = Vec::new();
    for case in floats {
        let python = str_at(case, "/jcs");
        let ours = to_jcs(&Value::from(float_from_bits(case))).expect("finite");
        if ours != python {
            mismatches.push(format!(
                "{}: python {python}, ours {ours}",
                str_at(case, "/bits")
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} mismatches:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}
