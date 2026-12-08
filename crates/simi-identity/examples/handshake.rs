//! Pairs with a running `dx-sky_drone` agent and makes signed requests to it over TLS pinned to the
//! drone's key, then shows that a connection pinned to any other key is refused before a request goes
//! out. `parity/e2e/scenarios/g1_handshake.py` runs it against the SITL `agent` stack.
//!
//! ```text
//! cargo run -p simi-identity --example handshake -- --agent 127.0.0.1:18765 --code <pairing code> --key <file>
//! ```
//!
//! The key file is the GCS identity, created on first use. Exits 0 only when every step held.

use std::error::Error;
use std::io::{self, Read as _, Write as _};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs as _};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustls::pki_types::ServerName;
use rustls::{ClientConnection, StreamOwned};
use serde::Deserialize;
use serde_json::json;
use simi_identity::pairing::{Claim, ClaimAck, PairingCode, PairingKey, PairingSalt};
use simi_identity::{GcsIdentity, Pin, PinRefusal, PinVerifier};
use simi_wire::signing::{
    DeviceKey, HEADER_DEVICE_SIGNATURE, Nonce, RequestToSign, verify_response,
};

const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const CLAIM_SCHEMA_VERSION: u32 = 1;

type Failure = Box<dyn Error>;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("handshake failed: {error}");
            ExitCode::FAILURE
        }
    }
}

struct Args {
    agent: SocketAddr,
    code: PairingCode,
    key: PathBuf,
}

impl Args {
    fn parse() -> Result<Self, Failure> {
        let (mut agent, mut code, mut key) = (None, None, None);
        let mut words = std::env::args().skip(1);
        while let Some(flag) = words.next() {
            let value = words.next().ok_or(format!("{flag} needs a value"))?;
            match flag.as_str() {
                "--agent" => agent = Some(value),
                "--code" => code = Some(value),
                "--key" => key = Some(value),
                _ => return Err(format!("unknown flag {flag}").into()),
            }
        }
        let agent = agent.ok_or("--agent host:port is required")?;
        Ok(Self {
            agent: agent
                .to_socket_addrs()?
                .next()
                .ok_or(format!("{agent} does not resolve"))?,
            code: PairingCode::parse(&code.ok_or("--code is required")?)?,
            key: key.ok_or("--key is required")?.into(),
        })
    }
}

/// `GET /api/v1/identity` as the agent answers it before pairing.
#[derive(Deserialize)]
struct Identity {
    device_id: String,
    public_key: String,
    pairing_salt: Option<String>,
}

/// The fields of the `POST /api/v1/pairing/claim` answer that the acknowledgement covers.
#[derive(Deserialize)]
struct Ack {
    device_id: String,
    device_public_key: String,
    ack_mac: String,
    signature: String,
    encryption_key: String,
    encryption_key_epoch: u64,
    encryption_key_signature: String,
}

fn run() -> Result<(), Failure> {
    let args = Args::parse()?;
    let (gcs, _) = GcsIdentity::load_or_create(&args.key)?;

    let response = exchange(
        args.agent,
        Pin::FirstContact,
        &Request::get("/api/v1/identity", Vec::new()),
    )?;
    let identity: Identity = serde_json::from_slice(&response.ok()?.body)?;
    println!(
        "first contact: {} names key {} (TLS 1.3, no pin yet)",
        identity.device_id, identity.public_key
    );

    let salt = PairingSalt::parse(identity.pairing_salt.as_deref().ok_or(
        "the agent has no open pairing offer; run `python -m dxsky_setup pair` in its container",
    )?)?;
    let key = PairingKey::derive(&args.code, &salt);
    let claim = Claim::new(
        &gcs,
        &key,
        &identity.device_id,
        Nonce::generate(),
        unix_now(),
    );
    let body = json!({
        "schema_version": CLAIM_SCHEMA_VERSION,
        "device_id": claim.device_id,
        "gcs_id": claim.gcs_id,
        "gcs_public_key": claim.gcs_public_key,
        "nonce": claim.nonce.as_str(),
        "timestamp": claim.timestamp,
        "gcs_pop": claim.gcs_pop,
        "proof": claim.proof,
    });
    let claimed_key = DeviceKey::parse(&identity.public_key)?;
    let response = exchange(
        args.agent,
        Pin::Paired(claimed_key),
        &Request {
            method: "POST",
            path: "/api/v1/pairing/claim",
            headers: vec![("Content-Type", "application/json".to_owned())],
            body: serde_json::to_vec(&body)?,
        },
    )?;
    let ack: Ack = serde_json::from_slice(&response.ok()?.body)?;
    let paired = claim.verify_ack(
        &key,
        &ClaimAck {
            device_id: &ack.device_id,
            device_public_key: &ack.device_public_key,
            ack_mac: &ack.ack_mac,
            signature: &ack.signature,
            encryption_key: &ack.encryption_key,
            encryption_key_epoch: ack.encryption_key_epoch,
            encryption_key_signature: &ack.encryption_key_signature,
        },
    )?;
    println!(
        "paired over TLS pinned to that key: {} accepted {}; ack MAC, ack signature and encryption key signature verified (epoch {})",
        paired.device.device_id(),
        gcs.gcs_id(),
        paired.encryption_key_epoch
    );

    // /health is public: the agent signs the answer to any request carrying a signature. The detailed
    // health needs a request signature the agent accepts from its paired GCS.
    for path in ["/health", "/api/v1/health"] {
        let nonce = Nonce::generate();
        let signed = gcs.sign_request(&RequestToSign {
            device_id: paired.device.device_id(),
            method: "GET",
            raw_path: path,
            raw_query: "",
            content_type: "",
            timestamp: unix_now(),
            nonce: &nonce,
            body: &[],
        })?;
        let headers = signed
            .headers()
            .iter()
            .map(|(name, value)| (*name, value.clone()))
            .collect();
        let response = exchange(
            args.agent,
            Pin::Paired(paired.device.clone()),
            &Request::get(path, headers),
        )?;
        let signature = response.header(HEADER_DEVICE_SIGNATURE).map(str::to_owned);
        let verified = verify_response(
            &paired.device,
            signed.signature(),
            response.status,
            signature.as_deref(),
            response.body,
        )?;
        if verified.status() != 200 {
            return Err(format!(
                "signed GET {path} answered {}: {}",
                verified.status(),
                String::from_utf8_lossy(verified.bytes())
            )
            .into());
        }
        println!(
            "signed GET {path}: 200, device response signature verified ({} bytes)",
            verified.bytes().len()
        );
    }

    // The GCS's own key is a valid Ed25519 key that is not the drone's.
    let wrong = DeviceKey::parse(gcs.public_key())?;
    match exchange(
        args.agent,
        Pin::Paired(wrong),
        &Request::get("/health", Vec::new()),
    ) {
        Err(Exchange::Tls(error)) if PinRefusal::of(&error) == Some(PinRefusal::OtherKey) => {
            println!(
                "wrong pin: refused during the TLS handshake, before any request ({})",
                PinRefusal::OtherKey
            );
            Ok(())
        }
        Err(other) => Err(format!("wrong pin failed for another reason: {other}").into()),
        Ok(response) => Err(format!("wrong pin was accepted: status {}", response.status).into()),
    }
}

