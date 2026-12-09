mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use fleet_agent::diagnostics::{
    CAPABILITIES_PATH, DeclarationsReading, Diagnostics, HEALTH_PATH, HealthReading, HealthStatus,
    ReadFailure,
};
use fleet_agent::identity_alert::Acknowledgement;
use fleet_agent::probe::{AgentIdentity, ProbeError};
use fleet_agent::{
    FleetAgent, KeyChange, PairedAgent, PairedAgents, PairedDevice, ProbeReport, ProbeResult,
    RegistryUnavailable,
};
use ops_api::Sysid;
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, ErrorEnvelope, Role};
use simi_store::Store;
use support::{Keys, Reply, closed_port, serve, serve_raw};
use tempfile::TempDir;
use tower::ServiceExt as _;

const DRONE: u8 = 1;
const OTHER: u8 = 2;

/// `x-test-actor: admin` or `operator` is a logged-in user with that role.
struct FakeAuth;

impl Authenticator for FakeAuth {
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let role = match headers.get("x-test-actor").map(|v| v.to_str().unwrap()) {
            Some("admin") => Some(Role::Admin),
            Some("operator") => Some(Role::Operator),
            _ => None,
        };
        let actor = role.map(|role| Actor::User {
            id: 1,
            username: "user".to_owned(),
            role,
        });
        Box::pin(async move { Ok(actor) })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

struct Registry(Mutex<HashMap<u8, PairedDevice>>);

impl PairedAgents for Registry {
    fn paired_device(&self, sysid: Sysid) -> BoxFuture<'_, Option<PairedDevice>> {
        let found = self.0.lock().unwrap().get(&sysid.get()).cloned();
        Box::pin(async move { found })
    }

    fn acknowledge_key_change(
        &self,
        sysid: Sysid,
        by: String,
    ) -> BoxFuture<'_, Result<bool, RegistryUnavailable>> {
        let mut devices = self.0.lock().unwrap();
        let change = devices
            .get_mut(&sysid.get())
            .and_then(|device| device.key_change.as_mut());
        let found = change.is_some();
        if let Some(change) = change {
            change.acknowledged = Some(Acknowledgement { by, at: 1 });
        }
        Box::pin(async move { Ok(found) })
    }
}

struct Server {
    router: Router,
    registry: Arc<Registry>,
    store: Store,
    _dir: TempDir,
}

async fn server(paired: HashMap<u8, PairedAgent>) -> Server {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store.migrate(&[simi_http::MIGRATIONS]).await.unwrap();
    let devices = paired
        .into_iter()
        .map(|(sysid, agent)| {
            let device = PairedDevice {
                agent,
                key_change: None,
            };
            (sysid, device)
        })
        .collect();
    let registry = Arc::new(Registry(Mutex::new(devices)));
    let agent = FleetAgent::open(&dir.path().join("gcs-identity.key"), registry.clone()).unwrap();
    let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(FakeAuth)))
        .nest("/api/fleet/v1", agent.fleet_routes())
        .nest("/api/ops/v1", agent.ops_routes())
        .into_parts();
    Server {
        router,
        registry,
        store,
        _dir: dir,
    }
}

