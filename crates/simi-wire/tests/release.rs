use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;
use simi_wire::ContentHash;
use simi_wire::release::{
    BundleError, FileDigest, LABELS_FILE, MANIFEST_FILE, MAX_BUNDLE_BYTES, MODEL_FILE, ModelBundle,
    ReleaseDocument, ReleaseRejected, SIGNATURE_FILE, SignatureRejected, TrustedKeys, parse_labels,
    verify_model_signature, verify_release,
};

fn read_json(relative: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    serde_json::from_slice(&std::fs::read(&path).expect(relative)).expect(relative)
}

fn ai() -> Value {
    read_json("vectors/vectors-ai.json")
}

fn text<'a>(value: &'a Value, pointer: &str) -> &'a str {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("{pointer} is not a string"))
}

fn digest(value: &Value, pointer: &str) -> FileDigest {
    text(value, pointer).parse().expect("sha256 hex")
}

fn bundle_bytes(ai: &Value) -> Vec<u8> {
    STANDARD
        .decode(text(ai, "/release_bundle/bundle_base64"))
        .expect("base64")
}

fn document(ai: &Value, manifest: &Value, labels_txt: &str) -> ReleaseDocument {
    ReleaseDocument {
        blob_sha256: digest(ai, "/blob/sha256"),
        manifest: manifest.as_object().expect("manifest").clone(),
        labels: parse_labels(labels_txt),
        test_assets: ai["test_assets"]
            .as_object()
            .expect("test_assets")
            .iter()
            .map(|(name, asset)| (name.clone(), digest(asset, "/sha256")))
            .collect(),
    }
}

#[test]
fn file_digests_match() {
    let ai = ai();
    assert_eq!(
        FileDigest::of(text(&ai, "/blob/bytes_utf8").as_bytes()),
        digest(&ai, "/blob/sha256")
    );
    for (name, asset) in ai["test_assets"].as_object().expect("test_assets") {
        assert_eq!(
            FileDigest::of(text(asset, "/bytes_utf8").as_bytes()),
            digest(asset, "/sha256"),
            "{name}"
        );
    }
}

#[test]
fn release_digest_vectors() {
    let ai = ai();
    for (section, manifest) in [
        ("/release", "/release/manifest"),
        ("/release_labels_changed", "/release/manifest"),
    ] {
        let labels = text(&ai, &format!("{section}/labels_txt"));
        let release = document(&ai, ai.pointer(manifest).expect("manifest"), labels);
        assert_eq!(
            release.canonical_json().as_deref(),
            Ok(text(&ai, &format!("{section}/canonical_json"))),
            "{section}"
        );
        assert_eq!(
            release.digest().map(|hash| hash.to_string()).as_deref(),
            Ok(text(&ai, &format!("{section}/release_digest"))),
            "{section}"
        );
    }

    // Key order in the manifest never reaches the digest.
    let reordered = document(
        &ai,
        &ai["release"]["manifest_reordered"],
        text(&ai, "/release/labels_txt"),
    );
    assert_eq!(
        reordered.digest().map(|hash| hash.to_string()).as_deref(),
        Ok(text(&ai, "/release/release_digest"))
    );
}

#[test]
fn labels_split_like_python() {
    assert_eq!(parse_labels("person\n"), ["person"]);
    assert_eq!(parse_labels("\u{feff}"), ["\u{feff}"]);
    assert_eq!(
        parse_labels(" person \r\n\r\ncar\u{2028}\u{a0}truck\u{1c}\u{0b}bus\t"),
        ["person", "car", "truck", "bus"]
    );
    assert!(parse_labels(" \n\t\n").is_empty());
}

