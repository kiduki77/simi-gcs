//! The FC log pull yield: `POST /vehicles/{sysid}/flight-log/yield` (spec REC-21), over the
//! companion's yield call as the assembly reaches it.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use ops_api::Sysid;
use ops_records::yield_port::{FlightLogYieldPort, YieldAnswer, YieldError};
use serde_json::{Value, json};
use simi_http::{
    Actor, Api, ApiContext, ApiError, AssistantClass, Audit, Auth, Authenticator, BoxFuture,
    EventKind, Role,
};
use simi_store::{Durability, Store, StoreError};
use tempfile::TempDir;
use tower::ServiceExt;

const PREFIX: &str = "/api/ops/v1";
const SORTIE: &str = "3-20261208T101500Z";

struct Operator;

impl Authenticator for Operator {
    fn identify<'a>(&'a self, _: &'a HeaderMap) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        Box::pin(async {
            Ok(Some(Actor::User {
                id: 1,
                username: "operator".to_owned(),
                role: Role::Operator,
            }))
        })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

/// The companion's yield call, answering what the test set and recording each sysid asked.
#[derive(Clone)]
struct Companion {
    answer: Arc<Mutex<Result<YieldAnswer, YieldError>>>,
    asked: Arc<Mutex<Vec<u8>>>,
}

impl FlightLogYieldPort for Companion {
    fn yield_log_pull(&self, sysid: Sysid) -> BoxFuture<'_, Result<YieldAnswer, YieldError>> {
        self.asked.lock().unwrap().push(sysid.get());
        let answer = self.answer.lock().unwrap().clone();
        Box::pin(async move { answer })
    }
}

struct Gcs {
    router: Router,
    store: Store,
    companion: Companion,
    _dir: TempDir,
}

async fn gcs(answer: Result<YieldAnswer, YieldError>) -> Gcs {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, ops_records::MIGRATIONS])
        .await
        .unwrap();
    let companion = Companion {
        answer: Arc::new(Mutex::new(answer)),
        asked: Arc::default(),
    };
    let (router, _) = api(&store, &companion).into_parts();
    Gcs {
        router,
        store,
        companion,
        _dir: dir,
    }
}

fn api(store: &Store, companion: &Companion) -> Api {
    Api::new(ApiContext::new(store.clone(), Arc::new(Operator))).nest(
        PREFIX,
        ops_records::yield_routes(Arc::new(companion.clone())),
    )
}

impl Gcs {
    async fn yield_on(&self, sysid: u8) -> (StatusCode, Value) {
        let request = Request::post(format!("{PREFIX}/vehicles/{sysid}/flight-log/yield"))
            .header("host", "localhost")
            .body(Body::empty())
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (status, body)
    }

    fn answer(&self, next: Result<YieldAnswer, YieldError>) {
        *self.companion.answer.lock().unwrap() = next;
    }

    fn asked(&self) -> Vec<u8> {
        self.companion.asked.lock().unwrap().clone()
    }
}

fn answered(was_pulling: bool) -> YieldAnswer {
    YieldAnswer {
        answered: true,
        was_pulling,
        sortie_id: None,
        attempts: None,
    }
}

#[tokio::test]
async fn yield_reports_a_paused_pull() {
    let gcs = gcs(Ok(YieldAnswer {
        answered: true,
        was_pulling: true,
        sortie_id: Some(SORTIE.to_owned()),
        attempts: Some(2),
    }))
    .await;
    let (status, body) = gcs.yield_on(3).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({"answered": true, "was_pulling": true, "sortie_id": SORTIE, "attempts": 2})
    );
    assert_eq!(
        gcs.asked(),
        [3],
        "the companion of the path's vehicle is asked"
    );
}

#[tokio::test]
async fn yield_with_nothing_pulling_answers_false() {
    let gcs = gcs(Ok(answered(false))).await;
    let (status, body) = gcs.yield_on(3).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["answered"], true);
    assert_eq!(body["was_pulling"], false);
    assert_eq!(body["sortie_id"], Value::Null);
    assert_eq!(body["attempts"], Value::Null);
}

