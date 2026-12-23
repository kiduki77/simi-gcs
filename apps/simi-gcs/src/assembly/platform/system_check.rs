//! The GCS host's health, one row per thing checked. A row carries a closed [`CheckCode`] and
//! its `params`; the sentence for each code lives in the screen catalog (`@simi/i18n`,
//! `system_check.<code>`), so the server sends no prose and Korean and English stay equal.
//!
//! Every check only reads. Ports come from the OS socket table and firewall rules from the OS,
//! so a check never binds a port and never changes a rule.

mod clock;
mod firewall;
mod sockets;

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use ops_records::field_analysis::ColmapCheck;
use serde::Serialize;
use serde_json::{Value, json};
use simi_http::Params;
use simi_store::{Store, StoreError};
use utoipa::ToSchema;

pub use sockets::Protocol;

/// How a row reads at a glance. Fixed by its code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Ok,
    Warning,
    Failed,
}

macro_rules! check_codes {
    ($( $(#[doc = $doc:literal])* $code:ident => $status:ident, )+) => {
        /// What a check found. Each code has one sentence in each screen catalog.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, ToSchema)]
        #[serde(rename_all = "snake_case")]
        pub enum CheckCode {
            $($(#[doc = $doc])* $code,)+
        }

        impl CheckCode {
            #[cfg(test)]
            pub const ALL: &[CheckCode] = &[$(CheckCode::$code),+];

            pub const fn status(self) -> CheckStatus {
                match self {
                    $(CheckCode::$code => CheckStatus::$status,)+
                }
            }
        }
    };
}

check_codes! {
    /// `PRAGMA quick_check` found nothing wrong.
    DatabaseOk => Ok,
    /// `params.problems`: the first lines `quick_check` reported.
    DatabaseCorrupt => Failed,
    DatabaseUnreadable => Failed,
    /// `params.free_bytes` on the volume of `var/`.
    DiskSpaceOk => Ok,
    /// `params.free_bytes` below `params.min_bytes`.
    DiskSpaceLow => Failed,
    DiskSpaceUnknown => Warning,
    /// `params.wal_bytes`.
    WalSizeOk => Ok,
    /// `params.wal_bytes` above `params.max_bytes`: checkpoints are not keeping up.
    WalSizeLarge => Warning,
    /// This GCS holds the port. `params`: `role`, `protocol`, `port`.
    PortHeldByGcs => Ok,
    /// Nothing holds the port yet.
    PortFree => Ok,
    /// Another program holds the port. `params.pid` and `params.process` when known.
    PortTaken => Failed,
    /// No other program holds a port of the range. `params`: `role`, `protocol`, `first`,
    /// `last`, `held_by_gcs` (how many this GCS holds).
    PortRangeFree => Ok,
    /// Other programs hold some ports of the range. `params.taken`: `[{port, pid, process}]`.
    PortRangePartlyTaken => Warning,
    /// The socket table could not be read. `params.reason`.
    PortsUnknown => Warning,
    /// Every firewall profile is off, so nothing is blocked.
    FirewallOff => Ok,
    /// An enabled inbound rule allows every port of the row. `params`: `role`, `protocol`,
    /// `first`, `last`.
    FirewallAllows => Ok,
    /// No enabled inbound rule allows some port of the row. `params.uncovered`: up to 10 of them.
    FirewallNoRule => Warning,
    /// An enabled inbound rule blocks some port of the row. `params.blocked`: up to 10.
    FirewallBlocks => Failed,
    /// The rules could not be read. `params.reason`.
    FirewallUnknown => Warning,
    ClockSynced => Ok,
    /// The OS says the clock is not synchronized. `params.reason` when the time service is
    /// not running.
    ClockUnsynced => Warning,
    /// The OS could not say. `params.reason`.
    ClockUnknown => Warning,
    /// The field analysis runs the CUDA COLMAP on `params.name` with `params.vram_bytes`.
    FieldAnalysisGpu => Ok,
    /// No NVIDIA GPU with 4 GiB: the field analysis runs the CPU COLMAP, smaller and slower.
    FieldAnalysisCpuOnly => Warning,
    /// A COLMAP build is not installed: the field analysis judges from recorded poses only.
    ColmapMissing => Warning,
    /// A COLMAP build is not the pinned one: it never runs, and the field analysis judges from
    /// recorded poses only.
    ColmapMismatch => Warning,
}

/// One thing checked.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct CheckResult {
    pub code: CheckCode,
    pub status: CheckStatus,
    #[schema(value_type = Object)]
    pub params: Params,
}

impl CheckResult {
    fn new(code: CheckCode, params: Value) -> CheckResult {
        let params = match params {
            Value::Object(params) => params,
            Value::Null => Params::new(),
            other => unreachable!("check params are an object, not {other}"),
        };
        CheckResult {
            code,
            status: code.status(),
            params,
        }
    }
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct SystemCheckReport {
    pub checks: Vec<CheckResult>,
}

/// What a watched port is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PortRole {
    /// The browser and API listener.
    Http,
    /// Studio pairing (TLS).
    StudioLink,
    /// Vehicle beacons.
    Beacon,
    /// MAVLink links.
    Mavlink,
}

/// A port or an inclusive range of ports this GCS uses.
#[derive(Debug, Clone, Copy)]
pub struct WatchedPort {
    pub role: PortRole,
    pub protocol: Protocol,
    pub first: u16,
    pub last: u16,
    /// Other PCs reach it, so the firewall must let it in.
    pub inbound: bool,
}

impl WatchedPort {
    fn params(&self) -> Value {
        if self.first == self.last {
            json!({ "role": self.role, "protocol": self.protocol, "port": self.first })
        } else {
            json!({
                "role": self.role, "protocol": self.protocol,
                "first": self.first, "last": self.last,
            })
        }
    }
}

/// Below this, saving a setting is what fails first.
const DISK_FREE_MIN_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// SQLite checkpoints at about 4 MB; a WAL this big means readers hold it back.
const WAL_MAX_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone)]
pub struct SystemCheck {
    pub store: Store,
    /// `var/`, whose volume holds the database and every file the GCS writes.
    pub var: PathBuf,
    /// `var/gcs.db`.
    pub database: PathBuf,
    pub ports: Vec<WatchedPort>,
    /// The field analyser whose COLMAP builds are checked. `None` leaves those rows out.
    pub field_analysis: Option<ops_records::field_analysis::FieldAnalyses>,
}

impl SystemCheck {
    pub async fn run(&self) -> SystemCheckReport {
        let (database, disk, sockets, firewall, clock, colmap) = tokio::join!(
            self.database(),
            self.disk(),
            sockets::listening(),
            firewall::read(),
            clock::read(),
            self.colmap(),
        );
        let mut checks = vec![database, disk, self.wal()];
        checks.extend(port_checks(&self.ports, sockets).await);
        checks.extend(firewall::checks(&self.ports, firewall));
        checks.push(clock);
        checks.extend(colmap);
        SystemCheckReport { checks }
    }

    /// Reads both COLMAP executables, so off the async threads.
    async fn colmap(&self) -> Option<CheckResult> {
        let analyses = self.field_analysis.clone()?;
        let check = tokio::task::spawn_blocking(move || analyses.check())
            .await
            .ok()?;
        Some(colmap_check(check))
    }

    async fn database(&self) -> CheckResult {
        let problems = self
            .store
            .read(|conn| {
                let mut statement = conn.prepare("PRAGMA quick_check(10)")?;
                let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
                rows.collect::<Result<Vec<String>, _>>()
                    .map_err(StoreError::from)
            })
            .await;
        match problems {
            Ok(lines) if lines == ["ok"] => CheckResult::new(CheckCode::DatabaseOk, Value::Null),
            Ok(lines) => {
                tracing::error!(?lines, "the database failed quick_check");
                CheckResult::new(CheckCode::DatabaseCorrupt, json!({ "problems": lines }))
            }
            Err(error) => {
                tracing::error!(%error, "quick_check could not run");
                CheckResult::new(CheckCode::DatabaseUnreadable, Value::Null)
            }
        }
    }

    async fn disk(&self) -> CheckResult {
        let var = self.var.clone();
        match tokio::task::spawn_blocking(move || fs4::available_space(var)).await {
            Ok(Ok(free)) if free < DISK_FREE_MIN_BYTES => CheckResult::new(
                CheckCode::DiskSpaceLow,
                json!({ "free_bytes": free, "min_bytes": DISK_FREE_MIN_BYTES }),
            ),
            Ok(Ok(free)) => CheckResult::new(CheckCode::DiskSpaceOk, json!({ "free_bytes": free })),
            Ok(Err(error)) => {
                tracing::warn!(%error, "free space unknown");
                CheckResult::new(CheckCode::DiskSpaceUnknown, Value::Null)
            }
            Err(_) => CheckResult::new(CheckCode::DiskSpaceUnknown, Value::Null),
        }
    }

    fn wal(&self) -> CheckResult {
        let mut wal = self.database.clone().into_os_string();
        wal.push("-wal");
        let bytes = std::fs::metadata(PathBuf::from(wal)).map_or(0, |meta| meta.len());
        if bytes > WAL_MAX_BYTES {
            CheckResult::new(
                CheckCode::WalSizeLarge,
                json!({ "wal_bytes": bytes, "max_bytes": WAL_MAX_BYTES }),
            )
        } else {
            CheckResult::new(CheckCode::WalSizeOk, json!({ "wal_bytes": bytes }))
        }
    }
}

fn colmap_check(check: ColmapCheck) -> CheckResult {
    match check {
        ColmapCheck::Ready { gpu: Some(gpu) } => CheckResult::new(
            CheckCode::FieldAnalysisGpu,
            json!({ "name": gpu.name, "vram_bytes": gpu.vram_bytes }),
        ),
        ColmapCheck::Ready { gpu: None } => {
            CheckResult::new(CheckCode::FieldAnalysisCpuOnly, Value::Null)
        }
        ColmapCheck::Missing => CheckResult::new(CheckCode::ColmapMissing, Value::Null),
        // A pin of another release than this build writes for is a changed build too.
        ColmapCheck::Mismatch | ColmapCheck::SchemaUnknown => {
            CheckResult::new(CheckCode::ColmapMismatch, Value::Null)
        }
    }
}

async fn port_checks(
    ports: &[WatchedPort],
    sockets: io::Result<Vec<sockets::Socket>>,
) -> Vec<CheckResult> {
    let sockets = match sockets {
        Ok(sockets) => sockets,
        Err(error) => {
            tracing::warn!(%error, "the socket table could not be read");
            return vec![CheckResult::new(
                CheckCode::PortsUnknown,
                json!({ "reason": "socket_table_unreadable" }),
            )];
        }
    };
    let mut checks = Vec::new();
    for watched in ports {
        let mut held = 0usize;
        let mut taken: BTreeMap<u16, Option<u32>> = BTreeMap::new();
        for socket in &sockets {
            if socket.protocol != watched.protocol
                || !(watched.first..=watched.last).contains(&socket.port)
            {
                continue;
            }
            match socket.owner {
                sockets::Owner::Us => held += 1,
                sockets::Owner::Other { pid } => {
                    taken.entry(socket.port).or_insert(pid);
                }
            }
        }
        let mut params = watched.params();
        let code = if watched.first == watched.last {
            match taken.values().next() {
                Some(&pid) => {
                    params["pid"] = json!(pid);
                    params["process"] = json!(sockets::process_name(pid).await);
                    CheckCode::PortTaken
                }
                None if held > 0 => CheckCode::PortHeldByGcs,
                None => CheckCode::PortFree,
            }
        } else if taken.is_empty() {
            params["held_by_gcs"] = json!(held);
            CheckCode::PortRangeFree
        } else {
            let mut list = Vec::new();
            for (port, pid) in taken {
                list.push(json!({
                    "port": port, "pid": pid, "process": sockets::process_name(pid).await,
                }));
            }
            params["taken"] = Value::Array(list);
            CheckCode::PortRangePartlyTaken
        };
        checks.push(CheckResult::new(code, params));
    }
    checks
}

/// PowerShell reading every firewall rule takes a few seconds.
const TOOL_TIMEOUT: Duration = Duration::from_secs(20);

/// Runs a fixed command line, never through a shell, and answers its stdout.
async fn run_tool(program: &str, args: &[&str]) -> io::Result<String> {
    let output = tokio::time::timeout(
        TOOL_TIMEOUT,
        tokio::process::Command::new(program)
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, format!("{program} timed out")))??;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "{program} exited with {}",
            output.status
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const KO: &str = include_str!("../../../../../web/packages/i18n/src/messages_ko.ts");
    const EN: &str = include_str!("../../../../../web/packages/i18n/src/messages_en.ts");

    fn id(code: CheckCode) -> String {
        match serde_json::to_value(code) {
            Ok(Value::String(id)) => id,
            _ => unreachable!(),
        }
    }

    #[test]
    fn check_codes_have_messages() {
        for &code in CheckCode::ALL {
            let key = format!("'system_check.{}':", id(code));
            assert!(KO.contains(&key), "messages_ko.ts has no {key}");
            assert!(EN.contains(&key), "messages_en.ts has no {key}");
        }
        for (name, catalog) in [("ko", KO), ("en", EN)] {
            let listed = catalog.matches("'system_check.").count();
            assert_eq!(
                listed,
                CheckCode::ALL.len(),
                "{name} lists a system_check message for a code that does not exist"
            );
        }
    }

    #[tokio::test]
    async fn a_port_held_by_this_process_is_told_apart_from_a_free_one() {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let held = socket.local_addr().unwrap().port();
        let free = {
            let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            probe.local_addr().unwrap().port()
        };
        let watched = |port| WatchedPort {
            role: PortRole::Beacon,
            protocol: Protocol::Udp,
            first: port,
            last: port,
            inbound: true,
        };
        let checks = port_checks(&[watched(held), watched(free)], sockets::listening().await).await;
        let codes: Vec<CheckCode> = checks.iter().map(|check| check.code).collect();
        assert_eq!(codes, [CheckCode::PortHeldByGcs, CheckCode::PortFree]);
        assert_eq!(checks[0].params["port"], held);
        assert_eq!(checks[0].params["role"], "beacon");
        assert_eq!(checks[0].status, CheckStatus::Ok);
    }

    #[tokio::test]
    async fn ports_taken_by_others_are_named_by_port() {
        let sockets = vec![
            sockets::Socket {
                protocol: Protocol::Udp,
                port: 14601,
                owner: sockets::Owner::Other { pid: None },
            },
            sockets::Socket {
                protocol: Protocol::Udp,
                port: 14602,
                owner: sockets::Owner::Us,
            },
            sockets::Socket {
                protocol: Protocol::Tcp,
                port: 14603,
                owner: sockets::Owner::Other { pid: None },
            },
        ];
        let range = WatchedPort {
            role: PortRole::Mavlink,
            protocol: Protocol::Udp,
            first: 14600,
            last: 14610,
            inbound: true,
        };
        let checks = port_checks(&[range], Ok(sockets)).await;
        assert_eq!(checks[0].code, CheckCode::PortRangePartlyTaken);
        assert_eq!(
            checks[0].params["taken"],
            json!([{ "port": 14601, "pid": null, "process": null }])
        );
        let unreadable = port_checks(&[range], Err(std::io::Error::other("x"))).await;
        assert_eq!(unreadable[0].code, CheckCode::PortsUnknown);
    }
}
