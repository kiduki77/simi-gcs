//! The quit check (G8-05, spec PLT-42): before the shell closes it asks the server on this PC
//! whether a vehicle may be flying. Only an explicit `clear` closes it without asking.

use std::fmt::Write as _;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::lifecycle::Event;

/// The server's quit-check route.
pub const QUIT_CHECK_PATH: &str = "/api/platform/v1/quit-check";
/// How long the whole exchange may take: connect, write and every read together.
pub const QUIT_PROBE_DEADLINE: Duration = Duration::from_secs(3);
/// The longest body the probe reads. 255 named blockers fit about three times over.
const BODY_CAP: usize = 256 * 1024;
const HEAD_CAP: usize = 16 * 1024;
/// How many blockers the dialog names; the rest are counted.
pub const PROMPT_BLOCKERS: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuitReason {
    Armed,
    ArmedUnknown,
    Stale,
    LinkLost,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuitBlocker {
    pub sysid: u8,
    pub name: String,
    pub reason: QuitReason,
}

/// A well-formed answer of the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuitAnswer {
    Clear,
    Confirm {
        blockers: Vec<QuitBlocker>,
        links_settling: bool,
    },
}

/// The server's body as it is on the wire, before the rule that a `confirm` names something.
#[derive(Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case", deny_unknown_fields)]
enum WireAnswer {
    Clear {},
    Confirm {
        blockers: Vec<QuitBlocker>,
        links_settling: bool,
    },
}

/// Why the check has no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoAnswer {
    Unreachable,
    TimedOut,
    BadStatus(u16),
    BadBody,
    /// The probe task itself failed.
    ProbeFailed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuitProbe {
    Answered(QuitAnswer),
    NoAnswer(NoAnswer),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuitDecision {
    QuitNow,
    Confirm {
        blockers: Vec<QuitBlocker>,
        links_settling: bool,
    },
    ConfirmUnverified(NoAnswer),
}

/// Asks the server on `127.0.0.1:port`, giving up at `deadline`.
pub fn check_quit(port: u16, deadline: Instant) -> QuitProbe {
    match exchange(port, deadline) {
        Ok(answer) => QuitProbe::Answered(answer),
        Err(why) => QuitProbe::NoAnswer(why),
    }
}

fn exchange(port: u16, deadline: Instant) -> Result<QuitAnswer, NoAnswer> {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&address, time_left(deadline)?)
        .map_err(|error| io_failure(&error))?;
    let request = format!(
        "GET {QUIT_CHECK_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream
        .set_write_timeout(Some(time_left(deadline)?))
        .map_err(|error| io_failure(&error))?;
    stream
        .write_all(request.as_bytes())
        .map_err(|error| io_failure(&error))?;

    let mut received = Vec::new();
    let head_end = loop {
        if let Some(at) = received.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
        if received.len() > HEAD_CAP {
            return Err(NoAnswer::BadBody);
        }
        read_some(&mut stream, &mut received, deadline)?;
    };
    let length = parse_head(&received[..head_end])?;
    let mut body = received.split_off(head_end);
    while body.len() < length {
        if body.len() > BODY_CAP {
            return Err(NoAnswer::BadBody);
        }
        read_some(&mut stream, &mut body, deadline)?;
    }
    if body.len() != length || length > BODY_CAP {
        return Err(NoAnswer::BadBody);
    }
    parse_body(&body)
}

fn time_left(deadline: Instant) -> Result<Duration, NoAnswer> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        Err(NoAnswer::TimedOut)
    } else {
        Ok(left)
    }
}

fn io_failure(error: &io::Error) -> NoAnswer {
    match error.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => NoAnswer::TimedOut,
        _ => NoAnswer::Unreachable,
    }
}

/// Reads what has arrived into `into`, with the socket timeout set to the time left, so the
/// deadline bounds the whole exchange however the server paces its bytes. The end of the stream
/// before the response is whole is a bad body.
fn read_some(
    stream: &mut TcpStream,
    into: &mut Vec<u8>,
    deadline: Instant,
) -> Result<(), NoAnswer> {
    let mut chunk = [0u8; 8 * 1024];
    loop {
        stream
            .set_read_timeout(Some(time_left(deadline)?))
            .map_err(|error| io_failure(&error))?;
        match stream.read(&mut chunk) {
            Ok(0) => return Err(NoAnswer::BadBody),
            Ok(read) => {
                into.extend_from_slice(&chunk[..read]);
                return Ok(());
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(io_failure(&error)),
        }
    }
}

/// The body length a `200` head declares. Anything but one `Content-Length` and no
/// `Transfer-Encoding` is a bad body.
fn parse_head(head: &[u8]) -> Result<usize, NoAnswer> {
    let head = std::str::from_utf8(head).map_err(|_| NoAnswer::BadBody)?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut parts = status_line.splitn(3, ' ');
    let (Some("HTTP/1.1" | "HTTP/1.0"), Some(code)) = (parts.next(), parts.next()) else {
        return Err(NoAnswer::BadBody);
    };
    let code: u16 = match code.as_bytes() {
        [b'1'..=b'5', b'0'..=b'9', b'0'..=b'9'] => code.parse().map_err(|_| NoAnswer::BadBody)?,
        _ => return Err(NoAnswer::BadBody),
    };
    if code != 200 {
        return Err(NoAnswer::BadStatus(code));
    }
    let mut length = None;
    for line in lines.filter(|line| !line.is_empty()) {
        let (name, value) = line.split_once(':').ok_or(NoAnswer::BadBody)?;
        let name = name.trim().to_ascii_lowercase();
        if name == "transfer-encoding" {
            return Err(NoAnswer::BadBody);
        }
        if name == "content-length" {
            let value = value.trim();
            if length.is_some() || value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(NoAnswer::BadBody);
            }
            length = Some(value.parse().map_err(|_| NoAnswer::BadBody)?);
        }
    }
    length.ok_or(NoAnswer::BadBody)
}

