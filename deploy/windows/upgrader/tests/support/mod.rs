//! A fake GCS PC for the upgrade flow: real files under a temp root and a real SQLite database,
//! with the SCM, `msiexec`, the GCS's HTTP listener, the directory security and the clock
//! simulated. Time moves only when the flow sleeps, so no test depends on how fast the machine
//! is. A fake GCS process holds `var/gcs.lock` with the same OS lock the real store takes.

use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use simi_store::rusqlite::{Connection, OpenFlags};
use simi_upgrader::host::{
    ExitCode, Host, HostError, HttpGet, HttpReply, MsiAction, ServiceInfo, ServiceState, StartType,
};
use simi_upgrader::{Command, Outcome, OutcomeKind, Step};
use tempfile::TempDir;

pub const N: &str = "1.9.0";
/// Newer than [`N`] by number, older by text.
pub const N1: &str = "1.10.0";
pub const N2: &str = "1.11.0";

pub const NO_ERROR: ExitCode = ExitCode::Win32(0);
pub const FAILED: ExitCode = ExitCode::ServiceSpecific(1);
pub const RESTART: ExitCode = ExitCode::ServiceSpecific(75);

pub const CHECK_PATH: &str = "/api/platform/v1/upgrade-check";
pub const LIVE_PATH: &str = "/api/platform/v1/health/live";
pub const MANIFEST: &str = "release_manifest.json";

/// What `protect_dir` leaves, as `(Get-Acl).Sddl` prints it.
pub const PROTECTED: &str = "O:BAG:SYD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
pub const SERVICE_SID: &str = "S-1-5-80-1111111111-2222222222-3333333333-4444444444-5555555555";

/// What a directory the service account creates inside `var/` gets: its owner is the service.
pub fn inherited_sddl() -> String {
    format!(
        "O:{SERVICE_SID}G:{SERVICE_SID}D:AI(A;OICIID;FA;;;SY)(A;OICIID;FA;;;BA)(A;OICIID;0x1301bf;;;{SERVICE_SID})"
    )
}

pub type Files = BTreeMap<String, Vec<u8>>;

const PROGRAM_FILES: [&str; 4] = [
    "simi-gcs.exe",
    "simi-gcs-shell.exe",
    "mediamtx/mediamtx.exe",
    "web/apps/gcs/dist/index.html",
];

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// `release_manifest.json` of `files`, in the G8-04 format.
pub fn manifest(version: &str, build_sha: &str, files: &Files) -> Vec<u8> {
    let listed: serde_json::Map<String, Value> = files
        .iter()
        .filter(|(path, _)| path.as_str() != MANIFEST)
        .map(|(path, bytes)| {
            (
                path.clone(),
                json!({ "sha256": sha256_hex(bytes), "size": bytes.len() }),
            )
        })
        .collect();
    let value = json!({
        "kind": "simi-gcs-windows-release",
        "schema": 1,
        "version": version,
        "build_sha": build_sha,
        "profile": "ci",
        "signed": false,
        "components": {},
        "licenses": [],
        "files": listed,
    });
    let mut text = serde_json::to_string_pretty(&value).unwrap();
    text.push('\n');
    text.into_bytes()
}

/// Every file release `version` installs, its manifest included, built from `build_sha`.
pub fn payload_built(version: &str, build_sha: &str) -> Files {
    let mut files: Files = PROGRAM_FILES
        .iter()
        .map(|path| ((*path).to_owned(), format!("{path} {version}").into_bytes()))
        .collect();
    let manifest = manifest(version, build_sha, &files);
    files.insert(MANIFEST.to_owned(), manifest);
    files
}

pub fn payload(version: &str) -> Files {
    payload_built(version, &format!("build-{version}"))
}

/// Writes `<parent>/simi-gcs-<version>-x64/`: the MSI, a cab and the manifest. The MSI holds
/// `msi_files`, which a corrupt release makes differ from the manifest it ships.
pub fn write_release(parent: &Path, version: &str, msi_files: &Files, manifest: &[u8]) -> PathBuf {
    let name = format!("simi-gcs-{version}-x64");
    let dir = parent.join(&name);
    if dir.exists() {
        fs::remove_dir_all(&dir).unwrap();
    }
    fs::create_dir_all(&dir).unwrap();
    let image = json!({
        "version": version,
        "files": msi_files
            .iter()
            .map(|(path, bytes)| (path.clone(), Value::String(hex::encode(bytes))))
            .collect::<serde_json::Map<_, _>>(),
    });
    fs::write(dir.join(format!("{name}.msi")), image.to_string()).unwrap();
    fs::write(dir.join("simi1.cab"), format!("cab of {version}")).unwrap();
    fs::write(dir.join(MANIFEST), manifest).unwrap();
    dir
}

struct MsiImage {
    version: String,
    files: Files,
}

