use std::path::Path;

use ed25519_dalek::{Signer as _, SigningKey};
use serde_json::Value;
use simi_wire::signing::{
    CLOCK_SKEW_S, DeviceKey, KEY_BYTES, NONCE_BYTES, NewlineInField, PUBLIC_REQUESTS,
    RESPONSE_SCHEME, RequestSignature, RequestToSign, ResponseRejected, SIGNING_SCHEME,
    b64url_decode, b64url_encode, device_id_for, gcs_id_for, is_unsigned_response_path,
    response_message, verify_response,
};

fn contract() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("vectors/contract-vectors.json");
    serde_json::from_slice(&std::fs::read(path).expect("contract-vectors.json")).expect("json")
}

fn text<'a>(value: &'a Value, pointer: &str) -> &'a str {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("{pointer} is not a string"))
}

fn seed(contract: &Value, name: &str) -> SigningKey {
    let hex = text(contract, &format!("/seeds/{name}"));
    let bytes: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).expect("hex seed"))
        .collect();
    SigningKey::from_bytes(&bytes.try_into().expect("32-byte seed"))
}

fn request<'a>(case: &'a Value) -> RequestToSign<'a> {
    RequestToSign {
        device_id: text(case, "/device_id"),
        method: text(case, "/method"),
        raw_path: text(case, "/raw_path"),
        raw_query: text(case, "/raw_query"),
        content_type: text(case, "/content_type"),
        timestamp: case["timestamp"].as_i64().expect("timestamp"),
        nonce: text(case, "/nonce"),
        body: text(case, "/body_utf8").as_bytes(),
    }
}

fn device(contract: &Value) -> DeviceKey {
    DeviceKey::parse(text(contract, "/identities/device_public_key")).expect("device key")
}

fn first_request_signature(contract: &Value) -> RequestSignature {
    let case = &contract["request_signing"][0];
    request(case)
        .sign(&seed(contract, "gcs_ed25519"))
        .expect("signs")
}

#[test]
fn identities_derive_from_the_seeds() {
    let contract = contract();
    let ids = &contract["identities"];
    for (seed_name, key_field, id_field, id_for) in [
        (
            "device_ed25519",
            "device_public_key",
            "device_id",
            device_id_for as fn(&[u8; 32]) -> String,
        ),
        ("gcs_ed25519", "gcs_public_key", "gcs_id", gcs_id_for),
    ] {
        let public = seed(&contract, seed_name).verifying_key().to_bytes();
        assert_eq!(b64url_encode(&public), text(ids, &format!("/{key_field}")));
        assert_eq!(id_for(&public), text(ids, &format!("/{id_field}")));
    }
    let ones = b64url_decode::<KEY_BYTES>(text(ids, "/pubkey_01/b64url")).expect("b64url");
    assert_eq!(ones, [1; 32]);
    assert_eq!(device_id_for(&ones), text(ids, "/pubkey_01/device_id"));
    assert_eq!(gcs_id_for(&ones), text(ids, "/pubkey_01/gcs_id"));
    assert_eq!(device(&contract).device_id(), text(ids, "/device_id"));
}

#[test]
fn constants_and_schemes_agree() {
    let contract = contract();
    let constants = &contract["constants"];
    assert_eq!(constants["clock_skew_s"].as_u64(), Some(CLOCK_SKEW_S));
    assert_eq!(constants["nonce_bytes"].as_u64(), Some(NONCE_BYTES as u64));
    assert_eq!(constants["key_bytes"].as_u64(), Some(KEY_BYTES as u64));
    assert_eq!(text(&contract, "/schemes/signing"), SIGNING_SCHEME);
    assert_eq!(text(&contract, "/schemes/response"), RESPONSE_SCHEME);
}

#[test]
fn b64url_has_one_spelling() {
    let ones = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE";
    assert!(b64url_decode::<32>(ones).is_ok());
    for other in [
        &format!("{ones}="),
        "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQF", // spare bits set
        "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQ",
        "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBA+E",
    ] {
        assert!(b64url_decode::<32>(other).is_err(), "{other}");
    }
}

#[test]
fn signing_vectors() {
    let contract = contract();
    let gcs = seed(&contract, "gcs_ed25519");
    let cases = contract["request_signing"]
        .as_array()
        .expect("request_signing");
    assert_eq!(cases.len(), 3);
    for case in cases {
        let why = text(case, "/why");
        let request = request(case);
        assert_eq!(
            request.canonical().as_deref(),
            Ok(text(case, "/canonical").as_bytes()),
            "{why}"
        );
        assert_eq!(
            request
                .sign(&gcs)
                .map(|signature| signature.to_string())
                .as_deref(),
            Ok(text(case, "/gcs_signature")),
            "{why}"
        );
    }

    let device_seed = seed(&contract, "device_ed25519");
    let device = device(&contract);
    let request_signature = first_request_signature(&contract);
    let cases = contract["response_signing"]
        .as_array()
        .expect("response_signing");
    assert_eq!(cases.len(), 3);
    for case in cases {
        let why = text(case, "/why");
        let status = u16::try_from(case["status"].as_u64().expect("status")).expect("u16 status");
        let body = text(case, "/body_utf8").as_bytes();
        let message = response_message(device.device_id(), &request_signature, status, body);
        assert_eq!(message, text(case, "/message").as_bytes(), "{why}");
        let signature = b64url_encode(&device_seed.sign(&message).to_bytes());
        assert_eq!(signature, text(case, "/device_signature"), "{why}");
        let verified = verify_response(
            &device,
            &request_signature,
            status,
            Some(&signature),
            body.to_vec(),
        )
        .unwrap_or_else(|error| panic!("{why}: {error}"));
        assert_eq!(
            (verified.status(), verified.bytes()),
            (status, body),
            "{why}"
        );
    }
}

