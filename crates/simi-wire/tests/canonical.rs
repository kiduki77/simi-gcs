use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use simi_wire::{
    CanonicalError, ContentHash, JcsError, ParseDigestError, PayloadHash, canonical_json, jcs_json,
    to_canonical, to_jcs,
};

/// Every drone wire vector file, relative to this crate. The geometry vectors live in simi-geo
/// with the code they test.
const VECTOR_FILES: [&str; 5] = [
    "vectors/contract-vectors.json",
    "vectors/vectors-ai.json",
    "vectors/vectors-collect-live.json",
    "vectors/vectors-collect.json",
    "../simi-geo/vectors/vectors-geo.json",
];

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

/// Every canonical string the drone wrote into its vectors: `canonical_json.cases[].canonical` and each
/// string under a key ending in `canonical_json`.
fn canonical_strings(value: &Value, key: &str, out: &mut Vec<String>) {
    match value {
        Value::String(text) if key.ends_with("canonical_json") => out.push(text.clone()),
        Value::Object(map) => {
            if key == "canonical_json" {
                for case in map["cases"].as_array().expect("cases") {
                    out.push(str_at(case, "/canonical").to_owned());
                }
            }
            for (child_key, child) in map {
                canonical_strings(child, child_key, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                canonical_strings(item, key, out);
            }
        }
        _ => {}
    }
}

#[test]
fn every_vector_canonical_string_is_a_fixed_point() {
    let mut strings = Vec::new();
    for file in VECTOR_FILES {
        canonical_strings(&read_json(&crate_file(file)), "", &mut strings);
    }
    assert_eq!(strings.len(), 27);
    for text in strings {
        let parsed: Value = serde_json::from_str(&text).expect(&text);
        assert_eq!(to_canonical(&parsed).as_deref(), Ok(text.as_str()));
    }
}

#[derive(Serialize)]
struct RenderedProfile {
    profile_id: String,
    revision: u32,
    body: ProfileBody,
}

#[derive(Serialize)]
struct ProfileBody {
    classes: Vec<String>,
    score_threshold: f64,
    top_k: u32,
    nms_iou: f64,
    max_hz: f64,
    roi: Option<Vec<f64>>,
    outputs: HashMap<String, bool>,
}

#[test]
fn typed_value_writes_the_drone_rendered_file() {
    let ai = vector("vectors-ai.json");
    let profile = RenderedProfile {
        profile_id: "0192f5a4-1111-7abc-8def-0123456789ab".to_owned(),
        revision: 7,
        body: ProfileBody {
            classes: vec!["person".to_owned()],
            score_threshold: 0.35,
            top_k: 100,
            nms_iou: 0.45,
            max_hz: 5.0,
            roi: None,
            outputs: HashMap::from([
                ("tracking".to_owned(), false),
                ("record".to_owned(), true),
                ("overlay".to_owned(), true),
            ]),
        },
    };
    let expected = str_at(&ai, "/task_profile/rendered_file_canonical_json");
    assert_eq!(canonical_json(&profile).as_deref(), Ok(expected));
    assert_eq!(
        ContentHash::of(&profile).map(|hash| *hash.as_bytes()),
        Ok(Sha256::digest(expected).into())
    );
}

#[test]
fn keys_sort_by_code_point_for_canonical_and_utf16_for_jcs() {
    // U+FF61 sorts before U+10000 by code point, after it by UTF-16 unit (0xFF61 > 0xD800).
    let value = json!({"\u{ff61}": 1, "\u{10000}": 2});
    assert_eq!(
        to_canonical(&value).as_deref(),
        Ok("{\"\u{ff61}\":1,\"\u{10000}\":2}")
    );
    assert_eq!(
        ContentHash::of(&value)
            .map(|hash| hash.to_string())
            .as_deref(),
        Ok("7d223b709a32f962124f12bdf9987354d5fa7b9ea0d0191b99f213adfa018099")
    );
    assert_eq!(
        to_jcs(&value).as_deref(),
        Ok("{\"\u{10000}\":2,\"\u{ff61}\":1}")
    );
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
    heading: Option<f64>,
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
    let heading_nan = Telemetry {
        altitude: 1.0,
        heading: Some(f64::NAN),
    };
    assert_eq!(
        ContentHash::of(&heading_nan),
        Err(CanonicalError::NonFiniteFloat)
    );

    // Python reads these as nan or inf and then refuses to dump them. serde_json refuses to read them.
    for text in ["NaN", "Infinity", "-Infinity", "1e400", "-1e400"] {
        assert!(serde_json::from_str::<Value>(text).is_err(), "{text}");
    }
}

#[derive(Serialize)]
struct Gimbal {
    heading: f32,
}

#[test]
fn f32_rejected() {
    // Widened, 0.1f32 is 0.10000000149011612: the hash would cover digits the wire text does not carry.
    let gimbal = Gimbal { heading: 0.1 };
    assert_eq!(canonical_json(&gimbal), Err(CanonicalError::F32));
    assert_eq!(ContentHash::of(&gimbal), Err(CanonicalError::F32));
    assert_eq!(jcs_json(&gimbal), Err(JcsError::Value(CanonicalError::F32)));
    assert_eq!(
        PayloadHash::of(&gimbal),
        Err(JcsError::Value(CanonicalError::F32))
    );
}

#[test]
fn digests_parse_from_lowercase_hex() {
    let value = json!({"b": 1, "a": [true, null]});
    let content = ContentHash::of(&value).expect("hashes");
    assert_eq!(content.to_string().parse(), Ok(content));
    let payload = PayloadHash::of(&value).expect("hashes");
    assert_eq!(payload.to_string().parse(), Ok(payload));

    let hex = content.to_string();
    for bad in [
        hex.to_uppercase(),
        hex[..63].to_owned(),
        format!("{hex}0"),
        format!("{}g", &hex[..63]),
        format!("0x{}", &hex[2..]),
        String::new(),
    ] {
        assert_eq!(bad.parse::<ContentHash>(), Err(ParseDigestError), "{bad}");
        assert_eq!(bad.parse::<PayloadHash>(), Err(ParseDigestError), "{bad}");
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
