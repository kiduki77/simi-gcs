//! The commands the installer and the service manager run (G8-04 S1, S2).

use std::path::Path;
use std::process::{Command, Output};

use simi_store::Store;

fn simi_gcs(args: &[&str], root: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_simi-gcs"))
        .args(args)
        .arg("--root")
        .arg(root)
        .output()
        .unwrap()
}

fn lock_check(root: &Path) -> Option<i32> {
    simi_gcs(&["lock-check"], root).status.code()
}

#[test]
fn lock_check_exit_codes() {
    let absent = tempfile::tempdir().unwrap();
    assert_eq!(lock_check(absent.path()), Some(0), "no var/gcs.lock: free");

    let free = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(free.path().join("var")).unwrap();
    std::fs::write(free.path().join("var/gcs.lock"), "").unwrap();
    assert_eq!(
        lock_check(free.path()),
        Some(0),
        "an unheld lock file: free"
    );
    let store = Store::open(&free.path().join("var/gcs.db"))
        .expect("the check leaves the lock free for the GCS");
    assert_eq!(lock_check(free.path()), Some(3), "held by a running GCS");
    drop(store);

    let held = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(held.path().join("var")).unwrap();
    let store = Store::open(&held.path().join("var/gcs.db")).unwrap();
    assert_eq!(lock_check(held.path()), Some(3), "held by another process");
    drop(store);

    let file = tempfile::NamedTempFile::new().unwrap();
    assert_eq!(
        lock_check(file.path()),
        Some(1),
        "a root that is a file is unknown"
    );

    let unreadable = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(unreadable.path().join("var/gcs.lock")).unwrap();
    assert_eq!(
        lock_check(unreadable.path()),
        Some(1),
        "a lock that cannot be opened is unknown, never free"
    );
}

#[cfg(windows)]
#[test]
fn service_outside_scm_refuses() {
    let root = tempfile::tempdir().unwrap();
    let output = simi_gcs(&["service"], root.path());
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    assert!(stderr.contains("service manager"), "{stderr}");
    assert!(!root.path().join("var").exists(), "nothing is created");
}