#[test]
fn a_line_break_in_any_field_is_not_signed() {
    let contract = contract();
    let gcs = seed(&contract, "gcs_ed25519");
    let case = &contract["request_signing"][0];
    let broken = [
        RequestToSign {
            raw_path: "/api/v1/config\n",
            ..request(case)
        },
        RequestToSign {
            raw_query: "a=1\rb=2",
            ..request(case)
        },
        RequestToSign {
            content_type: "application/json\n",
            ..request(case)
        },
        RequestToSign {
            nonce: "CAgI\nCAgI",
            ..request(case)
        },
        RequestToSign {
            device_id: "dx-PRQ8CZX2YCXFWRPN\n",
            ..request(case)
        },
        RequestToSign {
            method: "POST\n",
            ..request(case)
        },
    ];
    for request in broken {
        assert_eq!(request.sign(&gcs), Err(NewlineInField), "{request:?}");
    }
}

#[test]
fn response_signature_checked_before_parse() {
    let contract = contract();
    let device = device(&contract);
    let request_signature = first_request_signature(&contract);
    let case = &contract["response_signing"][1];
    assert_eq!(text(case, "/why"), "error_envelope");
    let signature = text(case, "/device_signature");
    let body = text(case, "/body_utf8").as_bytes().to_vec();

    // A signed error response verifies and only then reads.
    let verified = verify_response(
        &device,
        &request_signature,
        422,
        Some(signature),
        body.clone(),
    )
    .expect("a signed 422 verifies");
    let parsed: Value = verified.json().expect("json");
    assert_eq!(parsed["detail"]["code"], "envelope_invalid");

    let mut tampered = body.clone();
    tampered[12] ^= 1;
    let other_request = request(&contract["request_signing"][1])
        .sign(&seed(&contract, "gcs_ed25519"))
        .expect("signs");
    let other_device =
        DeviceKey::parse(text(&contract, "/identities/gcs_public_key")).expect("key");
    let refused = [
        (
            "unsigned 500",
            verify_response(&device, &request_signature, 500, None, body.clone()),
            ResponseRejected::Unsigned,
        ),
        (
            "unsigned 200",
            verify_response(&device, &request_signature, 200, None, body.clone()),
            ResponseRejected::Unsigned,
        ),
        (
            "body changed",
            verify_response(&device, &request_signature, 422, Some(signature), tampered),
            ResponseRejected::BadSignature,
        ),
        (
            "status changed",
            verify_response(
                &device,
                &request_signature,
                200,
                Some(signature),
                body.clone(),
            ),
            ResponseRejected::BadSignature,
        ),
        (
            "answer to another request",
            verify_response(&device, &other_request, 422, Some(signature), body.clone()),
            ResponseRejected::BadSignature,
        ),
        (
            "another device",
            verify_response(
                &other_device,
                &request_signature,
                422,
                Some(signature),
                body.clone(),
            ),
            ResponseRejected::BadSignature,
        ),
        (
            "not base64url",
            verify_response(
                &device,
                &request_signature,
                422,
                Some("not a signature"),
                body.clone(),
            ),
            ResponseRejected::MalformedSignature,
        ),
        (
            "padded",
            verify_response(
                &device,
                &request_signature,
                422,
                Some(&format!("{signature}==")),
                body,
            ),
            ResponseRejected::MalformedSignature,
        ),
    ];
    for (why, result, expected) in refused {
        assert_eq!(result, Err(expected), "{why}");
    }
}

#[test]
fn public_requests_and_unsigned_responses_agree() {
    let contract = contract();
    let unsigned = &contract["unsigned"];
    let public: Vec<(String, String)> = unsigned["public_requests"]
        .as_array()
        .expect("public_requests")
        .iter()
        .map(|pair| (text(pair, "/0").to_owned(), text(pair, "/1").to_owned()))
        .collect();
    let ours: Vec<(String, String)> = PUBLIC_REQUESTS
        .iter()
        .map(|&(method, path)| (method.to_owned(), path.to_owned()))
        .collect();
    assert_eq!(public, ours);

    let cases = unsigned["unsigned_response_paths"]
        .as_array()
        .expect("paths");
    assert_eq!(cases.len(), 7);
    for case in cases {
        let path = text(case, "/path");
        assert_eq!(
            Some(is_unsigned_response_path(path)),
            case["unsigned"].as_bool(),
            "{path}"
        );
    }
    for path in [
        "/api/v1/sorties//files/x",
        "/api/v1/sorties/s-1/files/",
        "/api/v1/captures/",
        "/api/v1/captures/a/b",
    ] {
        assert!(!is_unsigned_response_path(path), "{path}");
    }
}
