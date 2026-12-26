//! The upgrade: guard, prove, stop, copy, install, verify, and the rollback that converges from
//! any step.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::data::{self, CopyError};
use crate::host::{
    ExitCode, Host, HostError, HttpGet, MsiAction, ServiceInfo, ServiceState, StartType,
};
use crate::journal::{self, Found, Guard, Journal, Phase, RollbackStep, Version};
use crate::release::{self, MANIFEST, Manifest};
use crate::sddl;
use crate::wire::{self, Blocker, Verdict};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// `simi-upgrader upgrade --release <dir> [--previous <dir>]`.
    Upgrade {
        release: PathBuf,
        previous: Option<PathBuf>,
    },
    /// `simi-upgrader resume`: finishes the journal's upgrade.
    Resume,
}

/// A point where the flow calls its hook. `n` counts the hook calls within `phase` from 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Step {
    pub phase: Phase,
    pub n: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeKind {
    Upgraded,
    /// Nothing was changed.
    Refused,
    /// Changed, then put back as found; the version did not change.
    Aborted,
    RolledBack,
    Stuck,
}

/// The end of one run, as `var/upgrade/last.json` records it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Outcome {
    pub outcome: OutcomeKind,
    pub code: String,
    /// An object.
    pub params: Value,
    pub reboot_required: bool,
    /// STOP requests sent during the whole upgrade, across resumes.
    pub stops_sent: u32,
}

impl Outcome {
    /// 0 upgraded, 3 refused or aborted, 4 rolled back, 5 stuck.
    pub fn exit_code(&self) -> u8 {
        match self.outcome {
            OutcomeKind::Upgraded => 0,
            OutcomeKind::Refused | OutcomeKind::Aborted => 3,
            OutcomeKind::RolledBack => 4,
            OutcomeKind::Stuck => 5,
        }
    }
}

fn ended(outcome: OutcomeKind, code: &str, params: Value) -> Outcome {
    Outcome {
        outcome,
        code: code.to_owned(),
        params,
        reboot_required: false,
        stops_sent: 0,
    }
}

fn refused(code: &str, params: Value) -> Outcome {
    ended(OutcomeKind::Refused, code, params)
}

const POLL: Duration = Duration::from_secs(1);
/// The server's links settle 15 s after start.
const SETTLE_RETRY: Duration = Duration::from_secs(120);
const PENDING_WAIT: Duration = Duration::from_secs(600);
const STOP_WAIT: Duration = Duration::from_secs(600);
/// Large migrations run before the listener binds.
const ANSWER_WAIT: Duration = Duration::from_secs(1800);
const EXIT_WAIT: Duration = Duration::from_secs(600);
const OLDER_WAIT: Duration = Duration::from_secs(600);
const SPACE_MARGIN: u64 = 2 << 30;

const CHECK_PATH: &str = "/api/platform/v1/upgrade-check";
const LIVE_PATH: &str = "/api/platform/v1/health/live";
const LOOPBACK_HOST: &str = "127.0.0.1";
const NO_ERROR: ExitCode = ExitCode::Win32(0);
/// Installed files the desktop session keeps open, so an MSI may replace them only at reboot.
const SESSION_FILES: &[&str] = &["simi-gcs-shell.exe"];
const ID_PREFIX: &str = "upgrade-";

/// Runs `command` against the GCS installed at `root`. `hook` is called at each [`Step`].
pub fn run(
    host: &mut dyn Host,
    root: &Path,
    command: &Command,
    hook: &mut dyn FnMut(Step),
) -> Outcome {
    let var = root.join("var");
    let mut flow = Flow {
        host,
        hook,
        root: root.to_path_buf(),
        dir: var.join("upgrade"),
        var,
        upgrade_id: None,
        hooks: BTreeMap::new(),
    };
    flow.run(command)
}

/// What the upgrade check said.
enum Asked {
    Clear,
    Blocked {
        blockers: Vec<Blocker>,
        links_settling: bool,
    },
    Unreachable(String),
}

/// How a wait for `/health/live` ended.
enum Answer {
    Live,
    /// The process went away or was replaced: why.
    Gone(&'static str),
    Silent,
}

/// Where the older release comes from.
enum Previous {
    Kept,
    From(PathBuf),
}

struct Flow<'a> {
    host: &'a mut dyn Host,
    hook: &'a mut dyn FnMut(Step),
    root: PathBuf,
    var: PathBuf,
    /// `var/upgrade/`.
    dir: PathBuf,
    upgrade_id: Option<String>,
    hooks: BTreeMap<Phase, u32>,
}

/// Returns the outcome from the enclosing function when `$result` is `Err`.
macro_rules! or_end {
    ($result:expr) => {
        match $result {
            Ok(value) => value,
            Err(outcome) => return outcome,
        }
    };
}

