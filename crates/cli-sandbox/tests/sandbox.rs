//! The children are `#[ignore]`d tests of this same test binary, so a
//! normal run skips them and the sandbox runs one with `--ignored --exact`.

use std::ffi::OsString;
use std::time::Duration;

use cli_sandbox::{Failure, Limits, Sandbox, child};

const CHILDREN: &[&str] = &[
    "child_prints",
    "child_allocates",
    "child_sleeps",
    "child_floods",
    "child_spawns",
];

fn sandbox() -> Sandbox {
    Sandbox::current_exe(CHILDREN).expect("the test binary has a path")
}

fn libtest_args() -> Vec<OsString> {
    [
        "--ignored",
        "--exact",
        "--nocapture",
        "--test-threads=1",
        "--quiet",
    ]
    .map(OsString::from)
    .to_vec()
}

fn limits(memory_mib: u64, seconds: u64) -> Limits {
    Limits {
        memory_bytes: memory_mib * 1024 * 1024,
        wall_time: Duration::from_secs(seconds),
        stdout_bytes: 64 * 1024,
    }
}

#[test]
#[ignore = "run by the sandbox"]
fn child_prints() {
    child::wait_for_go().expect("go");
    println!("SANDBOXED-OUTPUT");
}

#[test]
#[ignore = "run by the sandbox"]
fn child_allocates() {
    child::wait_for_go().expect("go");
    let big = vec![7u8; 1024 * 1024 * 1024];
    println!("{}", big.iter().map(|&b| u64::from(b)).sum::<u64>());
}

#[test]
#[ignore = "run by the sandbox"]
fn child_sleeps() {
    child::wait_for_go().expect("go");
    std::thread::sleep(Duration::from_secs(60));
}

#[tokio::test]
async fn returns_stdout_of_an_allowed_child() {
    let out = sandbox()
        .run("child_prints", &libtest_args(), limits(512, 30))
        .await
        .expect("the child exits 0");
    assert!(String::from_utf8_lossy(&out).contains("SANDBOXED-OUTPUT"));
}

#[tokio::test]
async fn refuses_a_subcommand_off_the_allowlist() {
    let refused = sandbox().run("serve", &[], limits(512, 30)).await;
    assert!(matches!(refused, Err(Failure::NotAllowed(name)) if name == "serve"));
}

#[tokio::test]
async fn memory_cap_stops_a_large_allocation() {
    let capped = sandbox()
        .run("child_allocates", &libtest_args(), limits(256, 30))
        .await;
    assert!(matches!(capped, Err(Failure::MemoryLimit)), "{capped:?}");
}

#[tokio::test]
async fn wall_time_kills_a_slow_child() {
    let started = std::time::Instant::now();
    let slow = sandbox()
        .run("child_sleeps", &libtest_args(), limits(512, 2))
        .await;
    assert!(matches!(slow, Err(Failure::Timeout)), "{slow:?}");
    assert!(started.elapsed() < Duration::from_secs(20));
}

#[test]
#[ignore = "run by the sandbox"]
fn child_floods() {
    child::wait_for_go().expect("go");
    let line = "x".repeat(1023);
    for _ in 0..1024 {
        println!("{line}");
    }
}

#[test]
#[ignore = "run by the sandbox"]
fn child_spawns() {
    child::wait_for_go().expect("go");
    let spawned = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--list")
        .stdout(std::process::Stdio::null())
        .status();
    println!(
        "{}",
        if spawned.is_ok() {
            "SPAWN-OK"
        } else {
            "SPAWN-REFUSED"
        }
    );
}

#[tokio::test]
async fn stdout_over_the_cap_fails() {
    let flooded = sandbox()
        .run("child_floods", &libtest_args(), limits(512, 30))
        .await;
    assert!(
        matches!(flooded, Err(Failure::StdoutTooLarge)),
        "{flooded:?}"
    );
}

/// The Job Object holds one process: the child cannot start another.
#[cfg(windows)]
#[tokio::test]
async fn child_cannot_spawn_a_grandchild() {
    let out = sandbox()
        .run("child_spawns", &libtest_args(), limits(512, 30))
        .await
        .expect("the child exits 0");
    let out = String::from_utf8_lossy(&out);
    assert!(out.contains("SPAWN-REFUSED"), "{out}");
}

/// Starts a child of this test binary with no sandbox, stdin piped.
fn direct(child: &str) -> std::process::Child {
    std::process::Command::new(std::env::current_exe().unwrap())
        .arg(child)
        .args(libtest_args())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap()
}

fn wait_at_most(child: &mut std::process::Child, limit: Duration) -> std::process::ExitStatus {
    let deadline = std::time::Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the child is still running"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn child_reads_nothing_before_go() {
    use std::io::{Read as _, Write as _};
    let mut child = direct("child_prints");
    child.stdin.take().unwrap().write_all(b"start\n").unwrap();
    let status = wait_at_most(&mut child, Duration::from_secs(20));
    let mut out = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    assert!(!status.success());
    assert!(!out.contains("SANDBOXED-OUTPUT"), "{out}");
}

#[test]
fn child_exits_when_its_parent_goes_away() {
    use std::io::Write as _;
    let mut child = direct("child_sleeps");
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"go\n").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    drop(stdin);
    let status = wait_at_most(&mut child, Duration::from_secs(20));
    assert_eq!(status.code(), Some(child::EXIT_ORPHANED));
}
