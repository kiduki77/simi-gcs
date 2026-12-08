#![allow(dead_code)]

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use simi_http::{
    Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, ErrorEnvelope, HttpError, Role,
    Routes, Scope,
};
use simi_store::Store;
use tempfile::TempDir;
use tokio::sync::watch;
use tower::ServiceExt;

pub const HOST: &str = "gcs.local:8000";

/// Reads `x-test-actor`: `admin`, `operator`, `service`, `broken` (the
/// session store is down), or `must_change` (an operator who must change
/// their password first, admitted only on `Auth::OwnAccount` routes). Sessions end when `end_sessions` is called.
pub struct FakeAuth {
    ended: watch::Sender<bool>,
}

impl FakeAuth {
    pub fn new() -> Arc<FakeAuth> {
        Arc::new(FakeAuth {
            ended: watch::Sender::new(false),
        })
    }

    pub fn end_sessions(&self) {
        self.ended.send_replace(true);
    }
}

pub fn user(role: Role) -> Actor {
    Actor::User {
        id: 1,
        username: format!("{role:?}").to_lowercase(),
        role,
    }
}

impl Authenticator for FakeAuth {
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let found = match headers.get("x-test-actor").map(|v| v.to_str().unwrap()) {
            None => Ok(None),
            Some("admin") => Ok(Some(user(Role::Admin))),
            Some("operator") => Ok(Some(user(Role::Operator))),
            Some("service") => Ok(Some(Actor::Service {
                name: "studio".to_owned(),
                scope: Scope::SimAttach,
            })),
            Some("broken") => Err(HttpError::Status(StatusCode::SERVICE_UNAVAILABLE).into()),
            Some("must_change") => Err(HttpError::Forbidden.into()),
            Some(other) => panic!("unknown test actor {other}"),
        };
        Box::pin(async move { found })
    }

    fn identify_own_account<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        if headers
            .get("x-test-actor")
            .is_some_and(|v| v == "must_change")
        {
            return Box::pin(async { Ok(Some(user(Role::Operator))) });
        }
        self.identify(headers)
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        let mut ended = self.ended.subscribe();
        Box::pin(async move {
            let _ = ended.wait_for(|ended| *ended).await;
        })
    }
}

pub struct TestApi {
    pub router: Router,
    pub store: Store,
    pub auth: Arc<FakeAuth>,
    _dir: TempDir,
}

/// `make` gets the store the gate audits into, for handlers that read it.
pub async fn test_api(make: impl FnOnce(Store) -> Routes) -> TestApi {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store.migrate(&[simi_http::MIGRATIONS]).await.unwrap();
    let auth = FakeAuth::new();
    let ctx = ApiContext::new(store.clone(), auth.clone());
    let (router, _) = Api::new(ctx)
        .nest("/api/test/v1", make(store.clone()))
        .into_parts();
    TestApi {
        router,
        store,
        auth,
        _dir: dir,
    }
}

pub fn request(method: &str, path: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(path)
        .header("host", HOST)
}

pub async fn send(router: &Router, request: Request<Body>) -> (StatusCode, Vec<u8>) {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, body.to_vec())
}

pub fn envelope(body: &[u8]) -> ErrorEnvelope {
    serde_json::from_slice(body)
        .unwrap_or_else(|_| panic!("not an envelope: {}", String::from_utf8_lossy(body)))
}

pub type AuditRow = (String, String, String, String, String);

/// Every audit row in id order: actor, kind, target, params_json, result.
/// Queues behind writes already submitted, so it sees their effect.
pub async fn audit_rows(store: &Store) -> Vec<AuditRow> {
    store
        .write(simi_store::Durability::Normal, |_| {
            Ok::<_, simi_store::StoreError>(())
        })
        .await
        .unwrap();
    store
        .read(|conn| {
            let mut statement = conn.prepare(
                "SELECT actor, kind, target, params_json, result FROM audit_events ORDER BY id",
            )?;
            let rows = statement
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok::<_, simi_store::StoreError>(rows)
        })
        .await
        .unwrap()
}