#[test]
fn release_bundle_bytes() {
    let ai = ai();
    let vector = &ai["release_bundle"];
    let bytes = bundle_bytes(&ai);
    assert_eq!(
        bytes.len() as u64,
        vector["release_size"].as_u64().expect("size")
    );
    assert_eq!(FileDigest::of(&bytes), digest(vector, "/release_sha256"));
    assert_eq!(vector["max_bytes"].as_u64(), Some(MAX_BUNDLE_BYTES as u64));
    assert_eq!(text(vector, "/required_entries/0"), LABELS_FILE);
    assert_eq!(text(vector, "/required_entries/1"), MANIFEST_FILE);
    assert_eq!(text(vector, "/optional_entries/0"), SIGNATURE_FILE);
    assert_eq!(text(vector, "/forbidden_entries/0"), MODEL_FILE);

    let bundle = ModelBundle::read(&bytes).expect("the vector bundle reads");
    let listed = vector["entries"].as_object().expect("entries");
    assert_eq!(
        bundle.entries().keys().collect::<Vec<_>>(),
        listed.keys().collect::<Vec<_>>()
    );
    for (name, entry) in listed {
        let data = &bundle.entries()[name];
        assert_eq!(FileDigest::of(data), digest(entry, "/sha256"), "{name}");
        assert_eq!(
            data.len() as u64,
            entry["size"].as_u64().expect("size"),
            "{name}"
        );
    }

    // Writing the same entries gives the drone's bundle back byte for byte.
    let rebuilt = ModelBundle::new(bundle.entries().clone()).expect("entries are allowed");
    assert_eq!(rebuilt.to_bytes().expect("fits"), bytes);

    let release = bundle
        .release_document(digest(vector, "/blob_sha256"))
        .expect("release document");
    assert_eq!(
        release.digest().map(|hash| hash.to_string()).as_deref(),
        Ok(text(vector, "/release_digest"))
    );
    assert_eq!(
        release.labels,
        parse_labels(text(&ai, "/release/labels_txt"))
    );
    assert_eq!(
        Value::Object(release.manifest.clone()),
        ai["release"]["manifest"]
    );
}

#[test]
fn bundle_entries_follow_the_drone_rules() {
    let ai = ai();
    let entries = ModelBundle::read(&bundle_bytes(&ai))
        .expect("reads")
        .entries()
        .clone();
    let with = |name: &str, data: &[u8]| {
        let mut entries = entries.clone();
        entries.insert(name.to_owned(), data.to_vec());
        ModelBundle::new(entries)
    };
    let without = |name: &str| {
        let mut entries = entries.clone();
        entries.remove(name);
        ModelBundle::new(entries)
    };
    assert!(with(SIGNATURE_FILE, b"{}").is_ok());
    assert!(with("test/extra/frame-1.png", b"x").is_ok());
    for refused in [
        with(MODEL_FILE, b"onnx"),
        with("weights.bin", b"x"),
        with("test/../manifest.json", b"x"),
        with("test/con.txt", b"x"),
        with("test/a b.txt", b"x"),
        with("Labels.txt", b"x"),
        with("test/big.json", &vec![b' '; 1024 * 1024 + 1]),
        without(LABELS_FILE),
        without(MANIFEST_FILE),
    ] {
        assert!(
            matches!(refused, Err(BundleError::Entry { .. })),
            "{refused:?}"
        );
    }

    // A compressed or corrupted zip is not one this reader takes.
    let mut corrupt = bundle_bytes(&ai);
    let data_at = 30 + LABELS_FILE.len();
    corrupt[data_at] ^= 1;
    assert_eq!(
        ModelBundle::read(&corrupt),
        Err(BundleError::NotAZip("CRC mismatch"))
    );
    assert!(ModelBundle::read(b"PK").is_err());

    // A BOM on a sidecar does not change what it hashes to.
    let mut bom = entries.clone();
    let manifest = [b"\xef\xbb\xbf".as_slice(), &entries[MANIFEST_FILE]].concat();
    bom.insert(MANIFEST_FILE.to_owned(), manifest);
    let blob = digest(&ai, "/release_bundle/blob_sha256");
    let release = ModelBundle::new(bom)
        .expect("ok")
        .release_document(blob)
        .expect("document");
    assert_eq!(
        release.digest().map(|hash| hash.to_string()).as_deref(),
        Ok(text(&ai, "/release_bundle/release_digest"))
    );

    let mut duplicate = entries.clone();
    duplicate.insert(MANIFEST_FILE.to_owned(), b"{\"a\":1,\"a\":2}".to_vec());
    let bundle = ModelBundle::new(duplicate).expect("entries ok");
    assert_eq!(bundle.release_document(blob), Err(BundleError::Manifest));
    let mut no_labels = entries;
    no_labels.insert(LABELS_FILE.to_owned(), b"\n \n".to_vec());
    assert_eq!(
        ModelBundle::new(no_labels)
            .expect("ok")
            .release_document(blob),
        Err(BundleError::Labels)
    );
}