async fn call(
    router: &Router,
    request: axum::http::request::Builder,
    body: Body,
) -> (StatusCode, Value) {
    let response = router
        .clone()
        .oneshot(
            request
                .header(header::HOST, "localhost")
                .body(body)
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn post_probe(router: &Router, role: &str, address: &str) -> (StatusCode, Value) {
    call(
        router,
        Request::post("/api/fleet/v1/probe")
            .header("x-test-actor", role)
            .header(header::CONTENT_TYPE, "application/json"),
        Body::from(json!({ "address": address }).to_string()),
    )
    .await
}

#[tokio::test]
async fn admins_probe_an_address() {
    let keys = Keys::new(DRONE);
    let document = keys.identity_document();
    let agent = serve(keys.tls(), move |_| Reply::json(200, &document)).await;
    let server = server(HashMap::new()).await;

    let (status, body) = post_probe(&server.router, "admin", &agent.address.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let report: ProbeReport = serde_json::from_value(body.clone()).unwrap();
    assert_eq!(
        report,
        ProbeReport {
            address: agent.address.to_string(),
            result: ProbeResult::Agent(AgentIdentity {
                device_id: keys.device().device_id().to_owned(),
                public_key: keys.device().public_key(),
                paired: false,
                pairing_open: true,
                agent_version: Some("0.9.0".to_owned()),
            }),
        }
    );
    assert_eq!(body["result"]["status"], "agent");

    let closed = closed_port().await;
    let (status, body) = post_probe(&server.router, "admin", &closed.to_string()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["result"],
        json!({"status": "failed", "error": {"kind": "unreachable"}})
    );
    let report: ProbeReport = serde_json::from_value(body).unwrap();
    assert_eq!(
        report.result,
        ProbeResult::Failed {
            error: ProbeError::Unreachable
        }
    );

    let (status, body) = post_probe(&server.router, "admin", "not an address").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        serde_json::from_value::<ErrorEnvelope>(body).unwrap().code,
        "invalid_address"
    );

    let (status, _) = post_probe(&server.router, "operator", &agent.address.to_string()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        agent.received().len(),
        1,
        "only the admin's probe reached the agent"
    );
}

fn health() -> Value {
    json!({
        "status": "degraded",
        "agent_version": "0.9.0",
        "disk": {
            "sortie_root": "/var/lib/dx-sky-drone/sorties",
            "free_bytes": 1_000_000_000_u64,
            "total_bytes": 2_000_000_000_u64,
            "floor_bytes": 268_435_456,
            "accepting_sorties": true,
            "sorties": 2,
            "unreleased_bytes": 1024,
        },
        "services": [{"unit": "dxsky-agent.service", "active": "active"}],
        "subsystems": [{
            "name": "rtk",
            "status": "degraded",
            "reason": "no corrections for 12 s",
            "blocked_by": null,
            "age_s": 1.5,
            "facts": {"fix": "float"},
        }],
    })
}

fn capabilities() -> Value {
    json!({
        "agent_version": "0.9.0",
        "capabilities": ["ntrip"],
        "profile_refs": {},
        "services": [],
        "contracts": {"config_schema": 6, "digest_rule": 1},
        "build_sha": "6a8b4d1",
        "software_version": "2026.12.1",
    })
}

async fn get_diagnostics(router: &Router, sysid: u8) -> (StatusCode, Value) {
    call(
        router,
        Request::get(format!("/api/ops/v1/vehicles/{sysid}/diagnostics"))
            .header("x-test-actor", "operator"),
        Body::empty(),
    )
    .await
}

#[tokio::test]
async fn diagnostics_separate_observed_from_declared() {
    let (keys, other) = (Keys::new(DRONE), Keys::new(OTHER));
    let (good, forger) = (keys.signing.clone(), other.signing.clone());
    let device_id = keys.device().device_id().to_owned();
    let agent = serve(keys.tls(), move |request| match request.target.as_str() {
        HEALTH_PATH => Reply::json(200, &health()).signed(&good, &device_id, request),
        CAPABILITIES_PATH => Reply::json(200, &capabilities()).signed(&forger, &device_id, request),
        _ => Reply::json(404, &json!({})).signed(&good, &device_id, request),
    })
    .await;
    let server = server(HashMap::from([(7, agent.paired(&keys))])).await;

    let (status, body) = get_diagnostics(&server.router, 7).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let diagnostics: Diagnostics = serde_json::from_value(body.clone()).unwrap();
    assert_eq!(diagnostics.device_id, keys.device().device_id());
    let HealthReading::Observed { report } = diagnostics.health else {
        panic!("health not observed: {body}");
    };
    assert_eq!(report.status, HealthStatus::Degraded);
    assert_eq!(report.subsystems[0].reason, "no corrections for 12 s");
    assert_eq!(
        diagnostics.declarations,
        DeclarationsReading::Unavailable {
            reason: ReadFailure::ResponseSignatureInvalid
        },
        "a declaration the paired key did not sign is not shown"
    );
    assert_eq!(
        body["declarations"],
        json!({"status": "unavailable", "reason": {"code": "response_signature_invalid"}})
    );
}

#[tokio::test]
async fn diagnostics_read_both_documents_when_signed() {
    let keys = Keys::new(DRONE);
    let key = keys.signing.clone();
    let device_id = keys.device().device_id().to_owned();
    let agent = serve(keys.tls(), move |request| {
        let body = if request.target == HEALTH_PATH {
            health()
        } else {
            capabilities()
        };
        Reply::json(200, &body).signed(&key, &device_id, request)
    })
    .await;
    let server = server(HashMap::from([(7, agent.paired(&keys))])).await;

    let (status, body) = get_diagnostics(&server.router, 7).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let diagnostics: Diagnostics = serde_json::from_value(body).unwrap();
    assert!(matches!(diagnostics.health, HealthReading::Observed { .. }));
    let DeclarationsReading::Declared { declarations } = diagnostics.declarations else {
        panic!("declarations not read");
    };
    assert_eq!(declarations.software_version.as_deref(), Some("2026.12.1"));
    assert_eq!(declarations.contracts.unwrap()["config_schema"], 6);
    assert_eq!(declarations.document, capabilities());
    let mut targets: Vec<String> = agent.received().into_iter().map(|r| r.target).collect();
    targets.sort();
    assert_eq!(targets, [CAPABILITIES_PATH, HEALTH_PATH]);
}

#[tokio::test]
async fn diagnostics_of_an_impostor_name_the_pin() {
    let (keys, other) = (Keys::new(DRONE), Keys::new(OTHER));
    let key = other.signing.clone();
    let device_id = other.device().device_id().to_owned();
    let impostor = serve(other.tls(), move |request| {
        Reply::json(200, &health()).signed(&key, &device_id, request)
    })
    .await;
    let server = server(HashMap::from([(7, impostor.paired(&keys))])).await;

    let (_, body) = get_diagnostics(&server.router, 7).await;
    let pin = json!({"status": "unavailable", "reason": {"code": "tls_pin_mismatch"}});
    assert_eq!(body["health"], pin);
    assert_eq!(body["declarations"], pin);
    assert!(impostor.received().is_empty());
    let (_, body) = identity_alert(&server.router).await;
    assert_eq!(
        body["alerts"][0]["code"], "response_authentication_failed",
        "a certificate that is not the paired key raises the alert: {body}"
    );
}

#[tokio::test]
async fn diagnostics_need_a_paired_device() {
    let server = server(HashMap::new()).await;
    for sysid in [7, 0, 251] {
        let (status, body) = get_diagnostics(&server.router, sysid).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let envelope: ErrorEnvelope = serde_json::from_value(body).unwrap();
        assert_eq!(envelope.code, "device_not_paired");
        assert_eq!(envelope.params["sysid"], sysid);
    }
}

async fn identity_alert(router: &Router) -> (StatusCode, Value) {
    call(
        router,
        Request::get("/api/ops/v1/vehicles/7/identity-alert").header("x-test-actor", "operator"),
        Body::empty(),
    )
    .await
}

async fn acknowledge(router: &Router, role: &str, code: &str) -> (StatusCode, Value) {
    call(
        router,
        Request::post("/api/ops/v1/vehicles/7/identity-alert/ack")
            .header("x-test-actor", role)
            .header(header::CONTENT_TYPE, "application/json"),
        Body::from(json!({ "code": code }).to_string()),
    )
    .await
}

#[tokio::test]
async fn ack_does_not_bypass_auth() {
    let (keys, other) = (Keys::new(DRONE), Keys::new(OTHER));
    let forger = other.signing.clone();
    let device_id = keys.device().device_id().to_owned();
    let agent = serve(keys.tls(), move |request| {
        Reply::json(200, &health()).signed(&forger, &device_id, request)
    })
    .await;
    let server = server(HashMap::from([(7, agent.paired(&keys))])).await;

    let (status, body) = identity_alert(&server.router).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["alerts"],
        json!([]),
        "no alert before any exchange failed"
    );

    let (_, diagnostics) = get_diagnostics(&server.router, 7).await;
    let forged = json!({"status": "unavailable", "reason": {"code": "response_signature_invalid"}});
    assert_eq!(diagnostics["health"], forged);
    let (_, body) = identity_alert(&server.router).await;
    assert_eq!(body["device_id"], keys.device().device_id());
    let alerts = body["alerts"].as_array().unwrap();
    assert_eq!(alerts.len(), 1, "{body}");
    assert_eq!(alerts[0]["code"], "response_authentication_failed");
    assert_eq!(alerts[0]["acknowledged"], Value::Null);

    let (status, _) =
        acknowledge(&server.router, "operator", "response_authentication_failed").await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "operators see alerts, admins acknowledge them"
    );
    let (status, body) =
        acknowledge(&server.router, "admin", "response_authentication_failed").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["alerts"][0]["acknowledged"]["by"], "user");

    let (_, diagnostics) = get_diagnostics(&server.router, 7).await;
    assert_eq!(
        diagnostics["health"], forged,
        "an acknowledged alert lets no unverified response through"
    );
    let (_, body) = identity_alert(&server.router).await;
    assert_eq!(
        body["alerts"][0]["code"], "response_authentication_failed",
        "still open"
    );
    assert_eq!(body["alerts"][0]["acknowledged"]["by"], "user");
    let paired = server.registry.0.lock().unwrap()[&7].agent.clone();
    assert_eq!(
        paired,
        agent.paired(&keys),
        "no key was pinned by acknowledging"
    );

    let audited: Vec<(String, String)> = server
        .store
        .read(|conn| {
            let mut statement = conn.prepare("SELECT kind, actor FROM audit_events ORDER BY id")?;
            let rows = statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok::<_, simi_store::StoreError>(rows)
        })
        .await
        .unwrap();
    assert_eq!(
        audited,
        [("ops.identity_alert.ack".to_owned(), "user:user".to_owned())],
        "who acknowledged and when is audited"
    );
}

