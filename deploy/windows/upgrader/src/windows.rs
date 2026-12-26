//! The [`Host`] of a real GCS PC: the SCM through `windows-service` and `sc.exe`, `msiexec`, a
//! plain HTTP/1.1 client for the GCS's loopback listener, and `Set-Acl` and `Get-Acl`.

use std::ffi::OsStr;
use std::fs;
use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use windows_service::service::{
    ServiceAccess, ServiceExitCode, ServiceStartType, ServiceState as ScmState,
};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

use crate::host::{
    ExitCode, Host, HostError, HttpGet, HttpReply, MsiAction, ServiceInfo, ServiceState, StartType,
};
use crate::release::MANIFEST;

pub const SERVICE: &str = "SimiGCS";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
/// An HTTP answer larger than this is not an upgrade check.
const MAX_REPLY: u64 = 1 << 20;

pub struct WindowsHost {
    origin: Instant,
}

impl WindowsHost {
    pub fn new() -> WindowsHost {
        WindowsHost {
            origin: Instant::now(),
        }
    }
}

impl Default for WindowsHost {
    fn default() -> WindowsHost {
        WindowsHost::new()
    }
}

fn failed(detail: impl std::fmt::Display) -> HostError {
    HostError {
        detail: detail.to_string(),
    }
}

/// The executable of an SCM command line: the quoted first token, or the text up to `.exe`.
pub fn image_of(command_line: &str) -> PathBuf {
    let line = command_line.trim();
    if let Some(rest) = line.strip_prefix('"') {
        return PathBuf::from(rest.split('"').next().unwrap_or_default());
    }
    let lower = line.to_ascii_lowercase();
    match lower.find(".exe") {
        Some(at) => PathBuf::from(&line[..at + 4]),
        None => PathBuf::from(line.split(' ').next().unwrap_or_default()),
    }
}

fn manager(access: ServiceManagerAccess) -> Result<ServiceManager, HostError> {
    ServiceManager::local_computer(None::<&str>, access).map_err(failed)
}

fn run(program: &str, raw: &str) -> Result<std::process::Output, HostError> {
    Command::new(program)
        .raw_arg(raw)
        .output()
        .map_err(|error| failed(format!("{program}: {error}")))
}

/// Owner and group Administrators; SYSTEM and Administrators full, inherited, nobody else.
const PRIVATE_SDDL: &str = "O:BAG:BAD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// A PowerShell single-quoted literal.
fn literal(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "''"))
}

/// Runs `script` in Windows PowerShell and gives its trimmed standard output.
fn powershell(script: &str) -> Result<String, HostError> {
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output()
        .map_err(|error| failed(format!("powershell: {error}")))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        Err(failed(format!(
            "powershell: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

fn quoted(path: &Path) -> String {
    format!("\"{}\"", path.display())
}

/// The directory under `admin` that holds the laid-out tree, found by its manifest.
fn tree_root(admin: &Path) -> Option<PathBuf> {
    let mut stack = vec![(admin.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        if dir.join(MANIFEST).is_file() {
            return Some(dir);
        }
        if depth < 4 {
            for entry in fs::read_dir(&dir).ok()?.filter_map(Result::ok) {
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    stack.push((entry.path(), depth + 1));
                }
            }
        }
    }
    None
}

/// Splits a raw HTTP/1.1 response into its status and body, undoing chunked transfer coding.
fn parse_reply(raw: &[u8]) -> Result<HttpReply, HostError> {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| failed("no end of headers"))?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut body = raw[split + 4..].to_vec();
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| failed("no status line"))?;
    let chunked = head.lines().any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.trim().eq_ignore_ascii_case("transfer-encoding")
                && value.trim().eq_ignore_ascii_case("chunked")
        })
    });
    if chunked {
        body = unchunk(&body).ok_or_else(|| failed("bad chunked body"))?;
    }
    Ok(HttpReply { status, body })
}

