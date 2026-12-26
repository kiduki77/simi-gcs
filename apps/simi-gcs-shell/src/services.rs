//! The `SimiGCS` service as the shell sees it: its state and a start request. The shell has no
//! way to stop or pause it. Quitting the shell leaves the service running, so links, failsafes
//! and recording go on (G8-05).

use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    Stopped,
    StartPending,
    StopPending,
    Running,
    /// Paused, or a state change in flight the shell does not wait on.
    Other,
}

/// Why the service is not running. Each has its own tray text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceError {
    /// The operator may not start the service: the installer did not grant `SERVICE_START`.
    AccessDenied,
    NotInstalled,
    Disabled,
    TimedOut,
    /// The service stopped again while it was starting.
    StoppedAfterStart,
    Os(i32),
}

impl ServiceError {
    pub fn of_os(code: i32) -> ServiceError {
        const ERROR_ACCESS_DENIED: i32 = 5;
        const ERROR_SERVICE_DISABLED: i32 = 1058;
        const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
        match code {
            ERROR_ACCESS_DENIED => ServiceError::AccessDenied,
            ERROR_SERVICE_DOES_NOT_EXIST => ServiceError::NotInstalled,
            ERROR_SERVICE_DISABLED => ServiceError::Disabled,
            other => ServiceError::Os(other),
        }
    }
}

/// What the shell may ask of the service manager.
pub trait ServiceControl: Send + Sync {
    fn state(&self) -> Result<RunState, ServiceError>;
    /// Asks the service to start. Already running is not an error.
    fn start(&self) -> Result<(), ServiceError>;
}

#[derive(Debug, Clone, Copy)]
pub struct Pacing {
    pub poll: Duration,
    pub give_up: Duration,
}

impl Pacing {
    /// The service's own start timeout is 60 s; the shell waits a little longer.
    pub const PRODUCT: Pacing = Pacing {
        poll: Duration::from_millis(500),
        give_up: Duration::from_secs(90),
    };
}

/// Starts the service unless it runs, and waits until it does.
pub async fn bring_up(control: &dyn ServiceControl, pacing: Pacing) -> Result<(), ServiceError> {
    let began = tokio::time::Instant::now();
    let mut state = control.state()?;
    if state == RunState::StopPending {
        state = wait_until(control, pacing, began, RunState::Stopped).await?;
    }
    match state {
        RunState::Running => return Ok(()),
        RunState::StartPending => {}
        _ => control.start()?,
    }
    wait_until(control, pacing, began, RunState::Running)
        .await
        .map(drop)
}

async fn wait_until(
    control: &dyn ServiceControl,
    pacing: Pacing,
    began: tokio::time::Instant,
    target: RunState,
) -> Result<RunState, ServiceError> {
    loop {
        let state = control.state()?;
        if state == target {
            return Ok(state);
        }
        if target == RunState::Running && state == RunState::Stopped {
            return Err(ServiceError::StoppedAfterStart);
        }
        if began.elapsed() >= pacing.give_up {
            return Err(ServiceError::TimedOut);
        }
        tokio::time::sleep(pacing.poll).await;
    }
}

/// The Windows service manager, opened with only what the operator needs.
#[cfg(windows)]
pub struct Scm;

#[cfg(windows)]
impl Scm {
    fn open(
        access: windows_service::service::ServiceAccess,
    ) -> Result<windows_service::service::Service, ServiceError> {
        use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .map_err(error_of)?;
        manager
            .open_service(crate::pipe::SERVICE_NAME, access)
            .map_err(error_of)
    }
}

#[cfg(windows)]
fn error_of(error: windows_service::Error) -> ServiceError {
    match error {
        windows_service::Error::Winapi(error) => {
            ServiceError::of_os(error.raw_os_error().unwrap_or(-1))
        }
        _ => ServiceError::Os(-1),
    }
}

#[cfg(windows)]
impl ServiceControl for Scm {
    fn state(&self) -> Result<RunState, ServiceError> {
        use windows_service::service::{ServiceAccess, ServiceState};

        let status = Scm::open(ServiceAccess::QUERY_STATUS)?
            .query_status()
            .map_err(error_of)?;
        Ok(match status.current_state {
            ServiceState::Stopped => RunState::Stopped,
            ServiceState::StartPending => RunState::StartPending,
            ServiceState::StopPending => RunState::StopPending,
            ServiceState::Running => RunState::Running,
            _ => RunState::Other,
        })
    }