fn read_msi(path: &Path) -> Option<MsiImage> {
    let image: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    let files = image["files"]
        .as_object()?
        .iter()
        .map(|(path, bytes)| Some((path.clone(), hex::decode(bytes.as_str()?).ok()?)))
        .collect::<Option<Files>>()?;
    Some(MsiImage {
        version: image["version"].as_str()?.to_owned(),
        files,
    })
}

/// How one start of a fake GCS process behaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Behaviour {
    /// Answers `/health/live` and the upgrade check.
    Healthy,
    /// Runs and never answers.
    Silent,
    /// Never answers and exits with `ServiceSpecific(FAILED)` this long after it started.
    FailsAfter(Duration),
}

/// What one `msiexec /i` of a version does, in place of a full install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MsiScript {
    /// Installs and starts the service, then exits with `code`. Files in `stale` keep the
    /// previous release's bytes, as a file in use until the reboot does.
    Installs { code: u32, stale: Vec<String> },
    /// The MSI rolled itself back: the previous release is still installed, untouched.
    FailsKeepingPrevious(u32),
    /// The previous release was removed and the new one failed: nothing is installed.
    FailsRemovingPrevious(u32),
    /// 1618: another installation runs.
    Busy,
}

/// What the fake GCS answers for one upgrade check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// 200 with `tests/fixtures/upgrade-check/<name>`.
    Fixture(&'static str),
    Reply(u16, String),
    /// Nothing listens.
    Refused,
}

#[derive(Debug, Clone, Copy)]
pub struct CheckCall {
    /// Upgrade checks answered before this one.
    pub n: u32,
    /// The version of the process that answers.
    pub version: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Query,
    SetStartType(StartType),
    Start,
    /// `pid` is the process the STOP reached.
    Stop {
        pid: Option<u32>,
    },
    Msiexec {
        action: MsiAction,
        msi: PathBuf,
        log: PathBuf,
        code: u32,
    },
    Extract {
        msi: PathBuf,
    },
    Get {
        request: HttpGet,
        /// The answering process and whether it said `clear`.
        answered_by: Option<u32>,
        clear: bool,
    },
    FreeBytes,
    ProtectDir(PathBuf),
    DirSddl(PathBuf),
    Sleep(Duration),
}

