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

pub(crate) struct Gcs {
    pub http: Router,
    pub link_addr: SocketAddr,
    pub cookie: String,
    pub fingerprint: Fingerprint,
    pub link: StudioLink,
    pub ctx: ApiContext,
    pub store: Store,
    pub accounts: Accounts,
    pub identity: Arc<GcsIdentity>,
    _dir: tempfile::TempDir,
}

pub(crate) async fn start() -> Gcs {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, accounts::MIGRATIONS])
        .await
        .unwrap();
    let accounts = accounts_on(&store, dir.path());
    serve_gcs(dir, store, accounts, simi_http::Routes::new()).await
}

/// Accounts on `store` with an install token under `dir`. The store needs the accounts tables.
pub(crate) fn accounts_on(store: &Store, dir: &std::path::Path) -> Accounts {
    let install_token = dir.join("install-token");
    crate::install_token::ensure(&install_token).unwrap();
    Accounts::new(
        store.clone(),
        accounts::Config {
            install_token,
            secure_cookie: false,
            resync_every: accounts::RESYNC_EVERY,
        },
    )
}

/// Serves the studio-link listener on loopback with `sim` nested, and makes the first admin.
pub(crate) async fn serve_gcs(
    dir: tempfile::TempDir,
    store: Store,
    accounts: Accounts,
    sim: simi_http::Routes,
) -> Gcs {
    let install_token = dir.path().join("install-token");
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
    tokio::spawn(serve(
        link.router(ctx.clone(), sim),
        listener,
        std::future::pending(),
    ));
    let identity = Arc::new(identity);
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
        link,
        ctx,
        store,
        accounts,
        identity,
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
pub(crate) struct Studio {
    certificate: CertificateDer<'static>,
    seed: [u8; 32],
    identity: GcsIdentity,
    _dir: tempfile::TempDir,
}

impl Studio {
    pub(crate) fn new() -> Studio {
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
            identity,
            _dir: dir,
        }
    }

    pub(crate) fn fingerprint(&self) -> Fingerprint {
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
        let auth = bearer.map(|token| format!("Bearer {token}"));
        let headers: Vec<(&str, &str)> = auth
            .as_deref()
            .map(|auth| ("Authorization", auth))
            .into_iter()
            .collect();
        let body = body.map(|body| body.to_string().into_bytes());
        let (status, body, seen) = self.send(gcs.link_addr, method, path, &headers, body).await;
        let fingerprint = seen
            .lock()
            .unwrap()
            .expect("the handshake saw a certificate");
        (
            status,
            serde_json::from_slice(&body).unwrap_or(Value::Null),
            fingerprint,
        )
    }

    /// One HTTP/1.1 request over a fresh TLS connection to `addr`. Returns
    /// the status, the body, and where the fingerprint of the certificate
    /// the GCS presented landed. `headers` go out as given.
    pub(crate) async fn send(
        &self,
        addr: SocketAddr,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<Vec<u8>>,
    ) -> (u16, Vec<u8>, Arc<Mutex<Option<Fingerprint>>>) {
        let (mut stream, seen) = self.connect(addr).await;
        let body = body.unwrap_or_default();
        let auth: String = headers
            .iter()
            .map(|(name, value)| format!("{name}: {value}\r\n"))
            .collect();
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: gcs\r\nConnection: close\r\n{auth}\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(&body).await.unwrap();
        let mut raw = Vec::new();
        let _ = stream.read_to_end(&mut raw).await;
        let split = raw
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("a whole response");
        let status = std::str::from_utf8(&raw[9..12]).unwrap().parse().unwrap();
        (status, raw[split + 4..].to_vec(), seen)
    }

    /// A finished TLS handshake with the GCS at `addr`, and where the
    /// fingerprint of the certificate it presented lands.
    async fn connect(
        &self,
        addr: SocketAddr,
    ) -> (
        tokio_rustls::client::TlsStream<TcpStream>,
        Arc<Mutex<Option<Fingerprint>>>,
    ) {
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
        let tcp = TcpStream::connect(addr).await.unwrap();
        let stream = TlsConnector::from(Arc::new(config))
            .connect(ServerName::try_from("gcs").unwrap(), tcp)
            .await
            .unwrap();
        (stream, seen)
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

    /// Pairs through the studio-link listener at `via` with a fresh code, announcing
    /// `studio_port` as its rehearsal listener when given.
    pub(crate) async fn pair_announcing(
        &self,
        gcs: &Gcs,
        via: SocketAddr,
        name: &str,
        studio_port: Option<u16>,
    ) {
        let code = open_code(gcs).await;
        let proof = self.proof(code["code"].as_str().unwrap(), gcs.fingerprint);
        let mut body = json!({ "studio_name": name, "proof": proof });
        if let Some(port) = studio_port {
            body["studio_port"] = json!(port);
        }
        let (status, answer, _) = self
            .send(
                via,
                "POST",
                "/api/studio-link/v1/pair",
                &[],
                Some(body.to_string().into_bytes()),
            )
            .await;
        assert_eq!(status, 201, "{}", String::from_utf8_lossy(&answer));
    }

    /// Serves `router` on loopback as this Studio's own listener: TLS 1.3 with its certificate,
    /// a client certificate required, each request's peer as `ConnectInfo<StudioPeer>`.
    pub(crate) async fn serve(&self, router: Router) -> SocketAddr {
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listener = StudioListener::new(tcp, super::tls::server_config(&self.identity)).unwrap();
        let addr = listener.bound_to();
        tokio::spawn(serve(router, listener, std::future::pending()));
        addr
    }

    fn proof(&self, code: &str, gcs: Fingerprint) -> String {
        let code = PairingCode::parse(code).expect("a pairing code");
        let key = ProofKey::derive(&code, gcs, self.fingerprint());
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

pub(crate) async fn paired(gcs: &Gcs, studio: &Studio) -> String {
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
    assert!(
        code.len() == 11 && code.as_bytes()[5] == b'-',
        "shown as two groups: {code}"
    );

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
        &PairingCode::parse(code).unwrap(),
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
    let wrong = if code == "00000-00000" {
        "00000-00001"
    } else {
        "00000-00000"
    };
    for _ in 0..pair::MAX_ATTEMPTS {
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
async fn a_code_whose_admin_lost_the_role_pairs_nobody() {
    let gcs = start().await;
    let studio = Studio::new();
    let code = open_code(&gcs).await["code"].as_str().unwrap().to_owned();
    let conn = simi_store::rusqlite::Connection::open(gcs._dir.path().join("gcs.db")).unwrap();
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    conn.execute("UPDATE users SET role = 'operator'", [])
        .unwrap();
    let (status, body) = studio.pair(&gcs, &code, "studio-a").await;
    assert_eq!(
        (status, body["code"].as_str()),
        (403, Some("issuer_not_admin"))
    );
    conn.execute("UPDATE users SET role = 'admin'", []).unwrap();
    let (status, body) = studio.pair(&gcs, &code, "studio-a").await;
    assert_eq!(
        (status, body["code"].as_str()),
        (403, Some("pairing_code_invalid")),
        "the refused code is spent"
    );
}

#[tokio::test]
async fn the_listener_caps_connections_and_closes_idle_ones() {
    let gcs = start().await;
    let idle = Duration::from_millis(300);
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let listener = StudioListener::with_limits(tcp, gcs.link.inner.tls.clone(), 1, idle).unwrap();
    tokio::spawn(serve(
        gcs.link.router(gcs.ctx.clone(), simi_http::Routes::new()),
        listener,
        std::future::pending(),
    ));
    let studio = Studio::new();

    let (mut first, _) = studio.connect(addr).await;
    let second = tokio::spawn(async move {
        let studio = Studio::new();
        let (stream, _) = studio.connect(addr).await;
        (stream, studio)
    });
    tokio::time::sleep(idle / 2).await;
    assert!(
        !second.is_finished(),
        "a second connection waits for the first"
    );

    let mut byte = [0u8; 1];
    let read = tokio::time::timeout(idle * 10, first.read(&mut byte))
        .await
        .expect("an idle connection is closed");
    assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
    tokio::time::timeout(idle * 10, second)
        .await
        .expect("the freed slot takes the waiting connection")
        .unwrap();
}

#[test]
fn pairing_responses_do_not_print_secrets() {
    let view = PairingCodeView {
        code: "ABCDE-FGHJK".to_owned(),
        expires_in_s: 600,
        gcs_fingerprint: "ff".to_owned(),
    };
    assert!(!format!("{view:?}").contains("ABCDE"));
    let response = PairResponse {
        gcs_id: "gcs".to_owned(),
        gcs_fingerprint: "ff".to_owned(),
        studio_fingerprint: "ee".to_owned(),
        token_id: 1,
        token: "simi_st_secret".to_owned(),
        proof: "00".to_owned(),
    };
    assert!(!format!("{response:?}").contains("simi_st_secret"));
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
            // On Windows a send before the check binds draws an ICMP port unreachable, and the
            // next send_to returns it as ConnectionReset without sending, which reads as loss.
            for _ in 0..3 {
                if socket
                    .send_to(&heartbeat, ("127.0.0.1", ports.mavlink))
                    .await
                    .is_ok()
                {
                    break;
                }
            }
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

/// A sim attach request the test holds open: it says when it started and answers once released.
/// `answer_dropped` fires when the server drops a large answer's body before it was written.
#[derive(Default)]
struct HeldAttach {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    answer_dropped: Arc<tokio::sync::Notify>,
}

/// Fires its `Notify` when dropped.
struct DropSignal(Arc<tokio::sync::Notify>);

impl Drop for DropSignal {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

/// Larger than what the kernel and TLS buffers of one loopback connection hold.
const LARGE_ANSWER: usize = 32 * 1024 * 1024;

#[utoipa::path(post, path = "/held-attach", responses((status = 200)))]
async fn held_attach(State(held): State<Arc<HeldAttach>>) -> StatusCode {
    held.entered.notify_one();
    held.release.notified().await;
    StatusCode::OK
}

#[utoipa::path(get, path = "/large-answer", responses((status = 200)))]
async fn large_answer(State(held): State<Arc<HeldAttach>>) -> Body {
    use futures_util::StreamExt as _;
    let signal = DropSignal(Arc::clone(&held.answer_dropped));
    let chunks =
        (0..LARGE_ANSWER / (1024 * 1024)).map(|_| axum::body::Bytes::from(vec![b'x'; 1024 * 1024]));
    Body::from_stream(futures_util::stream::iter(chunks).map(move |chunk| {
        let _ = &signal;
        Ok::<_, std::convert::Infallible>(chunk)
    }))
}

fn drain_routes(held: &Arc<HeldAttach>) -> simi_http::Routes {
    let spec = || RouteSpec {
        auth: Auth::ServiceToken(Scope::SimAttach),
        audit: Audit::NotAudited("a test route"),
        assistant: AssistantClass::Forbidden,
    };
    Routes::new()
        .route(simi_http::handler!(held_attach), spec())
        .route(simi_http::handler!(large_answer), spec())
        .with_state(Arc::clone(held))
}

/// The response head, `None` when the connection ended before a whole head came.
async fn head_of<S: tokio::io::AsyncRead + Unpin>(stream: &mut S) -> Option<String> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte).await {
            Ok(1) => head.push(byte[0]),
            _ => return None,
        }
    }
    Some(String::from_utf8(head).unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_studio_link_drains_like_the_main_listener() {
    let gcs = start().await;
    let studio = Studio::new();
    let token = paired(&gcs, &studio).await;
    let held = Arc::new(HeldAttach::default());
    // An idle timeout far beyond the test, so only the stop's drain can drop the stalled peer.
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let listener = StudioListener::with_limits(
        tcp,
        gcs.link.inner.tls.clone(),
        tls::MAX_CONNECTIONS,
        Duration::from_secs(24 * 3600),
    )
    .unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let serving = tokio::spawn(serve(
        gcs.link.router(gcs.ctx.clone(), drain_routes(&held)),
        listener,
        async move {
            let _ = stopped.await;
        },
    ));

    let (mut idle, _) = studio.connect(addr).await;
    let (mut stalled, _) = studio.connect(addr).await;
    stalled
        .write_all(
            format!(
                "GET {}/large-answer HTTP/1.1\r\nHost: gcs\r\nAuthorization: Bearer {token}\r\n\r\n",
                sim_api::SIM_API
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let head = head_of(&mut stalled)
        .await
        .expect("the large answer's handler returned its head");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let (mut running, _) = studio.connect(addr).await;
    running
        .write_all(
            format!(
                "POST {}/held-attach HTTP/1.1\r\nHost: gcs\r\nAuthorization: Bearer {token}\r\n\
                 Content-Length: 0\r\n\r\n",
                sim_api::SIM_API
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    held.entered.notified().await;

    stop.send(()).unwrap();
    let mut byte = [0u8; 1];
    let read = idle.read(&mut byte).await;
    assert!(
        matches!(read, Ok(0) | Err(_)),
        "the idle peer is dropped: {read:?}"
    );
    held.answer_dropped.notified().await;
    assert!(
        !serving.is_finished(),
        "after the drain dropped the stalled answer, the stop still waits for the running sim \
         attach handler"
    );
    let mut delivered = Vec::new();
    let _ = stalled.read_to_end(&mut delivered).await;
    assert!(
        delivered.len() < LARGE_ANSWER,
        "the stalled answer was cut, not finished: {} bytes",
        delivered.len()
    );

    held.release.notify_one();
    let answer = head_of(&mut running)
        .await
        .expect("the held handler answers once released; its connection was never cut");
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    serving.await.unwrap().unwrap();
}
