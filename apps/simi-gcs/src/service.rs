//! What the MSI and the Windows service manager run (G8-04): the `SimiGCS` service entry and
//! the lock-check that guards every repair, upgrade and uninstall.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;
use std::process::ExitCode;

/// `lock-check`: no GCS holds `var/gcs.lock`.
const FREE: u8 = 0;
/// `lock-check`: anything the check could not read. Never taken for free.
const UNKNOWN: u8 = 1;
/// `lock-check`: a running GCS holds `var/gcs.lock`.
const HELD: u8 = 3;

enum Lock {
    Free,
    Held,
}

/// Exits 0 when no GCS holds `<root>/var/gcs.lock`, 3 when one does and 1 for anything else.
/// The lock is let go at once, so the GCS can always take it after a check.
pub fn lock_check(root: &Path) -> ExitCode {
    match probe(root) {
        Ok(Lock::Free) => ExitCode::from(FREE),
        Ok(Lock::Held) => {
            eprintln!("a running GCS holds {}", lock_path(root).display());
            ExitCode::from(HELD)
        }
        Err(error) => {
            eprintln!("error: {}: {error}", lock_path(root).display());
            ExitCode::from(UNKNOWN)
        }
    }
}

fn lock_path(root: &Path) -> std::path::PathBuf {
    root.join("var").join("gcs.lock")
}

fn probe(root: &Path) -> io::Result<Lock> {
    if !std::fs::metadata(root)?.is_dir() {
        return Err(io::Error::other("the root is not a directory"));
    }
    let var = root.join("var");
    match std::fs::metadata(&var) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(io::Error::other("var is not a directory")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Lock::Free),
        Err(error) => return Err(error),
    }
    let file = match open_lock(&lock_path(root)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Lock::Free),
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("the lock is not a file"));
    }
    match file.try_lock() {
        Ok(()) => {
            file.unlock()?;
            Ok(Lock::Free)
        }
        Err(TryLockError::WouldBlock) => Ok(Lock::Held),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// Opens an existing lock file without creating one.
fn open_lock(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).open(path)
}

#[cfg(not(windows))]
pub fn run(_root: std::path::PathBuf) -> ExitCode {
    eprintln!(
        "error: `simi-gcs service` runs only under the Windows service manager; run `simi-gcs serve`"
    );
    ExitCode::from(2)
}

#[cfg(windows)]
pub use scm::run;

#[cfg(windows)]
mod scm {
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::Duration;

