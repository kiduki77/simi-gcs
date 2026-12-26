//! The signed release on a clean Windows PC (G8-04 V1-V14), as one ordered scenario.
//!
//! `installer.yml` job `install_clean_vm` builds the release, trusts its test certificate and
//! runs this with `SIMI_INSTALL_CLEAN_VM=1`, `SIMI_RELEASE_DIR` (the `simi-gcs-<v>-x64/`
//! folder) and `SIMI_SIGN_THUMBPRINT`. It installs a service and firewall rules, so it never
//! runs on a developer PC. Waits poll until the job's timeout.
#![cfg(windows)]

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::Duration;

use sha2::{Digest, Sha256};

const INSTALL_DIR: &str = r"C:\Program Files\Simi GCS";
const SERVICE: &str = "SimiGCS";
const GROUP: &str = "Simi GCS";
const HTTP_PORT: u16 = 8000;
const ADMIN: &str = "admin";
const PASSWORD: &str = "correct horse battery staple";
/// SIDs no one but SYSTEM, Administrators and the service may hold on `var/`.
const PUBLIC_TRUSTEES: [(&str, &str); 7] = [
    ("WD", "S-1-1-0"),
    ("AU", "S-1-5-11"),
    ("BU", "S-1-5-32-545"),
    ("IU", "S-1-5-4"),
    ("AN", "S-1-5-7"),
    ("BG", "S-1-5-32-546"),
    ("NU", "S-1-5-2"),
];
const POLL: Duration = Duration::from_millis(500);
/// `sc` exit code for a service that does not exist.
const NO_SUCH_SERVICE: i32 = 1060;
const INSTALL_FAILURE: i32 = 1603;
const ERROR_SERVICE_SPECIFIC_ERROR: u32 = 1066;

struct Release {
    dir: PathBuf,
    msi: PathBuf,
    cabs: Vec<PathBuf>,
    thumbprint: String,
}

impl Release {
    fn from_env() -> Release {
        let dir = PathBuf::from(
            std::env::var("SIMI_RELEASE_DIR").expect("SIMI_RELEASE_DIR names the release"),
        );
        let files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        let with = |extension: &str| -> Vec<PathBuf> {
            files
                .iter()
                .filter(|file| {
                    file.extension()
                        .is_some_and(|have| have.eq_ignore_ascii_case(extension))
                })
                .cloned()
                .collect()
        };
        let msis = with("msi");
        assert_eq!(msis.len(), 1, "one MSI in {}", dir.display());
        Release {
            msi: msis[0].clone(),
            cabs: with("cab"),
            thumbprint: std::env::var("SIMI_SIGN_THUMBPRINT")
                .expect("SIMI_SIGN_THUMBPRINT names the test certificate"),
            dir,
        }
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

fn quoted(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "''"))
}

/// Runs `msiexec` with a verbose log; returns its exit code and the log.
fn msiexec(args: &[&str], package: &Path, log_name: &str) -> (i32, String) {
    let log = std::env::temp_dir().join(format!("simi-{log_name}.log"));
    let status = Command::new("msiexec")
        .args(args)
        .arg(package)
        .args(["/qn", "/l*v"])
        .arg(&log)
        .status()
        .unwrap();
    let bytes = std::fs::read(&log).unwrap_or_default();
    let text = if bytes.starts_with(&[0xff, 0xfe]) {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    };
    (status.code().unwrap(), text)
}