fn fixture_cases(kind: &str) -> Vec<Value> {
    let fixture = read_json("../../parity/fixtures/wire/drone_release.json");
    fixture["cases"]
        .as_array()
        .expect("cases")
        .iter()
        .filter(|case| case["kind"] == kind)
        .cloned()
        .collect()
}

#[test]
fn model_signatures_judged_like_the_drone() {
    let cases = fixture_cases("model_signature");
    assert_eq!(cases.len(), 4);
    for case in &cases {
        let why = text(case, "/why");
        let trusted =
            TrustedKeys::parse(text(case, "/trusted_keys").as_bytes()).expect("trust store");
        let release: ContentHash = text(case, "/release_digest").parse().expect("digest");
        let result =
            verify_model_signature(text(case, "/signature_json").as_bytes(), &release, &trusted);
        let state = match result {
            Ok(_) => "verified",
            Err(SignatureRejected::UnknownKey(_)) => "unknown_key",
            Err(SignatureRejected::BadSignature(_) | SignatureRejected::BadSignatureDocument) => {
                "invalid"
            }
            Err(other) => panic!("{why}: {other}"),
        };
        assert_eq!(state, text(case, "/state"), "{why}");
    }
    let signed = &cases[0];
    let release: ContentHash = text(signed, "/release_digest").parse().expect("digest");
    assert_eq!(
        verify_model_signature(
            text(signed, "/signature_json").as_bytes(),
            &release,
            &TrustedKeys::default()
        ),
        Err(SignatureRejected::NoTrustedKeys)
    );
}

#[test]
fn drone_release_signatures_judged_like_the_drone() {
    let cases = fixture_cases("drone_release");
    assert_eq!(cases.len(), 4);
    for case in &cases {
        let why = text(case, "/why");
        let bundle = STANDARD
            .decode(text(case, "/bundle_base64"))
            .expect("base64");
        let trusted =
            TrustedKeys::parse(text(case, "/trusted_keys").as_bytes()).expect("trust store");
        let result = verify_release(bundle.as_slice(), &trusted);
        let verdict = match &result {
            Ok(signed) => {
                assert_eq!(signed.key_id, text(case, "/key_id"), "{why}");
                assert_eq!(
                    signed.manifest,
                    text(case, "/manifest_utf8").as_bytes(),
                    "{why}"
                );
                "verified"
            }
            Err(ReleaseRejected::BadBundle(_)) => "bad_bundle",
            Err(ReleaseRejected::Signature(SignatureRejected::BadSignature(_))) => "bad_signature",
            Err(ReleaseRejected::Signature(SignatureRejected::UnknownKey(_))) => "untrusted_key",
            Err(other) => panic!("{why}: {other}"),
        };
        assert_eq!(verdict, text(case, "/verdict"), "{why}");
    }

    let signed = STANDARD
        .decode(text(&cases[0], "/bundle_base64"))
        .expect("base64");
    assert_eq!(
        verify_release(signed.as_slice(), &TrustedKeys::default()),
        Err(ReleaseRejected::Signature(SignatureRejected::NoTrustedKeys))
    );
    for cut in [b"not xz".as_slice(), &signed[..64]] {
        assert!(matches!(
            verify_release(cut, &trusted_of(&cases[0])),
            Err(ReleaseRejected::BadBundle(_))
        ));
    }
}

fn trusted_of(case: &Value) -> TrustedKeys {
    TrustedKeys::parse(text(case, "/trusted_keys").as_bytes()).expect("trust store")
}

#[test]
fn a_trust_store_is_key_id_to_base64_key() {
    assert!(TrustedKeys::parse(b"{}").expect("empty").is_empty());
    for bad in [
        &b"[]"[..],
        b"{\"k\": \"AQ==\"}",
        b"{\"\": \"AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=\"}",
        b"{\"k\": 1}",
    ] {
        assert_eq!(
            TrustedKeys::parse(bad),
            Err(SignatureRejected::BadTrustStore),
            "{}",
            String::from_utf8_lossy(bad)
        );
    }
}
