//! G8-06 frozen acceptance test on a real Windows PC (design rows V1 to V5), as one ordered
//! scenario.
//!
//! `upgrader.yml` job `upgrade_rollback_on_migration_failure` builds two `ci` releases with
//! `simi-installer build --version`: N `0.0.1` from default features and N+1 `0.0.2` from
//! `simi-gcs` with feature `upgrade-probe`. It runs this with `SIMI_UPGRADE_VM=1`,
//! `SIMI_UPGRADE_N` and `SIMI_UPGRADE_N1` naming the two `simi-gcs-<v>-x64/` folders. It installs
//! a service, so it never runs on a developer PC. Waits poll until the job's timeout.
#![cfg(windows)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use simi_store::rusqlite::Connection;

const INSTALL_DIR: &str = r"C:\Program Files\Simi GCS";
const SERVICE: &str = "SimiGCS";
const HTTP_PORT: u16 = 8000;
const ADMIN: &str = "admin";
const PASSWORD: &str = "correct horse battery staple";
const POLL: Duration = Duration::from_millis(500);
/// `sc` exit code for a service that does not exist.
const NO_SUCH_SERVICE: i32 = 1060;
const PROBE: &str = "upgrade_probe";

struct Release {
    dir: PathBuf,
    msi: PathBuf,
    manifest: Value,
}

impl Release {
    fn at(dir: PathBuf) -> Release {
        let msis: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|file| {
                file.extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("msi"))
            })
            .collect();
        assert_eq!(msis.len(), 1, "one MSI in {}", dir.display());
        let manifest =
            serde_json::from_slice(&std::fs::read(dir.join("release_manifest.json")).unwrap())
                .unwrap();
        Release {
            msi: msis[0].clone(),
            manifest,
            dir,
        }
    }

    fn from_env(name: &str) -> Release {
        Release::at(PathBuf::from(
            std::env::var(name).unwrap_or_else(|_| panic!("{name} names a release folder")),
        ))
    }
}

fn install_dir() -> PathBuf {
    PathBuf::from(INSTALL_DIR)
}

fn powershell(script: &str) -> String {
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output()
        .unwrap();
    assert!(output.status.success(), "{script}: {output:?}");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// `simi-upgrader <args>`; its exit code and `last.json`.
fn upgrader(args: &[&std::ffi::OsStr]) -> (i32, Value) {
    let status = Command::new(env!("CARGO_BIN_EXE_simi-upgrader"))
        .args(args)
        .status()
        .unwrap();
    let last = std::fs::read(install_dir().join(r"var\upgrade\last.json")).unwrap();
    (
        status.code().unwrap(),
        serde_json::from_slice(&last).unwrap(),
    )
}

fn upgrade(release: &Path, previous: Option<&Path>) -> (i32, Value) {
    let mut args: Vec<&std::ffi::OsStr> = vec![
        "upgrade".as_ref(),
        "--release".as_ref(),
        release.as_os_str(),
    ];
    if let Some(previous) = previous {
        args.extend(["--previous".as_ref(), previous.as_os_str()]);
    }
    upgrader(&args)
}

fn sc(args: &[&str]) -> (i32, String) {
    let output = Command::new("sc.exe").args(args).output().unwrap();
    (
        output.status.code().unwrap(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

/// `(STATE, PID)` of `SimiGCS`, or `None` when no such service exists.
fn service_state() -> Option<(String, u32)> {
    let (code, text) = sc(&["queryex", SERVICE]);
    if code == NO_SUCH_SERVICE {
        return None;
    }
    assert_eq!(code, 0, "{text}");
    let field = |name: &str| -> String {
        text.lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                (key.trim() == name).then(|| value.trim().to_owned())
            })
            .unwrap_or_else(|| panic!("{name} in {text}"))
    };
    Some((
        field("STATE").split_whitespace().nth(1).unwrap().to_owned(),
        field("PID").parse().unwrap(),
    ))
}

fn poll<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let mut polls: u64 = 0;
    loop {
        if let Some(value) = check() {
            return value;
        }
        polls += 1;
        if polls.is_multiple_of(120) {
            eprintln!("still waiting: {what}");
        }
        std::thread::sleep(POLL);
    }
}

struct Reply {
    status: u16,
    body: String,
    cookie: Option<String>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|_| panic!("{}", self.body))
    }
}

