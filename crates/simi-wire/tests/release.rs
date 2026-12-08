use std::io::Read as _;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;
use simi_wire::ContentHash;
use simi_wire::release::{
    BundleError, FileDigest, LABELS_FILE, MANIFEST_FILE, MAX_BUNDLE_BYTES,
    MAX_RELEASE_CONTENT_BYTES, MAX_SIDECAR_BYTES, MODEL_FILE, ModelBundle, ReleaseDocument,
    ReleaseRejected, SIGNATURE_FILE, SignatureRejected, TrustedKeys, parse_labels,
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
    // U+001F is not a line break for splitlines, but str.strip removes it.
    assert_eq!(parse_labels("\u{1f}person\u{1f}"), ["person"]);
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

/// The first two members of a drone release bundle, read back.
fn signed_members(bundle: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut archive = tar::Archive::new(liblzma::read::XzDecoder::new(bundle));
    let mut entries = archive.entries().expect("tar");
    let mut next = || {
        let mut data = Vec::new();
        entries
            .next()
            .expect("member")
            .expect("header")
            .read_to_end(&mut data)
            .expect("data");
        data
    };
    let manifest = next();
    (manifest, next())
}

fn drone_bundle(manifest: &[u8], signature: &[u8]) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for (name, data) in [("manifest.json", manifest), ("manifest.sig", signature)] {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        tar.append_data(&mut header, name, data)
            .expect("tar member");
    }
    let mut xz = Vec::new();
    liblzma::read::XzEncoder::new(tar.into_inner().expect("tar").as_slice(), 6)
        .read_to_end(&mut xz)
        .expect("xz");
    xz
}

#[test]
fn a_verified_release_names_the_bytes_it_read() {
    let case = &fixture_cases("drone_release")[0];
    let bundle = STANDARD
        .decode(text(case, "/bundle_base64"))
        .expect("base64");
    let signed = verify_release(bundle.as_slice(), &trusted_of(case)).expect("verified");
    assert_eq!(signed.bundle_sha256, FileDigest::of(&bundle));

    // What follows the signed members is hashed, not decompressed: these bytes are not even xz, and
    // there are more of them than any read buffer holds.
    let mut longer = bundle.clone();
    longer.extend(std::iter::repeat_n(0xa5, 1024 * 1024));
    let signed = verify_release(longer.as_slice(), &trusted_of(case)).expect("verified");
    assert_eq!(signed.bundle_sha256, FileDigest::of(&longer));
}

#[test]
fn a_bundle_asking_for_more_decoder_memory_than_the_limit_is_refused() {
    let case = &fixture_cases("drone_release")[0];
    let trusted = trusted_of(case);
    let original = STANDARD
        .decode(text(case, "/bundle_base64"))
        .expect("base64");
    let (manifest, signature) = signed_members(&original);
    let mut bundle = drone_bundle(&manifest, &signature);
    assert!(verify_release(bundle.as_slice(), &trusted).is_ok());

    // The block header after the 12-byte stream header: size byte, flags, then the LZMA2 filter
    // (id 0x21, one property byte holding the dictionary size), padding, and a CRC32 over the rest.
    assert_eq!(&bundle[12..16], &[0x02, 0x00, 0x21, 0x01]);
    // Property 31 is a 192 MiB dictionary: more than MAX_XZ_DECODER_BYTES, though the data needs less.
    bundle[16] = 31;
    let crc = crc32fast::hash(&bundle[12..20]);
    bundle[20..24].copy_from_slice(&crc.to_le_bytes());
    assert!(
        matches!(
            verify_release(bundle.as_slice(), &trusted),
            Err(ReleaseRejected::BadBundle(_))
        ),
        "a 192 MiB dictionary was allocated"
    );
}

