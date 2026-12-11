//! Acceptance tests for the `simi-model-validation` v1 file (design G5-22, table A).
//!
//! Files are built by hand here, independent of `model_validation::sign`, so every malformed
//! envelope can be produced. Keys follow the design's N2 helper.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use ed25519_dalek::{Signer, SigningKey};
use record_api::model_validation::{
    CertificateFingerprint, Condition, CriteriaRef, DOMAIN, FORMAT, FidelityAxis, FileVerdict,
    InvalidReason, MAX_CERTIFICATE_BYTES, MAX_FILE_BYTES, ModelSubject, ModelValidation,
    PayloadDigest, RecordError, RecordStatus, StudioRun, VERSION, ValidationEntry, sign, verify,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

/// An end-entity certificate with a P-256 key, made once with Python `cryptography` 50
/// (`ec.generate_private_key(SECP256R1())`, self-signed, CN `simi-record-api-p256-test`,
/// basicConstraints CA:FALSE). The private key was discarded.
const P256_CERTIFICATE: &str = "MIIBczCCARigAwIBAgIUMip9QTUlWR20jPlu4Ft3EQicbqgwCgYIKoZIzj0EAwIwJDEiMCAGA1UEAwwZc2ltaS1yZWNvcmQtYXBpLXAyNTYtdGVzdDAgFw0yNjAxMDEwMDAwMDBaGA8yMTI1MTIwODAwMDAwMFowJDEiMCAGA1UEAwwZc2ltaS1yZWNvcmQtYXBpLXAyNTYtdGVzdDBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABCZTWs0HnYiGchRyiGOKbld9MUhnBRT30TsfoeUzq_v5jUmxSbPDPM9-1brHT53RW4OL_xC4dVfpNoyTe-fjElKjJjAkMAwGA1UdEwEB_wQCMAAwFAYDVR0RBA0wC4IJcDI1Ni50ZXN0MAoGCCqGSM49BAMCA0kAMEYCIQDDIvbD0GqGBEdCSmRqVa3wamoL8C5vqmOZSMLKAH5n1wIhAIhWbkmHG8-OiHVKfyq1cL-hsbBRlp8EF291zVBH0CB0";

const FIXTURE: &[u8] = include_bytes!("fixtures/model-validation-v1.json");
const FIXTURE_EXPECTED: &[u8] = include_bytes!("fixtures/model-validation-v1.expected.json");
const FIXTURE_SIGNER_FINGERPRINT: &str =
    "a35a889f0b7037d4dc0211a8a396498ae841d1f9383576c0162eaf33799a33c5";
const FIXTURE_PAYLOAD_SHA256: &str =
    "66716753bcc1e70d291553068dc3cf78f2e670fec3e5ccef53d132c3910eb510";

const MODEL_SHA256: &str = "3f9a1c0b7d2e4f6a8b0c1d2e3f4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e1f2a";

struct StudioKey {
    signing: SigningKey,
    certificate: Vec<u8>,
    _dir: TempDir,
}

impl StudioKey {
    fn new() -> StudioKey {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("studio.key");
        let (identity, _) = simi_identity::GcsIdentity::load_or_create(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let seed: [u8; 32] = URL_SAFE_NO_PAD
            .decode(text.trim_end())
            .unwrap()
            .try_into()
            .unwrap();
        StudioKey {
            signing: SigningKey::from_bytes(&seed),
            certificate: identity.tls_certificate().as_ref().to_vec(),
            _dir: dir,
        }
    }

    fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.signing.sign(message).to_bytes()
    }
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn domain_message(payload: &[u8]) -> Vec<u8> {
    [DOMAIN, payload].concat()
}

fn envelope(payload: &[u8], certificate: &[u8], signature: &[u8]) -> Value {
    json!({
        "format": FORMAT,
        "version": VERSION,
        "payload": b64(payload),
        "signer": { "certificate": b64(certificate) },
        "signature": b64(signature),
    })
}

fn signed_envelope(key: &StudioKey, payload: &[u8]) -> Value {
    envelope(
        payload,
        &key.certificate,
        &key.sign(&domain_message(payload)),
    )
}

fn to_file(envelope: &Value) -> Vec<u8> {
    serde_json::to_vec(envelope).unwrap()
}

fn signed_file(key: &StudioKey, payload: &[u8]) -> Vec<u8> {
    to_file(&signed_envelope(key, payload))
}

fn signed_value(key: &StudioKey, payload: &Value) -> Vec<u8> {
    signed_file(key, &serde_json::to_vec(payload).unwrap())
}

fn text(s: &str) -> String {
    s.to_owned()
}

fn entry(id: &str, metric: &str, status: RecordStatus) -> ValidationEntry {
    ValidationEntry {
        id: text(id),
        metric: text(metric),
        value: Some(0.912),
        unit: None,
        criteria: CriteriaRef {
            id: text("det-precision-min"),
            version: 2,
        },
        status,
        conditions: vec![Condition {
            name: text("weather"),
            value: text("clear"),
        }],
        limitations: Vec::new(),
    }
}

fn payload(statuses: &[RecordStatus]) -> ModelValidation {
    ModelValidation {
        version: 1,
        model: ModelSubject {
            sha256: text(MODEL_SHA256),
            size: 12_884_017,
        },
        studio: StudioRun {
            instance_id: text("studio-7f3c2a9e"),
            name: text("Hangar 2 Studio"),
            software_version: text("0.7.2"),
        },
        produced_at_ms: 1_765_411_200_000,
        fidelity: vec![FidelityAxis {
            axis: text("sensor"),
            level: text("rendered"),
        }],
        records: statuses
            .iter()
            .enumerate()
            .map(|(i, status)| entry(&format!("run-0001/{i}"), "precision", *status))
            .collect(),
    }
}

fn payload_value(statuses: &[RecordStatus]) -> Value {
    serde_json::to_value(payload(statuses)).unwrap()
}

fn minimal_records(count: usize) -> Value {
    Value::Array(
        (0..count)
            .map(|i| {
                json!({
                    "id": format!("r{i}"),
                    "metric": "m",
                    "value": null,
                    "unit": null,
                    "criteria": { "id": "c", "version": 1 },
                    "status": "pass",
                    "conditions": [],
                    "limitations": [],
                })
            })
            .collect(),
    )
}

#[test]
fn a_signed_file_verifies_and_names_its_signer() {
    let key = StudioKey::new();
    let expected = payload(&[RecordStatus::Pass, RecordStatus::Pass]);
    let payload_bytes = serde_json::to_vec(&expected).unwrap();
    let file = signed_file(&key, &payload_bytes);

    let verified = verify(&file).expect("a well-formed signed file verifies");

    assert_eq!(
        verified.payload, expected,
        "verify returns the signed payload"
    );
    assert_eq!(
        verified.verdict,
        FileVerdict::Pass,
        "two pass records give pass"
    );
    assert_eq!(
        verified.signer_fingerprint,
        CertificateFingerprint(sha256(&key.certificate)),
        "the signer is named by sha256 of the certificate DER"
    );
    assert_eq!(
        verified.signer_fingerprint.to_string(),
        hex(&sha256(&key.certificate)),
        "the fingerprint displays as lowercase hex"
    );
    assert_eq!(
        verified.payload_sha256,
        PayloadDigest(sha256(&domain_message(&payload_bytes))),
        "payload_sha256 is sha256(DOMAIN || decoded payload bytes)"
    );
    assert_eq!(
        verified.file_sha256,
        hex(&sha256(&file)),
        "file_sha256 is lowercase hex sha256 of the raw file"
    );
}

#[test]
fn a_changed_payload_fails_the_signature() {
    let key = StudioKey::new();
    let payload_bytes = serde_json::to_vec(&payload(&[RecordStatus::Pass])).unwrap();
    let original = signed_envelope(&key, &payload_bytes);
    assert!(
        verify(&to_file(&original)).is_ok(),
        "the untouched file verifies"
    );

    let at = payload_bytes
        .windows(6)
        .position(|window| window == b"Hangar")
        .unwrap();
    let mut changed = payload_bytes.clone();
    changed[at] = b'J';
    serde_json::from_slice::<ModelValidation>(&changed)
        .expect("the changed payload is still a well-formed payload");
    let mut tampered = original.clone();
    tampered["payload"] = json!(b64(&changed));

    assert_eq!(
        verify(&to_file(&tampered)),
        Err(RecordError::SignatureInvalid),
        "one changed payload byte under the old signature fails"
    );
}

#[test]
fn a_signature_from_another_key_fails() {
    let studio = StudioKey::new();
    let other = StudioKey::new();
    let payload_bytes = serde_json::to_vec(&payload(&[RecordStatus::Pass])).unwrap();
    assert!(
        verify(&signed_file(&other, &payload_bytes)).is_ok(),
        "the other key's signature verifies under its own certificate"
    );

    let forged = envelope(
        &payload_bytes,
        &studio.certificate,
        &other.sign(&domain_message(&payload_bytes)),
    );

    assert_eq!(
        verify(&to_file(&forged)),
        Err(RecordError::SignatureInvalid),
        "a signature by a key other than the certificate's fails"
    );
}

#[test]
fn a_certificate_that_is_not_ed25519_is_refused() {
    let key = StudioKey::new();
    let payload_bytes = serde_json::to_vec(&payload(&[RecordStatus::Pass])).unwrap();
    let signature = key.sign(&domain_message(&payload_bytes));

    let not_der = envelope(&payload_bytes, b"this is not a certificate", &signature);
    assert_eq!(
        verify(&to_file(&not_der)),
        Err(RecordError::InvalidCertificate),
        "bytes that are not DER are an invalid certificate"
    );

    let truncated = &key.certificate[..key.certificate.len() / 2];
    let cut = envelope(&payload_bytes, truncated, &signature);
    assert_eq!(
        verify(&to_file(&cut)),
        Err(RecordError::InvalidCertificate),
        "a truncated certificate is an invalid certificate"
    );

    let p256 = URL_SAFE_NO_PAD.decode(P256_CERTIFICATE).unwrap();
    for signature in [signature, [0u8; 64]] {
        let wrong_key_type = envelope(&payload_bytes, &p256, &signature);
        assert_eq!(
            verify(&to_file(&wrong_key_type)),
            Err(RecordError::SignatureInvalid),
            "a certificate with a P-256 key never verifies an Ed25519 signature"
        );
    }
}

#[test]
fn signatures_are_bound_to_the_record_domain() {
    let key = StudioKey::new();
    let payload_bytes = serde_json::to_vec(&payload(&[RecordStatus::Pass])).unwrap();
    assert!(
        verify(&signed_file(&key, &payload_bytes)).is_ok(),
        "a signature over DOMAIN || payload verifies"
    );

    let bare = envelope(&payload_bytes, &key.certificate, &key.sign(&payload_bytes));
    assert_eq!(
        verify(&to_file(&bare)),
        Err(RecordError::SignatureInvalid),
        "a signature over the payload alone fails"
    );

    let other_artifact = [b"simi-capture-record-v1\0".as_slice(), &payload_bytes].concat();
    let reused = envelope(&payload_bytes, &key.certificate, &key.sign(&other_artifact));
    assert_eq!(
        verify(&to_file(&reused)),
        Err(RecordError::SignatureInvalid),
        "a signature made under another artifact's domain fails"
    );
}

#[test]
fn malformed_envelopes_are_refused() {
    let key = StudioKey::new();
    let payload_bytes = serde_json::to_vec(&payload(&[RecordStatus::Pass])).unwrap();
    let base = signed_envelope(&key, &payload_bytes);
    let signature = key.sign(&domain_message(&payload_bytes));
    let edited = |edit: &dyn Fn(&mut Value)| {
        let mut value = base.clone();
        edit(&mut value);
        to_file(&value)
    };

    let mut padded_payload = payload_bytes.clone();
    while padded_payload.len() % 3 != 1 {
        padded_payload.push(b' ');
    }
    let mut padded = signed_envelope(&key, &padded_payload);
    padded["payload"] = json!(URL_SAFE.encode(&padded_payload));
    assert!(
        padded["payload"].as_str().unwrap().ends_with("=="),
        "the payload encoding carries padding"
    );

    let full = to_file(&base);
    let cases: Vec<(&str, Vec<u8>, InvalidReason)> = vec![
        (
            "not JSON",
            b"this is not json".to_vec(),
            InvalidReason::NotJson,
        ),
        ("empty file", Vec::new(), InvalidReason::NotJson),
        (
            "truncated JSON",
            full[..full.len() / 2].to_vec(),
            InvalidReason::NotJson,
        ),
        (
            "unknown envelope key",
            edited(&|v| v["comment"] = json!("added by hand")),
            InvalidReason::UnknownField,
        ),
        (
            "unknown key inside signer",
            edited(&|v| v["signer"]["key_id"] = json!("studio-1")),
            InvalidReason::UnknownField,
        ),
        (
            "missing format",
            edited(&|v| {
                v.as_object_mut().unwrap().remove("format");
            }),
            InvalidReason::MissingField,
        ),
        (
            "missing version",
            edited(&|v| {
                v.as_object_mut().unwrap().remove("version");
            }),
            InvalidReason::MissingField,
        ),
        (
            "missing payload",
            edited(&|v| {
                v.as_object_mut().unwrap().remove("payload");
            }),
            InvalidReason::MissingField,
        ),
        (
            "missing signer",
            edited(&|v| {
                v.as_object_mut().unwrap().remove("signer");
            }),
            InvalidReason::MissingField,
        ),
        (
            "missing signer certificate",
            edited(&|v| v["signer"] = json!({})),
            InvalidReason::MissingField,
        ),
        (
            "missing signature",
            edited(&|v| {
                v.as_object_mut().unwrap().remove("signature");
            }),
            InvalidReason::MissingField,
        ),
        (
            "signature with padding",
            edited(&|v| v["signature"] = json!(URL_SAFE.encode(signature))),
            InvalidReason::BadBase64,
        ),
        (
            "payload with padding",
            to_file(&padded),
            InvalidReason::BadBase64,
        ),
        (
            "signature in the standard alphabet",
            edited(&|v| v["signature"] = json!(STANDARD_NO_PAD.encode([0xfb_u8; 64]))),
            InvalidReason::BadBase64,
        ),
        (
            "payload with a character outside base64",
            edited(&|v| v["payload"] = json!("eyJ2ZXJzaW9uIjox!")),
            InvalidReason::BadBase64,
        ),
        (
            "signature of 63 bytes",
            edited(&|v| v["signature"] = json!(b64(&signature[..63]))),
            InvalidReason::BadSignatureLength,
        ),
        (
            "signature of 65 bytes",
            edited(&|v| v["signature"] = json!(b64(&[signature.as_slice(), &[0]].concat()))),
            InvalidReason::BadSignatureLength,
        ),
        (
            "empty signature",
            edited(&|v| v["signature"] = json!("")),
            InvalidReason::BadSignatureLength,
        ),
    ];

    assert!(verify(&full).is_ok(), "the unedited envelope verifies");
    for (case, file, reason) in cases {
        assert_eq!(
            verify(&file),
            Err(RecordError::Invalid { reason }),
            "{case}"
        );
    }
}

#[test]
fn another_format_or_version_is_named() {
    let key = StudioKey::new();
    let payload_bytes = serde_json::to_vec(&payload(&[RecordStatus::Pass])).unwrap();
    let base = signed_envelope(&key, &payload_bytes);
    let edited = |format: &str, version: u32| {
        let mut value = base.clone();
        value["format"] = json!(format);
        value["version"] = json!(version);
        to_file(&value)
    };

    assert!(
        verify(&edited(FORMAT, 1)).is_ok(),
        "format and version 1 verify"
    );
    assert_eq!(
        verify(&edited("simi-sortie-archive", 1)),
        Err(RecordError::NotThisFormat),
        "another format word"
    );
    assert_eq!(
        verify(&edited("Simi-Model-Validation", 1)),
        Err(RecordError::NotThisFormat),
        "the format word is exact"
    );
    assert_eq!(
        verify(&edited(FORMAT, 2)),
        Err(RecordError::UnsupportedVersion { version: 2 }),
        "version 2 is named"
    );
    assert_eq!(
        verify(&edited(FORMAT, 0)),
        Err(RecordError::UnsupportedVersion { version: 0 }),
        "version 0 is named"
    );
    assert_eq!(
        verify(&edited("simi-sortie-archive", 2)),
        Err(RecordError::NotThisFormat),
        "the format is checked before the version"
    );
}

#[test]
fn payload_limits_are_enforced() {
    let key = StudioKey::new();
    let base = payload_value(&[RecordStatus::Pass]);
    let edited = |edit: &dyn Fn(&mut Value)| {
        let mut value = base.clone();
        edit(&mut value);
        value
    };
    let long = |n: usize| json!("x".repeat(n));
    let many = |n: usize, item: Value| Value::Array(vec![item; n]);

    let mut at_caps = base.clone();
    at_caps["studio"]["instance_id"] = long(128);
    at_caps["studio"]["name"] = json!("시".repeat(128));
    at_caps["studio"]["software_version"] = long(128);
    at_caps["fidelity"] = many(
        32,
        json!({ "axis": "x".repeat(128), "level": "x".repeat(128) }),
    );
    at_caps["records"][0]["id"] = long(128);
    at_caps["records"][0]["metric"] = long(128);
    at_caps["records"][0]["unit"] = long(32);
    at_caps["records"][0]["criteria"]["id"] = long(128);
    at_caps["records"][0]["conditions"] = many(
        32,
        json!({ "name": "x".repeat(128), "value": "x".repeat(128) }),
    );
    at_caps["records"][0]["limitations"] = many(32, long(1000));
    let mut empty_unit = base.clone();
    empty_unit["records"][0]["unit"] = json!("");
    let mut most_records = base.clone();
    most_records["records"] = minimal_records(10_000);
    for (case, value) in [
        ("every text at its cap, 128 multibyte chars", at_caps),
        ("an empty unit", empty_unit),
        ("10 000 records", most_records),
    ] {
        let verified = verify(&signed_value(&key, &value)).unwrap_or_else(|error| {
            panic!("{case} is within the limits, got {error:?}");
        });
        assert_eq!(
            serde_json::to_value(&verified.payload).unwrap(),
            value,
            "{case}"
        );
    }

    let exact: Vec<(&str, Value, InvalidReason)> = vec![
        (
            "unknown payload key",
            edited(&|v| v["notes"] = json!("hand edit")),
            InvalidReason::UnknownField,
        ),
        (
            "unknown model key",
            edited(&|v| v["model"]["format"] = json!("onnx")),
            InvalidReason::UnknownField,
        ),
        (
            "unknown record key",
            edited(&|v| v["records"][0]["score"] = json!(1)),
            InvalidReason::UnknownField,
        ),
        (
            "missing payload key",
            edited(&|v| {
                v.as_object_mut().unwrap().remove("produced_at_ms");
            }),
            InvalidReason::MissingField,
        ),
        (
            "records empty",
            edited(&|v| v["records"] = json!([])),
            InvalidReason::EmptyRecords,
        ),
        (
            "10 001 records",
            edited(&|v| v["records"] = minimal_records(10_001)),
            InvalidReason::TooManyRecords,
        ),
        (
            "uppercase model sha256",
            edited(&|v| v["model"]["sha256"] = json!(MODEL_SHA256.to_uppercase())),
            InvalidReason::BadModelSha256,
        ),
        (
            "63 hex model sha256",
            edited(&|v| v["model"]["sha256"] = json!(&MODEL_SHA256[..63])),
            InvalidReason::BadModelSha256,
        ),
        (
            "65 hex model sha256",
            edited(&|v| v["model"]["sha256"] = json!(format!("{MODEL_SHA256}0"))),
            InvalidReason::BadModelSha256,
        ),
        (
            "non-hex model sha256",
            edited(&|v| v["model"]["sha256"] = json!(format!("g{}", &MODEL_SHA256[1..]))),
            InvalidReason::BadModelSha256,
        ),
        (
            "studio instance_id of 129",
            edited(&|v| v["studio"]["instance_id"] = long(129)),
            InvalidReason::TextTooLong,
        ),
        (
            "studio name of 129 multibyte chars",
            edited(&|v| v["studio"]["name"] = json!("시".repeat(129))),
            InvalidReason::TextTooLong,
        ),
        (
            "studio software_version of 129",
            edited(&|v| v["studio"]["software_version"] = long(129)),
            InvalidReason::TextTooLong,
        ),
        (
            "fidelity axis of 129",
            edited(&|v| v["fidelity"][0]["axis"] = long(129)),
            InvalidReason::TextTooLong,
        ),
        (
            "fidelity level of 129",
            edited(&|v| v["fidelity"][0]["level"] = long(129)),
            InvalidReason::TextTooLong,
        ),
        (
            "record id of 129",
            edited(&|v| v["records"][0]["id"] = long(129)),
            InvalidReason::TextTooLong,
        ),
        (
            "record metric of 129",
            edited(&|v| v["records"][0]["metric"] = long(129)),
            InvalidReason::TextTooLong,
        ),
        (
            "record unit of 33",
            edited(&|v| v["records"][0]["unit"] = long(33)),
            InvalidReason::TextTooLong,
        ),
        (
            "criteria id of 129",
            edited(&|v| v["records"][0]["criteria"]["id"] = long(129)),
            InvalidReason::TextTooLong,
        ),
        (
            "condition name of 129",
            edited(&|v| v["records"][0]["conditions"][0]["name"] = long(129)),
            InvalidReason::TextTooLong,
        ),
        (
            "condition value of 129",
            edited(&|v| v["records"][0]["conditions"][0]["value"] = long(129)),
            InvalidReason::TextTooLong,
        ),
        (
            "limitation of 1001",
            edited(&|v| v["records"][0]["limitations"] = json!(["x".repeat(1001)])),
            InvalidReason::TextTooLong,
        ),
        (
            "payload version 2 under envelope version 1",
            edited(&|v| v["version"] = json!(2)),
            InvalidReason::VersionMismatch,
        ),
    ];
    for (case, value, reason) in exact {
        assert_eq!(
            verify(&signed_value(&key, &value)),
            Err(RecordError::Invalid { reason }),
            "{case}"
        );
    }

    let any_reason: Vec<(&str, Value)> = vec![
        (
            "33 fidelity axes",
            edited(&|v| v["fidelity"] = many(33, json!({ "axis": "a", "level": "b" }))),
        ),
        (
            "33 conditions",
            edited(&|v| {
                v["records"][0]["conditions"] = many(33, json!({ "name": "a", "value": "b" }));
            }),
        ),
        (
            "33 limitations",
            edited(&|v| v["records"][0]["limitations"] = many(33, json!("a"))),
        ),
        (
            "empty studio name",
            edited(&|v| v["studio"]["name"] = json!("")),
        ),
        (
            "empty record id",
            edited(&|v| v["records"][0]["id"] = json!("")),
        ),
        (
            "empty metric",
            edited(&|v| v["records"][0]["metric"] = json!("")),
        ),
        (
            "empty limitation",
            edited(&|v| v["records"][0]["limitations"] = json!([""])),
        ),
    ];
    for (case, value) in any_reason {
        let result = verify(&signed_value(&key, &value));
        assert!(
            matches!(result, Err(RecordError::Invalid { .. })),
            "{case}: got {result:?}"
        );
    }

    let empty_records = serde_json::to_vec(&edited(&|v| v["records"] = json!([]))).unwrap();
    let valid = serde_json::to_vec(&base).unwrap();
    for (case, signature) in [
        ("zero signature", [0u8; 64]),
        (
            "signature over another payload",
            key.sign(&domain_message(&valid)),
        ),
    ] {
        let unsigned = envelope(&empty_records, &key.certificate, &signature);
        assert_eq!(
            verify(&to_file(&unsigned)),
            Err(RecordError::SignatureInvalid),
            "the signature is checked before the payload ({case})"
        );
    }
}

#[test]
fn an_oversized_file_is_refused_before_parsing() {
    let key = StudioKey::new();
    let file = signed_file(
        &key,
        &serde_json::to_vec(&payload(&[RecordStatus::Pass])).unwrap(),
    );
    let padded_to = |len: usize| {
        let mut padded = file.clone();
        padded.resize(len, b' ');
        padded
    };

    assert!(
        verify(&padded_to(MAX_FILE_BYTES)).is_ok(),
        "a valid file of exactly 4 MiB verifies"
    );
    assert_eq!(
        verify(&padded_to(MAX_FILE_BYTES + 1)),
        Err(RecordError::TooLarge),
        "a valid file one byte over 4 MiB is too large"
    );
    assert_eq!(
        verify(&vec![b'x'; MAX_FILE_BYTES + 1]),
        Err(RecordError::TooLarge),
        "an oversized file that is not JSON is too large, not invalid"
    );
}

#[test]
fn outer_whitespace_and_line_endings_do_not_matter() {
    let key = StudioKey::new();
    let payload_bytes = serde_json::to_vec(&payload(&[RecordStatus::Pass])).unwrap();
    let value = signed_envelope(&key, &payload_bytes);
    let compact = to_file(&value);
    let indented = serde_json::to_vec_pretty(&value).unwrap();
    let crlf = String::from_utf8(indented.clone())
        .unwrap()
        .replace('\n', "\r\n")
        .into_bytes();
    assert!(crlf.windows(2).any(|w| w == b"\r\n"), "the copy uses CRLF");

    let original = verify(&compact).expect("the compact file verifies");
    for (case, file) in [("re-indented", &indented), ("CRLF", &crlf)] {
        let copy = verify(file).unwrap_or_else(|error| panic!("{case} copy: {error:?}"));
        assert_eq!(copy.payload, original.payload, "{case}: same payload");
        assert_eq!(
            copy.payload_sha256, original.payload_sha256,
            "{case}: same payload_sha256"
        );
        assert_eq!(
            copy.signer_fingerprint, original.signer_fingerprint,
            "{case}: same signer"
        );
        assert_eq!(copy.file_sha256, hex(&sha256(file)), "{case}: file_sha256");
        assert_ne!(
            copy.file_sha256, original.file_sha256,
            "{case}: file_sha256 differs from the original"
        );
    }
}

#[test]
fn a_file_passes_only_when_every_record_passes() {
    use RecordStatus::{Fail, Inconclusive, NoReferenceData, Pass};
    let key = StudioKey::new();
    let cases: [(&[RecordStatus], FileVerdict); 8] = [
        (&[Pass], FileVerdict::Pass),
        (&[Pass, Pass, Pass], FileVerdict::Pass),
        (&[Pass, Fail], FileVerdict::Fail),
        (&[Fail, Inconclusive, NoReferenceData], FileVerdict::Fail),
        (&[NoReferenceData, Pass, Fail], FileVerdict::Fail),
        (&[Pass, NoReferenceData], FileVerdict::Inconclusive),
        (&[Pass, Inconclusive], FileVerdict::Inconclusive),
        (&[NoReferenceData], FileVerdict::Inconclusive),
    ];
    for (statuses, expected) in cases {
        let file = signed_file(&key, &serde_json::to_vec(&payload(statuses)).unwrap());
        let verified = verify(&file).unwrap();
        assert_eq!(verified.verdict, expected, "records {statuses:?}");
    }
}

#[test]
fn the_v1_fixture_still_verifies() {
    let key = StudioKey::new();
    let original = payload(&[RecordStatus::Pass, RecordStatus::NoReferenceData]);
    let mut signed_message = None;
    let file = sign(&original, &key.certificate, |message| {
        signed_message = Some(message.to_vec());
        key.sign(message)
    });
    let message = signed_message.expect("sign calls the signer");
    assert!(
        message.starts_with(DOMAIN),
        "the signer receives DOMAIN first"
    );
    assert_eq!(
        serde_json::from_slice::<ModelValidation>(&message[DOMAIN.len()..]).unwrap(),
        original,
        "the signer receives DOMAIN followed by the payload JSON"
    );
    let round_trip = verify(&file).expect("a file from sign verifies");
    assert_eq!(round_trip.payload, original, "sign then verify round trip");
    assert_eq!(round_trip.verdict, FileVerdict::Inconclusive);
    assert_eq!(
        round_trip.signer_fingerprint,
        CertificateFingerprint(sha256(&key.certificate))
    );
    assert_eq!(
        round_trip.payload_sha256,
        PayloadDigest(sha256(&message)),
        "the dedup key covers exactly the signed message"
    );

    let expected: ModelValidation = serde_json::from_slice(FIXTURE_EXPECTED).unwrap();
    let fixture = verify(FIXTURE).expect("the committed v1 fixture verifies");
    assert_eq!(
        fixture.payload, expected,
        "the fixture parses to the expected payload"
    );
    assert_eq!(fixture.verdict, FileVerdict::Inconclusive);
    assert_eq!(
        fixture.signer_fingerprint.to_string(),
        FIXTURE_SIGNER_FINGERPRINT
    );
    assert_eq!(
        fixture.payload_sha256.to_string(),
        FIXTURE_PAYLOAD_SHA256,
        "the dedup key of a stored v1 file never changes"
    );
}

#[test]
fn an_oversized_certificate_is_refused_before_parsing() {
    let key = StudioKey::new();
    let payload_bytes = serde_json::to_vec(&payload(&[RecordStatus::Pass])).unwrap();
    let signature = key.sign(&domain_message(&payload_bytes));
    let with_certificate =
        |certificate: &[u8]| to_file(&envelope(&payload_bytes, certificate, &signature));

    assert_eq!(
        verify(&with_certificate(&vec![0x5a; MAX_CERTIFICATE_BYTES])),
        Err(RecordError::InvalidCertificate),
        "16 KiB of non-DER bytes reach the certificate parse"
    );
    assert_eq!(
        verify(&with_certificate(&vec![0x5a; MAX_CERTIFICATE_BYTES + 1])),
        Err(RecordError::Invalid {
            reason: InvalidReason::CertificateTooLarge
        }),
        "one byte over 16 KiB is refused before the certificate parse"
    );
}
