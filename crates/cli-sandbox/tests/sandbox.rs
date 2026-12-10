//! The child roles are this test binary run again with one ignored test selected by `--exact`.
//! A role reads its port from a second filter argument (`port_<n>`), since the sandbox passes no
//! environment of the test's own.

use std::ffi::OsString;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

use std::path::PathBuf;

use cli_sandbox::{AllowedCommand, Allowlist, Arg, Executable, Exit, Limits, SpawnError};

const PARENT_PORT_ENV: &str = "CLI_SANDBOX_TEST_CHILD_PORT";

fn role_args(role: &str, port: Option<u16>) -> Vec<String> {
    let mut args = vec![
        role.to_owned(),
        "--exact".to_owned(),
        "--ignored".to_owned(),
    ];
    args.extend(port.map(|port| format!("port_{port}")));
    args
}

fn allowlist(args: &[String]) -> Allowlist {
    Allowlist::new(vec![AllowedCommand {
        name: "self",
        executable: this_test(),
        args: args.iter().cloned().map(Arg::Literal).collect(),
    }])
}

fn this_test() -> Executable {
    Executable::new(std::env::current_exe().expect("test binary path")).expect("an absolute path")
}

fn spawn_role(role: &str, port: Option<u16>, limits: Limits) -> cli_sandbox::Sandboxed {
    let args = role_args(role, port);
    let os: Vec<OsString> = args.iter().map(OsString::from).collect();
    allowlist(&args)
        .spawn("self", &os, limits)
        .expect("allowed command starts")
}

fn free_port() -> u16 {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .and_then(|listener| listener.local_addr())
        .expect("a loopback port")
        .port()
}

fn port_arg() -> Option<u16> {
    std::env::args().find_map(|arg| arg.strip_prefix("port_")?.parse().ok())
}

fn listening(port: u16) -> bool {
    TcpStream::connect_timeout(
        &(Ipv4Addr::LOCALHOST, port).into(),
        Duration::from_millis(200),
    )
    .is_ok()
}

fn until(within: Duration, mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < within {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

#[test]
#[ignore = "child role"]
fn role_listener() {
    let Some(port) = port_arg() else { return };
    let _listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).expect("role port free");
    std::thread::sleep(Duration::from_secs(60));
}

#[test]
#[ignore = "child role"]
fn role_sleeper() {
    std::thread::sleep(Duration::from_secs(60));
}

#[test]
#[ignore = "parent role"]
fn role_parent() {
    let Some(port) = std::env::var(PARENT_PORT_ENV)
        .ok()
        .and_then(|port| port.parse().ok())
    else {
        return;
    };
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let mut child = spawn_role("role_listener", Some(port), Limits::default());
        let _ = child.wait().await;
    });
}

#[test]
fn a_command_off_the_list_or_with_other_arguments_does_not_start() {
    let args = role_args("role_sleeper", None);
    let list = allowlist(&args);
    let other: Vec<OsString> = vec!["--list".into()];
    assert!(matches!(
        list.spawn("other", &[], Limits::default()),
        Err(SpawnError::UnknownCommand)
    ));
    assert!(matches!(
        list.spawn("self", &other, Limits::default()),
        Err(SpawnError::ArgumentsNotAllowed)
    ));
}

#[test]
fn an_executable_is_an_absolute_path_never_a_name_to_look_up() {
    let shell = if cfg!(windows) { "cmd.exe" } else { "sh" };
    for path in [shell, "mediamtx", "./mediamtx", "bin/mediamtx", ""] {
        assert_eq!(Executable::new(PathBuf::from(path)), None, "{path:?}");
    }
    let own = std::env::current_exe().unwrap();
    assert_eq!(
        Executable::new(own.clone()).map(|e| e.path().to_owned()),
        Some(own)
    );
}

#[test]
fn an_existing_file_argument_must_exist() {
    let list = Allowlist::new(vec![AllowedCommand {
        name: "self",
        executable: this_test(),
        args: vec![Arg::ExistingFile],
    }]);
    let missing = std::env::temp_dir().join("cli-sandbox-no-such-file.yml");
    assert!(matches!(
        list.spawn("self", &[missing.into()], Limits::default()),
        Err(SpawnError::ArgumentsNotAllowed)
    ));
}

#[tokio::test]
async fn a_child_past_its_wall_time_is_killed() {
    let mut child = spawn_role(
        "role_sleeper",
        None,
        Limits {
            memory_bytes: None,
            wall_time: Some(Duration::from_millis(500)),
        },
    );
    let ended = tokio::time::timeout(Duration::from_secs(20), child.wait())
        .await
        .expect("ends at its limit")
        .expect("waited");
    assert_eq!(ended, Exit::TimedOut);
}

#[tokio::test]
async fn dropping_the_handle_kills_the_child() {
    let port = free_port();
    let child = spawn_role("role_listener", Some(port), Limits::default());
    assert!(
        until(Duration::from_secs(20), || listening(port)),
        "child listens"
    );
    drop(child);
    assert!(
        until(Duration::from_secs(10), || !listening(port)),
        "child gone"
    );
}

#[cfg(windows)]
#[test]
fn child_dies_with_parent() {
    let port = free_port();
    let mut parent = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(role_args("role_parent", None))
        .env(PARENT_PORT_ENV, port.to_string())
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("parent starts");
    let up = until(Duration::from_secs(30), || listening(port));
    if !up {
        let _ = parent.kill();
        panic!("the parent's child never listened");
    }
    // A hard kill: the parent runs no drop and no shutdown code.
    parent.kill().expect("parent killed");
    let _ = parent.wait();
    assert!(
        until(Duration::from_secs(10), || !listening(port)),
        "the child outlived its parent"
    );
}
