//! First contact with a drone before pairing: `GET /api/v1/identity` over TLS 1.3 that accepts any
//! Ed25519 key the server proves it holds (`dxsky_agent/api.py`).
//!
//! No pin protects this connection, so it carries that one fixed request and is closed. Nothing signed,
//! no claim, and no secret can go over it: the first-contact verifier is private to this crate, and
//! [`read_identity`] is the only way to use it. The claim that follows goes over TLS pinned to the key
//! returned here.

use std::fmt;
use std::io::{self, Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::ServerName;
use rustls::{ClientConnection, StreamOwned};
use serde::Deserialize;
use simi_wire::signing::DeviceKey;

use crate::pairing::PairingSalt;
use crate::pin::{PinVerifier, certificate_key};

pub const IDENTITY_PATH: &str = "/api/v1/identity";
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// What a drone says about itself before pairing, bound to the key its TLS handshake proved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceIdentity {
    /// The key the server proved in the handshake, which the identity document also names. The claim
    /// goes to this key, and the drone's acknowledgement must carry it.
    pub device: DeviceKey,
    /// The open pairing offer's salt, present while `dxsky pair` is running on the drone.
    pub pairing_salt: Option<PairingSalt>,
    /// The identity document's own version. `None` from an agent older than the field.
    pub schema_version: Option<u32>,
    /// The drone has paired with some GCS, not necessarily this one.
    pub paired: bool,
    pub pairing_open: bool,
    /// Told only while a pairing offer is open.
    pub agent_version: Option<String>,
}

#[derive(Deserialize)]
struct Document {
    schema_version: Option<u32>,
    device_id: String,
    public_key: String,
    paired: bool,
    pairing_open: bool,
    pairing_salt: Option<String>,
    agent_version: Option<String>,
}

/// Reads the identity of the agent at `agent` on its own connection.
pub fn read_identity(agent: SocketAddr) -> Result<DeviceIdentity, FirstContactError> {
    let config = Arc::new(PinVerifier::first_contact().client_config());
    let connection = ClientConnection::new(config, ServerName::from(agent.ip()))?;
    let socket = TcpStream::connect_timeout(&agent, TIMEOUT)?;
    socket.set_read_timeout(Some(TIMEOUT))?;
    socket.set_write_timeout(Some(TIMEOUT))?;
    let mut stream = StreamOwned::new(connection, socket);
    while stream.conn.is_handshaking() {
        stream.conn.complete_io(&mut stream.sock)?;
    }
    let presented = stream
        .conn
        .peer_certificates()
        .and_then(<[_]>::first)
        .ok_or(FirstContactError::Http(
            "the server presented no certificate",
        ))?;
    let proven = certificate_key(presented)?;

    write!(
        stream,
        "GET {IDENTITY_PATH} HTTP/1.1\r\nHost: {agent}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
    )?;
    stream.flush()?;
    let (status, body) = read_response(&mut stream)?;
    if status != 200 {
        return Err(FirstContactError::Status(status));
    }

    let document: Document = serde_json::from_slice(&body)
        .map_err(|_| FirstContactError::Document("not an identity document"))?;
    let device = DeviceKey::parse(&document.public_key)
        .map_err(|_| FirstContactError::Document("public_key is not an Ed25519 key"))?;
    if DeviceKey::from_bytes(&proven).ok().as_ref() != Some(&device) {
        return Err(FirstContactError::NotTheTlsKey);
    }
    if document.device_id != device.device_id() {
        return Err(FirstContactError::Document(
            "device_id is not the id of public_key",
        ));
    }
    let pairing_salt = document
        .pairing_salt
        .map(|salt| PairingSalt::parse(&salt))
        .transpose()
        .map_err(|_| FirstContactError::Document("pairing_salt is not 16 base64url bytes"))?;
    Ok(DeviceIdentity {
        device,
        pairing_salt,
        schema_version: document.schema_version,
        paired: document.paired,
        pairing_open: document.pairing_open,
        agent_version: document.agent_version,
    })
}

/// One HTTP/1.1 response framed by `Content-Length`.
fn read_response(
    stream: &mut StreamOwned<ClientConnection, TcpStream>,
) -> Result<(u16, Vec<u8>), FirstContactError> {
    let mut received = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut response = httparse::Response::new(&mut headers);
        let parsed = response
            .parse(&received)
            .map_err(|_| FirstContactError::Http("not an HTTP response"))?;
        if let httparse::Status::Complete(head) = parsed {
            let status = response.code.ok_or(FirstContactError::Http("no status"))?;
            let length: usize = response
                .headers
                .iter()
                .find(|header| header.name.eq_ignore_ascii_case("Content-Length"))
                .and_then(|header| std::str::from_utf8(header.value).ok()?.trim().parse().ok())
                .ok_or(FirstContactError::Http("no Content-Length"))?;
            if head + length > MAX_RESPONSE_BYTES {
                return Err(FirstContactError::Http("the response is too large"));
            }
            while received.len() < head + length {
                read_more(stream, &mut chunk, &mut received)?;
            }
            return Ok((status, received[head..head + length].to_vec()));
        }
        if received.len() > MAX_RESPONSE_BYTES {
            return Err(FirstContactError::Http("the response head never ended"));
        }
        read_more(stream, &mut chunk, &mut received)?;
    }
}