#[tokio::test]
async fn a_key_change_is_acknowledged_and_stays_listed() {
    let keys = Keys::new(DRONE);
    let key = keys.signing.clone();
    let device_id = keys.device().device_id().to_owned();
    let agent = serve(keys.tls(), move |request| {
        Reply::json(200, &health()).signed(&key, &device_id, request)
    })
    .await;
    let server = server(HashMap::from([(7, agent.paired(&keys))])).await;

    let (status, body) = acknowledge(&server.router, "admin", "encryption_key_changed").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "no_identity_alert");

    server
        .registry
        .0
        .lock()
        .unwrap()
        .get_mut(&7)
        .unwrap()
        .key_change = Some(KeyChange {
        epoch: 4,
        at: 1_800_000_000_000,
        acknowledged: None,
    });
    let (_, body) = identity_alert(&server.router).await;
    assert_eq!(
        body["alerts"],
        json!([{
            "code": "encryption_key_changed",
            "first_seen_at": 1_800_000_000_000_i64,
            "last_seen_at": 1_800_000_000_000_i64,
            "epoch": 4,
            "acknowledged": null,
        }])
    );
    let (status, body) = acknowledge(&server.router, "admin", "encryption_key_changed").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["alerts"][0]["acknowledged"]["by"], "user");

    let (_, diagnostics) = get_diagnostics(&server.router, 7).await;
    assert_eq!(diagnostics["health"]["status"], "observed");
    let (_, body) = identity_alert(&server.router).await;
    assert_eq!(
        body["alerts"].as_array().unwrap().len(),
        1,
        "a verified response clears only the signature alert"
    );
}