/// One HTTP/1.1 request to the installed GCS, or `None` while nothing listens.
fn request(method: &str, path: &str, cookie: Option<&str>, body: &str) -> Option<Reply> {
    let mut stream = TcpStream::connect(("127.0.0.1", HTTP_PORT)).ok()?;
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: localhost:{HTTP_PORT}\r\n");
    if let Some(cookie) = cookie {
        head.push_str(&format!("Cookie: {cookie}\r\n"));
    }
    if !body.is_empty() {
        head.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    write!(stream, "{head}Connection: close\r\n\r\n{body}").ok()?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw).ok()?;
    let (head, body) = raw.split_once("\r\n\r\n")?;
    let cookie = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("set-cookie").then(|| {
            value
                .trim()
                .split(';')
                .next()
                .unwrap_or_default()
                .to_owned()
        })
    });
    Some(Reply {
        status: head.get(9..12)?.parse().ok()?,
        body: body.to_owned(),
        cookie,
    })
}

fn call(method: &str, path: &str, cookie: Option<&str>, body: &str) -> Reply {
    request(method, path, cookie, body).unwrap_or_else(|| panic!("{method} {path}: no answer"))
}

/// The running service's PID, once the GCS answers `/health/live`.
fn wait_running() -> u32 {
    let pid = poll("SimiGCS runs", || {
        service_state()
            .filter(|(state, _)| state == "RUNNING")
            .map(|(_, pid)| pid)
    });
    poll("the GCS answers /health/live", || {
        request("GET", "/api/platform/v1/health/live", None, "").filter(|reply| reply.status == 200)
    });
    pid
}

fn msiexec_install(release: &Release) -> i32 {
    let log = std::env::temp_dir().join("simi-g8-06-install-n.log");
    Command::new("msiexec")
        .arg("/i")
        .arg(&release.msi)
        .args(["/qn", "/norestart", "/l*v"])
        .arg(&log)
        .status()
        .unwrap()
        .code()
        .unwrap()
}

fn assert_tree_matches(release: &Release) {
    for (path, file) in release.manifest["files"].as_object().unwrap() {
        let bytes = std::fs::read(install_dir().join(path))
            .unwrap_or_else(|error| panic!("{path} installed: {error}"));
        assert_eq!(bytes.len() as u64, file["size"].as_u64().unwrap(), "{path}");
        assert_eq!(
            hex::encode(Sha256::digest(&bytes)),
            file["sha256"].as_str().unwrap(),
            "{path}"
        );
    }
}

fn database() -> Connection {
    let db = Connection::open(install_dir().join(r"var\gcs.db")).unwrap();
    db.busy_timeout(Duration::from_secs(30)).unwrap();
    db
}

