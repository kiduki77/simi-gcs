use std::path::Path;

use ed25519_dalek::{Signer as _, SigningKey};
use serde_json::Value;
use simi_wire::release::FileDigest;
use simi_wire::signing::{
    CLOCK_SKEW_S, DeviceKey, DownloadMismatch, HEADER_CONTENT_TYPE, HEADER_DEVICE, HEADER_GCS,
    HEADER_NONCE, HEADER_SIGNATURE, HEADER_TIMESTAMP, KEY_BYTES, NONCE_BYTES, NONCE_LENGTH, Nonce,
    NonceError, PUBLIC_REQUESTS, RESPONSE_SCHEME, RequestSignature, RequestToSign,
    ResponseRejected, SIGNING_SCHEME, UnsignableField, b64url_decode, b64url_encode, device_id_for,
    gcs_id_for, is_unsigned_response_path, response_message, verify_download, verify_response,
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

fn nonce(case: &Value) -> Nonce {
    Nonce::parse(text(case, "/nonce")).expect("vector nonce")
}

fn request<'a>(case: &'a Value, nonce: &'a Nonce) -> RequestToSign<'a> {
    RequestToSign {
        device_id: text(case, "/device_id"),
        method: text(case, "/method"),
        raw_path: text(case, "/raw_path"),
        raw_query: text(case, "/raw_query"),
        content_type: text(case, "/content_type"),
        timestamp: case["timestamp"].as_i64().expect("timestamp"),
        nonce,
        body: text(case, "/body_utf8").as_bytes(),
    }
}

fn device(contract: &Value) -> DeviceKey {
    DeviceKey::parse(text(contract, "/identities/device_public_key")).expect("device key")
}

fn signature_of_request(contract: &Value, index: usize) -> RequestSignature {
    let case = &contract["request_signing"][index];
    request(case, &nonce(case))
        .sign(&seed(contract, "gcs_ed25519"))
        .expect("signs")
        .signature()
        .clone()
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
        let nonce = nonce(case);
        let request = request(case, &nonce);
        assert_eq!(
            request.canonical().as_deref(),
            Ok(text(case, "/canonical").as_bytes()),
            "{why}"
        );
        let signed = request.sign(&gcs).expect("signs");
        assert_eq!(
            signed.signature().as_str(),
            text(case, "/gcs_signature"),
            "{why}"
        );

        // The headers carry exactly the values that were signed.
        let mut expected = vec![
            (HEADER_DEVICE, text(case, "/device_id")),
            (HEADER_GCS, text(&contract, "/identities/gcs_id")),
            (HEADER_TIMESTAMP, &case["timestamp"].to_string()),
            (HEADER_NONCE, text(case, "/nonce")),
            (HEADER_SIGNATURE, text(case, "/gcs_signature")),
        ]
        .into_iter()
        .map(|(name, value)| (name, value.to_owned()))
        .collect::<Vec<_>>();
        if !request.content_type.is_empty() {
            expected.push((HEADER_CONTENT_TYPE, request.content_type.to_owned()));
        }
        assert_eq!(signed.headers(), expected, "{why}");
    }

    let device_seed = seed(&contract, "device_ed25519");
    let device = device(&contract);
    let request_signature = signature_of_request(&contract, 0);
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
fn only_fields_the_agent_sees_byte_for_byte_are_signed() {
    let contract = contract();
    let gcs = seed(&contract, "gcs_ed25519");
    let case = &contract["request_signing"][0];
    let nonce = nonce(case);
    let base = request(case, &nonce);
    let refused = [
        (
            "raw_path",
            RequestToSign {
                raw_path: "/api/v1/config\n",
                ..base
            },
        ),
        (
            "raw_path",
            RequestToSign {
                raw_path: "/api/v1/a b",
                ..base
            },
        ),
        (
            "raw_path",
            RequestToSign {
                raw_path: "/api/v1/caf\u{e9}",
                ..base
            },
        ),
        (
            "raw_path",
            RequestToSign {
                raw_path: "api/v1/config",
                ..base
            },
        ),
        (
            "raw_query",
            RequestToSign {
                raw_query: "a=1\rb=2",
                ..base
            },
        ),
        (
            "raw_query",
            RequestToSign {
                raw_query: "a=1\tb=2",
                ..base
            },
        ),
        (
            "content_type",
            RequestToSign {
                content_type: "application/json\n",
                ..base
            },
        ),
        (
            "content_type",
            RequestToSign {
                content_type: " application/json",
                ..base
            },
        ),
        (
            "content_type",
            RequestToSign {
                content_type: "application/json ",
                ..base
            },
        ),
        (
            "device_id",
            RequestToSign {
                device_id: "dx-PRQ8CZX2YCXFWRPN\n",
                ..base
            },
        ),
        (
            "method",
            RequestToSign {
                method: "POST\n",
                ..base
            },
        ),
        ("method", RequestToSign { method: "", ..base }),
    ];
    for (field, request) in refused {
        assert_eq!(
            request.sign(&gcs),
            Err(UnsignableField(field)),
            "{request:?}"
        );
    }
    let charset = RequestToSign {
        content_type: "application/json; charset=utf-8",
        ..base
    };
    assert!(charset.sign(&gcs).is_ok());
}

#[test]
fn nonces_have_the_one_shape_the_agent_takes() {
    let shape = |nonce: &Nonce| {
        nonce.as_str().len() == NONCE_LENGTH
            && nonce
                .as_str()
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    let first = Nonce::generate();
    let second = Nonce::generate();
    assert!(shape(&first) && shape(&second), "{first:?} {second:?}");
    assert_ne!(first, second);
    assert_eq!(Nonce::parse(first.as_str()), Ok(first));
    for bad in [
        "CAgI\nCAgI",
        "CAgICAgICAgICAgICAgIC",
        "CAgICAgICAgICAgICAgICAg",
        "CAgICAgICAgICAgICAgI+A",
        "CAgICAgICAgICAgICAgI=A",
    ] {
        assert_eq!(Nonce::parse(bad), Err(NonceError), "{bad:?}");
    }
}

#[test]
fn response_signature_checked_before_parse() {
    let contract = contract();
    let device = device(&contract);
    let request_signature = signature_of_request(&contract, 0);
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
    let other_request = signature_of_request(&contract, 1);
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
    // Python's re.match: `.` stops at a line break, `$` also matches before one final `\n`.
    for (path, unsigned) in [
        ("/api/v1/sorties//files/x", false),
        ("/api/v1/sorties/s-1/files/", false),
        ("/api/v1/captures/", false),
        ("/api/v1/captures/a/b", false),
        ("/api/v1/sorties/s/files/a\n", true),
        ("/api/v1/sorties/s/files/a\nb", false),
        ("/api/v1/sorties/s/files/a\n\n", false),
        ("/api/v1/sorties/s/files/\n", false),
        ("/api/v1/sorties/s\n/files/a", true),
        ("/api/v1/captures/a\nb", true),
    ] {
        assert_eq!(is_unsigned_response_path(path), unsigned, "{path:?}");
    }
}

#[test]
fn an_unsigned_download_is_used_only_at_its_listed_digest() {
    let body = b"flight log".to_vec();
    let listed = FileDigest::of(&body);
    let verified = verify_download(listed, body.clone()).expect("listed bytes");
    assert_eq!(verified.bytes(), body.as_slice());

    let mut changed = body;
    changed[0] ^= 1;
    assert_eq!(
        verify_download(listed, changed.clone()),
        Err(DownloadMismatch {
            expected: listed,
            actual: FileDigest::of(&changed),
        })
    );
}
