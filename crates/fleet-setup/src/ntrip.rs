//! The NTRIP caster test (spec FLT-19). The GCS sends the request a vehicle would send and
//! waits for the first RTCM 3 frame. Every step has its own deadline, so an unreachable or
//! silent caster answers within their sum. The test runs from the GCS network, which may
//! differ from the vehicle's, and the result says so.
//!
//! The password travels only in the `Authorization` header. It is never logged and never
//! put in the result.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fmt;
use std::io;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout_at};
use utoipa::ToSchema;

/// The caster to test, as an RTK profile names it.
pub struct Caster<'a> {
    pub host: &'a str,
    pub port: u16,
    pub mountpoint: &'a str,
    pub username: &'a str,
    pub password: Option<&'a str>,
}

impl fmt::Debug for Caster<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Caster")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("mountpoint", &self.mountpoint)
            .field("username", &self.username)
            .field("password", &self.password.map(|_| "<redacted>"))
            .finish()
    }
}

/// How long each step may take.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Name lookup and TCP connect together.
    pub connect: Duration,
    /// From the request sent to the end of the response head.
    pub response: Duration,
    /// From the response head to the first whole RTCM 3 frame.
    pub first_rtcm: Duration,
}

impl Limits {
    pub const DEFAULT: Limits = Limits {
        connect: Duration::from_secs(5),
        response: Duration::from_secs(5),
        first_rtcm: Duration::from_secs(10),
    };
}

/// Where the test ran. Always the GCS: a vehicle on another network may still fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TestedFrom {
    Gcs,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct NtripTest {
    pub tested_from: TestedFrom,
    pub outcome: NtripOutcome,
    /// The caster's first response line, at most 120 characters, when it sent one.
    pub status_line: Option<String>,
    /// Body bytes received after the response head.
    pub bytes_received: u64,
    pub elapsed_ms: u64,
}

/// What the admin does next follows from the outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NtripOutcome {
    /// A whole RTCM 3 frame with a valid CRC arrived.
    FirstRtcm {
        message_type: u16,
    },
    /// The caster accepted the request but sent nothing in time. A VRS mountpoint may wait
    /// for the vehicle's position (GGA) first.
    NoData,
    /// Data arrived, but no RTCM 3 frame within the time or byte limit.
    NotRtcm,
    /// The caster refused the account (401).
    Unauthorized,
    /// The mountpoint does not exist: a 404, or the caster sent its source table.
    MountNotFound,
    Unreachable {
        reason: UnreachableReason,
    },
    TimedOut {
        step: Step,
    },
    /// Any other response; `status_line` shows it.
    UnexpectedResponse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnreachableReason {
    /// The host name did not resolve.
    UnknownHost,
    ConnectionRefused,
    /// Any other network error, before or during the exchange.
    NetworkError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    Connect,
    Response,
}

const MAX_HEAD_BYTES: usize = 8 * 1024;
/// Many times the longest RTCM 3 frame (1029 bytes), and small enough that a hostile caster
/// cannot make the frame search costly.
const MAX_BODY_BYTES: u64 = 16 * 1024;
const MAX_STATUS_CHARS: usize = 120;
const RTCM3_PREAMBLE: u8 = 0xD3;

/// Tests `caster` once. Takes at most the sum of `limits` plus scheduling slack.
pub async fn test(caster: &Caster<'_>, limits: &Limits) -> NtripTest {
    let started = Instant::now();
    let mut exchange = Exchange::default();
    let outcome = exchange.run(caster, limits).await;
    NtripTest {
        tested_from: TestedFrom::Gcs,
        outcome,
        status_line: exchange.status_line,
        bytes_received: exchange.body_bytes,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    }
}

#[derive(Default)]
struct Exchange {
    status_line: Option<String>,
    body_bytes: u64,
}

struct Head {
    code: Option<u16>,
    sourcetable: bool,
    chunked: bool,
}

