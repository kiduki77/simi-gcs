//! A fake Studio pairs over real TLS with its own certificate.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use accounts::Accounts;
use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use serde_json::{Value, json};
use simi_http::{Api, ApiContext};
use simi_identity::GcsIdentity;
use simi_store::Store;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpStream, UdpSocket};
use tokio_rustls::TlsConnector;
use tower::ServiceExt;

use super::check::{Hint, Probe};
use super::pair::{PairingCode, ProofKey, Side};
use super::*;

const PASSWORD: &str = "correct horse battery";

struct Gcs {
    http: Router,
    link_addr: SocketAddr,
    cookie: String,
    fingerprint: Fingerprint,
    _dir: tempfile::TempDir,
}

async fn start() -> Gcs {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, accounts::MIGRATIONS])
        .await
        .unwrap();
    let install_token = dir.path().join("install-token");
    crate::install_token::ensure(&install_token).unwrap();
    let accounts = Accounts::new(
        store.clone(),
        accounts::Config {
            install_token: install_token.clone(),
            secure_cookie: false,
            resync_every: accounts::RESYNC_EVERY,
        },
    );
    let (identity, _) = GcsIdentity::load_or_create(&dir.path().join("gcs-identity.key")).unwrap();
    let link = StudioLink::new(&identity, accounts.clone());
    let ctx = ApiContext::new(store.clone(), Arc::new(accounts.clone()));
    let (http, _) = Api::new(ctx.clone())
        .nest("/api/auth/v1", accounts.routes())
        .nest("/api/platform/v1", accounts.service_token_routes())
        .nest("/api/platform/v1", link.admin_routes())
        .into_parts();
    let listener = link.bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let link_addr = listener.bound_to();
    tokio::spawn(serve(link.router(ctx), listener, std::future::pending()));
    let token = std::fs::read_to_string(&install_token).unwrap();
    let (status, cookie, _) = admin_call(
        &http,
        "POST",
        "/api/auth/v1/first-admin",
        None,
        Some(json!({ "username": "admin", "password": PASSWORD, "install_token": token.trim() })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    Gcs {
        http,
        link_addr,
        cookie: cookie.unwrap(),
        fingerprint: link.fingerprint(),
        _dir: dir,
    }
}

async fn admin_call(
    router: &Router,
    method: &str,
    path: &str,
    cookie: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Option<String>, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "localhost")
        .extension(ConnectInfo(
            "127.0.0.1:50000".parse::<SocketAddr>().unwrap(),
        ));
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    let request = match body {
        Some(body) => request
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
    .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let cookie = response.headers().get(header::SET_COOKIE).map(|value| {
        value
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned()
    });
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, cookie, body)
}

/// A Studio's certificate and key, made the way the GCS makes its own.
struct Studio {
    certificate: CertificateDer<'static>,
    seed: [u8; 32],
    _dir: tempfile::TempDir,
}

impl Studio {
    fn new() -> Studio {
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("studio.key");
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(seed);
        std::fs::write(&path, format!("{encoded}\n")).unwrap();
        let (identity, _) = GcsIdentity::load_or_create(&path).unwrap();
        Studio {
            certificate: identity.tls_certificate(),
            seed,
            _dir: dir,
        }
    }

    fn fingerprint(&self) -> Fingerprint {
        Fingerprint::of(&self.certificate)
    }