fn probe_migrations() -> Vec<u32> {
    let db = database();
    let mut statement = db
        .prepare("SELECT version FROM schema_migrations WHERE domain = ?1 ORDER BY version")
        .unwrap();
    statement
        .query_map([PROBE], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn login() -> String {
    let body = json!({ "username": ADMIN, "password": PASSWORD });
    let login = call("POST", "/api/auth/v1/login", None, &body.to_string());
    assert_eq!(login.status, 200, "{}", login.body);
    login.cookie.expect("a session cookie")
}

fn assert_mission_kept(cookie: &str) {
    let list = call("GET", "/api/ops/v1/missions", Some(cookie), "");
    assert_eq!(list.status, 200, "{}", list.body);
    let names: Vec<String> = list.json()["missions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|mission| mission["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names, ["patrol"]);
}

/// One `Service Control Manager` event about `SimiGCS` in the System log.
#[derive(Debug)]
struct ScmEvent {
    id: u64,
    props: Vec<String>,
    /// The event's binary data, as UTF-16 text: `SimiGCS/4` for a 7036 "running".
    binary: String,
}

impl ScmEvent {
    fn is_ours(&self) -> bool {
        let ours = |text: &str| {
            text.eq_ignore_ascii_case(SERVICE) || text.eq_ignore_ascii_case("Simi GCS")
        };
        self.props.iter().any(|prop| ours(prop))
            || self
                .binary
                .split('/')
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case(SERVICE))
    }

    fn is_running(&self) -> bool {
        self.id == 7036 && self.binary.eq_ignore_ascii_case(&format!("{SERVICE}/4"))
    }
}

fn now_for_events() -> String {
    powershell("(Get-Date).ToString('o')").trim().to_owned()
}

/// The SCM's 7036 (state), 7040 (start type) and 7045 (installed) events since `since`, in
/// record order. Read by number and service name, never by localized text.
fn scm_events(since: &str) -> Vec<ScmEvent> {
    let script = format!(
        "$since = [datetime]::Parse('{since}'); \
         $events = @(Get-WinEvent -FilterHashtable @{{LogName='System'; \
           ProviderName='Service Control Manager'; StartTime=$since}} -ErrorAction SilentlyContinue | \
           Where-Object {{ $_.Id -in 7036,7040,7045 }} | Sort-Object RecordId | ForEach-Object {{ \
             $xml = [xml]$_.ToXml(); \
             [pscustomobject]@{{ id = $_.Id; \
               props = @($_.Properties | ForEach-Object {{ [string]$_.Value }}); \
               binary = [string]$xml.Event.EventData.Binary }} }}); \
         ConvertTo-Json -InputObject $events -Depth 4 -Compress"
    );
    let events: Value = serde_json::from_str(powershell(&script).trim()).unwrap();
    events
        .as_array()
        .unwrap()
        .iter()
        .map(|event| {
            let bytes = hex::decode(event["binary"].as_str().unwrap_or_default()).unwrap();
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_le_bytes(*pair))
                .collect();
            ScmEvent {
                id: event["id"].as_u64().unwrap(),
                props: event["props"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|prop| prop.as_str().unwrap_or_default().to_owned())
                    .collect(),
                binary: String::from_utf16_lossy(&units)
                    .trim_end_matches('\0')
                    .to_owned(),
            }
        })
        .filter(ScmEvent::is_ours)
        .collect()
}

#[test]
#[ignore = "installs Simi GCS as a service; upgrader.yml runs it on a throwaway runner"]
fn upgrade_rollback_on_migration_failure() {
    assert_eq!(
        std::env::var("SIMI_UPGRADE_VM").as_deref(),
        Ok("1"),
        "this installs and upgrades a Windows service; only upgrader.yml runs it"
    );
    let n = Release::from_env("SIMI_UPGRADE_N");
    let n1 = Release::from_env("SIMI_UPGRADE_N1");
    install_n(&n);
    corrupt_release_refused_without_stop(&n, &n1);
    migration_failure_returns_to_n(&n, &n1);
    upgrade_reaches_n_plus_1(&n1);
    same_version_refused(&n1);
}

/// V1: N installed, a first admin, one saved mission.
fn install_n(n: &Release) {
    assert_eq!(service_state(), None, "a clean runner");
    assert_eq!(n.manifest["version"], "0.0.1");
    assert_eq!(msiexec_install(n), 0);
    wait_running();
    let token = std::fs::read_to_string(install_dir().join(r"var\install-token")).unwrap();
    let body = json!({ "username": ADMIN, "password": PASSWORD, "install_token": token.trim() });
    let created = call("POST", "/api/auth/v1/first-admin", None, &body.to_string());
    assert_eq!(created.status, 201, "{}", created.body);
    let cookie = created.cookie.expect("a session cookie");
    let alt = |m: f64| json!({ "m": m, "frame": "relative" });
    let plan = json!({
        "version": 1, "name": "patrol", "fences": [], "safety": {}, "lanes": [],
        "head": [
            { "id": "t", "item": { "kind": "takeoff", "alt": alt(20.0) } },
            { "id": "w", "item": { "kind": "waypoint", "at": { "lat_deg": 36.351, "lon_deg": 127.381 },
                                   "alt": alt(30.0), "hold_s": 0.0, "accept_radius_m": 0.0 } },
        ],
        "tail": [{ "id": "end", "item": { "kind": "rtl" } }],
    });
    let saved = call(
        "POST",
        "/api/ops/v1/missions",
        Some(&cookie),
        &json!({ "folder": null, "plan": plan }).to_string(),
    );
    assert_eq!(saved.status, 200, "{}", saved.body);
    assert_mission_kept(&cookie);
}