impl Exchange {
    async fn run(&mut self, caster: &Caster<'_>, limits: &Limits) -> NtripOutcome {
        let deadline = Instant::now() + limits.connect;
        let mut stream = match connect(caster.host, caster.port, deadline).await {
            Ok(stream) => stream,
            Err(outcome) => return outcome,
        };

        let deadline = Instant::now() + limits.response;
        let mut buffer = Vec::new();
        let sent = timeout_at(deadline, stream.write_all(&request(caster))).await;
        match sent {
            Err(_) => {
                return NtripOutcome::TimedOut {
                    step: Step::Response,
                };
            }
            Ok(Err(_)) => return NETWORK_ERROR,
            Ok(Ok(())) => {}
        }
        let (head, body_start) = loop {
            if let Some(parsed) = parse_head(&buffer) {
                break parsed;
            }
            if buffer.len() > MAX_HEAD_BYTES {
                self.status_line = Some(status_text(&buffer));
                return NtripOutcome::UnexpectedResponse;
            }
            match read_more(&mut stream, &mut buffer, deadline).await {
                Read::Data => {}
                Read::Closed if buffer.is_empty() => return NtripOutcome::UnexpectedResponse,
                Read::Closed => {
                    self.status_line = Some(status_text(&buffer));
                    return NtripOutcome::UnexpectedResponse;
                }
                Read::TimedOut => {
                    if !buffer.is_empty() {
                        self.status_line = Some(status_text(&buffer));
                    }
                    return NtripOutcome::TimedOut {
                        step: Step::Response,
                    };
                }
                Read::Failed => return NETWORK_ERROR,
            }
        };
        self.status_line = Some(status_text(&buffer));
        if head.sourcetable {
            return NtripOutcome::MountNotFound;
        }
        match head.code {
            Some(200) => {}
            Some(401) => return NtripOutcome::Unauthorized,
            Some(404) => return NtripOutcome::MountNotFound,
            _ => return NtripOutcome::UnexpectedResponse,
        }

        let mut fresh = buffer.split_off(body_start);
        let mut chunks = head.chunked.then(Dechunker::default);
        let mut data = Vec::new();
        let mut scanner = RtcmScanner::default();
        let deadline = Instant::now() + limits.first_rtcm;
        loop {
            self.body_bytes += fresh.len() as u64;
            match &mut chunks {
                Some(chunks) => chunks.feed(&fresh, &mut data),
                None => data.extend_from_slice(&fresh),
            }
            if let Some(message_type) = scanner.scan(&data) {
                return NtripOutcome::FirstRtcm { message_type };
            }
            if self.body_bytes >= MAX_BODY_BYTES {
                return NtripOutcome::NotRtcm;
            }
            fresh.clear();
            match read_more(&mut stream, &mut fresh, deadline).await {
                Read::Data => {}
                Read::Closed | Read::TimedOut if self.body_bytes == 0 => {
                    return NtripOutcome::NoData;
                }
                Read::Closed | Read::TimedOut => return NtripOutcome::NotRtcm,
                Read::Failed => return NETWORK_ERROR,
            }
        }
    }
}

async fn connect(host: &str, port: u16, deadline: Instant) -> Result<TcpStream, NtripOutcome> {
    let timed_out = NtripOutcome::TimedOut {
        step: Step::Connect,
    };
    let addresses: Vec<_> = match timeout_at(deadline, tokio::net::lookup_host((host, port))).await
    {
        Err(_) => return Err(timed_out),
        Ok(Err(_)) => Vec::new(),
        Ok(Ok(addresses)) => addresses.collect(),
    };
    if addresses.is_empty() {
        return Err(NtripOutcome::Unreachable {
            reason: UnreachableReason::UnknownHost,
        });
    }
    let mut last_error = None;
    for address in addresses {
        match timeout_at(deadline, TcpStream::connect(address)).await {
            Err(_) => return Err(timed_out),
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(error)) => last_error = Some(error),
        }
    }
    let refused = last_error.is_some_and(|error| error.kind() == io::ErrorKind::ConnectionRefused);
    Err(NtripOutcome::Unreachable {
        reason: if refused {
            UnreachableReason::ConnectionRefused
        } else {
            UnreachableReason::NetworkError
        },
    })
}

const NETWORK_ERROR: NtripOutcome = NtripOutcome::Unreachable {
    reason: UnreachableReason::NetworkError,
};

enum Read {
    Data,
    Closed,
    TimedOut,
    Failed,
}

async fn read_more(stream: &mut TcpStream, buffer: &mut Vec<u8>, deadline: Instant) -> Read {
    let mut chunk = [0u8; 4096];
    match timeout_at(deadline, stream.read(&mut chunk)).await {
        Err(_) => Read::TimedOut,
        Ok(Ok(0)) => Read::Closed,
        Ok(Ok(n)) => {
            buffer.extend_from_slice(&chunk[..n]);
            Read::Data
        }
        Ok(Err(_)) => Read::Failed,
    }
}