fn read_more(
    stream: &mut StreamOwned<ClientConnection, TcpStream>,
    chunk: &mut [u8],
    received: &mut Vec<u8>,
) -> Result<(), FirstContactError> {
    match stream.read(chunk)? {
        0 => Err(FirstContactError::Http("the response was cut short")),
        read => {
            received.extend_from_slice(&chunk[..read]);
            Ok(())
        }
    }
}

#[derive(Debug)]
pub enum FirstContactError {
    Tls(rustls::Error),
    Io(io::Error),
    Http(&'static str),
    Status(u16),
    Document(&'static str),
    /// The document names a key other than the one the server proved in the handshake.
    NotTheTlsKey,
}

impl fmt::Display for FirstContactError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tls(error) => write!(f, "TLS: {error}"),
            Self::Io(error) => write!(f, "I/O: {error}"),
            Self::Http(reason) => write!(f, "HTTP: {reason}"),
            Self::Status(status) => write!(f, "GET {IDENTITY_PATH} answered {status}"),
            Self::Document(reason) => write!(f, "identity document: {reason}"),
            Self::NotTheTlsKey => f.write_str(
                "the identity document names a key other than the one the TLS handshake proved",
            ),
        }
    }
}

impl std::error::Error for FirstContactError {}

impl From<rustls::Error> for FirstContactError {
    fn from(error: rustls::Error) -> Self {
        Self::Tls(error)
    }
}

impl From<io::Error> for FirstContactError {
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

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread::{self, JoinHandle};

    use ed25519_dalek::SigningKey;
    use rustls::ServerConnection;
    use serde_json::json;
    use simi_wire::signing::b64url_encode;

    use super::*;
    use crate::pin::tests::{drone, keys};

    const SALT: &str = "AAECAwQFBgcICQoLDA0ODw";

    /// An agent whose TLS key is `tls_key`, answering one request with `document`. Returns the request
    /// head it received.
    fn agent(
        tls_key: &SigningKey,
        document: serde_json::Value,
    ) -> (SocketAddr, JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let config = Arc::new(drone(tls_key));
        let served = thread::spawn(move || {
            let (socket, _) = listener.accept().expect("accept");
            let connection = ServerConnection::new(config).expect("server");
            let mut stream = StreamOwned::new(connection, socket);
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).expect("request");
                request.push(byte[0]);
            }
            let body = document.to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .expect("response");
            stream.conn.send_close_notify();
            stream.flush().expect("flush");
            String::from_utf8(request).expect("ASCII")
        });
        (address, served)
    }

    fn document(key: &SigningKey) -> serde_json::Value {
        let raw = key.verifying_key().to_bytes();
        let device = DeviceKey::from_bytes(&raw).expect("key");
        json!({
            "schema_version": 1,
            "device_id": device.device_id(),
            "public_key": b64url_encode(&raw),
            "paired": false,
            "pairing_open": true,
            "pairing_salt": SALT,
            "agent_version": "0.9.0",
        })
    }

    #[test]
    fn reads_the_identity_the_handshake_proved() {
        let (drone_key, _) = keys();
        let (address, served) = agent(&drone_key, document(&drone_key));
        let identity = read_identity(address).expect("the drone's identity");
        let request = served.join().expect("served");
        assert!(
            request.starts_with("GET /api/v1/identity HTTP/1.1\r\n"),
            "{request}"
        );
        assert_eq!(
            identity,
            DeviceIdentity {
                device: DeviceKey::from_bytes(&drone_key.verifying_key().to_bytes()).expect("key"),
                pairing_salt: Some(PairingSalt::parse(SALT).expect("salt")),
                schema_version: Some(1),
                paired: false,
                pairing_open: true,
                agent_version: Some("0.9.0".to_owned()),
            }
        );
    }

    #[test]
    fn a_document_naming_another_key_is_refused() {
        let (drone_key, other_key) = keys();
        let (address, served) = agent(&drone_key, document(&other_key));
        let error = read_identity(address).expect_err("a relayed identity");
        served.join().expect("served");
        assert!(matches!(error, FirstContactError::NotTheTlsKey), "{error}");
    }
}
