//! What the shell is doing, and what it shows for it. The window opens on the GCS app once the
//! server answers; until then, and on a failure, the tray tooltip and a notification say why.
//! Quit closes the shell only. It never stops or pauses `SimiGCS`.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::Duration;

use crate::quit::{QuitDecision, QuitProbe, decide_quit};
use crate::services::ServiceError;

/// How long one look at the server may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// The server's liveness route.
pub const LIVE_PATH: &str = "/api/platform/v1/health/live";
/// The GCS app the window opens.
pub const APP_PATH: &str = "/gcs/";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    StartingService,
    WaitingForServer,
    Ready,
    ServiceFailed(ServiceError),
    /// The service runs, but the server has not answered for a long time.
    ServerSilent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    ServiceRunning,
    ServiceFailed(ServiceError),
    ServerAnswered,
    ServerSilent,
    /// The bridge pipe could not be made: another shell has it, or another process took the name.
    BridgeUnavailable,
    QuitRequested,
    /// The quit check this quit request started has finished.
    QuitChecked(QuitProbe),
    /// The operator answered the quit dialog.
    QuitAnswered {
        confirmed: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    WatchServer,
    /// Run the quit check.
    CheckQuit,
    /// Show the quit dialog.
    AskToQuit(QuitDecision),
    OpenApp,
    Tooltip(String),
    Notify(&'static str),
    Exit,
}

/// Where a quit request is. A check result is taken only while `Checking`, and a dialog answer
/// only while `Confirming`, so a stale one never closes the shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuitPhase {
    Idle,
    Checking,
    Confirming,
}

/// The shell's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shell {
    pub phase: Phase,
    pub bridge: bool,
    quit: QuitPhase,
}

impl Default for Shell {
    fn default() -> Shell {
        Shell {
            phase: Phase::StartingService,
            bridge: true,
            quit: QuitPhase::Idle,
        }
    }
}

impl Shell {
    pub fn step(&mut self, event: Event) -> Vec<Effect> {
        let mut effects = Vec::new();
        match event {
            Event::ServiceRunning => {
                self.phase = Phase::WaitingForServer;
                effects.push(Effect::WatchServer);
            }
            Event::ServiceFailed(error) => {
                self.phase = Phase::ServiceFailed(error);
                effects.push(Effect::Notify(service_text(error)));
            }
            Event::ServerAnswered => {
                if self.phase != Phase::Ready {
                    self.phase = Phase::Ready;
                    effects.push(Effect::OpenApp);
                }
            }
            Event::ServerSilent => {
                if self.phase == Phase::WaitingForServer {
                    self.phase = Phase::ServerSilent;
                    effects.push(Effect::Notify(SERVER_SILENT));
                }
            }
            Event::BridgeUnavailable => {
                self.bridge = false;
                effects.push(Effect::Notify(NO_BRIDGE));
            }
            Event::QuitRequested => {
                if self.quit == QuitPhase::Idle {
                    self.quit = QuitPhase::Checking;
                    effects.push(Effect::CheckQuit);
                }
            }
            Event::QuitChecked(probe) => {
                if self.quit == QuitPhase::Checking {
                    match decide_quit(probe) {
                        QuitDecision::QuitNow => return vec![Effect::Exit],
                        decision => {
                            self.quit = QuitPhase::Confirming;
                            effects.push(Effect::AskToQuit(decision));
                        }
                    }
                }
            }
            Event::QuitAnswered { confirmed } => {
                if self.quit == QuitPhase::Confirming {
                    if confirmed {
                        return vec![Effect::Exit];
                    }
                    self.quit = QuitPhase::Idle;
                }
            }
        }
        effects.push(Effect::Tooltip(self.tooltip()));
        effects
    }

    pub fn tooltip(&self) -> String {
        let phase = match self.phase {
            Phase::StartingService => "GCS 서비스를 시작하는 중입니다.",
            Phase::WaitingForServer => "GCS 서버가 응답하기를 기다리는 중입니다.",
            Phase::Ready => "GCS가 실행 중입니다.",
            Phase::ServiceFailed(error) => service_text(error),
            Phase::ServerSilent => SERVER_SILENT,
        };
        let mut text = format!("Simi GCS\n{phase}");
        if !self.bridge {
            text.push('\n');
            text.push_str(NO_BRIDGE);
        }
        if self.quit == QuitPhase::Checking {
            text.push('\n');
            text.push_str(QUITTING);
        }
        text
    }
}

const QUITTING: &str = "종료하기 전에 기체 상태를 확인하는 중입니다.";
const SERVER_SILENT: &str = "GCS 서버가 응답하지 않습니다. 서비스 로그를 확인하세요.";
const NO_BRIDGE: &str =
    "AI 도우미 연결을 열지 못했습니다. 이 PC에서 다른 셸이 이미 실행 중일 수 있습니다.";

fn service_text(error: ServiceError) -> &'static str {
    match error {
        ServiceError::AccessDenied => "GCS 서비스를 시작할 권한이 없습니다. 설치를 복구하세요.",
        ServiceError::NotInstalled => "GCS 서비스가 설치되어 있지 않습니다.",
        ServiceError::Disabled => "GCS 서비스가 사용 안 함으로 설정되어 있습니다.",
        ServiceError::TimedOut => "GCS 서비스가 제때 시작되지 않았습니다.",
        ServiceError::StoppedAfterStart => "GCS 서비스가 시작하다가 멈췄습니다. 로그를 확인하세요.",
        ServiceError::Os(_) => "GCS 서비스를 시작하지 못했습니다.",
    }
}