#[tokio::test]
async fn an_unanswered_yield_says_unknown() {
    let gcs = gcs(Ok(YieldAnswer {
        answered: false,
        was_pulling: false,
        sortie_id: None,
        attempts: None,
    }))
    .await;
    let (status, body) = gcs.yield_on(3).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        (&body["answered"], &body["was_pulling"]),
        (&json!(false), &json!(false)),
        "the recorder did not answer in its wait, so whether it was pulling is not known"
    );
}

#[tokio::test]
async fn yield_on_an_unpaired_or_invalid_vehicle_is_not_found() {
    let gcs = gcs(Err(YieldError::NotPaired)).await;
    let (status, body) = gcs.yield_on(3).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "device_not_paired");

    gcs.answer(Ok(answered(true)));
    for sysid in [0, 251] {
        let (status, body) = gcs.yield_on(sysid).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "sysid {sysid}: {body}");
        assert_eq!(body["code"], "unknown_vehicle", "sysid {sysid}");
    }
    assert_eq!(
        gcs.asked(),
        [3],
        "an impossible sysid is refused before any companion is asked"
    );
}

#[tokio::test]
async fn yield_on_an_unreachable_companion_is_503() {
    let gcs = gcs(Err(YieldError::Unreachable)).await;
    let (status, body) = gcs.yield_on(3).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["code"], "companion_unreachable");
}

#[tokio::test]
async fn an_old_companion_without_yield_is_unsupported() {
    let gcs = gcs(Err(YieldError::Unsupported)).await;
    let (status, body) = gcs.yield_on(3).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(body["code"], "companion_yield_unsupported");
}

#[tokio::test]
async fn a_malformed_yield_answer_fails() {
    let gcs = gcs(Err(YieldError::Invalid)).await;
    for (error, reason) in [
        (YieldError::Invalid, "invalid"),
        (YieldError::Status(500), "status"),
        (YieldError::ResponseForged, "response_forged"),
    ] {
        gcs.answer(Err(error));
        let (status, body) = gcs.yield_on(3).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{error:?}: {body}");
        assert_eq!(body["code"], "companion_yield_failed", "{error:?}");
        assert_eq!(body["params"]["reason"], reason, "{error:?}");
    }
}

#[tokio::test]
async fn yield_is_operator_and_audited_with_the_sysid() {
    let gcs = gcs(Ok(answered(true))).await;
    let api = api(&gcs.store, &gcs.companion);
    let route = api
        .routes()
        .find(|route| route.path == format!("{PREFIX}/vehicles/{{sysid}}/flight-log/yield"))
        .expect("the yield route is registered");
    assert_eq!(route.method, Method::POST);
    assert_eq!(route.auth, Auth::Session(Role::Operator), "operators may");
    assert_eq!(
        route.audit,
        Audit::Audited(EventKind::flight_command("records.flight_log_yield"))
    );
    assert_eq!(
        route.assistant,
        AssistantClass::Forbidden,
        "never offered to the assistant"
    );

    let (status, body) = gcs.yield_on(3).await;
    assert_eq!(status, StatusCode::OK, "an operator is answered: {body}");

    // A flight command's audit row is closed after the answer.
    let mut rows = Vec::new();
    for _ in 0..500 {
        rows = audit_rows(&gcs.store).await;
        if rows.first().is_some_and(|row| row.3 == "accepted") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (actor, kind, params, result) = &rows[0];
    assert_eq!(actor, "user:operator");
    assert_eq!(kind, "records.flight_log_yield");
    assert_eq!(result, "accepted");
    let params: Value = serde_json::from_str(params).unwrap();
    assert_eq!(
        params["sysid"], "3",
        "the path's sysid, as the gate records it"
    );
}

async fn audit_rows(store: &Store) -> Vec<(String, String, String, String)> {
    store
        .write(Durability::Normal, |_| Ok::<_, StoreError>(()))
        .await
        .unwrap();
    store
        .read(|conn| {
            let mut rows = conn
                .prepare("SELECT actor, kind, params_json, result FROM audit_events ORDER BY id")?;
            let read = rows
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok::<_, StoreError>(read)
        })
        .await
        .unwrap()
}
