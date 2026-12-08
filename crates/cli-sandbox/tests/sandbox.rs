//! The children are `#[ignore]`d tests of this same test binary, so a
//! normal run skips them and the sandbox runs one with `--ignored --exact`.

use std::ffi::OsString;
use std::time::Duration;

use cli_sandbox::{Failure, Limits, Sandbox, child};

const CHILDREN: &[&str] = &["child_prints", "child_allocates", "child_sleeps"];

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
