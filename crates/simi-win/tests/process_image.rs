#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use simi_win::process_image_path;

fn same_file(found: &Path, expected: &Path) -> bool {
    let canonical = |path: &Path| {
        std::fs::canonicalize(path)
            .unwrap_or_else(|error| panic!("canonicalize {}: {error}", path.display()))
            .to_string_lossy()
            .to_lowercase()
    };
    canonical(found) == canonical(expected)
}

fn assert_drive_path(path: &Path) {
    let text = path.to_string_lossy();
    let bytes = text.as_bytes();
    assert!(
        bytes.len() > 3 && bytes[0].is_ascii_alphabetic() && &bytes[1..3] == b":\\",
        "a drive-letter path, not an NT or verbatim path: {text}"
    );
}

#[test]
fn own_process_image_is_the_current_exe() {
    let found = process_image_path(std::process::id()).expect("own image path");
    assert_drive_path(&found);
    let expected = std::env::current_exe().expect("current_exe");
    assert!(
        same_file(&found, &expected),
        "{} is {}",
        found.display(),
        expected.display()
    );
}

#[test]
fn absent_process_has_no_image() {
    assert_eq!(process_image_path(0xFFFF_FFFC), None);
}

#[test]
fn child_process_image_is_the_exe_it_was_started_from() {
    let system_root = std::env::var_os("SystemRoot").expect("SystemRoot");
    let cmd = PathBuf::from(system_root).join("System32").join("cmd.exe");
    let mut child = Command::new(&cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start cmd.exe");
    let found = process_image_path(child.id());
    child.kill().expect("stop cmd.exe");
    child.wait().expect("wait for cmd.exe");
    let found = found.expect("child image path");
    assert_drive_path(&found);
    assert!(
        same_file(&found, &cmd),
        "{} is {}",
        found.display(),
        cmd.display()
    );
}