/// Whether the server on this PC answers its liveness route with 200.
pub fn server_answers(port: u16) -> bool {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let Ok(mut stream) = TcpStream::connect_timeout(&address, PROBE_TIMEOUT) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(PROBE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(PROBE_TIMEOUT));
    let request =
        format!("GET {LIVE_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }
    let mut head = [0u8; 12];
    stream.read_exact(&mut head).is_ok() && head.starts_with(b"HTTP/1.") && &head[8..12] == b" 200"
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;
    use crate::quit::{QuitAnswer, QuitBlocker, QuitReason};
    use crate::services::tests::{Call, FakeScm, OnStart};
    use crate::services::{Pacing, RunState, bring_up};

    fn without_tooltips(effects: Vec<Effect>) -> Vec<Effect> {
        effects
            .into_iter()
            .filter(|effect| !matches!(effect, Effect::Tooltip(_)))
            .collect()
    }

    /// G8-05 H7, invariant I2: a confirmed quit and a clear quit add no call to the SCM.
    #[tokio::test(start_paused = true)]
    async fn quit_never_stops_the_service() {
        let armed = QuitProbe::Answered(QuitAnswer::Confirm {
            blockers: vec![QuitBlocker {
                sysid: 2,
                name: "정찰2".to_owned(),
                reason: QuitReason::Armed,
            }],
            links_settling: false,
        });
        let clear = QuitProbe::Answered(QuitAnswer::Clear);
        for (state, probe, asks) in [
            (RunState::Stopped, armed.clone(), true),
            (RunState::Running, armed, true),
            (RunState::StartPending, clear.clone(), false),
            (RunState::Running, clear, false),
        ] {
            let scm = FakeScm::new(Ok(state), OnStart::Runs);
            let mut shell = Shell::default();
            bring_up(&scm, Pacing::PRODUCT).await.unwrap();
            shell.step(Event::ServiceRunning);
            shell.step(Event::ServerAnswered);
            let before = scm.calls();
            assert_eq!(
                without_tooltips(shell.step(Event::QuitRequested)),
                [Effect::CheckQuit]
            );
            let checked = without_tooltips(shell.step(Event::QuitChecked(probe)));
            if asks {
                assert!(
                    matches!(
                        checked[..],
                        [Effect::AskToQuit(QuitDecision::Confirm { .. })]
                    ),
                    "{checked:?}"
                );
                assert_eq!(
                    without_tooltips(shell.step(Event::QuitAnswered { confirmed: true })),
                    [Effect::Exit]
                );
            } else {
                assert_eq!(checked, [Effect::Exit]);
            }
            assert_eq!(
                scm.calls(),
                before,
                "quit asks nothing of the service manager"
            );
            assert!(
                scm.calls()
                    .iter()
                    .all(|call| matches!(call, Call::State | Call::Start)),
                "the shell only reads and starts the service: {:?}",
                scm.calls()
            );
        }
    }

    #[test]
    fn the_window_opens_once_the_server_answers() {
        let mut shell = Shell::default();
        assert_eq!(
            shell.step(Event::ServiceRunning)[..1],
            [Effect::WatchServer]
        );
        assert!(shell.step(Event::ServerAnswered).contains(&Effect::OpenApp));
        assert!(
            !shell.step(Event::ServerAnswered).contains(&Effect::OpenApp),
            "a second answer opens nothing"
        );
    }

    #[test]
    fn every_failure_is_said_in_the_tray_and_a_notification() {
        let mut shell = Shell::default();
        let effects = shell.step(Event::ServiceFailed(ServiceError::AccessDenied));
        let text = service_text(ServiceError::AccessDenied);
        assert!(effects.contains(&Effect::Notify(text)));
        assert!(shell.tooltip().contains(text));

        let mut shell = Shell::default();
        shell.step(Event::ServiceRunning);
        assert!(
            shell
                .step(Event::ServerSilent)
                .contains(&Effect::Notify(SERVER_SILENT))
        );
        assert!(shell.tooltip().contains(SERVER_SILENT));

        let mut shell = Shell::default();
        assert!(
            shell
                .step(Event::BridgeUnavailable)
                .contains(&Effect::Notify(NO_BRIDGE))
        );
        shell.step(Event::ServiceRunning);
        shell.step(Event::ServerAnswered);
        assert!(
            shell.tooltip().contains(NO_BRIDGE),
            "the bridge stays named"
        );
    }

    fn serve_once(reply: &'static [u8]) -> u16 {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0u8; 1024];
                let _ = stream.read(&mut request);
                let _ = stream.write_all(reply);
            }
        });
        port
    }

    #[test]
    fn only_a_200_is_an_answer() {
        assert!(server_answers(serve_once(b"HTTP/1.1 200 OK\r\n\r\n{}")));
        assert!(!server_answers(serve_once(
            b"HTTP/1.1 503 Service Unavailable\r\n\r\n"
        )));
        assert!(!server_answers(serve_once(b"")));
    }
}