/// The NTRIP 2.0 request. NTRIP 1.0 casters answer it too.
fn request(caster: &Caster<'_>) -> Vec<u8> {
    let mut request = format!(
        "GET /{} HTTP/1.1\r\nHost: {}:{}\r\nNtrip-Version: Ntrip/2.0\r\n\
         User-Agent: NTRIP simi-gcs/{}\r\nConnection: close\r\n",
        caster.mountpoint,
        caster.host,
        caster.port,
        env!("CARGO_PKG_VERSION"),
    );
    if !caster.username.is_empty() || caster.password.is_some() {
        let credentials = format!("{}:{}", caster.username, caster.password.unwrap_or(""));
        request.push_str("Authorization: Basic ");
        request.push_str(&BASE64.encode(credentials));
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    request.into_bytes()
}

/// The response head and where the body starts, once the head is complete. NTRIP 1.0 answers
/// `ICY 200 OK` and may start the data right after that line; HTTP answers end their head
/// with an empty line.
fn parse_head(buffer: &[u8]) -> Option<(Head, usize)> {
    let line_end = buffer.windows(2).position(|pair| pair == b"\r\n")?;
    let status = String::from_utf8_lossy(&buffer[..line_end]);
    let code = status
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok());
    if status.starts_with("SOURCETABLE") {
        return Some((
            Head {
                code,
                sourcetable: true,
                chunked: false,
            },
            line_end + 2,
        ));
    }
    if !status.starts_with("HTTP/") {
        let mut body_start = line_end + 2;
        if buffer[body_start..].starts_with(b"\r\n") {
            body_start += 2;
        }
        return Some((
            Head {
                code,
                sourcetable: false,
                chunked: false,
            },
            body_start,
        ));
    }
    let head_end = buffer.windows(4).position(|four| four == b"\r\n\r\n")?;
    // A head with no header lines ends where the status line does.
    let headers = buffer.get(line_end + 2..head_end).unwrap_or_default();
    let headers = String::from_utf8_lossy(headers).to_ascii_lowercase();
    let header = |name: &str| {
        headers.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key.trim() == name).then(|| value.trim().to_owned())
        })
    };
    Some((
        Head {
            code,
            sourcetable: header("content-type").is_some_and(|value| value.contains("sourcetable")),
            chunked: header("transfer-encoding").is_some_and(|value| value.contains("chunked")),
        },
        head_end + 4,
    ))
}

fn status_text(buffer: &[u8]) -> String {
    let line_end = buffer
        .windows(2)
        .position(|pair| pair == b"\r\n")
        .unwrap_or(buffer.len());
    buffer[..line_end]
        .iter()
        .map(|&byte| char::from(byte))
        .filter(|c| !c.is_control())
        .take(MAX_STATUS_CHARS)
        .collect()
}

/// Decodes a chunked body as it arrives. A malformed size line ends the data.
enum Dechunker {
    Size(Vec<u8>),
    Data(usize),
    /// The CRLF after a chunk's data; its bytes are not checked.
    DataEnd(u8),
    Done,
}

impl Default for Dechunker {
    fn default() -> Self {
        Dechunker::Size(Vec::new())
    }
}

const MAX_SIZE_LINE_BYTES: usize = 64;

impl Dechunker {
    fn feed(&mut self, mut input: &[u8], data: &mut Vec<u8>) {
        while let Some((&byte, rest)) = input.split_first() {
            match self {
                Dechunker::Size(line) => {
                    input = rest;
                    line.push(byte);
                    if line.ends_with(b"\r\n") {
                        *self = match chunk_size(&line[..line.len() - 2]) {
                            Some(0) | None => Dechunker::Done,
                            Some(size) => Dechunker::Data(size),
                        };
                    } else if line.len() > MAX_SIZE_LINE_BYTES {
                        *self = Dechunker::Done;
                    }
                }
                Dechunker::Data(left) => {
                    let take = (*left).min(input.len());
                    data.extend_from_slice(&input[..take]);
                    input = &input[take..];
                    *left -= take;
                    if *left == 0 {
                        *self = Dechunker::DataEnd(2);
                    }
                }
                Dechunker::DataEnd(left) => {
                    input = rest;
                    *left -= 1;
                    if *left == 0 {
                        *self = Dechunker::default();
                    }
                }
                Dechunker::Done => return,
            }
        }
    }
}

fn chunk_size(line: &[u8]) -> Option<usize> {
    let line = String::from_utf8_lossy(line);
    let size = line.split(';').next().unwrap_or_default().trim();
    usize::from_str_radix(size, 16).ok()
}

