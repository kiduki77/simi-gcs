use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Barrier};

use serde_json::Value;
use simi_identity::{GcsIdentity, IdentityError, KeyOrigin};
use simi_wire::signing::{Nonce, RequestToSign};

const HELPER_PATH: &str = "SIMI_IDENTITY_HELPER_PATH";
const RACERS: usize = 6;

/// Runs only as a child of `identity_file_created_once`, which names the key file in the environment.
#[test]
fn helper_load_or_create() {
    let Some(path) = std::env::var_os(HELPER_PATH) else {
        return;
    };
    let (identity, origin) = GcsIdentity::load_or_create(Path::new(&path)).expect("loads");
    println!("identity {} {origin:?}", identity.gcs_id());
}

#[test]
fn identity_file_created_once() {
    let directory = tempfile::tempdir().expect("tempdir");
    let var = directory.path().join("var");
    let path = var.join("gcs-identity.key");

    let children: Vec<_> = (0..RACERS)
        .map(|_| {
            Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "helper_load_or_create",
                    "--exact",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(HELPER_PATH, &path)
                .stdout(Stdio::piped())
                .spawn()
                .expect("spawn")
        })
        .collect();
    let barrier = Arc::new(Barrier::new(RACERS));
    let threads: Vec<_> = (0..RACERS)
        .map(|_| {
            let (barrier, path) = (Arc::clone(&barrier), path.clone());
            std::thread::spawn(move || {
                barrier.wait();
                let (identity, origin) = GcsIdentity::load_or_create(&path).expect("loads");
                (identity.gcs_id().to_owned(), origin)
            })
        })
        .collect();

    let mut outcomes: Vec<(String, KeyOrigin)> = threads
        .into_iter()
        .map(|thread| thread.join().expect("thread"))
        .collect();
    for child in children {
        let output = child.wait_with_output().expect("child");
        assert!(output.status.success(), "child failed");
        let stdout = String::from_utf8(output.stdout).expect("utf-8");
        let line = stdout
            .lines()
            .find_map(|line| line.split_once("identity ").map(|(_, rest)| rest))
            .unwrap_or_else(|| panic!("child printed no identity: {stdout}"));
        let (id, origin) = line.split_once(' ').expect("id and origin");
        let origin = match origin {
            "Created" => KeyOrigin::Created,
            "Loaded" => KeyOrigin::Loaded,
            other => panic!("unknown origin {other}"),
        };
        outcomes.push((id.to_owned(), origin));
    }

    assert_eq!(outcomes.len(), 2 * RACERS);
    let created = outcomes
        .iter()
        .filter(|(_, origin)| *origin == KeyOrigin::Created)
        .count();
    assert_eq!(created, 1, "exactly one caller makes the key: {outcomes:?}");
    let first = &outcomes[0].0;
    assert!(
        outcomes.iter().all(|(id, _)| id == first),
        "every caller, in any process, holds the same identity: {outcomes:?}"
    );

    let written = fs::read(&path).expect("key file");
    assert_eq!(written.len(), 44, "a base64url seed and a newline");
    assert_eq!(written.last(), Some(&b'\n'));
    let (again, origin) = GcsIdentity::load_or_create(&path).expect("loads");
    assert_eq!(
        (again.gcs_id(), origin),
        (first.as_str(), KeyOrigin::Loaded)
    );
    assert_eq!(
        fs::read(&path).expect("key file"),
        written,
        "never rewritten"
    );

    let left: Vec<_> = fs::read_dir(&var)
        .expect("var")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(left, ["gcs-identity.key"], "no temporary key copies remain");
}

#[test]
fn an_unreadable_key_file_is_an_error_and_left_alone() {
    let directory = tempfile::tempdir().expect("tempdir");
    for (why, contents) in [
        ("empty", &b""[..]),
        ("not base64url", b"not a key\n"),
        ("too short", b"BAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBA\n"),
        ("padded", b"BAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQ=\n"),
    ] {
        let path = directory
            .path()
            .join(format!("{}.key", why.replace(' ', "-")));
        fs::write(&path, contents).expect("write");
        let error = GcsIdentity::load_or_create(&path).expect_err(why);
        assert!(
            matches!(error, IdentityError::Malformed { .. }),
            "{why}: {error}"
        );
        assert_eq!(fs::read(&path).expect("read"), contents, "{why}: unchanged");
    }
}

#[cfg(unix)]
#[test]
fn key_file_is_readable_only_by_its_owner() {
    use std::os::unix::fs::PermissionsExt as _;
    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("gcs-identity.key");
    GcsIdentity::load_or_create(&path).expect("creates");
    let mode = fs::metadata(&path).expect("metadata").permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn a_loaded_identity_signs_as_the_contract_vectors() {
    let contract_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../simi-wire/vectors/contract-vectors.json");
    let contract: Value =
        serde_json::from_slice(&fs::read(contract_path).expect("vectors")).expect("json");
    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("gcs-identity.key");
    // The gcs_ed25519 seed, 32 bytes of 0x04.
    fs::write(&path, "BAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQ\n").expect("write");
    let (identity, origin) = GcsIdentity::load_or_create(&path).expect("loads");
    assert_eq!(origin, KeyOrigin::Loaded);
    assert_eq!(identity.gcs_id(), contract["identities"]["gcs_id"]);
    assert_eq!(
        identity.public_key(),
        contract["identities"]["gcs_public_key"]
    );

    let case = &contract["request_signing"][0];
    let field = |name: &str| case[name].as_str().expect(name);
    let nonce = Nonce::parse(field("nonce")).expect("nonce");
    let signed = identity
        .sign_request(&RequestToSign {
            device_id: field("device_id"),
            method: field("method"),
            raw_path: field("raw_path"),
            raw_query: field("raw_query"),
            content_type: field("content_type"),
            timestamp: case["timestamp"].as_i64().expect("timestamp"),
            nonce: &nonce,
            body: field("body_utf8").as_bytes(),
        })
        .expect("signs");
    assert_eq!(signed.signature().as_str(), field("gcs_signature"));
}