    use tokio::sync::watch;
    use windows_service::service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
        ServiceType,
    };
    use windows_service::service_control_handler::{
        self, ServiceControlHandlerResult, ServiceStatusHandle,
    };
    use windows_service::service_dispatcher;

    use crate::{Error, Stopped};

    /// The service the MSI installs and the shell starts (`simi-gcs-shell/src/pipe.rs`).
    pub const SERVICE_NAME: &str = "SimiGCS";
    /// A pending state reports progress this often, so a long migration never trips the SCM.
    const CHECKPOINT: Duration = Duration::from_secs(5);
    const PENDING_HINT: Duration = Duration::from_secs(30);
    /// `ERROR_SERVICE_SPECIFIC_ERROR` codes: an admin asked for a restart, or the GCS failed.
    /// Both take the failure actions, which start the service again.
    const RESTART: u32 = crate::RESTART_EXIT_CODE as u32;
    const FAILED: u32 = 1;

    /// The service manager passes the service no arguments of the command line.
    static ROOT: OnceLock<PathBuf> = OnceLock::new();

    pub fn run(root: PathBuf) -> ExitCode {
        let _ = ROOT.set(root);
        match service_dispatcher::start(SERVICE_NAME, service_entry) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!(
                    "error: `simi-gcs service` runs only under the Windows service manager \
                     ({error}); run `simi-gcs serve` at a console"
                );
                ExitCode::from(2)
            }
        }
    }

    /// The `ServiceMain` the dispatcher calls. Its arguments are the `sc start` ones, which the
    /// GCS does not take.
    extern "system" fn service_entry(_argc: u32, _argv: *mut *mut u16) {
        if let Some(root) = ROOT.get() {
            run_service(root);
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Phase {
        Starting,
        Running,
        Stopping,
        Stopped,
    }

    struct Status {
        handle: ServiceStatusHandle,
        /// The phase and its checkpoint.
        phase: Mutex<(Phase, u32)>,
    }

    impl Status {
        fn enter(&self, phase: Phase) {
            let mut current = self.phase.lock().expect("service status lock");
            if current.0 == Phase::Stopped {
                return;
            }
            *current = (phase, 0);
            self.report(phase, 0, ServiceExitCode::NO_ERROR);
        }

        fn tick(&self) {
            let mut current = self.phase.lock().expect("service status lock");
            if matches!(current.0, Phase::Starting | Phase::Stopping) {
                current.1 += 1;
                self.report(current.0, current.1, ServiceExitCode::NO_ERROR);
            }
        }

        fn stopped(&self, exit: ServiceExitCode) {
            let mut current = self.phase.lock().expect("service status lock");
            *current = (Phase::Stopped, 0);
            self.report(Phase::Stopped, 0, exit);
        }

        fn report(&self, phase: Phase, checkpoint: u32, exit_code: ServiceExitCode) {
            let (current_state, controls_accepted, wait_hint) = match phase {
                // A shutdown now kills the process; the restore journal resumes on the next start.
                Phase::Starting => (
                    ServiceState::StartPending,
                    ServiceControlAccept::empty(),
                    PENDING_HINT,
                ),
                Phase::Running => (
                    ServiceState::Running,
                    ServiceControlAccept::STOP | ServiceControlAccept::PRESHUTDOWN,
                    Duration::ZERO,
                ),
                Phase::Stopping => (
                    ServiceState::StopPending,
                    ServiceControlAccept::empty(),
                    PENDING_HINT,
                ),
                Phase::Stopped => (
                    ServiceState::Stopped,
                    ServiceControlAccept::empty(),
                    Duration::ZERO,
                ),
            };
            let _ = self.handle.set_service_status(ServiceStatus {
                service_type: ServiceType::OWN_PROCESS,
                current_state,
                controls_accepted,
                exit_code,
                checkpoint,
                wait_hint,
                process_id: None,
            });
        }
    }

    fn run_service(root: &Path) {
        let (stop, stop_requested) = watch::channel(false);
        let handler = move |control| match control {
            ServiceControl::Stop | ServiceControl::Preshutdown => {
                let _ = stop.send(true);
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        };
        let Ok(handle) = service_control_handler::register(SERVICE_NAME, handler) else {
            return;
        };
        let status = Arc::new(Status {
            handle,
            phase: Mutex::new((Phase::Starting, 0)),
        });
        status.enter(Phase::Starting);

        let (ticks_end, ticks) = mpsc::channel::<()>();
        let ticker = std::thread::spawn({
            let status = Arc::clone(&status);
            move || {
                while let Err(RecvTimeoutError::Timeout) = ticks.recv_timeout(CHECKPOINT) {
                    status.tick();
                }
            }
        });

        let stopping = {
            let status = Arc::clone(&status);
            let mut stop_requested = stop_requested;
            async move {
                let _ = stop_requested.wait_for(|requested| *requested).await;
                status.enter(Phase::Stopping);
            }
        };
        let locked = {
            let status = Arc::clone(&status);
            move || status.enter(Phase::Running)
        };
        let result = crate::run(crate::serve(root, stopping, locked));

        drop(ticks_end);
        let _ = ticker.join();
        status.stopped(exit_code(&result));
    }

    fn exit_code(result: &Result<Stopped, Error>) -> ServiceExitCode {
        match result {
            Ok(Stopped::Done) => ServiceExitCode::NO_ERROR,
            Ok(Stopped::ForRestart) => ServiceExitCode::ServiceSpecific(RESTART),
            Err(_) => ServiceExitCode::ServiceSpecific(FAILED),
        }
    }
}