impl Flow<'_> {
    /// `last.json` records the outcome of a run that held the upgrader lock and found the
    /// journal readable and its own.
    fn run(&mut self, command: &Command) -> Outcome {
        if !self.host.elevated() {
            return refused("not_elevated", json!({}));
        }
        if !self.var.is_dir() {
            return refused("gcs_not_installed", json!({}));
        }
        if let Err(detail) = self.secure_dir() {
            return refused("upgrade_dir_unsafe", json!({ "detail": detail }));
        }
        let _lock = match self.lock() {
            Ok(lock) => lock,
            Err(outcome) => return outcome,
        };
        let (outcome, record) = self.decide(command);
        if record {
            self.record(&outcome);
        }
        outcome
    }

    fn decide(&mut self, command: &Command) -> (Outcome, bool) {
        match journal::read(&self.dir) {
            Err(error) => (
                ended(
                    OutcomeKind::Stuck,
                    "journal_unreadable",
                    json!({ "error": error }),
                ),
                false,
            ),
            Ok(Some(journal)) => match command {
                Command::Upgrade { .. } => (
                    refused(
                        "upgrade_unfinished",
                        json!({ "upgrade_id": journal.upgrade_id }),
                    ),
                    false,
                ),
                Command::Resume => {
                    self.upgrade_id = Some(journal.upgrade_id.clone());
                    (self.resume(journal), true)
                }
            },
            Ok(None) => match command {
                Command::Upgrade { release, previous } => {
                    (self.upgrade(release, previous.as_deref()), true)
                }
                Command::Resume => (refused("nothing_to_resume", json!({})), true),
            },
        }
    }

    /// Creates `var/upgrade/` protected, or checks the one there is still private (I5).
    fn secure_dir(&mut self) -> Result<(), String> {
        match fs::create_dir(&self.dir) {
            Ok(()) => {
                self.host
                    .protect_dir(&self.dir)
                    .map_err(|error| error.detail)?;
                let entries = fs::read_dir(&self.dir)
                    .map_err(|error| error.to_string())?
                    .count();
                if entries != 0 {
                    return Err("an entry appeared while it was protected".into());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.to_string()),
        }
        let metadata = fs::symlink_metadata(&self.dir).map_err(|error| error.to_string())?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err("not a plain directory".into());
        }
        let sddl = self
            .host
            .dir_sddl(&self.dir)
            .map_err(|error| error.detail)?;
        if sddl::is_private(&sddl) {
            Ok(())
        } else {
            Err(sddl)
        }
    }

    fn lock(&mut self) -> Result<File, Outcome> {
        let failed =
            |error: io::Error| refused("host_failed", json!({ "detail": error.to_string() }));
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join("upgrader.lock"))
            .map_err(failed)?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(TryLockError::WouldBlock) => Err(refused("upgrade_in_progress", json!({}))),
            Err(TryLockError::Error(error)) => Err(failed(error)),
        }
    }

    fn record(&mut self, outcome: &Outcome) {
        let at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis());
        let last = json!({
            "upgrade_id": self.upgrade_id,
            "outcome": outcome.outcome,
            "code": outcome.code,
            "params": outcome.params,
            "reboot_required": outcome.reboot_required,
            "stops_sent": outcome.stops_sent,
            "at_ms": at_ms,
        });
        let bytes = serde_json::to_vec_pretty(&last).unwrap_or_default();
        if let Err(error) = journal::write_atomic(&self.dir.join("last.json"), &bytes) {
            eprintln!("last.json not written: {error}");
        }
    }

    fn hook(&mut self, phase: Phase) {
        let n = self.hooks.entry(phase).or_insert(0);
        let step = Step { phase, n: *n };
        *n += 1;
        (self.hook)(step);
    }

    fn now(&mut self) -> Duration {
        self.host.now()
    }

    fn new_upgrade_id(&self) -> String {
        let mut ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis());
        loop {
            let id = format!("{ID_PREFIX}{ms}");
            if !self.dir.join(&id).exists() {
                return id;
            }
            ms += 1;
        }
    }

    fn id_dir(&self, journal: &Journal) -> PathBuf {
        self.dir.join(&journal.upgrade_id)
    }

    fn release_dir(&self, version: &str) -> PathBuf {
        self.dir.join("releases").join(version)
    }

    fn manifest_of(&self, version: &str) -> Result<Manifest, String> {
        Manifest::read(&self.release_dir(version).join(MANIFEST))
    }

    fn save(&mut self, journal: &Journal) -> Result<(), Outcome> {
        journal::write(&self.dir, journal).map_err(|error| {
            ended(
                OutcomeKind::Stuck,
                "stuck",
                json!({ "step": "journal", "error": error.to_string() }),
            )
        })
    }

    /// Ends the upgrade the journal describes. Only `stuck` keeps the journal.
    fn finish(
        &mut self,
        journal: &Journal,
        kind: OutcomeKind,
        code: &str,
        params: Value,
    ) -> Outcome {
        let outcome = Outcome {
            outcome: kind,
            code: code.to_owned(),
            params,
            reboot_required: journal.reboot_required,
            stops_sent: journal.stops_sent,
        };
        if kind != OutcomeKind::Stuck
            && let Err(error) = journal::remove(&self.dir)
        {
            eprintln!("journal.json not removed: {error}");
        }
        outcome
    }

    fn stuck(&mut self, journal: &Journal, params: Value) -> Outcome {
        self.finish(journal, OutcomeKind::Stuck, "stuck", params)
    }

    // ---- the service and the GCS's answers

    /// The service once it is not pending.
    fn steady(&mut self) -> Result<ServiceInfo, Outcome> {
        let start = self.now();
        loop {
            let info = self
                .host
                .service()
                .map_err(|error| refused("host_failed", json!({ "detail": error.detail })))?
                .ok_or_else(|| refused("gcs_not_installed", json!({})))?;
            match info.state {
                ServiceState::StartPending | ServiceState::StopPending => {
                    if self.now().saturating_sub(start) >= PENDING_WAIT {
                        return Err(refused("gcs_state_unsettled", json!({})));
                    }
                    self.host.sleep(POLL);
                }
                ServiceState::Stopped { .. } | ServiceState::Running { .. } => return Ok(info),
            }
        }
    }

    /// The GCS's listener per `var/gcs-config.json`, on loopback when it binds every address.
    fn dial(&self) -> Result<SocketAddr, String> {
        let path = self.var.join("gcs-config.json");
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => b"{}".to_vec(),
            Err(error) => return Err(error.to_string()),
        };
        let value: Value = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        let object = value.as_object().ok_or("not an object")?;
        let listen = match object.get("listen") {
            None => IpAddr::V4(Ipv4Addr::LOCALHOST),
            Some(listen) => listen
                .as_str()
                .and_then(|text| text.parse().ok())
                .ok_or("listen is not an address")?,
        };
        let port = match object.get("http_port") {
            None => 8000,
            Some(port) => port
                .as_u64()
                .and_then(|port| u16::try_from(port).ok())
                .ok_or("http_port is not a port")?,
        };
        let ip = match listen {
            IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
            ip => ip,
        };
        Ok(SocketAddr::new(ip, port))
    }

    fn get(&mut self, path: &str) -> Result<crate::host::HttpReply, HostError> {
        let addr = self.dial().map_err(|detail| HostError { detail })?;
        self.host.get(&HttpGet {
            addr,
            host: LOOPBACK_HOST.to_owned(),
            path: path.to_owned(),
        })
    }

    /// One upgrade check, retried while the links settle or nothing answers.
    fn ask(&mut self) -> Asked {
        let start = self.now();
        loop {
            let retry = self.now().saturating_sub(start) < SETTLE_RETRY;
            match self.ask_once() {
                Asked::Blocked {
                    blockers,
                    links_settling: true,
                } if blockers.is_empty() && retry => {}
                Asked::Unreachable(_) if retry => {}
                asked => return asked,
            }
            self.host.sleep(POLL);
        }
    }

    fn ask_once(&mut self) -> Asked {
        match self.get(CHECK_PATH) {
            Err(error) => Asked::Unreachable(error.detail),
            Ok(reply) => match wire::parse_check(reply.status, &reply.body) {
                Ok(Verdict::Clear) => Asked::Clear,
                Ok(Verdict::Blocked {
                    blockers,
                    links_settling,
                }) => Asked::Blocked {
                    blockers,
                    links_settling,
                },
                Err(bad) => Asked::Unreachable(bad.detail),
            },
        }
    }

    fn not_clear(asked: Asked) -> Outcome {
        match asked {
            Asked::Clear => refused("upgrade_blocked", json!({})),
            Asked::Blocked {
                blockers,
                links_settling,
            } => refused(
                "upgrade_blocked",
                json!({
                    "blockers": wire::blockers_json(&blockers),
                    "links_settling": links_settling,
                }),
            ),
            Asked::Unreachable(detail) => refused("gcs_unreachable", json!({ "detail": detail })),
        }
    }

    /// Waits until the service is stopped or gone.
    fn wait_stopped(&mut self, limit: Duration) -> bool {
        let start = self.now();
        loop {
            match self.host.service() {
                Ok(None) => return true,
                Ok(Some(info)) if matches!(info.state, ServiceState::Stopped { .. }) => {
                    return true;
                }
                _ => {}
            }
            if self.now().saturating_sub(start) >= limit {
                return false;
            }
            self.host.sleep(POLL);
        }
    }

    /// Waits for `/health/live` from one process: a new PID or a stop ends the wait.
    fn wait_answer(&mut self, limit: Duration) -> Answer {
        let start = self.now();
        let mut first = None;
        loop {
            match self.host.service() {
                Ok(None) => return Answer::Gone("gcs_missing"),
                Ok(Some(info)) => match info.state {
                    ServiceState::Stopped { .. } | ServiceState::StopPending => {
                        return Answer::Gone("gcs_exited");
                    }
                    ServiceState::StartPending => {}
                    ServiceState::Running { pid } => {
                        if *first.get_or_insert(pid) != pid {
                            return Answer::Gone("gcs_restarted");
                        }
                        if self.get(LIVE_PATH).is_ok_and(|reply| reply.status == 200) {
                            return Answer::Live;
                        }
                    }
                },
                Err(_) => {}
            }
            if self.now().saturating_sub(start) >= limit {
                return Answer::Silent;
            }
            self.host.sleep(POLL);
        }
    }

    fn set_start_type(&mut self, start_type: StartType) -> Result<(), HostError> {
        match self.host.service()? {
            Some(info) if info.start_type != start_type => self.host.set_start_type(start_type),
            _ => Ok(()),
        }
    }

    /// Files of `manifest` that are off in the installed tree. With `pending`, a session file
    /// that still holds `pending`'s bytes waits for the reboot and is not off.
    fn installed_off(&self, manifest: &Manifest, pending: Option<&Manifest>) -> Vec<String> {
        release::off_paths(&self.root, manifest, false)
            .into_iter()
            .filter(|path| {
                !pending.is_some_and(|pending| {
                    SESSION_FILES.contains(&path.as_str())
                        && release::holds(&self.root, pending, path)
                })
            })
            .collect()
    }

    // ---- before anything changes

    fn upgrade(&mut self, release: &Path, previous: Option<&Path>) -> Outcome {
        let id = self.new_upgrade_id();
        self.upgrade_id = Some(id.clone());
        let mut staged = Vec::new();
        match self.prepare(&id, release, previous, &mut staged) {
            Ok(journal) => self.proceed(journal),
            Err(outcome) => {
                for dir in staged {
                    let _ = fs::remove_dir_all(dir);
                }
                let _ = fs::remove_dir_all(self.dir.join(&id));
                outcome
            }
        }
    }

    fn prepare(
        &mut self,
        id: &str,
        release: &Path,
        previous: Option<&Path>,
        staged: &mut Vec<PathBuf>,
    ) -> Result<Journal, Outcome> {
        let info = self.steady()?;
        if !info
            .image
            .parent()
            .is_some_and(|dir| same_dir(dir, &self.root))
        {
            return Err(refused(
                "root_mismatch",
                json!({ "image": info.image.display().to_string() }),
            ));
        }
        let running = match info.state {
            ServiceState::Running { .. } => true,
            ServiceState::Stopped { exit } if exit == NO_ERROR => false,
            ServiceState::Stopped { exit } => {
                return Err(refused(
                    "gcs_restarting",
                    json!({ "exit_code": exit_code_json(exit) }),
                ));
            }
            ServiceState::StartPending | ServiceState::StopPending => {
                return Err(refused("gcs_state_unsettled", json!({})));
            }
        };
        self.dial()
            .map_err(|detail| refused("config_unreadable", json!({ "detail": detail })))?;
        let installed = Manifest::read(&self.root.join(MANIFEST)).map_err(|detail| {
            refused("installed_release_unreadable", json!({ "detail": detail }))
        })?;
        let offered = Manifest::read(&release.join(MANIFEST)).map_err(|detail| {
            refused(
                "release_unreadable",
                json!({ "release": release.display().to_string(), "detail": detail }),
            )
        })?;
        if !release::newer(&offered.version, &installed.version) {
            return Err(refused(
                "not_newer",
                json!({ "installed": installed.version, "offered": offered.version }),
            ));
        }
        let source = self.previous_source(&installed, previous)?;

        let guard = if running {
            match self.ask() {
                Asked::Clear => Guard::Passed,
                asked => return Err(Flow::not_clear(asked)),
            }
        } else {
            Guard::GcsNotRunning
        };

        self.check_space(release, &source, &installed, &offered)?;

        let to_dir = self.release_dir(&offered.version);
        let from_dir = self.release_dir(&installed.version);
        if to_dir.exists() {
            fs::remove_dir_all(&to_dir).map_err(|error| host_failed(&error))?;
        }
        staged.push(to_dir.clone());
        self.stage(release, &to_dir, &offered)?;
        if let Previous::From(previous) = &source {
            if from_dir.exists() {
                fs::remove_dir_all(&from_dir).map_err(|error| host_failed(&error))?;
            }
            staged.push(from_dir.clone());
            self.stage(previous, &from_dir, &installed)?;
        }
        self.prove(id, &to_dir, &offered)?;
        if let Err(outcome) = self.prove(id, &from_dir, &installed) {
            // A kept copy that no longer proves is useless; the next run stages `--previous`.
            staged.push(from_dir);
            return Err(outcome);
        }

        let journal = Journal {
            upgrade_id: id.to_owned(),
            from: Version {
                version: installed.version,
            },
            to: Version {
                version: offered.version,
            },
            found: Found {
                start_type: info.start_type,
                running,
            },
            guard,
            phase: Phase::Prepared,
            stops_sent: 0,
            error: None,
            reboot_required: false,
            rollback: None,
        };
        journal::write(&self.dir, &journal).map_err(|error| host_failed(&error))?;
        Ok(journal)
    }

    /// A kept copy of the installed release, or `--previous` when it is the installed one.
    fn previous_source(
        &self,
        installed: &Manifest,
        previous: Option<&Path>,
    ) -> Result<Previous, Outcome> {
        let kept = self.release_dir(&installed.version).join(MANIFEST);
        if fs::read(kept).is_ok_and(|bytes| bytes == installed.bytes) {
            return Ok(Previous::Kept);
        }
        let Some(previous) = previous else {
            return Err(refused(
                "previous_release_needed",
                json!({ "installed": installed.version }),
            ));
        };
        match fs::read(previous.join(MANIFEST)) {
            Ok(bytes) if bytes == installed.bytes => Ok(Previous::From(previous.to_path_buf())),
            _ => Err(refused(
                "previous_release_mismatch",
                json!({ "installed": installed.version }),
            )),
        }
    }

    fn check_space(
        &mut self,
        release: &Path,
        source: &Previous,
        installed: &Manifest,
        offered: &Manifest,
    ) -> Result<(), Outcome> {
        let len = |path: PathBuf| fs::metadata(path).map_or(0, |metadata| metadata.len());
        let folder = |dir: &Path| release::dir_bytes(dir).map_err(|error| host_failed(&error));
        let mut needed = len(self.var.join("gcs.db"))
            + len(self.var.join("gcs.db-wal"))
            + folder(release)?
            + installed.total_bytes().max(offered.total_bytes())
            + SPACE_MARGIN;
        if let Previous::From(previous) = source {
            needed += folder(previous)?;
        }
        let free = self
            .host
            .free_bytes(&self.dir)
            .map_err(|error| refused("host_failed", json!({ "detail": error.detail })))?;
        if free < needed {
            return Err(refused(
                "insufficient_disk_space",
                json!({ "needed_bytes": needed, "free_bytes": free }),
            ));
        }
        Ok(())
    }

    fn stage(&self, from: &Path, to: &Path, manifest: &Manifest) -> Result<(), Outcome> {
        release::copy_dir(from, to).map_err(|error| {
            refused(
                "release_unreadable",
                json!({ "release": manifest.version, "detail": error.to_string() }),
            )
        })?;
        match fs::read(to.join(MANIFEST)) {
            Ok(bytes) if bytes == manifest.bytes => Ok(()),
            _ => Err(corrupt(manifest, MANIFEST)),
        }
    }

    /// Lays out the staged copy's MSI and checks every file against its manifest (I2).
    fn prove(&mut self, id: &str, dir: &Path, manifest: &Manifest) -> Result<(), Outcome> {
        let msi = release::find_msi(dir).map_err(|_| corrupt(manifest, "*.msi"))?;
        let into = self.dir.join(id).join("proof").join(&manifest.version);
        if into.exists() {
            fs::remove_dir_all(&into).map_err(|error| host_failed(&error))?;
        }
        if let Some(parent) = into.parent() {
            fs::create_dir_all(parent).map_err(|error| host_failed(&error))?;
        }
        let msi_name = msi
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let laid_out = self.host.extract(&msi, &into);
        let off = laid_out
            .as_ref()
            .map(|()| release::off_paths(&into, manifest, true));
        let _ = fs::remove_dir_all(&into);
        match off {
            Err(error) => Err(refused(
                "release_corrupt",
                json!({ "release": manifest.version, "path": msi_name, "detail": error.detail }),
            )),
            Ok(off) => match off.first() {
                Some(path) => Err(corrupt(manifest, path)),
                None => Ok(()),
            },
        }
    }

    // ---- the change

    /// Disables the start, asks once more right before STOP, stops, copies and installs.
    fn proceed(&mut self, mut journal: Journal) -> Outcome {
        self.hook(Phase::Prepared);
        if let Err(error) = self.host.set_start_type(StartType::Disabled) {
            return self.refuse_after(
                &journal,
                refused("host_failed", json!({ "detail": error.detail })),
            );
        }
        let info = match self.steady() {
            Ok(info) => info,
            Err(outcome) => return self.refuse_after(&journal, outcome),
        };
        let running = match info.state {
            ServiceState::Stopped { exit } if exit == NO_ERROR => {
                journal.guard = Guard::GcsNotRunning;
                false
            }
            ServiceState::Stopped { exit } => {
                let outcome = refused(
                    "gcs_restarting",
                    json!({ "exit_code": exit_code_json(exit) }),
                );
                return self.refuse_after(&journal, outcome);
            }
            ServiceState::Running { .. } => match self.ask() {
                Asked::Clear => {
                    journal.guard = Guard::Passed;
                    journal.found.running = true;
                    true
                }
                asked => return self.refuse_after(&journal, Flow::not_clear(asked)),
            },
            ServiceState::StartPending | ServiceState::StopPending => {
                let outcome = refused("gcs_state_unsettled", json!({}));
                return self.refuse_after(&journal, outcome);
            }
        };

        journal.phase = Phase::Stopping;
        or_end!(self.save(&journal));
        self.hook(Phase::Stopping);
        if running {
            journal.stops_sent += 1;
            or_end!(self.save(&journal));
            let _ = self.host.stop();
        }
        if !self.wait_stopped(STOP_WAIT) {
            return self.stuck(&journal, json!({ "step": "stop", "error": "stop_timeout" }));
        }
        journal.phase = Phase::Stopped;
        or_end!(self.save(&journal));
        self.hook(Phase::Stopped);

        if data::gcs_lock_held(&self.var) {
            return self.abort(&journal, "gcs_lock_held", json!({}));
        }
        if self.var.join("restore").join("pending.json").exists() {
            return self.abort(&journal, "restore_pending", json!({}));
        }
        let copy = self.id_dir(&journal).join("copy");
        match data::copy_database(&self.var, &copy) {
            Ok(()) => {}
            Err(CopyError::LockHeld) => return self.abort(&journal, "gcs_lock_held", json!({})),
            Err(CopyError::Failed(detail)) => {
                return self.abort(&journal, "copy_failed", json!({ "detail": detail }));
            }
        }
        journal.phase = Phase::Copied;
        or_end!(self.save(&journal));
        self.hook(Phase::Copied);
        self.remove_older(&journal.upgrade_id);
        self.install(journal)
    }

    /// Puts the start type back and ends refused: nothing else was changed.
    fn refuse_after(&mut self, journal: &Journal, outcome: Outcome) -> Outcome {
        if let Err(error) = self.set_start_type(journal.found.start_type) {
            return self.stuck(
                journal,
                json!({ "step": "start_type", "error": error.detail, "refused": outcome.code }),
            );
        }
        let _ = fs::remove_dir_all(self.release_dir(&journal.to.version));
        let _ = fs::remove_dir_all(self.id_dir(journal));
        self.finish(journal, OutcomeKind::Refused, &outcome.code, outcome.params)
    }

    /// Before the newer release ran: puts the service back as found and drops the copy.
    fn abort(&mut self, journal: &Journal, code: &str, params: Value) -> Outcome {
        let start = self.now();
        loop {
            match self.host.service() {
                Ok(Some(info))
                    if matches!(
                        info.state,
                        ServiceState::StartPending | ServiceState::StopPending
                    ) => {}
                Ok(_) => break,
                Err(_) => {}
            }
            if self.now().saturating_sub(start) >= PENDING_WAIT {
                return self.stuck(
                    journal,
                    json!({ "step": "abort", "error": "gcs_state_unsettled" }),
                );
            }
            self.host.sleep(POLL);
        }
        if let Err(error) = self.set_start_type(journal.found.start_type) {
            return self.stuck(journal, json!({ "step": "abort", "error": error.detail }));
        }
        if journal.found.running
            && let Ok(Some(info)) = self.host.service()
            && matches!(info.state, ServiceState::Stopped { .. })
            && let Err(error) = self.host.start()
        {
            return self.stuck(journal, json!({ "step": "abort", "error": error.detail }));
        }
        let _ = fs::remove_dir_all(self.id_dir(journal).join("copy"));
        let _ = fs::remove_dir_all(self.release_dir(&journal.to.version));
        self.finish(journal, OutcomeKind::Aborted, code, params)
    }

    /// Removes the dirs of earlier upgrades, now that this one's copy exists (I4).
    fn remove_older(&self, id: &str) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(ID_PREFIX) && name != id && entry.path().is_dir() {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }

    fn install(&mut self, mut journal: Journal) -> Outcome {
        journal.phase = Phase::Installing;
        or_end!(self.save(&journal));
        let msi = match release::find_msi(&self.release_dir(&journal.to.version)) {
            Ok(msi) => msi,
            Err(error) => return self.rollback(journal, &format!("msi_missing: {error}")),
        };
        let log = self.id_dir(&journal).join("install.log");
        let code = self.host.msiexec(MsiAction::Install, &msi, &log);
        self.hook(Phase::Installing);
        match code {
            Ok(code @ (0 | 3010 | 1641)) => {
                journal.reboot_required = code != 0;
                journal.phase = Phase::Verifying;
                or_end!(self.save(&journal));
                self.hook(Phase::Verifying);
                self.verify(journal)
            }
            Ok(1618) => {
                let unchanged = self
                    .manifest_of(&journal.from.version)
                    .is_ok_and(|from| self.installed_off(&from, None).is_empty());
                if unchanged {
                    self.abort(&journal, "msi_busy", json!({}))
                } else {
                    self.rollback(journal, "msi_busy_tree_changed")
                }
            }
            Ok(code) => self.rollback(journal, &format!("msi_exit_{code}")),
            Err(error) => self.rollback(journal, &format!("msi_failed: {}", error.detail)),
        }
    }

    /// The newer release must answer with its tree; anything else rolls back.
    fn verify(&mut self, journal: Journal) -> Outcome {
        match self.wait_answer(ANSWER_WAIT) {
            Answer::Live => {}
            Answer::Gone(reason) => return self.rollback(journal, reason),
            Answer::Silent => return self.rollback(journal, "never_answered"),
        }
        let (to, from) = match (
            self.manifest_of(&journal.to.version),
            self.manifest_of(&journal.from.version),
        ) {
            (Ok(to), Ok(from)) => (to, from),
            (Err(error), _) | (_, Err(error)) => {
                return self.stuck(&journal, json!({ "step": "verify", "error": error }));
            }
        };
        let pending = journal.reboot_required.then_some(&from);
        if let Some(path) = self.installed_off(&to, pending).first() {
            let reason = format!("tree_mismatch: {path}");
            return self.rollback(journal, &reason);
        }
        let _ = fs::remove_dir_all(self.release_dir(&journal.from.version));
        let params = json!({ "from": journal.from.version, "to": journal.to.version });
        self.finish(&journal, OutcomeKind::Upgraded, "upgraded", params)
    }

    // ---- rollback

    fn rollback(&mut self, mut journal: Journal, reason: &str) -> Outcome {
        let _ = self.set_start_type(StartType::Disabled);
        journal.phase = Phase::RollingBack;
        journal.error = Some(reason.to_owned());
        journal.rollback = None;
        or_end!(self.save(&journal));
        self.hook(Phase::RollingBack);
        self.roll_back(journal)
    }

    /// Every step converges when run again; the journal names the last one that completed.
    fn roll_back(&mut self, mut journal: Journal) -> Outcome {
        let done = |journal: &Journal, step: RollbackStep| journal.rollback >= Some(step);
        if !done(&journal, RollbackStep::Down) {
            or_end!(self.bring_down(&mut journal));
            journal.rollback = Some(RollbackStep::Down);
            or_end!(self.save(&journal));
        }
        if !done(&journal, RollbackStep::Uninstalled) {
            or_end!(self.uninstall_newer(&journal));
            journal.rollback = Some(RollbackStep::Uninstalled);
            or_end!(self.save(&journal));
            self.hook(Phase::RollingBack);
        }
        if !done(&journal, RollbackStep::FailedMoved) {
            if let Err(error) = data::move_failed(&self.var, &self.id_dir(&journal).join("failed"))
            {
                return self.stuck(
                    &journal,
                    json!({ "step": "restore", "error": error.to_string() }),
                );
            }
            journal.rollback = Some(RollbackStep::FailedMoved);
            or_end!(self.save(&journal));
        }
        if !done(&journal, RollbackStep::Restored) {
            if let Err(error) = data::restore_copy(&self.var, &self.id_dir(&journal).join("copy")) {
                return self.stuck(&journal, json!({ "step": "restore", "error": error }));
            }
            journal.rollback = Some(RollbackStep::Restored);
            or_end!(self.save(&journal));
            self.hook(Phase::RollingBack);
        }
        if !done(&journal, RollbackStep::Started) {
            or_end!(self.start_older(&mut journal));
            journal.rollback = Some(RollbackStep::Started);
            or_end!(self.save(&journal));
            self.hook(Phase::RollingBack);
        }
        match self.wait_answer(OLDER_WAIT) {
            Answer::Live => {}
            Answer::Gone(error) => {
                return self.stuck(
                    &journal,
                    json!({ "step": "start_previous", "error": error }),
                );
            }
            Answer::Silent => {
                return self.stuck(
                    &journal,
                    json!({ "step": "start_previous", "error": "never_answered" }),
                );
            }
        }
        let (from, to) = match (
            self.manifest_of(&journal.from.version),
            self.manifest_of(&journal.to.version),
        ) {
            (Ok(from), Ok(to)) => (from, to),
            (Err(error), _) | (_, Err(error)) => {
                return self.stuck(
                    &journal,
                    json!({ "step": "verify_previous", "error": error }),
                );
            }
        };
        let pending = journal.reboot_required.then_some(&to);
        if let Some(path) = self.installed_off(&from, pending).first() {
            let params =
                json!({ "step": "verify_previous", "error": "tree_mismatch", "path": path });
            return self.stuck(&journal, params);
        }
        let _ = fs::remove_dir_all(self.release_dir(&journal.to.version));
        let reason = journal
            .error
            .clone()
            .unwrap_or_else(|| "resumed".to_owned());
        self.finish(
            &journal,
            OutcomeKind::RolledBack,
            "rolled_back",
            json!({ "reason": reason }),
        )
    }

    /// Ends with the newer release not running. A GCS that answers is stopped only after it
    /// says `clear`; one that does not answer is left to exit by itself (I1).
    fn bring_down(&mut self, journal: &mut Journal) -> Result<(), Outcome> {
        let start = self.now();
        let _ = self.set_start_type(StartType::Disabled);
        loop {
            match self.host.service() {
                Ok(None) => return Ok(()),
                Ok(Some(info)) => match info.state {
                    ServiceState::Stopped { .. } => return Ok(()),
                    ServiceState::StartPending | ServiceState::StopPending => {}
                    ServiceState::Running { .. } => match self.ask_once() {
                        Asked::Clear => {
                            journal.stops_sent += 1;
                            self.save(journal)?;
                            let _ = self.host.stop();
                            if self.wait_stopped(STOP_WAIT) {
                                return Ok(());
                            }
                            let params = json!({ "step": "stop", "error": "stop_timeout" });
                            return Err(self.stuck(journal, params));
                        }
                        Asked::Blocked { blockers, .. } if !blockers.is_empty() => {
                            let params = json!({
                                "step": "stop",
                                "blockers": wire::blockers_json(&blockers),
                            });
                            return Err(self.stuck(journal, params));
                        }
                        Asked::Blocked { .. } | Asked::Unreachable(_) => {}
                    },
                },
                Err(_) => {}
            }
            if self.now().saturating_sub(start) >= EXIT_WAIT {
                let params = json!({ "step": "stop", "reason": "never_answered" });
                return Err(self.stuck(journal, params));
            }
            self.host.sleep(POLL);
        }
    }

    fn uninstall_newer(&mut self, journal: &Journal) -> Result<(), Outcome> {
        let msi = release::find_msi(&self.release_dir(&journal.to.version)).map_err(|error| {
            let params = json!({ "step": "uninstall", "error": error.to_string() });
            self.stuck(journal, params)
        })?;
        let log = self.id_dir(journal).join("uninstall.log");
        match self.host.msiexec(MsiAction::Uninstall, &msi, &log) {
            Ok(0 | 1605 | 3010 | 1641) => Ok(()),
            Ok(code) => Err(self.stuck(
                journal,
                json!({ "step": "uninstall", "error": format!("msi_exit_{code}") }),
            )),
            Err(error) => Err(self.stuck(
                journal,
                json!({ "step": "uninstall", "error": error.detail }),
            )),
        }
    }

    /// Starts the older release when its tree is in place, or reinstalls it from the proven copy.
    fn start_older(&mut self, journal: &mut Journal) -> Result<(), Outcome> {
        let from = self.manifest_of(&journal.from.version).map_err(|error| {
            let params = json!({ "step": "reinstall", "error": error });
            self.stuck(journal, params)
        })?;
        let service = self.host.service().ok().flatten();
        if service.is_some() && self.installed_off(&from, None).is_empty() {
            let started =
                self.set_start_type(StartType::Auto)
                    .and_then(|()| match self.host.service()? {
                        Some(info) if matches!(info.state, ServiceState::Stopped { .. }) => {
                            self.host.start()
                        }
                        _ => Ok(()),
                    });
            return started.map_err(|error| {
                self.stuck(
                    journal,
                    json!({ "step": "start_previous", "error": error.detail }),
                )
            });
        }
        let msi = release::find_msi(&self.release_dir(&journal.from.version)).map_err(|error| {
            let params = json!({ "step": "reinstall", "error": error.to_string() });
            self.stuck(journal, params)
        })?;
        let log = self.id_dir(journal).join("rollback.log");
        match self.host.msiexec(MsiAction::Install, &msi, &log) {
            Ok(0) => Ok(()),
            Ok(3010 | 1641) => {
                journal.reboot_required = true;
                Ok(())
            }
            Ok(code) => Err(self.stuck(
                journal,
                json!({ "step": "reinstall", "error": format!("msi_exit_{code}") }),
            )),
            Err(error) => Err(self.stuck(
                journal,
                json!({ "step": "reinstall", "error": error.detail }),
            )),
        }
    }

    fn resume(&mut self, journal: Journal) -> Outcome {
        match journal.phase {
            Phase::Prepared | Phase::Stopping | Phase::Stopped | Phase::Copied => {
                self.abort(&journal, "upgrade_interrupted", json!({}))
            }
            Phase::Installing | Phase::Verifying => self.verify(journal),
            Phase::RollingBack => {
                // Once N was started again, its `auto` start type is part of the rollback.
                if journal.rollback < Some(RollbackStep::Started) {
                    let _ = self.set_start_type(StartType::Disabled);
                }
                self.roll_back(journal)
            }
        }
    }
}

fn host_failed(error: &io::Error) -> Outcome {
    refused("host_failed", json!({ "detail": error.to_string() }))
}

fn corrupt(manifest: &Manifest, path: &str) -> Outcome {
    refused(
        "release_corrupt",
        json!({ "release": manifest.version, "path": path }),
    )
}

fn exit_code_json(exit: ExitCode) -> Value {
    match exit {
        ExitCode::Win32(code) => json!({ "win32": code }),
        ExitCode::ServiceSpecific(code) => json!({ "service_specific": code }),
    }
}

/// The service's directory is the root, compared as Windows compares paths there.
fn same_dir(a: &Path, b: &Path) -> bool {
    let parts = |path: &Path| -> Vec<String> {
        path.components()
            .map(|component| {
                let text = component.as_os_str().to_string_lossy();
                if cfg!(windows) {
                    text.to_lowercase()
                } else {
                    text.into_owned()
                }
            })
            .collect()
    };
    parts(a) == parts(b)
}