    fn start(&self) -> Result<(), ServiceError> {
        use windows_service::service::ServiceAccess;

        const ERROR_SERVICE_ALREADY_RUNNING: i32 = 1056;
        match Scm::open(ServiceAccess::START)?.start::<&std::ffi::OsStr>(&[]) {
            Ok(()) => Ok(()),
            Err(windows_service::Error::Winapi(error))
                if error.raw_os_error() == Some(ERROR_SERVICE_ALREADY_RUNNING) =>
            {
                Ok(())
            }
            Err(error) => Err(error_of(error)),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Call {
        State,
        Start,
    }

    #[derive(Clone, Copy)]
    pub(crate) enum OnStart {
        Runs,
        Dies,
        Hangs,
        Denied,
    }

    /// A service manager whose service is in `state` and does `on_start` when started. Every
    /// call it gets is kept.
    pub(crate) struct FakeScm {
        state: Mutex<Result<RunState, ServiceError>>,
        on_start: OnStart,
        pub(crate) calls: Mutex<Vec<Call>>,
    }

    impl FakeScm {
        pub(crate) fn new(state: Result<RunState, ServiceError>, on_start: OnStart) -> FakeScm {
            FakeScm {
                state: Mutex::new(state),
                on_start,
                calls: Mutex::new(Vec::new()),
            }
        }

        pub(crate) fn calls(&self) -> Vec<Call> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl ServiceControl for FakeScm {
        fn state(&self) -> Result<RunState, ServiceError> {
            self.calls.lock().unwrap().push(Call::State);
            let mut state = self.state.lock().unwrap();
            let now = *state;
            // A pending state settles by the next look.
            match now {
                Ok(RunState::StartPending) => *state = Ok(RunState::Running),
                Ok(RunState::StopPending) => *state = Ok(RunState::Stopped),
                _ => {}
            }
            now
        }

        fn start(&self) -> Result<(), ServiceError> {
            self.calls.lock().unwrap().push(Call::Start);
            let mut state = self.state.lock().unwrap();
            match self.on_start {
                OnStart::Runs => *state = Ok(RunState::StartPending),
                OnStart::Dies => *state = Ok(RunState::Stopped),
                OnStart::Hangs => *state = Ok(RunState::Other),
                OnStart::Denied => return Err(ServiceError::AccessDenied),
            }
            Ok(())
        }
    }

    async fn up(scm: &FakeScm) -> Result<(), ServiceError> {
        bring_up(scm, Pacing::PRODUCT).await
    }

    #[tokio::test(start_paused = true)]
    async fn a_stopped_service_is_started_and_waited_for() {
        let scm = FakeScm::new(Ok(RunState::Stopped), OnStart::Runs);
        assert_eq!(up(&scm).await, Ok(()));
        assert_eq!(
            scm.calls(),
            [Call::State, Call::Start, Call::State, Call::State]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_running_or_starting_service_is_not_started_again() {
        let scm = FakeScm::new(Ok(RunState::Running), OnStart::Runs);
        assert_eq!(up(&scm).await, Ok(()));
        assert_eq!(scm.calls(), [Call::State]);

        let scm = FakeScm::new(Ok(RunState::StartPending), OnStart::Runs);
        assert_eq!(up(&scm).await, Ok(()));
        assert!(!scm.calls().contains(&Call::Start));
    }

    #[tokio::test(start_paused = true)]
    async fn a_stopping_service_is_started_once_it_stopped() {
        let scm = FakeScm::new(Ok(RunState::StopPending), OnStart::Runs);
        assert_eq!(up(&scm).await, Ok(()));
        assert_eq!(
            scm.calls()
                .iter()
                .filter(|call| **call == Call::Start)
                .count(),
            1
        );
    }

    #[tokio::test(start_paused = true)]
    async fn each_failure_keeps_its_reason() {
        let cases = [
            (
                Ok(RunState::Stopped),
                OnStart::Denied,
                ServiceError::AccessDenied,
            ),
            (
                Err(ServiceError::NotInstalled),
                OnStart::Runs,
                ServiceError::NotInstalled,
            ),
            (
                Ok(RunState::Stopped),
                OnStart::Dies,
                ServiceError::StoppedAfterStart,
            ),
            (
                Ok(RunState::Stopped),
                OnStart::Hangs,
                ServiceError::TimedOut,
            ),
        ];
        for (state, on_start, expected) in cases {
            let scm = FakeScm::new(state, on_start);
            assert_eq!(up(&scm).await, Err(expected));
        }
    }

    #[test]
    fn os_codes_map_to_their_reasons() {
        assert_eq!(ServiceError::of_os(5), ServiceError::AccessDenied);
        assert_eq!(ServiceError::of_os(1060), ServiceError::NotInstalled);
        assert_eq!(ServiceError::of_os(1058), ServiceError::Disabled);
        assert_eq!(ServiceError::of_os(1051), ServiceError::Os(1051));
    }
}