/// Finds the first RTCM 3 frame with a valid CRC-24Q in data that grows between calls. Each
/// start position is examined once and each candidate frame checked once, so the work over a
/// whole body stays linear in its length times the longest frame.
#[derive(Default)]
struct RtcmScanner {
    /// The first start position not yet examined.
    scan_from: usize,
    /// Candidates whose frame has not fully arrived, as `(end, start)`, nearest end first.
    waiting: BinaryHeap<Reverse<(usize, usize)>>,
}

impl RtcmScanner {
    fn scan(&mut self, data: &[u8]) -> Option<u16> {
        while let Some(&Reverse((end, start))) = self.waiting.peek() {
            if end > data.len() {
                break;
            }
            self.waiting.pop();
            if let Some(message_type) = checked_frame(&data[start..end]) {
                return Some(message_type);
            }
        }
        while self.scan_from < data.len() {
            let start = self.scan_from;
            match frame_len(&data[start..]) {
                Candidate::Incomplete => return None,
                Candidate::No => {}
                Candidate::Frame(len) if start + len <= data.len() => {
                    if let Some(message_type) = checked_frame(&data[start..start + len]) {
                        return Some(message_type);
                    }
                }
                Candidate::Frame(len) => self.waiting.push(Reverse((start + len, start))),
            }
            self.scan_from += 1;
        }
        None
    }
}

enum Candidate {
    No,
    /// A preamble with too few bytes after it to read the length.
    Incomplete,
    /// The whole frame's length, header and CRC included.
    Frame(usize),
}

fn frame_len(from: &[u8]) -> Candidate {
    match from {
        [RTCM3_PREAMBLE] | [RTCM3_PREAMBLE, _] => Candidate::Incomplete,
        [RTCM3_PREAMBLE, high, low, ..] if high & 0xFC == 0 => {
            let length = usize::from(high & 0x03) << 8 | usize::from(*low);
            if length < 2 {
                Candidate::No
            } else {
                Candidate::Frame(3 + length + 3)
            }
        }
        _ => Candidate::No,
    }
}

/// The message type of `frame` when its CRC-24Q checks out.
fn checked_frame(frame: &[u8]) -> Option<u16> {
    let (body, crc) = frame.split_at(frame.len() - 3);
    let crc = u32::from(crc[0]) << 16 | u32::from(crc[1]) << 8 | u32::from(crc[2]);
    (crc24q(body) == crc).then(|| u16::from(body[3]) << 4 | u16::from(body[4] >> 4))
}

const CRC24Q_POLY: u32 = 0x0186_4CFB;

const CRC24Q_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut index = 0;
    while index < 256 {
        let mut crc = (index as u32) << 16;
        let mut bit = 0;
        while bit < 8 {
            crc <<= 1;
            if crc & 0x0100_0000 != 0 {
                crc ^= CRC24Q_POLY;
            }
            bit += 1;
        }
        table[index] = crc & 0x00FF_FFFF;
        index += 1;
    }
    table
};