fn unix_now() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after 1970");
    i64::try_from(elapsed.as_secs()).expect("seconds fit in i64")
}

struct Request {
    method: &'static str,
    path: &'static str,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

impl Request {
    fn get(path: &'static str, headers: Vec<(&'static str, String)>) -> Self {
        Self {
            method: "GET",
            path,
            headers,
            body: Vec::new(),
        }
    }
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn ok(self) -> Result<Self, Failure> {
        if self.status == 200 {
            Ok(self)
        } else {
            Err(format!(
                "the agent answered {}: {}",
                self.status,
                String::from_utf8_lossy(&self.body)
            )
            .into())
        }
    }
}

#[derive(Debug)]
enum Exchange {
    Tls(rustls::Error),
    Io(io::Error),
    Http(String),
}

impl std::fmt::Display for Exchange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tls(error) => write!(f, "TLS: {error}"),
            Self::Io(error) => write!(f, "I/O: {error}"),
            Self::Http(reason) => write!(f, "HTTP: {reason}"),
        }
    }
}

impl Error for Exchange {}

impl From<io::Error> for Exchange {
    fn from(error: io::Error) -> Self {
        match error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<rustls::Error>())
        {
            Some(tls) => Self::Tls(tls.clone()),
            None => Self::Io(error),
        }
    }
}

/// One HTTP/1.1 request on its own TLS connection. The handshake, and with it the pin check, finishes
/// before a byte of the request is written.
fn exchange(agent: SocketAddr, pin: Pin, request: &Request) -> Result<Response, Exchange> {
    let config = Arc::new(PinVerifier::new(pin).client_config());
    let connection =
        ClientConnection::new(config, ServerName::from(agent.ip())).map_err(Exchange::Tls)?;
    let socket = TcpStream::connect_timeout(&agent, TIMEOUT)?;
    socket.set_read_timeout(Some(TIMEOUT))?;
    socket.set_write_timeout(Some(TIMEOUT))?;
    let mut stream = StreamOwned::new(connection, socket);
    while stream.conn.is_handshaking() {
        stream.conn.complete_io(&mut stream.sock)?;
    }

    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: {agent}\r\nConnection: close\r\nContent-Length: {}\r\n",
        request.method,
        request.path,
        request.body.len()
    );
    for (name, value) in &request.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(&request.body)?;
    stream.flush()?;

    let mut received = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let mut headers = [httparse::EMPTY_HEADER; 64];
        let mut parsed = httparse::Response::new(&mut headers);
        let status = parsed
            .parse(&received)
            .map_err(|error| Exchange::Http(error.to_string()))?;
        if let httparse::Status::Complete(head_length) = status {
            let response = Response {
                status: parsed.code.ok_or(Exchange::Http("no status".into()))?,
                headers: parsed
                    .headers
                    .iter()
                    .map(|h| {
                        (
                            h.name.to_owned(),
                            String::from_utf8_lossy(h.value).into_owned(),
                        )
                    })
                    .collect(),
                body: Vec::new(),
            };
            let length: usize = response
                .header("Content-Length")
                .ok_or(Exchange::Http("no Content-Length".into()))?
                .parse()
                .map_err(|_| Exchange::Http("bad Content-Length".into()))?;
            if length > MAX_RESPONSE_BYTES {
                return Err(Exchange::Http(format!("a {length}-byte response")));
            }
            while received.len() < head_length + length {
                let read = stream.read(&mut chunk)?;
                if read == 0 {
                    return Err(Exchange::Http("the body was cut short".into()));
                }
                received.extend_from_slice(&chunk[..read]);
            }
            return Ok(Response {
                body: received[head_length..head_length + length].to_vec(),
                ..response
            });
        }
        if received.len() > MAX_RESPONSE_BYTES {
            return Err(Exchange::Http("the response head never ended".into()));
        }
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Err(Exchange::Http(
                "the connection closed before a response".into(),
            ));
        }
        received.extend_from_slice(&chunk[..read]);
    }
}
