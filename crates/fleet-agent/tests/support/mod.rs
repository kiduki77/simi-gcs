//! A fake drone agent: TLS 1.3 with a self-signed Ed25519 certificate, one HTTP/1.1 request per
//! connection, answered by a closure.

#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use ed25519_dalek::{Signature, Signer as _, SigningKey, Verifier as _, VerifyingKey};
use fleet_agent::PairedAgent;
use rustls::ServerConfig;
use sha2::{Digest as _, Sha256};
use simi_identity::GcsIdentity;
use simi_wire::signing::{
    DeviceKey, HEADER_DEVICE, HEADER_NONCE, HEADER_SIGNATURE, HEADER_TIMESTAMP, Nonce,
    RESPONSE_SCHEME, RequestToSign, b64url_decode, b64url_encode,
};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

/// A key pair loaded the way the GCS loads its own, so its TLS certificate is the one a real agent
/// presents for that key.
pub struct Keys {
    pub signing: SigningKey,
    pub identity: Arc<GcsIdentity>,
    _dir: TempDir,
}

impl Keys {
    pub fn new(seed: u8) -> Keys {
        let raw = [seed; 32];
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("key");
        std::fs::write(&path, format!("{}\n", b64url_encode(&raw))).unwrap();
        let (identity, _) = GcsIdentity::load_or_create(&path).unwrap();
        Keys {
            signing: SigningKey::from_bytes(&raw),
            identity: Arc::new(identity),
            _dir: dir,
        }
    }

    pub fn device(&self) -> DeviceKey {
        DeviceKey::from_bytes(self.signing.verifying_key().as_bytes()).unwrap()
    }

    pub fn tls(&self) -> ServerConfig {
        self.identity.tls_server_config()
    }

    /// The identity document `GET /api/v1/identity` answers with.
    pub fn identity_document(&self) -> serde_json::Value {
        let device = self.device();
        serde_json::json!({
            "schema_version": 1,
            "device_id": device.device_id(),
            "public_key": device.public_key(),
            "paired": false,
            "pairing_open": true,
            "pairing_expires_at": 1_900_000_000,
            "server_time": 1_800_000_000,
            "clock_synced": true,
            "sysid": 1,
            "agent_version": "0.9.0",
            "paired_gcs_id": null,
            "pairing_salt": "AAECAwQFBgcICQoLDA0ODw",
            "offer_id": "offer",
        })
    }
}

#[derive(Debug, Clone)]
pub struct Received {
    pub method: String,
    /// The request target as it came on the wire.
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Received {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// Whether `gcs` signed exactly this method, target, content type, and body for `device`.
    pub fn signed_by(&self, gcs: &GcsIdentity, device: &DeviceKey) -> bool {
        let (path, query) = self.target.split_once('?').unwrap_or((&self.target, ""));
        let Some(nonce) = self.header(HEADER_NONCE).and_then(|n| Nonce::parse(n).ok()) else {
            return false;
        };
        let canonical = RequestToSign {
            device_id: device.device_id(),
            method: &self.method,
            raw_path: path,
            raw_query: query,
            content_type: self.header("content-type").unwrap_or_default(),
            timestamp: self.header(HEADER_TIMESTAMP).unwrap().parse().unwrap(),
            nonce: &nonce,
            body: &self.body,
        }
        .canonical()
        .unwrap();
        let key =
            VerifyingKey::from_bytes(&b64url_decode::<32>(gcs.public_key()).unwrap()).unwrap();
        let signature = Signature::from_bytes(
            &b64url_decode::<64>(self.header(HEADER_SIGNATURE).unwrap_or_default()).unwrap(),
        );
        self.header(HEADER_DEVICE) == Some(device.device_id())
            && key.verify(&canonical, &signature).is_ok()
    }
}

pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn json(status: u16, body: &serde_json::Value) -> Reply {
        Reply {
            status,
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: body.to_string().into_bytes(),
        }
    }

    /// Signed the way `dxsky_agent.response_signing` signs, by `key` for `device_id`.
    pub fn signed(mut self, key: &SigningKey, device_id: &str, request: &Received) -> Reply {
        let digest: String = Sha256::digest(&self.body)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let message = [
            RESPONSE_SCHEME,
            device_id,
            request.header(HEADER_SIGNATURE).unwrap_or_default(),
            &self.status.to_string(),
            &digest,
        ]
        .join("\n");
        let signature = b64url_encode(&key.sign(message.as_bytes()).to_bytes());
        self.headers
            .push(("X-DXSky-Device-Signature".to_owned(), signature));
        self
    }
}

pub struct FakeAgent {
    pub address: SocketAddr,
    pub received: Arc<Mutex<Vec<Received>>>,
}

impl FakeAgent {
    pub fn paired(&self, keys: &Keys) -> PairedAgent {
        PairedAgent {
            address: self.address,
            device: keys.device(),
        }
    }

    pub fn received(&self) -> Vec<Received> {
        self.received.lock().unwrap().clone()
    }
}

/// Serves `respond` over TLS with `tls` until the test ends.
pub async fn serve(
    tls: ServerConfig,
    respond: impl Fn(&Received) -> Reply + Send + Sync + 'static,
) -> FakeAgent {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let received = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&received);
    let acceptor = TlsAcceptor::from(Arc::new(tls));
    let respond = Arc::new(respond);
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let (acceptor, respond, log) =
                (acceptor.clone(), Arc::clone(&respond), Arc::clone(&log));
            tokio::spawn(async move {
                let Ok(mut stream) = acceptor.accept(socket).await else {
                    return;
                };
                let Some(request) = read_request(&mut stream).await else {
                    return;
                };
                let reply = respond(&request);
                log.lock().unwrap().push(request);
                let mut head = format!(
                    "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                    reply.status,
                    reply.body.len()
                );
                for (name, value) in &reply.headers {
                    head.push_str(&format!("{name}: {value}\r\n"));
                }
                head.push_str("\r\n");
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&reply.body).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    FakeAgent { address, received }
}

/// Answers each request with `response` exactly as given, over TLS with `tls`.
pub async fn serve_raw(tls: ServerConfig, response: &'static [u8]) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(tls));
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut stream) = acceptor.accept(socket).await else {
                    return;
                };
                if read_request(&mut stream).await.is_some() {
                    let _ = stream.write_all(response).await;
                    let _ = stream.shutdown().await;
                }
            });
        }
    });
    address
}

pub async fn read_request(stream: &mut (impl tokio::io::AsyncRead + Unpin)) -> Option<Received> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut request = httparse::Request::new(&mut headers);
        if let httparse::Status::Complete(head) = request.parse(&buffer).ok()? {
            let headers: Vec<(String, String)> = request
                .headers
                .iter()
                .map(|h| {
                    (
                        h.name.to_owned(),
                        String::from_utf8_lossy(h.value).into_owned(),
                    )
                })
                .collect();
            let length: usize = headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, value)| value.parse().unwrap());
            let (method, target) = (request.method?.to_owned(), request.path?.to_owned());
            while buffer.len() < head + length {
                let read = stream.read(&mut chunk).await.ok()?;
                if read == 0 {
                    return None;
                }
                buffer.extend_from_slice(&chunk[..read]);
            }
            return Some(Received {
                method,
                target,
                headers,
                body: buffer[head..head + length].to_vec(),
            });
        }
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

/// A port nothing listens on.
pub async fn closed_port() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap()
}