fn crc24q(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0u32, |crc, &byte| {
        let index = usize::from(crc.to_be_bytes()[1] ^ byte);
        (crc << 8 ^ CRC24Q_TABLE[index]) & 0x00FF_FFFF
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    const SHORT: Limits = Limits {
        connect: Duration::from_millis(500),
        response: Duration::from_millis(500),
        first_rtcm: Duration::from_millis(500),
    };

    /// An RTCM 3 frame of `message_type` with a few payload bytes and its CRC.
    fn frame(message_type: u16) -> Vec<u8> {
        let payload = [
            u8::try_from(message_type >> 4).unwrap(),
            u8::try_from((message_type & 0x0F) << 4).unwrap(),
            0x12,
            0x34,
        ];
        let mut frame = vec![RTCM3_PREAMBLE, 0, u8::try_from(payload.len()).unwrap()];
        frame.extend_from_slice(&payload);
        let crc = crc24q(&frame);
        frame.extend_from_slice(&crc.to_be_bytes()[1..]);
        frame
    }

    /// A caster on 127.0.0.1 that reads one request head, hands it to `reply`, and writes
    /// what `reply` returns. `None` keeps the connection open and silent.
    async fn fake_caster(
        reply: impl FnOnce(String) -> Option<Vec<u8>> + Send + 'static,
    ) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if socket.read(&mut byte).await.unwrap() == 0 {
                    return;
                }
                head.push(byte[0]);
            }
            match reply(String::from_utf8(head).unwrap()) {
                Some(bytes) => {
                    socket.write_all(&bytes).await.unwrap();
                    socket.shutdown().await.unwrap();
                }
                None => std::future::pending::<()>().await,
            }
        });
        (port, task)
    }

    fn caster(port: u16) -> Caster<'static> {
        Caster {
            host: "127.0.0.1",
            port,
            mountpoint: "RTCM32",
            username: "surveyor",
            password: Some("s3cret pass"),
        }
    }

    fn ok_head() -> Vec<u8> {
        b"HTTP/1.1 200 OK\r\nContent-Type: gnss/data\r\n\r\n".to_vec()
    }

    #[tokio::test]
    async fn reports_the_first_rtcm_frame_after_junk() {
        let (port, _caster) = fake_caster(|head| {
            assert!(head.starts_with("GET /RTCM32 HTTP/1.1\r\n"), "{head}");
            let expected = format!(
                "Authorization: Basic {}\r\n",
                BASE64.encode("surveyor:s3cret pass")
            );
            assert!(head.contains(&expected), "{head}");
            assert!(head.contains("Ntrip-Version: Ntrip/2.0\r\n"), "{head}");
            let mut reply = ok_head();
            reply.extend_from_slice(&[0xD3, 0x00, 0x05, 0xFF, 0x00]);
            reply.extend(frame(1005));
            Some(reply)
        })
        .await;
        let result = test(&caster(port), &SHORT).await;
        assert_eq!(
            result.outcome,
            NtripOutcome::FirstRtcm { message_type: 1005 }
        );
        assert_eq!(result.tested_from, TestedFrom::Gcs);
        assert_eq!(result.status_line.as_deref(), Some("HTTP/1.1 200 OK"));
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["tested_from"], "gcs");
        assert_eq!(json["outcome"]["kind"], "first_rtcm");
        assert!(!json.to_string().contains("s3cret"));
    }

    #[tokio::test]
    async fn reads_a_chunked_ntrip2_body_with_a_frame_across_chunks() {
        let (port, _caster) = fake_caster(|_| {
            let frame = frame(1077);
            let (first, second) = frame.split_at(4);
            let mut reply = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
            for part in [first, second] {
                reply.extend(format!("{:x}\r\n", part.len()).into_bytes());
                reply.extend_from_slice(part);
                reply.extend_from_slice(b"\r\n");
            }
            Some(reply)
        })
        .await;
        let result = test(&caster(port), &SHORT).await;
        assert_eq!(
            result.outcome,
            NtripOutcome::FirstRtcm { message_type: 1077 }
        );
    }

    #[tokio::test]
    async fn accepts_an_ntrip1_icy_answer() {
        let (port, _caster) = fake_caster(|_| {
            let mut reply = b"ICY 200 OK\r\n".to_vec();
            reply.extend(frame(1230));
            Some(reply)
        })
        .await;
        let result = test(&caster(port), &SHORT).await;
        assert_eq!(
            result.outcome,
            NtripOutcome::FirstRtcm { message_type: 1230 }
        );
    }

    #[tokio::test]
    async fn sends_no_authorization_without_an_account() {
        let (port, _caster) = fake_caster(|head| {
            assert!(!head.contains("Authorization"), "{head}");
            let mut reply = ok_head();
            reply.extend(frame(1005));
            Some(reply)
        })
        .await;
        let mut caster = caster(port);
        caster.username = "";
        caster.password = None;
        let result = test(&caster, &SHORT).await;
        assert_eq!(
            result.outcome,
            NtripOutcome::FirstRtcm { message_type: 1005 }
        );
    }

    #[tokio::test]
    async fn sorts_refusals_by_what_the_admin_fixes() {
        let cases: [(&[u8], NtripOutcome); 4] = [
            (
                b"HTTP/1.1 401 Unauthorized\r\n\r\n",
                NtripOutcome::Unauthorized,
            ),
            (
                b"HTTP/1.1 404 Not Found\r\n\r\n",
                NtripOutcome::MountNotFound,
            ),
            (
                b"SOURCETABLE 200 OK\r\nSTR;OTHER;\r\nENDSOURCETABLE\r\n",
                NtripOutcome::MountNotFound,
            ),
            (
                b"HTTP/1.1 503 Busy\r\n\r\n",
                NtripOutcome::UnexpectedResponse,
            ),
        ];
        for (reply, expected) in cases {
            let (port, _caster) = fake_caster(move |_| Some(reply.to_vec())).await;
            let result = test(&caster(port), &SHORT).await;
            assert_eq!(
                result.outcome,
                expected,
                "{}",
                String::from_utf8_lossy(reply)
            );
        }
    }

    #[tokio::test]
    async fn silent_casters_answer_in_bounded_time() {
        let (port, _caster) = fake_caster(|_| None).await;
        let started = Instant::now();
        let result = test(&caster(port), &SHORT).await;
        assert_eq!(
            result.outcome,
            NtripOutcome::TimedOut {
                step: Step::Response
            }
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let _caster = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 1024];
            let _ = socket.read(&mut buffer).await;
            socket.write_all(&ok_head()).await.unwrap();
            std::future::pending::<()>().await;
        });
        let started = Instant::now();
        let result = test(&caster(port), &SHORT).await;
        assert_eq!(result.outcome, NtripOutcome::NoData);
        assert_eq!(result.bytes_received, 0);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn data_without_a_valid_frame_is_not_rtcm() {
        let (port, _caster) = fake_caster(|_| {
            let mut reply = ok_head();
            let mut broken = frame(1005);
            let last = broken.len() - 1;
            broken[last] ^= 0xFF;
            reply.extend(broken);
            reply.extend_from_slice(b"$GPGGA,not rtcm\r\n");
            Some(reply)
        })
        .await;
        let result = test(&caster(port), &SHORT).await;
        assert_eq!(result.outcome, NtripOutcome::NotRtcm);
        assert!(result.bytes_received > 0);
    }

    #[tokio::test]
    async fn a_closed_port_is_unreachable() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        // Windows retries a refused loopback connect for about two seconds.
        let limits = Limits {
            connect: Duration::from_secs(4),
            ..SHORT
        };
        let started = Instant::now();
        let result = test(&caster(port), &limits).await;
        assert_eq!(
            result.outcome,
            NtripOutcome::Unreachable {
                reason: UnreachableReason::ConnectionRefused
            }
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn debug_hides_the_password() {
        let text = format!("{:?}", caster(2101));
        assert!(!text.contains("s3cret"), "{text}");
    }

    #[test]
    fn crc24q_matches_the_rtcm_check_value() {
        // CRC-24/LTE-A (the RTCM 3 polynomial) of "123456789".
        assert_eq!(crc24q(b"123456789"), 0x00CD_E703);
    }

    fn crc24q_bitwise(bytes: &[u8]) -> u32 {
        let mut crc = 0u32;
        for &byte in bytes {
            crc ^= u32::from(byte) << 16;
            for _ in 0..8 {
                crc <<= 1;
                if crc & 0x0100_0000 != 0 {
                    crc ^= CRC24Q_POLY;
                }
            }
        }
        crc & 0x00FF_FFFF
    }

    #[test]
    fn table_crc24q_matches_the_bitwise_one_on_random_input() {
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..2000 {
            let len = usize::try_from(next() % 1100).unwrap();
            let bytes: Vec<u8> = (0..len).map(|_| next().to_le_bytes()[0]).collect();
            assert_eq!(crc24q(&bytes), crc24q_bitwise(&bytes), "{bytes:02x?}");
        }
    }

    #[test]
    fn dechunks_a_body_fed_one_byte_at_a_time() {
        let body = b"4\r\nabcd\r\n3;ext=1\r\nefg\r\n0\r\n\r\nignored";
        let mut chunks = Dechunker::default();
        let mut data = Vec::new();
        for byte in body {
            chunks.feed(std::slice::from_ref(byte), &mut data);
        }
        assert_eq!(data, b"abcdefg");
    }

    #[tokio::test]
    async fn a_body_of_false_frame_starts_is_not_rtcm_quickly() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let _caster = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 1024];
            let _ = socket.read(&mut buffer).await;
            let mut reply = ok_head();
            reply.extend([0xD3, 0x03].repeat(100_000));
            // The test stops reading at the body cap, so the rest of the write may fail.
            let _ = socket.write_all(&reply).await;
        });
        let started = Instant::now();
        let result = test(&caster(port), &Limits::DEFAULT).await;
        let elapsed = started.elapsed();
        assert_eq!(result.outcome, NtripOutcome::NotRtcm);
        // The full-rescan search took 3.9 s optimized and 34 s unoptimized on this body.
        let bound = if cfg!(debug_assertions) {
            Duration::from_secs(3)
        } else {
            Duration::from_millis(200)
        };
        assert!(elapsed < bound, "{elapsed:?}");
    }
}
