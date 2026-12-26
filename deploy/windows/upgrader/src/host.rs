//! What the flow asks of the machine. The Windows host talks to the SCM, `msiexec`, the GCS's
//! HTTP listener and the file system's security; tests give a fake.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// What the SCM says about `SimiGCS`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceInfo {
    pub state: ServiceState,
    pub start_type: StartType,
    /// The service's executable, from its configuration. Its directory is the install root.
    pub image: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceState {
    /// `exit` is the code of the last stop.
    Stopped {
        exit: ExitCode,
    },
    StartPending,
    StopPending,
    Running {
        pid: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartType {
    Auto,
    Manual,
    Disabled,
}

/// The code a service reported when it stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitCode {
    /// `NO_ERROR` is `Win32(0)`.
    Win32(u32),
    ServiceSpecific(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsiAction {
    /// `msiexec /i <msi> /qn /norestart /l*v <log>`.
    Install,
    /// `msiexec /x <msi> /qn /norestart /l*v <log>`.
    Uninstall,
}

/// One `GET` to the GCS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpGet {
    pub addr: SocketAddr,
    /// The `Host` header.
    pub host: String,
    /// From `/api/`, with no query.
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpReply {
    pub status: u16,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostError {
    pub detail: String,
}

pub trait Host {
    /// `None` when no `SimiGCS` service exists.
    fn service(&mut self) -> Result<Option<ServiceInfo>, HostError>;
    fn set_start_type(&mut self, start_type: StartType) -> Result<(), HostError>;
    /// Asks the SCM to start the service; does not wait.
    fn start(&mut self) -> Result<(), HostError>;
    /// Sends STOP; does not wait.
    fn stop(&mut self) -> Result<(), HostError>;
    /// Runs `msiexec` on `msi`, logging verbosely to `log`, and gives its exit code.
    fn msiexec(&mut self, action: MsiAction, msi: &Path, log: &Path) -> Result<u32, HostError>;
    /// Lays the files `msi` installs out under `into`, at the paths its manifest names
    /// (`msiexec /a`).
    fn extract(&mut self, msi: &Path, into: &Path) -> Result<(), HostError>;
    /// `Err` when nothing answers within the request timeout.
    fn get(&mut self, request: &HttpGet) -> Result<HttpReply, HostError>;
    fn free_bytes(&mut self, dir: &Path) -> Result<u64, HostError>;
    fn elevated(&mut self) -> bool;
    /// Makes `dir` owned by Administrators, with a protected DACL that grants full control to
    /// SYSTEM and Administrators only.
    fn protect_dir(&mut self, dir: &Path) -> Result<(), HostError>;
    /// The owner and DACL of `dir` as SDDL.
    fn dir_sddl(&mut self, dir: &Path) -> Result<String, HostError>;
    /// Monotonic time since an arbitrary origin. Every wait of the flow reads this clock.
    fn now(&mut self) -> Duration;
    fn sleep(&mut self, duration: Duration);
}