async fn get_raw(router: &Router, path: &str) -> axum::http::Response<Body> {
    router
        .clone()
        .oneshot(
            Request::get(path)
                .header(header::HOST, "localhost")
                .header("x-test-actor", "operator")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn get_json(router: &Router, path: &str) -> (StatusCode, Value) {
    call(
        router,
        Request::get(path).header("x-test-actor", "operator"),
        Body::empty(),
    )
    .await
}

fn error_code(body: Value) -> String {
    serde_json::from_value::<ErrorEnvelope>(body).unwrap().code
}

#[tokio::test]
async fn captures_list_the_newest_with_links_this_gcs_serves() {
    let keys = Keys::new(DRONE);
    let key = keys.signing.clone();
    let device_id = keys.device().device_id().to_owned();
    let agent = serve(keys.tls(), move |request| {
        let listing = json!({
            "capture_root": "/var/lib/dx-sky-drone/captures",
            "captures": [
                {"name": "사진 2.jpg", "bytes": 2048, "modified_ns": 2_000, "media_type": "image/jpeg", "url": "/api/v1/captures/x"},
                {"name": "../escape.jpg", "bytes": 1, "modified_ns": 1_500, "media_type": "image/jpeg", "url": "/api/v1/captures/y"},
                {"name": "IMG_0001.png", "bytes": 1024, "modified_ns": 1_000, "media_type": "image/png", "url": "/api/v1/captures/z"},
            ],
        });
        Reply::json(200, &listing).signed(&key, &device_id, request)
    })
    .await;
    let server = server(HashMap::from([(7, agent.paired(&keys))])).await;

    let (status, body) = get_json(&server.router, "/api/ops/v1/vehicles/7/captures").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({
            "sysid": 7,
            "capture_root": "/var/lib/dx-sky-drone/captures",
            "captures": [
                {"name": "사진 2.jpg", "bytes": 2048, "modified_ns": 2_000, "media_type": "image/jpeg",
                 "url": "/api/ops/v1/vehicles/7/captures/%EC%82%AC%EC%A7%84%202.jpg"},
                {"name": "IMG_0001.png", "bytes": 1024, "modified_ns": 1_000, "media_type": "image/png",
                 "url": "/api/ops/v1/vehicles/7/captures/IMG_0001.png"},
            ],
        }),
        "a name that leaves the folder is not listed"
    );
    let (status, _) = get_json(&server.router, "/api/ops/v1/vehicles/7/captures?limit=200").await;
    assert_eq!(status, StatusCode::OK);
    let targets: Vec<String> = agent.received().into_iter().map(|r| r.target).collect();
    assert_eq!(
        targets,
        ["/api/v1/captures?limit=50", "/api/v1/captures?limit=200"]
    );

    for limit in ["0", "201"] {
        let path = format!("/api/ops/v1/vehicles/7/captures?limit={limit}");
        let (status, body) = get_json(&server.router, &path).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(error_code(body), "invalid_capture_limit");
    }
    assert_eq!(agent.received().len(), 2, "a refused limit asks nothing");
}

#[tokio::test]
async fn captures_name_why_they_cannot_be_listed() {
    let (keys, other) = (Keys::new(DRONE), Keys::new(OTHER));
    let unsigned = serve(keys.tls(), |_| {
        Reply::json(200, &json!({"capture_root": "", "captures": []}))
    })
    .await;
    let impostor = serve(other.tls(), |_| Reply::json(200, &json!({}))).await;
    let closed = PairedAgent {
        address: closed_port().await,
        device: keys.device(),
    };
    let server = server(HashMap::from([
        (1, unsigned.paired(&keys)),
        (2, impostor.paired(&keys)),
        (3, closed),
    ]))
    .await;

    for (sysid, status, code) in [
        (1, StatusCode::BAD_GATEWAY, "companion_unverified"),
        (2, StatusCode::BAD_GATEWAY, "companion_unverified"),
        (3, StatusCode::SERVICE_UNAVAILABLE, "companion_unreachable"),
        (4, StatusCode::CONFLICT, "device_not_paired"),
    ] {
        let path = format!("/api/ops/v1/vehicles/{sysid}/captures");
        let (answered, body) = get_json(&server.router, &path).await;
        assert_eq!(
            (answered, error_code(body).as_str()),
            (status, code),
            "sysid {sysid}"
        );
    }
}

#[tokio::test]
async fn a_capture_streams_through_past_the_signed_response_limit() {
    let keys = Keys::new(DRONE);
    let photo: Vec<u8> = (0..5 * 1024 * 1024).map(|n: u32| (n % 251) as u8).collect();
    let served = photo.clone();
    let agent = serve(keys.tls(), move |request| {
        let content_type = if request.target.ends_with(".html") {
            "text/html"
        } else {
            "image/jpeg"
        };
        if request.target.contains("missing") {
            return Reply::json(404, &json!({"detail": "no such capture"}));
        }
        Reply {
            status: 200,
            headers: vec![("Content-Type".to_owned(), content_type.to_owned())],
            body: served.clone(),
        }
    })
    .await;
    let server = server(HashMap::from([(7, agent.paired(&keys))])).await;

    let response = get_raw(
        &server.router,
        "/api/ops/v1/vehicles/7/captures/IMG%200001.jpg",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers().clone();
    assert_eq!(headers[header::CONTENT_TYPE], "image/jpeg");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(
        body.len() == photo.len() && body == photo,
        "every byte arrives"
    );
    assert_eq!(
        agent.received()[0].target,
        "/api/v1/captures/IMG%200001.jpg"
    );

    let response = get_raw(&server.router, "/api/ops/v1/vehicles/7/captures/page.html").await;
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "application/octet-stream",
        "a capture never renders as a page"
    );

    let response = get_raw(
        &server.router,
        "/api/ops/v1/vehicles/7/captures/missing.jpg",
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        error_code(serde_json::from_slice(&body).unwrap()),
        "capture_not_found"
    );
}

#[tokio::test]
async fn a_capture_name_that_leaves_the_folder_is_refused_before_any_request() {
    let keys = Keys::new(DRONE);
    let agent = serve(keys.tls(), |_| Reply::json(200, &json!({}))).await;
    let server = server(HashMap::from([(7, agent.paired(&keys))])).await;

    for name in [
        "..",
        "%2e%2e",
        "..%2F..%2Fetc%2Fpasswd",
        "a%2Fb.jpg",
        "..%5Cx.jpg",
        "a%00.jpg",
    ] {
        let path = format!("/api/ops/v1/vehicles/7/captures/{name}");
        let (status, body) = get_json(&server.router, &path).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{name}");
        assert_eq!(error_code(body), "invalid_capture_name", "{name}");
    }
    assert!(agent.received().is_empty());
}

#[tokio::test]
async fn a_capture_larger_than_the_relay_takes_is_refused_from_its_length() {
    let keys = Keys::new(DRONE);
    let address = serve_raw(
        keys.tls(),
        b"HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: 70000000\r\n\r\n",
    )
    .await;
    let agent = PairedAgent {
        address,
        device: keys.device(),
    };
    let server = server(HashMap::from([(7, agent)])).await;

    let (status, body) = get_json(&server.router, "/api/ops/v1/vehicles/7/captures/big.dng").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let envelope: ErrorEnvelope = serde_json::from_value(body).unwrap();
    assert_eq!(envelope.code, "capture_too_large");
    assert_eq!(envelope.params["max_bytes"], 64 * 1024 * 1024);
}