fn parse_body(body: &[u8]) -> Result<QuitAnswer, NoAnswer> {
    match serde_json::from_slice(body).map_err(|_| NoAnswer::BadBody)? {
        WireAnswer::Clear {} => Ok(QuitAnswer::Clear),
        WireAnswer::Confirm {
            blockers,
            links_settling,
        } if !blockers.is_empty() || links_settling => Ok(QuitAnswer::Confirm {
            blockers,
            links_settling,
        }),
        WireAnswer::Confirm { .. } => Err(NoAnswer::BadBody),
    }
}

pub fn decide_quit(probe: QuitProbe) -> QuitDecision {
    match probe {
        QuitProbe::Answered(QuitAnswer::Clear) => QuitDecision::QuitNow,
        QuitProbe::Answered(QuitAnswer::Confirm {
            blockers,
            links_settling,
        }) => QuitDecision::Confirm {
            blockers,
            links_settling,
        },
        QuitProbe::NoAnswer(why) => QuitDecision::ConfirmUnverified(why),
    }
}

/// The event a finished probe task gives, whether it returned or failed.
pub fn probe_finished<E>(joined: Result<QuitProbe, E>) -> Event {
    Event::QuitChecked(joined.unwrap_or(QuitProbe::NoAnswer(NoAnswer::ProbeFailed)))
}

/// The quit dialog's callback, called exactly once: with the operator's answer, or with `false`
/// when it is dropped unanswered.
pub struct OneAnswer<F: FnOnce(bool)> {
    callback: Option<F>,
}

impl<F: FnOnce(bool)> OneAnswer<F> {
    pub fn new(callback: F) -> OneAnswer<F> {
        OneAnswer {
            callback: Some(callback),
        }
    }

    pub fn answer(mut self, confirmed: bool) {
        if let Some(callback) = self.callback.take() {
            callback(confirmed);
        }
    }
}

impl<F: FnOnce(bool)> Drop for OneAnswer<F> {
    fn drop(&mut self) {
        if let Some(callback) = self.callback.take() {
            callback(false);
        }
    }
}

const SERVICE_KEEPS_RUNNING: &str = "셸을 종료해도 GCS 서비스는 멈추지 않습니다.";

/// The quit dialog's text for `decision`.
pub fn quit_prompt(decision: &QuitDecision) -> String {
    let mut text = String::new();
    match decision {
        QuitDecision::QuitNow => {}
        QuitDecision::Confirm {
            blockers,
            links_settling,
        } => {
            if !blockers.is_empty() {
                text.push_str("시동이 걸렸거나 상태를 확인할 수 없는 기체가 있습니다.\n");
                for blocker in blockers.iter().take(PROMPT_BLOCKERS) {
                    let _ = writeln!(
                        text,
                        "- {} ({}번): {}",
                        blocker.name,
                        blocker.sysid,
                        reason_text(blocker.reason)
                    );
                }
                if let Some(more) = blockers
                    .len()
                    .checked_sub(PROMPT_BLOCKERS)
                    .filter(|n| *n > 0)
                {
                    let _ = writeln!(text, "외 {more}대");
                }
                text.push('\n');
            }
            if *links_settling {
                text.push_str(
                    "기체 링크를 아직 모두 확인하지 못했습니다. 비행 중인 기체가 더 있을 수 있습니다.\n\n",
                );
            }
            text.push_str(SERVICE_KEEPS_RUNNING);
            text.push_str(" 링크, 페일세이프, 기록은 서비스가 계속 이어 갑니다.\n");
        }
        QuitDecision::ConfirmUnverified(why) => {
            text.push_str(unverified_text(*why));
            text.push_str("\n비행 중인 기체가 있는지 확인하지 못했습니다.\n\n");
            text.push_str(SERVICE_KEEPS_RUNNING);
            text.push('\n');
        }
    }
    text.push_str("Simi GCS 셸을 종료할까요?");
    text
}

fn reason_text(reason: QuitReason) -> &'static str {
    match reason {
        QuitReason::Armed => "시동 걸림",
        QuitReason::ArmedUnknown => "시동 상태를 알 수 없음",
        QuitReason::Stale => "상태 정보가 오래됨",
        QuitReason::LinkLost => "링크 끊김",
    }
}