fn sc(args: &[&str]) -> (i32, String) {
    let output = Command::new("sc.exe").args(args).output().unwrap();
    (
        output.status.code().unwrap(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ServiceState {
    state: String,
    pid: u32,
    win32_exit: u32,
    service_exit: u32,
}

/// `sc queryex SimiGCS`, or `None` when no such service exists.
fn service_state() -> Option<ServiceState> {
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
    let number = |name: &str| -> u32 {
        field(name)
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    };
    Some(ServiceState {
        state: field("STATE").split_whitespace().nth(1).unwrap().to_owned(),
        pid: number("PID"),
        win32_exit: number("WIN32_EXIT_CODE"),
        service_exit: number("SERVICE_EXIT_CODE"),
    })
}

/// Polls `check` until it gives a value.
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

fn lock_check() -> i32 {
    Command::new(install_dir().join("simi-gcs.exe"))
        .args(["lock-check", "--root"])
        .arg(install_dir())
        .status()
        .unwrap()
        .code()
        .unwrap()
}

fn firewall_rules() -> BTreeSet<String> {
    powershell(&format!(
        "Get-NetFirewallRule -Group '{GROUP}' -ErrorAction SilentlyContinue | ForEach-Object {{ \
           $port = $_ | Get-NetFirewallPortFilter; \
           $app = $_ | Get-NetFirewallApplicationFilter; \
           $address = $_ | Get-NetFirewallAddressFilter; \
           foreach ($local in @($port.LocalPort)) {{ \
             '{{0}}|{{1}}|{{2}}|{{3}}|{{4}}|{{5}}|{{6}}|{{7}}' -f $_.Direction, $_.Action, $_.Enabled, \
               $_.Profile, $port.Protocol, $local, $app.Program, (@($address.RemoteAddress) -join ',') \
           }} }}"
    ))
    .lines()
    .map(|line| line.trim().to_ascii_lowercase())
    .filter(|line| !line.is_empty())
    .collect()
}

fn installed_binaries() -> Vec<PathBuf> {
    [
        "simi-gcs.exe",
        "simi-gcs-shell.exe",
        "mediamtx",
        "tools",
        "web",
    ]
    .iter()
    .map(|name| install_dir().join(name))
    .filter(|path| path.exists())
    .collect()
}

fn assert_nothing_installed() {
    assert_eq!(service_state(), None, "no SimiGCS service");
    assert!(firewall_rules().is_empty(), "no {GROUP} rules");
    assert!(
        !install_dir().join("simi-gcs.exe").exists(),
        "no simi-gcs.exe"
    );
}

struct Reply {
    status: u16,
    body: String,
    cookie: Option<String>,
}

impl Reply {
    fn json(&self) -> serde_json::Value {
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

fn wait_live() {
    poll("the GCS answers /health/live", || {
        request("GET", "/api/platform/v1/health/live", None, "").filter(|reply| reply.status == 200)
    });
}

fn wait_running() -> u32 {
    let pid = poll("SimiGCS runs", || {
        service_state()
            .filter(|state| state.state == "RUNNING")
            .map(|state| state.pid)
    });
    wait_live();
    pid
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// `(Get-Acl).Sddl` of `path`.
fn sddl(path: &Path) -> String {
    powershell(&format!("(Get-Acl -LiteralPath {}).Sddl", quoted(path)))
        .trim()
        .to_owned()
}

fn assert_no_public_trustee(path: &Path) {
    let sddl = sddl(path);
    let dacl = &sddl[sddl.find("D:").unwrap() + 2..];
    for ace in dacl.split('(').skip(1) {
        let sid = ace.trim_end_matches(')').rsplit(';').next().unwrap();
        assert!(
            !PUBLIC_TRUSTEES
                .iter()
                .any(|(alias, full)| sid == *alias || sid == *full),
            "{}: {sid} may read it ({sddl})",
            path.display()
        );
    }
}

fn assert_signed_by_test_certificate(files: &[PathBuf], thumbprint: &str) {
    for file in files {
        let shown = powershell(&format!(
            "$s = Get-AuthenticodeSignature -LiteralPath {}; $s.Status.ToString() + '|' + $s.SignerCertificate.Thumbprint",
            quoted(file)
        ));
        let (status, signer) = shown.trim().split_once('|').unwrap();
        assert_eq!(status, "Valid", "{}", file.display());
        assert!(
            signer.eq_ignore_ascii_case(thumbprint),
            "{} signed by {signer}",
            file.display()
        );
    }
}

fn manifest_files(manifest: &serde_json::Value) -> Vec<(String, String, u64)> {
    manifest["files"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(path, file)| {
            (
                path.clone(),
                file["sha256"].as_str().unwrap().to_owned(),
                file["size"].as_u64().unwrap(),
            )
        })
        .collect()
}

fn assert_tree_matches(release: &Release) {
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(release.dir.join("release_manifest.json")).unwrap())
            .unwrap();
    for (path, sha, size) in manifest_files(&manifest) {
        let bytes = std::fs::read(install_dir().join(&path))
            .unwrap_or_else(|error| panic!("{path} installed: {error}"));
        assert_eq!(bytes.len() as u64, size, "{path}");
        assert_eq!(sha256(&bytes), sha, "{path}");
    }
}

fn log_lines() -> Vec<serde_json::Value> {
    std::fs::read_to_string(install_dir().join(r"logs\gcs.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn read_kept(path: &str) -> Option<Vec<u8>> {
    std::fs::read(install_dir().join(path)).ok()
}

const KEPT: [&str; 4] = [
    r"var\gcs.db",
    r"var\gcs-identity.key",
    r"var\install-token",
    r"logs\gcs.jsonl",
];

#[test]
#[ignore = "installs a service and firewall rules; installer.yml job install_clean_vm runs it"]
fn install_clean_vm() {
    assert_eq!(
        std::env::var("SIMI_INSTALL_CLEAN_VM").as_deref(),
        Ok("1"),
        "this scenario runs only on the clean runner of installer.yml"
    );
    let release = Release::from_env();
    firewall_profiles_on();
    fresh_install_refused_by_held_lock(&release);
    tampered_release_refused(&release);
    install_with_http_port_taken(&release);
    let pid = install_runs_service();
    first_run_pending();
    operator_data_private();
    let admin = token_and_firewall_work();
    installed_tree_matches_manifest(&release);
    maintenance_refused_while_running(&release, pid);
    let shell = shell_bridge_accepted_under_service_account(&admin);
    restart_request_restarts_service(&admin);
    admin_stop_is_clean(shell);
    let kept = uninstall_keeps_operator_data(&release);
    reinstall_reuses_identity(&release, &kept);
}

/// The hosted runner may turn a profile off; the system check reads them all on.
fn firewall_profiles_on() {
    powershell("Set-NetFirewallProfile -Profile Domain,Private,Public -Enabled True");
    let enabled = powershell("Get-NetFirewallProfile | ForEach-Object { $_.Enabled.ToString() }");
    let enabled: Vec<&str> = enabled
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    assert_eq!(enabled, ["True", "True", "True"]);
    assert!(!install_dir().exists(), "a clean PC");
    assert_nothing_installed();
}

/// V1.
fn fresh_install_refused_by_held_lock(release: &Release) {
    let var = install_dir().join("var");
    std::fs::create_dir_all(&var).unwrap();
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(var.join("gcs.lock"))
        .unwrap();
    lock.try_lock().unwrap();

    let (code, log) = msiexec(&["/i"], &release.msi, "v1-held-lock");
    assert_eq!(code, INSTALL_FAILURE, "{log}");
    assert_nothing_installed();
    assert!(
        var.join("gcs.lock").is_file(),
        "the pre-made lock file remains"
    );

    drop(lock);
    std::fs::remove_dir_all(install_dir()).unwrap();
}

/// V2.
fn tampered_release_refused(release: &Release) {
    assert!(!release.cabs.is_empty(), "the release has external cabs");
    let tampered = std::env::temp_dir().join("simi-tampered-release");
    let _ = std::fs::remove_dir_all(&tampered);
    std::fs::create_dir_all(&tampered).unwrap();
    std::fs::copy(
        &release.msi,
        tampered.join(release.msi.file_name().unwrap()),
    )
    .unwrap();
    for (index, cab) in release.cabs.iter().enumerate() {
        let copy = tampered.join(cab.file_name().unwrap());
        if index == 0 {
            let mut bytes = std::fs::read(cab).unwrap();
            let middle = bytes.len() / 2;
            bytes[middle] ^= 0x01;
            std::fs::write(&copy, bytes).unwrap();
        } else {
            std::fs::hard_link(cab, &copy).unwrap();
        }
    }
    let (code, log) = msiexec(
        &["/i"],
        &tampered.join(release.msi.file_name().unwrap()),
        "v2-tampered",
    );
    assert!(
        code != 0 && code != 3010,
        "a flipped cab byte installs: {code}\n{log}"
    );
    assert_nothing_installed();
    std::fs::remove_dir_all(&tampered).unwrap();

    let mut signed = vec![release.msi.clone()];
    signed.extend(release.cabs.iter().cloned());
    assert_signed_by_test_certificate(&signed, &release.thumbprint);
}

/// V3.
fn install_with_http_port_taken(release: &Release) {
    let taken = TcpListener::bind(("127.0.0.1", HTTP_PORT)).unwrap();
    let (code, log) = msiexec(&["/i"], &release.msi, "v3-port-taken");
    assert_eq!(code, 0, "{log}");

    let mut stopped_with_failure = false;
    let mut lock_checks = BTreeSet::new();
    poll(
        "SimiGCS fails on the held port and is started again",
        || {
            lock_checks.insert(lock_check());
            let state = service_state().expect("the service is installed");
            if state.state == "STOPPED" {
                assert_eq!(
                    (state.win32_exit, state.service_exit),
                    (ERROR_SERVICE_SPECIFIC_ERROR, 1),
                    "{state:?}"
                );
                stopped_with_failure = true;
                return None;
            }
            (stopped_with_failure && state.pid != 0).then_some(())
        },
    );
    assert!(
        lock_checks.iter().all(|code| *code == 0 || *code == 3),
        "lock-check never fails while the service restarts: {lock_checks:?}"
    );
    assert!(
        log_lines()
            .iter()
            .any(|line| line["level"] == "ERROR" && line["message"] == "simi-gcs stopped"),
        "the fatal error reaches logs/gcs.jsonl"
    );
    assert!(install_dir().join(r"var\install-token").is_file());
    drop(taken);
}

/// V4.
fn install_runs_service() -> u32 {
    let pid = wait_running();
    let (_, config) = sc(&["qc", SERVICE]);
    assert!(config.contains(r"NT SERVICE\SimiGCS"), "{config}");
    assert!(config.contains("AUTO_START"), "{config}");
    let (_, flag) = sc(&["qfailureflag", SERVICE]);
    assert!(flag.contains("TRUE"), "{flag}");
    let (_, sddl) = sc(&["sdshow", SERVICE]);
    let interactive = sddl
        .trim()
        .split('(')
        .find(|ace| ace.trim_end_matches(')').ends_with(";IU"))
        .unwrap_or_else(|| panic!("an IU ACE in {sddl}"));
    let rights: Vec<&str> = interactive
        .split(';')
        .nth(2)
        .unwrap()
        .as_bytes()
        .chunks(2)
        .map(|pair| std::str::from_utf8(pair).unwrap())
        .collect();
    assert!(rights.contains(&"RP"), "operators start it: {interactive}");
    assert!(
        !rights.contains(&"WP"),
        "operators never stop it: {interactive}"
    );
    pid
}

/// V5. The wizard's own view needs a session, so the public admin view stands for it here and
/// V7 reads the wizard after the first admin exists.
fn first_run_pending() {
    let needed = call("GET", "/api/auth/v1/first-admin", None, "");
    assert_eq!(needed.status, 200, "{}", needed.body);
    assert_eq!(needed.json()["needed"], true);
    let admin_view = call("GET", "/api/platform/v1/first-run/admin", None, "");
    assert_eq!(admin_view.status, 200, "{}", admin_view.body);
    assert_eq!(admin_view.json()["admin_needed"], true);
    assert_eq!(admin_view.json()["install_token"]["state"], "private");
    let screen = call("GET", "/gcs/", None, "");
    assert_eq!(screen.status, 200, "{}", screen.body);
}

/// V6.
fn operator_data_private() {
    let var = install_dir().join("var");
    let sddl = sddl(&var);
    let flags = &sddl[sddl.find("D:").unwrap() + 2..];
    assert!(
        flags[..flags.find('(').unwrap_or(flags.len())].contains('P'),
        "var/ is protected: {sddl}"
    );
    assert_no_public_trustee(&var);
    let token_path = var.join("install-token");
    let token = std::fs::read_to_string(&token_path).unwrap();
    assert_eq!(token.trim().len(), 64, "{token}");
    assert!(token.trim().chars().all(|c| c.is_ascii_hexdigit()));
    assert_no_public_trustee(&token_path);
}

fn expected_rules() -> BTreeSet<String> {
    let gcs = format!(r"{INSTALL_DIR}\simi-gcs.exe");
    let mediamtx = format!(r"{INSTALL_DIR}\mediamtx\mediamtx.exe");
    [
        ("tcp", "8000", gcs.as_str(), "any"),
        ("tcp", "8010", &gcs, "any"),
        ("tcp", "8443", &gcs, "any"),
        ("udp", "14600-14849", &gcs, "any"),
        ("udp", "14549", &gcs, "localsubnet"),
        ("tcp", "8554", &mediamtx, "any"),
        ("tcp", "8889", &mediamtx, "any"),
        ("udp", "8189", &mediamtx, "any"),
    ]
    .iter()
    .map(|(protocol, port, program, remote)| {
        format!("inbound|allow|true|domain, private|{protocol}|{port}|{program}|{remote}")
            .to_ascii_lowercase()
    })
    .collect()
}

/// V7.
fn token_and_firewall_work() -> String {
    let token = std::fs::read_to_string(install_dir().join(r"var\install-token")).unwrap();
    let body = serde_json::json!({
        "username": ADMIN, "password": PASSWORD, "install_token": token.trim(),
    });
    let created = call("POST", "/api/auth/v1/first-admin", None, &body.to_string());
    assert_eq!(created.status, 201, "{}", created.body);
    let admin = created.cookie.expect("a session cookie");

    let wizard = call("GET", "/api/platform/v1/first-run", Some(&admin), "");
    assert_eq!(wizard.status, 200, "{}", wizard.body);
    assert!(
        !wizard.json()["next"].is_null(),
        "the wizard is not done: {}",
        wizard.body
    );

    let report = call("GET", "/api/platform/v1/system-check", Some(&admin), "");
    assert_eq!(report.status, 200, "{}", report.body);
    let checks = report.json()["checks"].as_array().unwrap().clone();
    for role in ["studio_link", "beacon", "mavlink"] {
        let rows: Vec<&serde_json::Value> = checks
            .iter()
            .filter(|check| {
                check["params"]["role"] == role
                    && check["code"]
                        .as_str()
                        .is_some_and(|code| code.starts_with("firewall_"))
            })
            .collect();
        assert!(!rows.is_empty(), "a firewall row for {role}: {checks:?}");
        for row in rows {
            assert_eq!(row["code"], "firewall_allows", "{role}: {row}");
        }
    }
    for code in ["colmap_missing", "colmap_mismatch"] {
        assert!(
            !checks.iter().any(|check| check["code"] == code),
            "{code}: {checks:?}"
        );
    }
    assert_eq!(firewall_rules(), expected_rules());
    admin
}

/// V8. The PEs exist as files only once installed, so their signatures are read here.
fn installed_tree_matches_manifest(release: &Release) {
    assert_tree_matches(release);
    assert_eq!(
        std::fs::read(install_dir().join("release_manifest.json")).unwrap(),
        std::fs::read(release.dir.join("release_manifest.json")).unwrap()
    );
    let ours: Vec<PathBuf> = [
        "simi-gcs.exe",
        "simi-gcs-shell.exe",
        r"tools\predictor\simi-predictor.exe",
    ]
    .iter()
    .map(|path| install_dir().join(path))
    .collect();
    assert_signed_by_test_certificate(&ours, &release.thumbprint);
}

/// V9.
fn maintenance_refused_while_running(release: &Release, pid: u32) {
    let (repair, log) = msiexec(&["/fa"], &release.msi, "v9-repair");
    assert_eq!(repair, INSTALL_FAILURE, "{log}");
    let (uninstall, log) = msiexec(&["/x"], &release.msi, "v9-uninstall");
    assert_eq!(uninstall, INSTALL_FAILURE, "{log}");
    let state = service_state().expect("still installed");
    assert_eq!((state.state.as_str(), state.pid), ("RUNNING", pid));
    assert_tree_matches(release);
}

fn providers_unreachable(admin: &str) -> Vec<bool> {
    let reply = call("GET", "/api/assistant/v1/providers", Some(admin), "");
    assert_eq!(reply.status, 200, "{}", reply.body);
    reply.json()["providers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|provider| provider["status"]["state"] == "unreachable")
        .collect()
}

/// V10.
fn shell_bridge_accepted_under_service_account(admin: &str) -> Child {
    let before = providers_unreachable(admin);
    assert!(
        !before.is_empty() && before.iter().all(|unreachable| *unreachable),
        "{before:?}"
    );
    let shell = Command::new(install_dir().join("simi-gcs-shell.exe"))
        .spawn()
        .unwrap();
    poll("the service accepts the installed shell's bridge", || {
        providers_unreachable(admin)
            .iter()
            .all(|unreachable| !unreachable)
            .then_some(())
    });
    shell
}

/// V11.
fn restart_request_restarts_service(admin: &str) {
    let before = service_state().unwrap().pid;
    poll("a restart request is accepted", || {
        let reply = call(
            "POST",
            "/api/platform/v1/first-run/restart",
            Some(admin),
            "{}",
        );
        match reply.status {
            202 => Some(()),
            409 if reply.json()["code"] == "links_settling" => None,
            status => panic!("restart: {status} {}", reply.body),
        }
    });
    poll("a new SimiGCS process runs", || {
        service_state()
            .filter(|state| state.state == "RUNNING" && state.pid != 0 && state.pid != before)
            .map(|_| ())
    });
    wait_live();
}

/// V12.
fn admin_stop_is_clean(mut shell: Child) {
    shell.kill().unwrap();
    shell.wait().unwrap();
    let (code, text) = sc(&["stop", SERVICE]);
    assert_eq!(code, 0, "{text}");
    let state = poll("SimiGCS stops", || {
        service_state().filter(|state| state.state == "STOPPED")
    });
    assert_eq!(
        state.win32_exit, 0,
        "an admin stop is no failure: {state:?}"
    );
    let last = log_lines().pop().expect("a log line");
    assert_eq!(last["message"], "stopped", "{last}");
}

/// V13.
fn uninstall_keeps_operator_data(release: &Release) -> Vec<Option<Vec<u8>>> {
    let kept: Vec<Option<Vec<u8>>> = KEPT.iter().map(|path| read_kept(path)).collect();
    assert!(
        kept[0].is_some() && kept[1].is_some() && kept[3].is_some(),
        "operator data exists"
    );
    let run_key = r"HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run";
    let run_values = || {
        powershell(&format!(
            "(Get-ItemProperty -LiteralPath '{run_key}').PSObject.Properties | ForEach-Object {{ [string]$_.Value }}"
        ))
        .to_ascii_lowercase()
    };
    assert!(
        run_values().contains("simi-gcs-shell.exe"),
        "the shell starts at logon"
    );

    let (code, log) = msiexec(&["/x"], &release.msi, "v13-uninstall");
    assert_eq!(code, 0, "{log}");
    assert_nothing_installed();
    assert!(
        !run_values().contains("simi-gcs-shell.exe"),
        "the Run value is gone"
    );
    let shortcuts = powershell(
        "Get-ChildItem -Recurse -LiteralPath \"$env:ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\" | Where-Object { $_.Name -like '*Simi GCS*' } | ForEach-Object { $_.FullName }",
    );
    assert!(shortcuts.trim().is_empty(), "{shortcuts}");
    assert_eq!(installed_binaries(), Vec::<PathBuf>::new());
    assert!(!install_dir().join("release_manifest.json").exists());
    for (path, before) in KEPT.iter().zip(&kept) {
        assert_eq!(&read_kept(path), before, "{path} is untouched");
    }
    kept
}

/// V14.
fn reinstall_reuses_identity(release: &Release, kept: &[Option<Vec<u8>>]) {
    let (code, log) = msiexec(&["/i"], &release.msi, "v14-reinstall");
    assert_eq!(code, 0, "{log}");
    wait_running();
    let body = serde_json::json!({ "username": ADMIN, "password": PASSWORD });
    let login = call("POST", "/api/auth/v1/login", None, &body.to_string());
    assert_eq!(login.status, 200, "{}", login.body);
    assert_eq!(
        call("GET", "/api/auth/v1/first-admin", None, "").json()["needed"],
        false
    );
    assert_eq!(
        read_kept(KEPT[1]),
        kept[1],
        "gcs-identity.key, and with it gcs_id, is the one from before"
    );
}
