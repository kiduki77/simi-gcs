use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Barrier};
use std::time::{Duration, SystemTime};

use serde_json::Value;
use simi_identity::{GcsIdentity, IdentityError, KeyOrigin};
use simi_wire::signing::{Nonce, RequestToSign};

const HELPER_PATH: &str = "SIMI_IDENTITY_HELPER_PATH";
const RACERS: usize = 6;
/// The contract vectors' gcs_ed25519 seed, 32 bytes of 0x04.
const SEED_LINE: &str = "BAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQ\n";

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

#[test]
fn threads_racing_on_a_new_key_agree_and_leave_no_temporary() {
    for round in 0..20 {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("gcs-identity.key");
        let threads: Vec<_> = (0..12)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let (identity, origin) = GcsIdentity::load_or_create(&path).expect("loads");
                    (identity.gcs_id().to_owned(), origin)
                })
            })
            .collect();
        let outcomes: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().expect("thread"))
            .collect();
        let created = outcomes
            .iter()
            .filter(|(_, origin)| *origin == KeyOrigin::Created)
            .count();
        assert_eq!(created, 1, "round {round}: {outcomes:?}");
        assert!(
            outcomes.iter().all(|(id, _)| *id == outcomes[0].0),
            "round {round}: {outcomes:?}"
        );
        let left = fs::read_dir(directory.path()).expect("dir").count();
        assert_eq!(left, 1, "round {round}: a temporary key copy remains");
    }
}

#[test]
fn a_key_file_with_stray_bytes_is_never_rewritten() {
    let directory = tempfile::tempdir().expect("tempdir");
    let seed = SEED_LINE.trim_end();
    for (why, contents) in [
        ("crlf", format!("{seed}\r\n")),
        ("no newline", seed.to_owned()),
        ("two newlines", format!("{seed}\n\n")),
        ("bom", format!("\u{feff}{seed}\n")),
        ("leading space", format!(" {seed}\n")),
        ("trailing line", format!("{seed}\nextra\n")),
    ] {
        let path = directory
            .path()
            .join(format!("{}.key", why.replace(' ', "-")));
        fs::write(&path, &contents).expect("write");
        match GcsIdentity::load_or_create(&path) {
            Ok((_, origin)) => assert_eq!(origin, KeyOrigin::Loaded, "{why}"),
            Err(error) => assert!(
                matches!(error, IdentityError::Malformed { .. }),
                "{why}: {error}"
            ),
        }
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            contents,
            "{why}: unchanged"
        );
    }
}