fn unchunk(mut rest: &[u8]) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let line_end = rest.windows(2).position(|window| window == b"\r\n")?;
        let size_text = std::str::from_utf8(&rest[..line_end]).ok()?;
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        rest = &rest[line_end + 2..];
        if size == 0 {
            return Some(body);
        }
        body.extend_from_slice(rest.get(..size)?);
        rest = rest.get(size + 2..)?;
    }
}

impl Host for WindowsHost {
    fn service(&mut self) -> Result<Option<ServiceInfo>, HostError> {
        let manager = manager(ServiceManagerAccess::CONNECT)?;
        let service = match manager.open_service(
            SERVICE,
            ServiceAccess::QUERY_STATUS | ServiceAccess::QUERY_CONFIG,
        ) {
            Ok(service) => service,
            Err(windows_service::Error::Winapi(error))
                if error.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(failed(error)),
        };
        let status = service.query_status().map_err(failed)?;
        let config = service.query_config().map_err(failed)?;
        let state = match status.current_state {
            ScmState::Stopped => ServiceState::Stopped {
                exit: match status.exit_code {
                    ServiceExitCode::Win32(code) => ExitCode::Win32(code),
                    ServiceExitCode::ServiceSpecific(code) => ExitCode::ServiceSpecific(code),
                },
            },
            ScmState::StartPending | ScmState::ContinuePending => ServiceState::StartPending,
            ScmState::StopPending | ScmState::PausePending => ServiceState::StopPending,
            ScmState::Running | ScmState::Paused => ServiceState::Running {
                pid: status.process_id.unwrap_or(0),
            },
        };
        let start_type = match config.start_type {
            ServiceStartType::Disabled => StartType::Disabled,
            ServiceStartType::OnDemand => StartType::Manual,
            ServiceStartType::AutoStart
            | ServiceStartType::SystemStart
            | ServiceStartType::BootStart => StartType::Auto,
        };
        Ok(Some(ServiceInfo {
            state,
            start_type,
            image: image_of(&config.executable_path.to_string_lossy()),
        }))
    }