    fn key(&self) -> PrivateKeyDer<'static> {
        const PKCS8_ED25519_PREFIX: [u8; 16] = [
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ];
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
            [&PKCS8_ED25519_PREFIX[..], &self.seed].concat(),
        ))
    }

    /// One HTTP/1.1 request over a fresh TLS connection. Returns the status,
    /// the body, and the fingerprint of the certificate the GCS presented.
    async fn call(
        &self,
        gcs: &Gcs,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<Value>,
    ) -> (u16, Value, Fingerprint) {
        let seen = Arc::new(Mutex::new(None));
        let verifier = Arc::new(TrustOnFirstUse {
            seen: Arc::clone(&seen),
            provider: rustls::crypto::aws_lc_rs::default_provider(),
        });
        let config = ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(vec![self.certificate.clone()], self.key())
        .unwrap();
        let tcp = TcpStream::connect(gcs.link_addr).await.unwrap();
        let mut stream = TlsConnector::from(Arc::new(config))
            .connect(ServerName::try_from("gcs").unwrap(), tcp)
            .await
            .unwrap();
        let body = body.map(|body| body.to_string()).unwrap_or_default();
        let auth = bearer
            .map(|token| format!("Authorization: Bearer {token}\r\n"))
            .unwrap_or_default();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: gcs\r\nConnection: close\r\n{auth}\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        let _ = stream.read_to_end(&mut raw).await;
        let raw = String::from_utf8(raw).unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        let fingerprint = seen
            .lock()
            .unwrap()
            .expect("the handshake saw a certificate");
        (
            head[9..12].parse().unwrap(),
            serde_json::from_str(body).unwrap_or(Value::Null),
            fingerprint,
        )
    }

    async fn pair(&self, gcs: &Gcs, code: &str, name: &str) -> (u16, Value) {
        let proof = self.proof(code, gcs.fingerprint);
        let (status, body, _) = self
            .call(
                gcs,
                "POST",
                "/api/studio-link/v1/pair",
                None,
                Some(json!({ "studio_name": name, "proof": proof })),
            )
            .await;
        (status, body)
    }

    fn proof(&self, code: &str, gcs: Fingerprint) -> String {
        let key = ProofKey::derive(&PairingCode::from_digits(code), gcs, self.fingerprint());
        hex::encode(key.proof(Side::Studio, gcs, self.fingerprint()))
    }
}

/// Accepts the GCS's certificate on the handshake's own proof and records
/// its fingerprint, as a Studio does before it has pinned one.
#[derive(Debug)]
struct TrustOnFirstUse {
    seen: Arc<Mutex<Option<Fingerprint>>>,
    provider: rustls::crypto::CryptoProvider,
}

impl ServerCertVerifier for TrustOnFirstUse {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        *self.seen.lock().unwrap() = Some(Fingerprint::of(end_entity));
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::PeerIncompatible::Tls12NotOffered.into())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