fn unverified_text(why: NoAnswer) -> &'static str {
    match why {
        NoAnswer::Unreachable | NoAnswer::TimedOut => "GCS 서버가 응답하지 않았습니다.",
        NoAnswer::BadStatus(_) | NoAnswer::BadBody => "GCS 서버의 응답을 읽지 못했습니다.",
        NoAnswer::ProbeFailed => "종료 전 확인을 실행하지 못했습니다.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocker(sysid: u8) -> QuitBlocker {
        QuitBlocker {
            sysid,
            name: format!("정찰{sysid}"),
            reason: QuitReason::Armed,
        }
    }

    /// H10: a full fleet names the first few vehicles and counts the rest.
    #[test]
    fn the_prompt_caps_the_vehicle_list() {
        let prompt = quit_prompt(&QuitDecision::Confirm {
            blockers: (1..=255).map(blocker).collect(),
            links_settling: false,
        });
        assert!(prompt.contains("- 정찰1 (1번): 시동 걸림"), "{prompt}");
        assert!(
            prompt.contains(&format!("- 정찰{PROMPT_BLOCKERS} ")),
            "{prompt}"
        );
        assert!(
            !prompt.contains(&format!("- 정찰{} ", PROMPT_BLOCKERS + 1)),
            "{prompt}"
        );
        assert!(
            prompt.contains(&format!("외 {}대", 255 - PROMPT_BLOCKERS)),
            "{prompt}"
        );
        assert_eq!(
            prompt.lines().filter(|line| line.starts_with("- ")).count(),
            PROMPT_BLOCKERS
        );

        let exactly = quit_prompt(&QuitDecision::Confirm {
            blockers: (1..=PROMPT_BLOCKERS as u8).map(blocker).collect(),
            links_settling: false,
        });
        assert!(!exactly.contains('외'), "{exactly}");
    }

    #[test]
    fn every_prompt_says_the_service_keeps_running() {
        for decision in [
            QuitDecision::Confirm {
                blockers: vec![blocker(2)],
                links_settling: false,
            },
            QuitDecision::Confirm {
                blockers: Vec::new(),
                links_settling: true,
            },
            QuitDecision::ConfirmUnverified(NoAnswer::Unreachable),
            QuitDecision::ConfirmUnverified(NoAnswer::ProbeFailed),
        ] {
            let prompt = quit_prompt(&decision);
            assert!(prompt.contains(SERVICE_KEEPS_RUNNING), "{prompt}");
            assert!(prompt.ends_with("종료할까요?"), "{prompt}");
        }
        let settling = quit_prompt(&QuitDecision::Confirm {
            blockers: Vec::new(),
            links_settling: true,
        });
        assert!(settling.contains("확인하지 못했습니다"), "{settling}");
        let unverified = quit_prompt(&QuitDecision::ConfirmUnverified(NoAnswer::TimedOut));
        assert!(unverified.contains("응답하지 않았습니다"), "{unverified}");
    }

    #[test]
    fn the_body_is_an_allowlist() {
        assert_eq!(parse_body(br#"{"verdict":"clear"}"#), Ok(QuitAnswer::Clear));
        for body in [
            r#"{"verdict":"clear","extra":1}"#,
            r#"{"verdict":"confirm","blockers":[{"sysid":2,"name":"a","reason":"armed","x":1}],"links_settling":false}"#,
            r#"{"verdict":"confirm","blockers":[{"sysid":256,"name":"a","reason":"armed"}],"links_settling":false}"#,
            r#"{"verdict":"confirm","links_settling":true}"#,
            r#"{"blockers":[],"links_settling":true}"#,
            r#"{"verdict":"clear","verdict":"clear"}"#,
            "[]",
            "",
        ] {
            assert_eq!(
                parse_body(body.as_bytes()),
                Err(NoAnswer::BadBody),
                "{body}"
            );
        }
    }

    #[test]
    fn the_head_needs_one_length_and_no_transfer_encoding() {
        assert_eq!(
            parse_head(b"HTTP/1.1 200 OK\r\nContent-Length: 19\r\n\r\n"),
            Ok(19)
        );
        assert_eq!(
            parse_head(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n"),
            Err(NoAnswer::BadStatus(404))
        );
        for head in [
            &b"HTTP/1.1 200 OK\r\n\r\n"[..],
            b"HTTP/1.1 200 OK\r\ncontent-length: 1\r\ncontent-length: 1\r\n\r\n",
            b"HTTP/1.1 200 OK\r\ncontent-length: +1\r\n\r\n",
            b"HTTP/1.1 200 OK\r\ncontent-length: 1\r\ntransfer-encoding: identity\r\n\r\n",
            b"HTTP/2 200 OK\r\ncontent-length: 1\r\n\r\n",
            b"HTTP/1.1 2000 OK\r\ncontent-length: 1\r\n\r\n",
            b"garbage\r\n\r\n",
        ] {
            assert_eq!(
                parse_head(head),
                Err(NoAnswer::BadBody),
                "{}",
                String::from_utf8_lossy(head)
            );
        }
    }
}