#[test]
fn a_drone_signature_document_is_strict_json() {
    let case = &fixture_cases("drone_release")[0];
    let trusted = trusted_of(case);
    let original = STANDARD
        .decode(text(case, "/bundle_base64"))
        .expect("base64");
    let (manifest, signature) = signed_members(&original);
    let rewrapped = drone_bundle(&manifest, &signature);
    assert!(verify_release(rewrapped.as_slice(), &trusted).is_ok());

    let document: Value = serde_json::from_slice(&signature).expect("signature json");
    let sig = text(&document, "/sig");
    let repeated = format!(
        "{{\"key_id\":\"{}\",\"alg\":\"ed25519\",\"sig\":\"{sig}\",\"sig\":\"{sig}\"}}",
        text(&document, "/key_id")
    );
    for refused in [
        [b"\xef\xbb\xbf".as_slice(), &signature].concat(),
        repeated.into_bytes(),
    ] {
        assert_eq!(
            verify_release(drone_bundle(&manifest, &refused).as_slice(), &trusted),
            Err(ReleaseRejected::Signature(
                SignatureRejected::BadSignatureDocument
            )),
            "{}",
            String::from_utf8_lossy(&refused)
        );
    }
}

#[test]
fn a_manifest_number_reads_one_way_or_is_refused() {
    let entries = ModelBundle::read(&bundle_bytes(&ai()))
        .expect("reads")
        .entries()
        .clone();
    let blob = digest(&ai(), "/release_bundle/blob_sha256");
    let release = |manifest: &str| {
        let mut entries = entries.clone();
        entries.insert(MANIFEST_FILE.to_owned(), manifest.as_bytes().to_vec());
        ModelBundle::new(entries)
            .expect("entries ok")
            .release_document(blob)
    };
    // Python reads the first of each pair as an int and the second as a float, so their digests differ.
    // serde_json alone reads both as the same f64.
    for (refused, accepted) in [
        (
            r#"{"x":18446744073709551616}"#,
            r#"{"x":1.8446744073709552e19}"#,
        ),
        (
            r#"{"x":-9223372036854775809}"#,
            r#"{"x":-9.223372036854776e18}"#,
        ),
        (r#"{"x":-0}"#, r#"{"x":-0.0}"#),
    ] {
        assert_eq!(release(refused), Err(BundleError::Manifest), "{refused}");
        assert!(release(accepted).is_ok(), "{accepted}");
    }
    assert!(release(r#"{"x":18446744073709551615,"y":-9223372036854775808}"#).is_ok());
}

/// A stored zip written member by member, whose central directory a test may then bend.
struct RawZip {
    locals: Vec<u8>,
    central: Vec<CentralRecord>,
}

struct CentralRecord {
    name: String,
    mode: u32,
    offset: usize,
    data_start: usize,
    size: usize,
}

impl RawZip {
    fn new(members: &[(&str, &[u8])]) -> Self {
        let mut zip = Self {
            locals: Vec::new(),
            central: Vec::new(),
        };
        for &(name, data) in members {
            let offset = zip.locals.len();
            zip.locals.extend_from_slice(b"PK\x03\x04");
            zip.locals
                .extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0x21, 0]);
            zip.locals
                .extend_from_slice(&crc32fast::hash(data).to_le_bytes());
            for _ in 0..2 {
                zip.locals
                    .extend_from_slice(&(data.len() as u32).to_le_bytes());
            }
            zip.locals
                .extend_from_slice(&(name.len() as u16).to_le_bytes());
            zip.locals.extend_from_slice(&[0, 0]);
            zip.locals.extend_from_slice(name.as_bytes());
            let data_start = zip.locals.len();
            zip.locals.extend_from_slice(data);
            zip.central.push(CentralRecord {
                name: name.to_owned(),
                mode: 0o100_644,
                offset,
                data_start,
                size: data.len(),
            });
        }
        zip
    }

    fn finish(&self) -> Vec<u8> {
        let mut out = self.locals.clone();
        let central_at = out.len() as u32;
        for record in &self.central {
            let data = &self.locals[record.data_start..record.data_start + record.size];
            out.extend_from_slice(b"PK\x01\x02");
            out.extend_from_slice(&[20, 3, 20, 0, 0, 0, 0, 0, 0, 0, 0x21, 0]);
            out.extend_from_slice(&crc32fast::hash(data).to_le_bytes());
            for _ in 0..2 {
                out.extend_from_slice(&(record.size as u32).to_le_bytes());
            }
            out.extend_from_slice(&(record.name.len() as u16).to_le_bytes());
            out.extend_from_slice(&[0; 8]);
            out.extend_from_slice(&(record.mode << 16).to_le_bytes());
            out.extend_from_slice(&(record.offset as u32).to_le_bytes());
            out.extend_from_slice(record.name.as_bytes());
        }
        let central_size = out.len() as u32 - central_at;
        let count = (self.central.len() as u16).to_le_bytes();
        out.extend_from_slice(b"PK\x05\x06\0\0\0\0");
        out.extend_from_slice(&count);
        out.extend_from_slice(&count);
        out.extend_from_slice(&central_size.to_le_bytes());
        out.extend_from_slice(&central_at.to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out
    }
}

const REQUIRED: [(&str, &[u8]); 2] = [(MANIFEST_FILE, b"{}"), (LABELS_FILE, b"person\n")];

fn zip_with(extra: &[(&str, &[u8])]) -> RawZip {
    RawZip::new(&[REQUIRED.as_slice(), extra].concat())
}

fn refused_entry(bytes: &[u8]) -> &'static str {
    match ModelBundle::read(bytes) {
        Err(BundleError::Entry { problem, .. }) => problem,
        other => panic!("expected an entry refusal, got {other:?}"),
    }
}

#[test]
fn hostile_zips_are_refused_as_python_zipfile_and_the_drone_refuse_them() {
    let honest = zip_with(&[("test/a.json", b"{}"), ("test/b.bin", b"frame")]);
    assert!(ModelBundle::read(&honest.finish()).is_ok());

    let mut symlink = zip_with(&[("test/link", b"/etc/passwd")]);
    symlink.central[2].mode = 0o120_777;
    assert_eq!(refused_entry(&symlink.finish()), "a symbolic link");

    let case_fold = zip_with(&[("test/a.json", b"{}"), ("test/A.json", b"{}")]);
    assert_eq!(
        refused_entry(&case_fold.finish()),
        "duplicate entry (names compare ignoring case)"
    );

    let names: Vec<String> = (0..63).map(|index| format!("test/f{index}.bin")).collect();
    let many: Vec<(&str, &[u8])> = names
        .iter()
        .map(|name| (name.as_str(), &b"x"[..]))
        .collect();
    assert_eq!(
        refused_entry(&zip_with(&many).finish()),
        "more than 64 entries"
    );
    assert!(ModelBundle::read(&zip_with(&many[..62]).finish()).is_ok());

    let big_sidecar = vec![b' '; MAX_SIDECAR_BYTES + 1];
    assert_eq!(
        refused_entry(&zip_with(&[("test/big.json", &big_sidecar)]).finish()),
        "sidecar larger than 1 MiB"
    );
    let big_asset = vec![0; MAX_RELEASE_CONTENT_BYTES];
    assert_eq!(
        refused_entry(&zip_with(&[("test/big.bin", &big_asset)]).finish()),
        "more than 31 MiB of content"
    );

    // An extractor that trusts the local header would write a name the checks never saw.
    let mut renamed = zip_with(&[("test/a.bin", b"x")]);
    renamed.central[2].name = "test/b.bin".to_owned();
    assert_eq!(
        ModelBundle::read(&renamed.finish()),
        Err(BundleError::NotAZip("local and central names differ"))
    );

    // test/a.bin claims its own bytes plus all of test/b.bin, header included.
    let mut overlapping = zip_with(&[("test/a.bin", b"x"), ("test/b.bin", b"frame")]);
    overlapping.central[2].size = overlapping.locals.len() - overlapping.central[2].data_start;
    assert_eq!(
        ModelBundle::read(&overlapping.finish()),
        Err(BundleError::NotAZip("overlapping entries"))
    );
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