async fn open_code(gcs: &Gcs) -> Value {
    let (status, _, body) = admin_call(
        &gcs.http,
        "POST",
        "/api/platform/v1/studio-link/code",
        Some(&gcs.cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    body
}

async fn paired(gcs: &Gcs, studio: &Studio) -> String {
    let code = open_code(gcs).await;
    let (status, body) = studio
        .pair(gcs, code["code"].as_str().unwrap(), "studio-a")
        .await;
    assert_eq!(status, 201, "{body}");
    body["token"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn pair_pins_both_sides() {
    let gcs = start().await;
    let studio = Studio::new();
    let view = open_code(&gcs).await;
    let code = view["code"].as_str().unwrap();
    assert_eq!(view["gcs_fingerprint"], gcs.fingerprint.hex());

    let proof = studio.proof(code, gcs.fingerprint);
    let (status, body, seen) = studio
        .call(
            &gcs,
            "POST",
            "/api/studio-link/v1/pair",
            None,
            Some(json!({ "studio_name": "studio-a", "proof": proof })),
        )
        .await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(
        seen, gcs.fingerprint,
        "the Studio pins the certificate it saw"
    );
    assert_eq!(body["gcs_fingerprint"], seen.hex());
    assert_eq!(body["studio_fingerprint"], studio.fingerprint().hex());
    let gcs_proof = hex::decode(body["proof"].as_str().unwrap()).unwrap();
    let key = ProofKey::derive(
        &PairingCode::from_digits(code),
        gcs.fingerprint,
        studio.fingerprint(),
    );
    assert!(
        key.verify(Side::Gcs, gcs.fingerprint, studio.fingerprint(), &gcs_proof),
        "the GCS proves it saw the same code"
    );
    let token = body["token"].as_str().unwrap();

    let (_, _, listed) = admin_call(
        &gcs.http,
        "GET",
        "/api/platform/v1/service-tokens",
        Some(&gcs.cookie),
        None,
    )
    .await;
    assert_eq!(listed[0]["peer_fingerprint"], studio.fingerprint().hex());
    assert_eq!(listed[0]["created_by"], "user:admin");
    assert_eq!(listed[0]["scope"], "sim_attach");

    let (status, _, _) = studio
        .call(&gcs, "GET", "/api/studio-link/v1/time", Some(token), None)
        .await;
    assert_eq!(status, 200);
    let thief = Studio::new();
    let (status, body, _) = thief
        .call(&gcs, "GET", "/api/studio-link/v1/time", Some(token), None)
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (403, Some("peer_mismatch"))
    );
    let (status, body) = thief.pair(&gcs, code, "thief").await;
    assert_eq!(
        (status, body["code"].as_str()),
        (403, Some("pairing_code_invalid")),
        "a code pairs once"
    );
    let (status, _, _) = studio
        .call(
            &gcs,
            "GET",
            "/api/platform/v1/service-tokens",
            Some(token),
            None,
        )
        .await;
    assert_eq!(status, 404, "the link listener serves no browser route");

    let id = listed[0]["id"].as_i64().unwrap();
    let (status, _, _) = admin_call(
        &gcs.http,
        "POST",
        &format!("/api/platform/v1/service-tokens/{id}/revoke"),
        Some(&gcs.cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body, _) = studio
        .call(&gcs, "GET", "/api/studio-link/v1/time", Some(token), None)
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (401, Some("service_token_invalid"))
    );

    let conn = simi_store::rusqlite::Connection::open(gcs._dir.path().join("gcs.db")).unwrap();
    let kinds: Vec<String> = conn
        .prepare("SELECT actor || ' ' || kind FROM audit_events ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        kinds,
        [
            "user:admin accounts.first_admin",
            "user:admin platform.studio_link.code",
            "user:admin accounts.service_token.issue",
            "user:admin accounts.service_token.revoke",
        ]
    );
}

#[tokio::test]
async fn five_wrong_proofs_burn_the_code() {
    let gcs = start().await;
    let studio = Studio::new();
    let code = open_code(&gcs).await["code"].as_str().unwrap().to_owned();
    let wrong = if code == "000000" { "000001" } else { "000000" };
    for _ in 0..pair::MAX_FAILURES {
        let (status, body) = studio.pair(&gcs, wrong, "studio-a").await;
        assert_eq!(
            (status, body["code"].as_str()),
            (403, Some("pairing_code_invalid"))
        );
    }
    let (status, _) = studio.pair(&gcs, &code, "studio-a").await;
    assert_eq!(status, 403, "the right code no longer pairs");
}

#[tokio::test]
async fn check_reports_heartbeat_port() {
    let gcs = start().await;
    let studio = Studio::new();
    let token = paired(&gcs, &studio).await;
    let slot = 13u8;
    let ports = SlotPorts::of(slot).unwrap();

    let sender = tokio::spawn(async move {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        for sequence in 0..30u8 {
            let heartbeat = [
                0xFD, 9, 0, 0, sequence, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            ];
            let _ = socket
                .send_to(&heartbeat, ("127.0.0.1", ports.mavlink))
                .await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    let pad = "x".repeat(super::check::MIN_THROUGHPUT_BYTES);
    let (status, report, _) = studio
        .call(
            &gcs,
            "POST",
            "/api/studio-link/v1/check",
            Some(&token),
            Some(json!({ "slot": slot, "pad": pad })),
        )
        .await;
    sender.abort();
    assert_eq!(status, 200, "{report}");
    let report: CheckReport = serde_json::from_value(report).unwrap();
    assert_eq!(report.ports.mavlink, 47152);
    assert_eq!(report.heartbeat, Probe::Ok);
    assert!(report.baseline.heartbeats >= 5, "{report:?}");
    assert_eq!(report.baseline.loss_ratio, Some(0.0));
    assert!(report.baseline.throughput_bps.is_some());
    assert_eq!(
        report.companion,
        Probe::Refused,
        "nothing listens on the sim PC"
    );
    assert!(
        !report.hints.contains(&Hint::FirewallRuleMissing)
            && !report.hints.contains(&Hint::ClientIsolation),
        "{report:?}"
    );

    let (status, body, _) = studio
        .call(
            &gcs,
            "POST",
            "/api/studio-link/v1/check",
            Some(&token),
            Some(json!({ "slot": 16 })),
        )
        .await;
    assert_eq!((status, body["code"].as_str()), (422, Some("invalid_slot")));
    let (status, _, _) = studio
        .call(
            &gcs,
            "POST",
            "/api/studio-link/v1/check",
            None,
            Some(json!({ "slot": slot })),
        )
        .await;
    assert_eq!(status, 401, "the check needs the token");
}