impl Call {
    /// A call that changes the service, the installed product or a release.
    pub fn changes_something(&self) -> bool {
        matches!(
            self,
            Call::SetStartType(_)
                | Call::Start
                | Call::Stop { .. }
                | Call::Msiexec { .. }
                | Call::Extract { .. }
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartedBy {
    Msi,
    Request,
    FailureRestart,
    Pending,
    Shell,
    Test,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Started {
    pub version: &'static str,
    pub pid: u32,
    pub by: StartedBy,
}

struct Service {
    start_type: StartType,
    image: PathBuf,
}

struct Process {
    pid: u32,
    version: &'static str,
    behaviour: Behaviour,
    exit_at: Option<Duration>,
    /// The fake GCS's hold on `var/gcs.lock`.
    _lock: File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pending {
    Start,
    Stop,
}

struct Installed {
    version: &'static str,
    files: Files,
}

type MachineHook = Box<dyn FnMut(&mut Machine) + Send>;
type CheckScript = Box<dyn FnMut(CheckCall) -> Answer + Send>;

pub struct Machine {
    root: PathBuf,
    clock: Duration,
    service: Option<Service>,
    installed: Option<Installed>,
    process: Option<Process>,
    last_exit: ExitCode,
    restart_at: Option<Duration>,
    failure_restarts: u32,
    stopping_until: Option<Duration>,
    pending: Option<(Pending, Option<Duration>)>,
    next_pid: u32,
    pub restart_delay: Duration,
    pub stop_delay: Duration,
    pub behaviours: BTreeMap<&'static str, Vec<Behaviour>>,
    /// Versions whose every start writes to the database, the secrets and the config.
    pub writes_on_start: Vec<&'static str>,
    pub install_scripts: BTreeMap<&'static str, VecDeque<MsiScript>>,
    pub checks: CheckScript,
    checks_answered: u32,
    /// The address the fake GCS listens on.
    pub listen: SocketAddr,
    pub free: u64,
    pub sddl: BTreeMap<PathBuf, String>,
    /// `protect_dir` finds a file planted inside the directory right after it.
    pub plant_on_protect: bool,
    /// Runs once, right after a STOP reached the process.
    pub on_stop: Option<MachineHook>,
    /// Runs once, right after the next service query.
    pub on_query: Option<MachineHook>,
    /// After the next process exit another program takes `var/gcs.lock`.
    pub grab_lock_on_exit: bool,
    /// That program lets the lock go when the service is next started.
    stray: Option<File>,
    pub starts: Vec<Started>,
    pub log: Vec<Call>,
    violations: Vec<String>,
    calls: u64,
}

const VERSIONS: [&str; 3] = [N, N1, N2];

fn version_str(version: &str) -> &'static str {
    VERSIONS
        .into_iter()
        .find(|known| *known == version)
        .unwrap_or_else(|| panic!("the fake knows releases {VERSIONS:?}, not {version}"))
}

fn key(path: &Path) -> PathBuf {
    path.components().collect()
}

fn try_lock(path: &Path) -> Option<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .unwrap();
    file.try_lock().ok().map(|()| file)
}

impl Machine {
    fn var(&self) -> PathBuf {
        self.root.join("var")
    }

    fn tick(&mut self) {
        self.calls += 1;
        assert!(
            self.calls < 1_000_000,
            "the flow made a million host calls without ending"
        );
    }

    fn installed_version(&self) -> Option<&'static str> {
        self.installed.as_ref().map(|installed| installed.version)
    }

    pub fn running(&self) -> Option<(&'static str, u32)> {
        self.process
            .as_ref()
            .map(|process| (process.version, process.pid))
    }

    pub fn start_type(&self) -> Option<StartType> {
        self.service.as_ref().map(|service| service.start_type)
    }

    pub fn stops(&self) -> usize {
        self.log
            .iter()
            .filter(|call| matches!(call, Call::Stop { .. }))
            .count()
    }

    pub fn starts_of(&self, version: &str) -> usize {
        self.starts
            .iter()
            .filter(|started| started.version == version)
            .count()
    }

    pub fn installs_of(&self, version: &str) -> usize {
        self.msiexec_calls(MsiAction::Install)
            .iter()
            .filter(|msi| read_msi(msi).is_some_and(|image| image.version == version))
            .count()
    }

    pub fn msiexec_calls(&self, action: MsiAction) -> Vec<PathBuf> {
        self.log
            .iter()
            .filter_map(|call| match call {
                Call::Msiexec {
                    action: done, msi, ..
                } if *done == action => Some(msi.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn msiexec_logs(&self) -> Vec<PathBuf> {
        self.log
            .iter()
            .filter_map(|call| match call {
                Call::Msiexec { log, .. } => Some(log.clone()),
                _ => None,
            })
            .collect()
    }

    /// The service's image moves elsewhere.
    pub fn move_image(&mut self, image: PathBuf) {
        self.service.as_mut().unwrap().image = image;
    }

    pub fn remove_service(&mut self) {
        self.service = None;
    }

    /// The process exits with `exit`; the SCM schedules no restart.
    pub fn halt(&mut self, exit: ExitCode) {
        self.process = None;
        self.last_exit = exit;
        self.restart_at = None;
    }

    /// The service enters a pending state that resolves `after` from now, or never.
    pub fn pend(&mut self, pending: Pending, after: Option<Duration>) {
        if pending == Pending::Start {
            self.halt(NO_ERROR);
        }
        self.pending = Some((pending, after.map(|after| self.clock + after)));
    }

    /// The desktop shell starts the service, as it does when it finds it stopped.
    pub fn shell_start(&mut self) {
        let auto = self.start_type() != Some(StartType::Disabled);
        if self.process.is_none() && auto {
            self.spawn(StartedBy::Shell);
        }
    }

    fn spawn(&mut self, by: StartedBy) {
        let Some(version) = self.installed_version() else {
            self.violations
                .push("a start with nothing installed".into());
            return;
        };
        self.restart_at = None;
        let Some(lock) = try_lock(&self.var().join("gcs.lock")) else {
            self.last_exit = FAILED;
            return;
        };
        let index = self.starts_of(version);
        let behaviour = self
            .behaviours
            .get(version)
            .and_then(|list| list.get(index).or(list.last()).copied())
            .unwrap_or(Behaviour::Healthy);
        self.next_pid += 1;
        let pid = self.next_pid;
        self.starts.push(Started { version, pid, by });
        if self.writes_on_start.contains(&version) {
            self.write_as(version);
        }
        self.process = Some(Process {
            pid,
            version,
            behaviour,
            exit_at: match behaviour {
                Behaviour::FailsAfter(after) => Some(self.clock + after),
                Behaviour::Healthy | Behaviour::Silent => None,
            },
            _lock: lock,
        });
    }

    /// What a newer GCS does to the data before anyone notices it is broken.
    fn write_as(&self, version: &str) {
        let var = self.var();
        let db = Connection::open(var.join("gcs.db")).unwrap();
        db.execute(
            "INSERT INTO missions (name) VALUES (?1)",
            [format!("from {version}")],
        )
        .unwrap();
        drop(db);
        fs::write(var.join("gcs.db-wal"), format!("wal left by {version}")).unwrap();
        fs::write(
            var.join("gcs-secrets.json"),
            format!("{{\"written_by\":\"{version}\"}}"),
        )
        .unwrap();
        let config = var.join("gcs-config.json");
        if let Ok(text) = fs::read_to_string(&config) {
            let value: Value = serde_json::from_str(&text).unwrap();
            fs::write(&config, serde_json::to_string_pretty(&value).unwrap()).unwrap();
        }
    }

    fn exit(&mut self, exit: ExitCode) {
        self.process = None;
        self.last_exit = exit;
        if self.grab_lock_on_exit {
            self.grab_lock_on_exit = false;
            self.stray = try_lock(&self.var().join("gcs.lock"));
            assert!(self.stray.is_some(), "the stray program got the lock");
        }
        if exit != NO_ERROR && self.failure_restarts < 3 {
            self.restart_at = Some(self.clock + self.restart_delay);
        }
    }

    /// Moves the clock to `to`, running every exit, restart and pending change on the way.
    fn advance(&mut self, to: Duration) {
        loop {
            let exit_at = self.process.as_ref().and_then(|process| process.exit_at);
            let next = [
                exit_at,
                self.stopping_until,
                self.restart_at,
                self.pending.and_then(|(_, until)| until),
            ]
            .into_iter()
            .flatten()
            .filter(|at| *at <= to)
            .min();
            let Some(at) = next else { break };
            self.clock = self.clock.max(at);
            if exit_at == Some(at) {
                self.exit(FAILED);
            } else if self.stopping_until == Some(at) {
                self.stopping_until = None;
                self.exit(NO_ERROR);
            } else if self.restart_at == Some(at) {
                self.restart_at = None;
                let enabled = self
                    .service
                    .as_ref()
                    .is_some_and(|service| service.start_type != StartType::Disabled);
                if enabled && self.process.is_none() {
                    self.failure_restarts += 1;
                    self.spawn(StartedBy::FailureRestart);
                }
            } else if let Some((pending, _)) = self.pending.take() {
                match pending {
                    Pending::Start => self.spawn(StartedBy::Pending),
                    Pending::Stop => self.exit(NO_ERROR),
                }
            }
        }
        self.clock = to;
        assert!(
            self.clock < Duration::from_secs(48 * 3600),
            "the flow waited 48 h of fake time"
        );
    }

    fn state(&self) -> ServiceState {
        match (self.pending, self.stopping_until, &self.process) {
            (Some((Pending::Start, _)), _, _) => ServiceState::StartPending,
            (Some((Pending::Stop, _)), _, _) | (None, Some(_), _) => ServiceState::StopPending,
            (None, None, Some(process)) => ServiceState::Running { pid: process.pid },
            (None, None, None) => ServiceState::Stopped {
                exit: self.last_exit,
            },
        }
    }

    fn lock_held(&self) -> bool {
        try_lock(&self.var().join("gcs.lock")).is_none()
    }

    fn remove_installed(&mut self) {
        if let Some(installed) = self.installed.take() {
            for path in installed.files.keys() {
                let _ = fs::remove_file(self.root.join(path));
            }
        }
        self.service = None;
    }

    fn lay_down(&mut self, version: &'static str, files: &Files, stale: &[String]) {
        let previous = self.installed.take().map(|installed| installed.files);
        for path in previous.iter().flat_map(|files| files.keys()) {
            if !stale.contains(path) {
                let _ = fs::remove_file(self.root.join(path));
            }
        }
        let mut on_disk = files.clone();
        for (path, bytes) in files {
            let kept = previous
                .as_ref()
                .and_then(|previous| previous.get(path))
                .filter(|_| stale.contains(path));
            let bytes = kept.unwrap_or(bytes);
            on_disk.insert(path.clone(), bytes.clone());
            let target = self.root.join(path);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(target, bytes).unwrap();
        }
        self.installed = Some(Installed {
            version,
            files: on_disk,
        });
    }

    /// Installs `version` straight onto the disk and starts it, as a plain MSI install did.
    fn install_directly(&mut self, version: &'static str) {
        self.lay_down(version, &payload(version), &[]);
        self.service = Some(Service {
            start_type: StartType::Auto,
            image: self.root.join("simi-gcs.exe"),
        });
        self.spawn(StartedBy::Test);
    }

    fn install(&mut self, msi: &Path) -> u32 {
        let Some(image) = read_msi(msi) else {
            return 1620;
        };
        let version = version_str(&image.version);
        if self.process.is_some() || self.stopping_until.is_some() {
            self.violations
                .push(format!("msiexec /i {} while the GCS runs", msi.display()));
            return 1603;
        }
        if self.installed.is_some() && self.lock_held() {
            return 1603;
        }
        let script = self
            .install_scripts
            .get_mut(version)
            .and_then(VecDeque::pop_front)
            .unwrap_or(MsiScript::Installs {
                code: 0,
                stale: vec![],
            });
        match script {
            MsiScript::Installs { code, stale } => {
                self.lay_down(version, &image.files, &stale);
                self.service = Some(Service {
                    start_type: StartType::Auto,
                    image: self.root.join("simi-gcs.exe"),
                });
                self.last_exit = NO_ERROR;
                self.failure_restarts = 0;
                self.spawn(StartedBy::Msi);
                code
            }
            MsiScript::FailsKeepingPrevious(code) => code,
            MsiScript::FailsRemovingPrevious(code) => {
                self.remove_installed();
                code
            }
            MsiScript::Busy => 1618,
        }
    }

    fn uninstall(&mut self, msi: &Path) -> u32 {
        let Some(image) = read_msi(msi) else {
            return 1620;
        };
        if self.installed_version() != Some(version_str(&image.version)) {
            return 1605;
        }
        if self.process.is_some() || self.stopping_until.is_some() {
            self.violations
                .push(format!("msiexec /x {} while the GCS runs", msi.display()));
            return 1603;
        }
        if self.lock_held() {
            return 1603;
        }
        self.remove_installed();
        0
    }

    fn answer(&mut self, request: &HttpGet) -> (Result<HttpReply, HostError>, Option<u32>, bool) {
        let refused = || HostError {
            detail: "connection refused".into(),
        };
        let steady = self.pending.is_none() && self.stopping_until.is_none();
        let listening = self.process.as_ref().filter(|process| {
            steady && process.behaviour == Behaviour::Healthy && self.accepts(request.addr)
        });
        let Some(process) = listening else {
            return (Err(refused()), None, false);
        };
        let (pid, version) = (process.pid, process.version);
        let reply = |status: u16, body: &str| HttpReply {
            status,
            body: body.as_bytes().to_vec(),
        };
        match request.path.as_str() {
            LIVE_PATH => (
                Ok(reply(200, &json!({ "version": version }).to_string())),
                Some(pid),
                false,
            ),
            CHECK_PATH => {
                let call = CheckCall {
                    n: self.checks_answered,
                    version,
                };
                self.checks_answered += 1;
                match (self.checks)(call) {
                    Answer::Fixture(name) => {
                        let body = fixture(name);
                        let clear = name == "clear.json";
                        (Ok(reply(200, &body)), Some(pid), clear)
                    }
                    Answer::Reply(status, body) => (Ok(reply(status, &body)), Some(pid), false),
                    Answer::Refused => (Err(refused()), None, false),
                }
            }
            _ => (
                Ok(reply(
                    404,
                    r#"{"code":"not_found","status":404,"params":{}}"#,
                )),
                Some(pid),
                false,
            ),
        }
    }

    fn accepts(&self, addr: SocketAddr) -> bool {
        if addr.port() != self.listen.port() {
            return false;
        }
        let bound = self.listen.ip();
        match bound {
            ip if ip.is_unspecified() && ip.is_ipv4() => addr.is_ipv4(),
            ip if ip.is_unspecified() => true,
            ip => ip == addr.ip(),
        }
    }

    /// Invariant I1 over the whole log, and nothing the fake refused as unsafe.
    pub fn assert_invariants(&self) {
        assert!(self.violations.is_empty(), "{:?}", self.violations);
        for (at, call) in self.log.iter().enumerate() {
            let Call::Stop { pid } = call else { continue };
            let since_check = self.log[..at].iter().rev().take_while(|earlier| {
                !matches!(earlier, Call::Get { request, .. } if request.path == CHECK_PATH)
            });
            let changed = since_check
                .filter(|earlier| matches!(earlier, Call::Start | Call::Msiexec { .. }))
                .count();
            let check = self.log[..at]
                .iter()
                .rev()
                .find_map(|earlier| match earlier {
                    Call::Get {
                        request,
                        answered_by,
                        clear,
                    } if request.path == CHECK_PATH => Some((*answered_by, *clear)),
                    _ => None,
                });
            assert_eq!(
                check,
                Some((*pid, true)),
                "STOP #{at} went to {pid:?}, which had not just answered clear: {:#?}",
                self.log
            );
            assert_eq!(
                changed, 0,
                "a start or msiexec between the check and STOP #{at}"
            );
        }
    }
}

/// A cheap handle on one machine. The flow gets one; a test keeps another to look and steer.
#[derive(Clone)]
pub struct FakeHost(Arc<Mutex<Machine>>);

impl FakeHost {
    pub fn machine(&self) -> MutexGuard<'_, Machine> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Host for FakeHost {
    fn service(&mut self) -> Result<Option<ServiceInfo>, HostError> {
        let mut m = self.machine();
        m.tick();
        m.log.push(Call::Query);
        let info = m.service.as_ref().map(|service| ServiceInfo {
            state: m.state(),
            start_type: service.start_type,
            image: service.image.clone(),
        });
        if let Some(mut hook) = m.on_query.take() {
            hook(&mut m);
        }
        Ok(info)
    }

    fn set_start_type(&mut self, start_type: StartType) -> Result<(), HostError> {
        let mut m = self.machine();
        m.tick();
        m.log.push(Call::SetStartType(start_type));
        match m.service.as_mut() {
            Some(service) => {
                service.start_type = start_type;
                Ok(())
            }
            None => Err(HostError {
                detail: "ERROR_SERVICE_DOES_NOT_EXIST".into(),
            }),
        }
    }

    fn start(&mut self) -> Result<(), HostError> {
        let mut m = self.machine();
        m.tick();
        m.log.push(Call::Start);
        m.stray = None;
        let fail = |detail: &str| {
            Err(HostError {
                detail: detail.into(),
            })
        };
        match m.service.as_ref().map(|service| service.start_type) {
            None => return fail("ERROR_SERVICE_DOES_NOT_EXIST"),
            Some(StartType::Disabled) => return fail("ERROR_SERVICE_DISABLED"),
            Some(_) => {}
        }
        if m.process.is_some() || m.pending.is_some() || m.stopping_until.is_some() {
            return fail("ERROR_SERVICE_ALREADY_RUNNING");
        }
        m.spawn(StartedBy::Request);
        Ok(())
    }

    fn stop(&mut self) -> Result<(), HostError> {
        let mut m = self.machine();
        m.tick();
        let pid = m.process.as_ref().map(|process| process.pid);
        m.log.push(Call::Stop { pid });
        if pid.is_none() || m.stopping_until.is_some() {
            return Err(HostError {
                detail: "ERROR_SERVICE_NOT_ACTIVE".into(),
            });
        }
        let until = m.clock + m.stop_delay;
        m.stopping_until = Some(until);
        if let Some(mut hook) = m.on_stop.take() {
            hook(&mut m);
        }
        Ok(())
    }

    fn msiexec(&mut self, action: MsiAction, msi: &Path, log: &Path) -> Result<u32, HostError> {
        let mut m = self.machine();
        m.tick();
        if let Some(parent) = log.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(log, format!("{action:?} {}", msi.display())).unwrap();
        let code = match action {
            MsiAction::Install => m.install(msi),
            MsiAction::Uninstall => m.uninstall(msi),
        };
        m.log.push(Call::Msiexec {
            action,
            msi: msi.to_owned(),
            log: log.to_owned(),
            code,
        });
        Ok(code)
    }

    fn extract(&mut self, msi: &Path, into: &Path) -> Result<(), HostError> {
        let mut m = self.machine();
        m.tick();
        m.log.push(Call::Extract {
            msi: msi.to_owned(),
        });
        let image = read_msi(msi).ok_or_else(|| HostError {
            detail: format!("{} is not a package", msi.display()),
        })?;
        for (path, bytes) in image.files {
            let target = into.join(path);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(target, bytes).unwrap();
        }
        Ok(())
    }

    fn get(&mut self, request: &HttpGet) -> Result<HttpReply, HostError> {
        let mut m = self.machine();
        m.tick();
        let (reply, answered_by, clear) = m.answer(request);
        m.log.push(Call::Get {
            request: request.clone(),
            answered_by,
            clear,
        });
        reply
    }

    fn free_bytes(&mut self, _: &Path) -> Result<u64, HostError> {
        let mut m = self.machine();
        m.tick();
        m.log.push(Call::FreeBytes);
        Ok(m.free)
    }

    fn elevated(&mut self) -> bool {
        true
    }

    fn protect_dir(&mut self, dir: &Path) -> Result<(), HostError> {
        let mut m = self.machine();
        m.tick();
        m.log.push(Call::ProtectDir(dir.to_owned()));
        if !dir.is_dir() {
            return Err(HostError {
                detail: format!("{} is not a directory", dir.display()),
            });
        }
        m.sddl.insert(key(dir), PROTECTED.to_owned());
        if m.plant_on_protect {
            m.plant_on_protect = false;
            fs::write(dir.join("planted.json"), "{}").unwrap();
        }
        Ok(())
    }

    fn dir_sddl(&mut self, dir: &Path) -> Result<String, HostError> {
        let mut m = self.machine();
        m.tick();
        m.log.push(Call::DirSddl(dir.to_owned()));
        if !dir.is_dir() {
            return Err(HostError {
                detail: format!("{} is not a directory", dir.display()),
            });
        }
        Ok(m.sddl
            .get(&key(dir))
            .cloned()
            .unwrap_or_else(inherited_sddl))
    }

    fn now(&mut self) -> Duration {
        let mut m = self.machine();
        m.tick();
        m.clock
    }

    fn sleep(&mut self, duration: Duration) {
        let mut m = self.machine();
        m.tick();
        m.log.push(Call::Sleep(duration));
        let to = m.clock + duration;
        m.advance(to);
    }
}

pub fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/upgrade-check")
        .join(name);
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

pub fn fixture_json(name: &str) -> Value {
    serde_json::from_str(&fixture(name)).unwrap()
}

/// The panic payload of a dropped process.
pub struct Crash;

pub const SECRETS: &str = r#"{"vworld_key":"k"}"#;
pub const CONFIG: &str = r#"{"listen":"127.0.0.1","http_port":8000}"#;

/// A GCS PC with release N installed and running, an operator database, and releases N and
/// N+1 on a USB stick.
pub struct World {
    pub host: FakeHost,
    pub root: PathBuf,
    pub usb: PathBuf,
    _dir: TempDir,
}

impl World {
    pub fn new() -> World {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("gcs");
        let usb = dir.path().join("usb");
        let var = root.join("var");
        fs::create_dir_all(&var).unwrap();
        fs::create_dir_all(&usb).unwrap();
        let db = Connection::open(var.join("gcs.db")).unwrap();
        db.pragma_update(None, "journal_mode", "WAL").unwrap();
        db.execute_batch(
            "CREATE TABLE missions (name TEXT NOT NULL) STRICT;
             INSERT INTO missions (name) VALUES ('patrol');",
        )
        .unwrap();
        drop(db);
        fs::write(var.join("gcs-secrets.json"), SECRETS).unwrap();
        fs::write(var.join("gcs-config.json"), CONFIG).unwrap();
        let mut machine = Machine {
            root: root.clone(),
            clock: Duration::ZERO,
            service: None,
            installed: None,
            process: None,
            last_exit: NO_ERROR,
            restart_at: None,
            failure_restarts: 0,
            stopping_until: None,
            pending: None,
            next_pid: 4000,
            restart_delay: Duration::from_secs(5),
            stop_delay: Duration::from_secs(2),
            behaviours: BTreeMap::new(),
            writes_on_start: Vec::new(),
            install_scripts: BTreeMap::new(),
            checks: Box::new(|_| Answer::Fixture("clear.json")),
            checks_answered: 0,
            listen: "127.0.0.1:8000".parse().unwrap(),
            free: 1 << 40,
            sddl: BTreeMap::new(),
            plant_on_protect: false,
            on_stop: None,
            on_query: None,
            grab_lock_on_exit: false,
            stray: None,
            starts: Vec::new(),
            log: Vec::new(),
            violations: Vec::new(),
            calls: 0,
        };
        machine.install_directly(N);
        let world = World {
            host: FakeHost(Arc::new(Mutex::new(machine))),
            root,
            usb,
            _dir: dir,
        };
        world.release(N);
        world.release(N1);
        world
    }

    pub fn m(&self) -> MutexGuard<'_, Machine> {
        self.host.machine()
    }

    pub fn var(&self) -> PathBuf {
        self.root.join("var")
    }

    pub fn upgrade_dir(&self) -> PathBuf {
        self.var().join("upgrade")
    }

    pub fn releases_dir(&self) -> PathBuf {
        self.upgrade_dir().join("releases")
    }

    /// The release folder of `version` on the USB stick, written as built.
    pub fn release(&self, version: &str) -> PathBuf {
        let files = payload(version);
        write_release(&self.usb, version, &files, &files[MANIFEST])
    }

    pub fn upgrade_to(&self, version: &str, previous: Option<&str>) -> Command {
        Command::Upgrade {
            release: self.usb.join(format!("simi-gcs-{version}-x64")),
            previous: previous.map(|previous| self.usb.join(format!("simi-gcs-{previous}-x64"))),
        }
    }

    /// `upgrade --release <N+1> --previous <N>`.
    pub fn upgrade_command(&self) -> Command {
        self.upgrade_to(N1, Some(N))
    }

    pub fn run_hooked(&self, command: &Command, hook: &mut dyn FnMut(Step)) -> Outcome {
        let mut host = self.host.clone();
        simi_upgrader::run(&mut host, &self.root, command, hook)
    }

    pub fn run(&self, command: &Command) -> Outcome {
        self.run_hooked(command, &mut |_| {})
    }

    pub fn upgrade(&self) -> Outcome {
        self.run(&self.upgrade_command())
    }

    pub fn last(&self) -> Value {
        let path = self.upgrade_dir().join("last.json");
        let bytes = fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        serde_json::from_slice(&bytes).unwrap()
    }

    pub fn journal_bytes(&self) -> Option<Vec<u8>> {
        fs::read(self.upgrade_dir().join("journal.json")).ok()
    }

    pub fn journal(&self) -> Option<Value> {
        self.journal_bytes()
            .map(|bytes| serde_json::from_slice(&bytes).unwrap())
    }

    /// `var/upgrade/<upgrade_id>/`, from `last.json`.
    pub fn last_upgrade_dir(&self) -> PathBuf {
        let last = self.last();
        let id = last["upgrade_id"]
            .as_str()
            .expect("last.json names the upgrade");
        self.upgrade_dir().join(id)
    }

    /// Checks the run's outcome, its exit code and `last.json`.
    pub fn assert_outcome(&self, outcome: &Outcome, kind: OutcomeKind, code: Option<&str>) {
        assert_returned(outcome, kind, code);
        let last = self.last();
        assert_eq!(last["outcome"], json!(outcome.outcome), "last.json {last}");
        assert_eq!(last["code"], json!(outcome.code), "last.json {last}");
        assert_eq!(last["params"], outcome.params, "last.json {last}");
        assert_eq!(
            last["stops_sent"],
            json!(outcome.stops_sent),
            "last.json {last}"
        );
        assert_eq!(
            last["reboot_required"],
            json!(outcome.reboot_required),
            "last.json {last}"
        );
    }

    /// Exactly `files` is installed under the root.
    pub fn assert_tree(&self, files: &Files) {
        for (path, bytes) in files {
            let on_disk = fs::read(self.root.join(path))
                .unwrap_or_else(|error| panic!("{path} is installed: {error}"));
            assert!(
                on_disk == *bytes,
                "{path} is {:?}",
                String::from_utf8_lossy(&on_disk)
            );
        }
    }

    /// The installed release answers: its process runs and says it is live.
    pub fn assert_runs(&self, version: &str) {
        let mut host = self.host.clone();
        let m = self.m();
        let (running, _) = m.running().expect("the GCS runs");
        assert_eq!(running, version);
        assert_eq!(m.start_type(), Some(StartType::Auto));
        drop(m);
        let live = host.get(&HttpGet {
            addr: "127.0.0.1:8000".parse().unwrap(),
            host: "127.0.0.1".into(),
            path: LIVE_PATH.into(),
        });
        assert_eq!(live.map(|reply| reply.status), Ok(200), "{version} answers");
    }

    /// Every file under `var/` but `upgrade/` and the lock files, by bytes.
    pub fn var_snapshot(&self) -> Files {
        let mut files = Files::new();
        let mut stack = vec![self.var()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                let relative = path
                    .strip_prefix(self.var())
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                if relative == "upgrade" || relative == "gcs.lock" || relative == "gcs.pid" {
                    continue;
                }
                if path.is_dir() {
                    stack.push(path);
                } else {
                    files.insert(relative, fs::read(&path).unwrap());
                }
            }
        }
        files
    }

    /// The mission names in `db`, read without touching its WAL or its bytes.
    pub fn rows(db: &Path) -> Vec<String> {
        let mut uri = String::from("file:");
        for c in db.to_string_lossy().replace('\\', "/").chars() {
            match c {
                ' ' => uri.push_str("%20"),
                '%' => uri.push_str("%25"),
                '?' => uri.push_str("%3f"),
                '#' => uri.push_str("%23"),
                c => uri.push(c),
            }
        }
        uri.push_str("?immutable=1");
        let conn = Connection::open_with_flags(
            &uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )
        .unwrap();
        let mut statement = conn
            .prepare("SELECT name FROM missions ORDER BY rowid")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    pub fn db_rows(&self) -> Vec<String> {
        World::rows(&self.var().join("gcs.db"))
    }

    /// The directories directly under `var/upgrade/releases/`.
    pub fn kept_releases(&self) -> Vec<String> {
        let Ok(entries) = fs::read_dir(self.releases_dir()) else {
            return vec![];
        };
        let mut names: Vec<String> = entries
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// Any `var/upgrade/<id>/copy/` left.
    pub fn copies(&self) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(self.upgrade_dir()) else {
            return vec![];
        };
        entries
            .map(|entry| entry.unwrap().path().join("copy"))
            .filter(|copy| copy.is_dir())
            .collect()
    }

    /// The state rollback must reach: release N runs over the copy of the database, with the
    /// newer release's writes kept aside in `failed/`.
    pub fn assert_back_on_n(&self, outcome: &Outcome) {
        self.assert_outcome(outcome, OutcomeKind::RolledBack, None);
        assert!(
            outcome.params["reason"]
                .as_str()
                .is_some_and(|reason| !reason.is_empty()),
            "rolled_back names its reason: {outcome:?}"
        );
        let upgrade = self.last_upgrade_dir();
        let var = self.var();
        let restored = fs::read(var.join("gcs.db")).unwrap();
        let copy = fs::read(upgrade.join("copy/gcs.db")).unwrap();
        assert!(restored == copy, "var/gcs.db is the copy, byte for byte");
        assert!(
            !var.join("gcs.db-wal").exists(),
            "no newer WAL beside the copy"
        );
        assert!(
            !var.join("gcs.db-shm").exists(),
            "no newer shared memory beside the copy"
        );
        assert_eq!(self.db_rows(), ["patrol"]);
        assert_eq!(
            fs::read_to_string(var.join("gcs-secrets.json")).unwrap(),
            SECRETS
        );
        assert_eq!(
            fs::read_to_string(var.join("gcs-config.json")).unwrap(),
            CONFIG
        );
        self.assert_tree(&payload(N));
        self.assert_runs(N);
        let m = self.m();
        assert_eq!(outcome.stops_sent as usize, m.stops());
        let releases = self.releases_dir();
        for msi in m
            .msiexec_calls(MsiAction::Install)
            .iter()
            .chain(&m.msiexec_calls(MsiAction::Uninstall))
        {
            assert!(
                msi.starts_with(&releases),
                "{} is a proven copy",
                msi.display()
            );
        }
        m.assert_invariants();
    }
}

/// Checks the returned outcome and its exit code only.
pub fn assert_returned(outcome: &Outcome, kind: OutcomeKind, code: Option<&str>) {
    assert_eq!(outcome.outcome, kind, "{outcome:?}");
    if let Some(code) = code {
        assert_eq!(outcome.code, code, "{outcome:?}");
    }
    let exit = match kind {
        OutcomeKind::Upgraded => 0,
        OutcomeKind::Refused | OutcomeKind::Aborted => 3,
        OutcomeKind::RolledBack => 4,
        OutcomeKind::Stuck => 5,
    };
    assert_eq!(outcome.exit_code(), exit, "{outcome:?}");
    assert!(outcome.params.is_object(), "{outcome:?}");
}