/// V2, invariant I2: a release with one cab byte flipped is refused before anything stops.
fn corrupt_release_refused_without_stop(n: &Release, n1: &Release) {
    let pid = wait_running();
    let corrupt = std::env::temp_dir()
        .join("simi-g8-06-corrupt")
        .join(n1.dir.file_name().unwrap());
    let _ = std::fs::remove_dir_all(&corrupt);
    std::fs::create_dir_all(&corrupt).unwrap();
    let mut cabs = Vec::new();
    for entry in std::fs::read_dir(&n1.dir).unwrap() {
        let entry = entry.unwrap();
        let target = corrupt.join(entry.file_name());
        std::fs::copy(entry.path(), &target).unwrap();
        if target
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("cab"))
        {
            cabs.push(target);
        }
    }
    cabs.sort();
    let cab = cabs.first().expect("the release has a cab");
    let mut bytes = std::fs::read(cab).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xff;
    std::fs::write(cab, bytes).unwrap();

    let (code, last) = upgrade(&corrupt, Some(&n.dir));
    assert_eq!(code, 3, "{last}");
    assert_eq!(last["code"], "release_corrupt", "{last}");
    assert_eq!(service_state(), Some(("RUNNING".to_owned(), pid)));
}

/// V3, invariants I1 and I3: N+1's migration fails at start; the upgrader never stops it, keeps
/// the SCM from restarting it once the start type is disabled, and N comes back over the copy.
fn migration_failure_returns_to_n(n: &Release, n1: &Release) {
    wait_running();
    database()
        .execute_batch(&format!(
            "CREATE TABLE {PROBE} (id INTEGER PRIMARY KEY) STRICT"
        ))
        .unwrap();
    let since = now_for_events();

    let (code, last) = upgrade(&n1.dir, Some(&n.dir));
    assert_eq!(code, 4, "{last}");
    assert_eq!(last["outcome"], "rolled_back", "{last}");
    assert_eq!(last["stops_sent"], 1, "{last}");

    let reason = last["params"]["reason"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let events = scm_events(&since);
    let installs: Vec<usize> = events
        .iter()
        .enumerate()
        .filter(|(_, event)| event.id == 7045)
        .map(|(at, _)| at)
        .collect();
    assert!(installs.len() >= 2, "N+1, then N, installed: {events:#?}");
    let (n1_installed, n_reinstalled) = (installs[0], installs[1]);
    if reason.starts_with("msi_exit_") {
        // N+1's own MSI caught the failed start and rolled back (U8): the upgrader never had a
        // running N+1 to disable, and nothing of N+1 runs after N is back.
        assert!(
            !events[n_reinstalled..]
                .iter()
                .skip(1)
                .any(|event| event.id == 7045),
            "{events:#?}"
        );
    } else {
        let disabled = events[n1_installed..n_reinstalled]
            .iter()
            .position(|event| event.id == 7040)
            .map(|at| n1_installed + at)
            .unwrap_or_else(|| panic!("N+1's start type was changed: {events:#?}"));
        assert!(
            !events[disabled..n_reinstalled]
                .iter()
                .any(ScmEvent::is_running),
            "no new N+1 process after its start type went disabled: {events:#?}"
        );
    }

    wait_running();
    assert_tree_matches(n);
    let cookie = login();
    assert_mission_kept(&cookie);
    assert_eq!(probe_migrations(), Vec::<u32>::new(), "no probe row");
}

/// V4: with the fault removed, the kept copy of N stands in for `--previous`.
fn upgrade_reaches_n_plus_1(n1: &Release) {
    database()
        .execute_batch(&format!("DROP TABLE {PROBE}"))
        .unwrap();
    let (code, last) = upgrade(&n1.dir, None);
    assert_eq!(code, 0, "{last}");
    assert_eq!(last["outcome"], "upgraded", "{last}");
    wait_running();
    assert_tree_matches(n1);
    assert_eq!(probe_migrations(), [1], "N+1 migrated at start");
    let cookie = login();
    assert_mission_kept(&cookie);
}

/// V5: the same release again is not newer, and nothing stops.
fn same_version_refused(n1: &Release) {
    let pid = wait_running();
    let (code, last) = upgrade(&n1.dir, None);
    assert_eq!(code, 3, "{last}");
    assert_eq!(last["code"], "not_newer", "{last}");
    assert_eq!(service_state(), Some(("RUNNING".to_owned(), pid)));
}