    fn set_start_type(&mut self, start_type: StartType) -> Result<(), HostError> {
        let value = match start_type {
            StartType::Auto => "auto",
            StartType::Manual => "demand",
            StartType::Disabled => "disabled",
        };
        let output = run("sc.exe", &format!("config {SERVICE} start= {value}"))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(failed(format!(
                "sc config start= {value}: {}",
                String::from_utf8_lossy(&output.stdout).trim()
            )))
        }
    }

    fn start(&mut self) -> Result<(), HostError> {
        let manager = manager(ServiceManagerAccess::CONNECT)?;
        let service = manager
            .open_service(SERVICE, ServiceAccess::START)
            .map_err(failed)?;
        service.start::<&OsStr>(&[]).map_err(failed)
    }

    fn stop(&mut self) -> Result<(), HostError> {
        let manager = manager(ServiceManagerAccess::CONNECT)?;
        let service = manager
            .open_service(SERVICE, ServiceAccess::STOP)
            .map_err(failed)?;
        service.stop().map(|_| ()).map_err(failed)
    }

    fn msiexec(&mut self, action: MsiAction, msi: &Path, log: &Path) -> Result<u32, HostError> {
        if let Some(parent) = log.parent() {
            fs::create_dir_all(parent).map_err(failed)?;
        }
        let flag = match action {
            MsiAction::Install => "/i",
            MsiAction::Uninstall => "/x",
        };
        let raw = format!("{flag} {} /qn /norestart /l*v {}", quoted(msi), quoted(log));
        let status = Command::new("msiexec.exe")
            .raw_arg(raw)
            .status()
            .map_err(|error| failed(format!("msiexec: {error}")))?;
        status
            .code()
            .and_then(|code| u32::try_from(code).ok())
            .ok_or_else(|| failed("msiexec ended without an exit code"))
    }

    fn extract(&mut self, msi: &Path, into: &Path) -> Result<(), HostError> {
        let mut admin = into.as_os_str().to_owned();
        admin.push(".admin");
        let admin = PathBuf::from(admin);
        let _ = fs::remove_dir_all(&admin);
        fs::create_dir_all(&admin).map_err(failed)?;
        let mut log = into.as_os_str().to_owned();
        log.push(".admin.log");
        let raw = format!(
            "/a {} /qn TARGETDIR={} /l*v {}",
            quoted(msi),
            quoted(&admin),
            quoted(Path::new(&log))
        );
        let status = Command::new("msiexec.exe")
            .raw_arg(raw)
            .status()
            .map_err(|error| failed(format!("msiexec /a: {error}")))?;
        let laid_out = if status.success() {
            tree_root(&admin)
                .ok_or_else(|| failed("the admin image holds no release_manifest.json"))
                .and_then(|tree| fs::rename(tree, into).map_err(failed))
        } else {
            Err(failed(format!("msiexec /a exited {:?}", status.code())))
        };
        let _ = fs::remove_dir_all(&admin);
        laid_out
    }

    fn get(&mut self, request: &HttpGet) -> Result<HttpReply, HostError> {
        let mut stream =
            TcpStream::connect_timeout(&request.addr, REQUEST_TIMEOUT).map_err(failed)?;
        stream
            .set_read_timeout(Some(REQUEST_TIMEOUT))
            .map_err(failed)?;
        stream
            .set_write_timeout(Some(REQUEST_TIMEOUT))
            .map_err(failed)?;
        write!(
            stream,
            "GET {} HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\nConnection: close\r\n\r\n",
            request.path, request.host
        )
        .map_err(failed)?;
        let mut raw = Vec::new();
        stream
            .take(MAX_REPLY)
            .read_to_end(&mut raw)
            .map_err(failed)?;
        parse_reply(&raw)
    }

    fn free_bytes(&mut self, dir: &Path) -> Result<u64, HostError> {
        fs4::available_space(dir).map_err(failed)
    }

    fn elevated(&mut self) -> bool {
        manager(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE).is_ok()
    }

    fn protect_dir(&mut self, dir: &Path) -> Result<(), HostError> {
        // One Set-Acl writes the owner and the whole protected DACL. `icacls /inheritance:r`
        // with `/grant:r` left the service SID's inherited entry in as an explicit one on the
        // runner (2026-12-27).
        powershell(&format!(
            "$ErrorActionPreference = 'Stop'; \
             $acl = New-Object System.Security.AccessControl.DirectorySecurity; \
             $acl.SetSecurityDescriptorSddlForm('{PRIVATE_SDDL}'); \
             Set-Acl -LiteralPath {} -AclObject $acl",
            literal(dir)
        ))
        .map(|_| ())
    }

    fn dir_sddl(&mut self, dir: &Path) -> Result<String, HostError> {
        let sddl = powershell(&format!("(Get-Acl -LiteralPath {}).Sddl", literal(dir)))?;
        if sddl.is_empty() {
            Err(failed("Get-Acl printed no SDDL"))
        } else {
            Ok(sddl)
        }
    }

    fn now(&mut self) -> Duration {
        self.origin.elapsed()
    }

    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_image_is_the_first_token_of_the_command_line() {
        assert_eq!(
            image_of(
                r#""C:\Program Files\Simi GCS\simi-gcs.exe" service --root "C:\Program Files\Simi GCS\.""#
            ),
            PathBuf::from(r"C:\Program Files\Simi GCS\simi-gcs.exe")
        );
        assert_eq!(
            image_of(r"C:\Program Files\Simi GCS\simi-gcs.exe service"),
            PathBuf::from(r"C:\Program Files\Simi GCS\simi-gcs.exe")
        );
    }

    #[test]
    fn replies_are_split_and_unchunked() {
        let plain = parse_reply(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}").unwrap();
        assert_eq!((plain.status, plain.body.as_slice()), (200, &b"{}"[..]));
        let chunked = parse_reply(
            b"HTTP/1.1 403 Forbidden\r\nTransfer-Encoding: chunked\r\n\r\n3\r\n{\"a\r\n2\r\n\"}\r\n0\r\n\r\n",
        )
        .unwrap();
        assert_eq!(
            (chunked.status, chunked.body.as_slice()),
            (403, &b"{\"a\"}"[..])
        );
    }
}
