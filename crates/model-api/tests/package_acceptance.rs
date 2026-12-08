//! The drone's shared `package_acceptance` vectors: every package the drone
//! accepts, `verify_package` accepts with the same release digest, and every
//! one it refuses is refused.

use std::collections::BTreeMap;
use std::io::Write;

use base64::Engine as _;
use model_api::verify_package;
use serde_json::Value;
use simi_wire::release::TrustedKeys;
use zip::write::SimpleFileOptions;

fn vectors() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../simi-wire/vectors/vectors-ai.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).expect("vectors-ai.json")).expect("json")
}

fn entry_bytes(form: &Value) -> Vec<u8> {
    let mut data = if let Some(text) = form["text"].as_str() {
        text.as_bytes().to_vec()
    } else if let Some(b64) = form["base64"].as_str() {
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .expect("base64")
    } else {
        Vec::new()
    };
    let bom = form["bom"].as_bool().unwrap_or(false);
    if let Some(repeat) = form["repeat"].as_str() {
        let size = form["size"].as_u64().expect("size") as usize;
        let body = if bom { size - 3 } else { size };
        data = repeat.bytes().cycle().take(body).collect();
    }
    if bom {
        data.splice(0..0, *b"\xef\xbb\xbf");
    }
    data
}

fn stored_zip(entries: &BTreeMap<String, Vec<u8>>) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .large_file(false);
    for (name, data) in entries {
        if name.ends_with('/') {
            zip.add_directory(name.as_str(), options).expect("dir");
        } else {
            zip.start_file(name.as_str(), options).expect("file");
            zip.write_all(data).expect("write");
        }
    }
    zip.finish().expect("finish").into_inner()
}

#[test]
fn package_acceptance_matches_the_drone() {
    let vectors = vectors();
    let acceptance = &vectors["package_acceptance"];
    let base: BTreeMap<String, Vec<u8>> = acceptance["base_entries"]
        .as_object()
        .expect("base entries")
        .iter()
        .map(|(name, form)| (name.clone(), entry_bytes(form)))
        .collect();
    let cases = acceptance["cases"].as_array().expect("cases");
    assert!(cases.len() > 60);
    for case in cases {
        let id = case["id"].as_str().expect("id");
        let mut entries = base.clone();
        for (name, form) in case["set"].as_object().expect("set") {
            if form.is_null() {
                entries.remove(name);
            } else {
                entries.insert(name.clone(), entry_bytes(form));
            }
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let package = dir.path().join("pkg.dxmodel");
        std::fs::write(&package, stored_zip(&entries)).expect("write package");
        let verdict = verify_package(
            &package,
            &dir.path().join("staging"),
            &TrustedKeys::default(),
        );
        match (case["accept"].as_bool().expect("accept"), verdict) {
            (true, Ok(verified)) => assert_eq!(
                verified.release_digest.to_string(),
                case["release_digest"].as_str().expect("digest"),
                "{id}"
            ),
            (false, Err(_)) => {}
            (accept, verdict) => panic!("{id}: drone accepts={accept}, got {verdict:?}"),
        }
    }
}