#[test]
fn stale_temporaries_are_removed_and_fresh_ones_kept() {
    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("gcs-identity.key");
    let eleven_minutes_ago = SystemTime::now() - Duration::from_secs(11 * 60);
    let place = |name: &str, modified: SystemTime| {
        let file = directory.path().join(name);
        fs::write(&file, SEED_LINE).expect("write");
        fs::File::options()
            .write(true)
            .open(&file)
            .expect("open")
            .set_modified(modified)
            .expect("set mtime");
        file
    };
    let stale = place(".gcs-identity.key.00000000deadbeef.tmp", eleven_minutes_ago);
    let fresh = place(".gcs-identity.key.0123456789abcdef.tmp", SystemTime::now());
    let unrelated = place(".gcs-identity.key.not-a-tag.tmp", eleven_minutes_ago);
    let other_key = place(".other.key.00000000deadbeef.tmp", eleven_minutes_ago);

    let (_, origin) = GcsIdentity::load_or_create(&path).expect("creates");
    assert_eq!(origin, KeyOrigin::Created);
    assert!(!stale.exists(), "a dead writer's temporary is removed");
    assert!(fresh.exists(), "a live writer's temporary is kept");
    assert!(
        unrelated.exists() && other_key.exists(),
        "other files are kept"
    );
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

#[cfg(windows)]
#[test]
fn key_file_is_readable_only_by_its_owner_system_and_administrators() {
    use windows_permissions::constants::{
        AccessRights, AceType, SeObjectType, SecurityInformation,
    };
    use windows_permissions::utilities::current_process_sid;
    use windows_permissions::wrappers::GetNamedSecurityInfo;

    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("gcs-identity.key");
    GcsIdentity::load_or_create(&path).expect("creates");
    let descriptor = GetNamedSecurityInfo(
        path.as_os_str(),
        SeObjectType::SE_FILE_OBJECT,
        SecurityInformation::Dacl,
    )
    .expect("security descriptor");
    let sddl = descriptor
        .as_sddl()
        .expect("sddl")
        .to_string_lossy()
        .into_owned();
    let flags = sddl
        .strip_prefix("D:")
        .and_then(|rest| rest.split('(').next())
        .expect("a DACL");
    assert!(flags.contains('P'), "inheritance is off: {sddl}");
    let dacl = descriptor.dacl().expect("a DACL");
    let mut granted: Vec<String> = (0..dacl.len())
        .map(|index| {
            let ace = dacl.get_ace(index).expect("ace");
            assert_eq!(ace.ace_type(), AceType::ACCESS_ALLOWED_ACE_TYPE, "{sddl}");
            assert_eq!(ace.mask(), AccessRights::FileAllAccess, "{sddl}");
            ace.sid().expect("sid").to_string()
        })
        .collect();
    granted.sort();
    let mut expected = vec![
        current_process_sid().expect("sid").to_string(),
        "S-1-5-18".to_owned(),
        "S-1-5-32-544".to_owned(),
    ];
    expected.sort();
    expected.dedup();
    assert_eq!(granted, expected);
}

#[cfg(windows)]
fn set_dacl(path: &Path, sddl: &str) {
    use windows_permissions::constants::{SeObjectType, SecurityInformation};
    use windows_permissions::wrappers::SetNamedSecurityInfo;
    use windows_permissions::{LocalBox, SecurityDescriptor};

    let descriptor: LocalBox<SecurityDescriptor> = sddl.parse().expect("sddl");
    SetNamedSecurityInfo(
        path.as_os_str(),
        SeObjectType::SE_FILE_OBJECT,
        SecurityInformation::Dacl | SecurityInformation::ProtectedDacl,
        None,
        None,
        Some(descriptor.dacl().expect("dacl")),
        None,
    )
    .expect("set dacl");
}

#[cfg(windows)]
#[test]
fn a_key_every_local_account_can_read_is_refused() {
    let me = windows_permissions::utilities::current_process_sid().expect("sid");
    let directory = tempfile::tempdir().expect("tempdir");
    for (alias, group) in [
        ("WD", "Everyone"),
        ("AU", "Authenticated Users"),
        ("BU", "Users"),
    ] {
        let path = directory.path().join(format!("{alias}.key"));
        fs::write(&path, SEED_LINE).expect("write");
        set_dacl(&path, &format!("D:P(A;;FA;;;{me})(A;;FR;;;{alias})"));
        let error = GcsIdentity::load_or_create(&path).expect_err(group);
        match &error {
            IdentityError::Exposed {
                path: named,
                group: found,
            } => {
                assert_eq!((named, *found), (&path, group));
            }
            other => panic!("{group}: {other}"),
        }
        assert!(error.to_string().contains(&path.display().to_string()));
        assert_eq!(fs::read_to_string(&path).expect("read"), SEED_LINE);
    }
}

#[cfg(windows)]
#[test]
fn a_key_that_cannot_be_read_is_an_error_and_left_alone() {
    use std::os::windows::fs::OpenOptionsExt as _;
    let me = windows_permissions::utilities::current_process_sid().expect("sid");
    let directory = tempfile::tempdir().expect("tempdir");

    let locked = directory.path().join("locked.key");
    fs::write(&locked, SEED_LINE).expect("write");
    let held = fs::File::options()
        .read(true)
        .share_mode(0)
        .open(&locked)
        .expect("open exclusively");
    assert!(GcsIdentity::load_or_create(&locked).is_err(), "locked");
    drop(held);
    assert_eq!(fs::read_to_string(&locked).expect("read"), SEED_LINE);

    let denied = directory.path().join("denied.key");
    fs::write(&denied, SEED_LINE).expect("write");
    set_dacl(&denied, &format!("D:P(D;;FR;;;{me})(A;;FA;;;{me})"));
    assert!(GcsIdentity::load_or_create(&denied).is_err(), "read denied");
    set_dacl(&denied, &format!("D:P(A;;FA;;;{me})"));
    assert_eq!(fs::read_to_string(&denied).expect("read"), SEED_LINE);
}

#[test]
fn a_loaded_identity_signs_as_the_contract_vectors() {
    let contract_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../simi-wire/vectors/contract-vectors.json");
    let contract: Value =
        serde_json::from_slice(&fs::read(contract_path).expect("vectors")).expect("json");
    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("gcs-identity.key");
    fs::write(&path, SEED_LINE).expect("write");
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
