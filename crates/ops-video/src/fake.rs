//! Test doubles: a MediaMTX control API on loopback, a launcher whose children the test ends,
//! settings the test sets, and an authenticator with sessions the test ends.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::{get, post};
use serde_json::Value;
use simi_http::{Actor, ApiError, Authenticator, BoxFuture, DomainError, Role};
use tokio::sync::{Notify, oneshot};

use crate::api::MediaApi;
use crate::streams::ServerProblem;
use crate::supervisor::{Launcher, RunningChild, VideoSettingsSource, VideoSetup};

/// MediaMTX's control API as far as the GCS calls it. It answers only while a child is alive.
#[derive(Clone, Default)]
pub struct FakeMediaMtx {
    pub paths: Arc<Mutex<Value>>,
    /// The `Authorization` header of each paths list call.
    pub authorizations: Arc<Mutex<Vec<String>>>,
    pub kicked: Arc<Mutex<Vec<String>>>,
    pub alive: Arc<Mutex<bool>>,
}

impl FakeMediaMtx {
    /// Serves on a loopback port; returns the API client and the port.
    pub async fn serve(&self) -> (MediaApi, u16) {
        *self.paths.lock().unwrap() = serde_json::json!({ "items": [] });
        let router = axum::Router::new()
            .route("/v3/paths/list", get(list))
            .route("/v3/{kind}/sessions/kick/{id}", post(kick))
            .with_state(self.clone());
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, router).await });
        (MediaApi::new(format!("http://127.0.0.1:{port}")), port)
    }

    pub fn set_paths(&self, paths: Value) {
        *self.paths.lock().unwrap() = paths;
    }
}

async fn list(
    State(fake): State<FakeMediaMtx>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    fake.authorizations
        .lock()
        .unwrap()
        .push(authorization.to_owned());
    if !*fake.alive.lock().unwrap() {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    Ok(Json(fake.paths.lock().unwrap().clone()))
}

async fn kick(
    State(fake): State<FakeMediaMtx>,
    UrlPath((kind, id)): UrlPath<(String, String)>,
) -> StatusCode {
    fake.kicked.lock().unwrap().push(format!("{kind}/{id}"));
    StatusCode::OK
}

/// Starts children that mark the fake API alive. The test ends one with [`FakeLauncher::kill`].
#[derive(Clone)]
pub struct FakeLauncher {
    pub mediamtx: FakeMediaMtx,
    pub launches: Arc<Mutex<Vec<String>>>,
    pub stops: Arc<Mutex<usize>>,
    deaths: Arc<Mutex<Vec<oneshot::Sender<()>>>>,
}

impl FakeLauncher {
    pub fn new(mediamtx: FakeMediaMtx) -> FakeLauncher {
        FakeLauncher {
            mediamtx,
            launches: Arc::default(),
            stops: Arc::default(),
            deaths: Arc::default(),
        }
    }

    /// Ends the newest child as if it crashed.
    pub fn kill(&self) {
        if let Some(death) = self.deaths.lock().unwrap().pop() {
            let _ = death.send(());
        }
    }
}

impl Launcher for FakeLauncher {
    fn launch<'a>(
        &'a self,
        conf: &'a Path,
    ) -> BoxFuture<'a, Result<Box<dyn RunningChild>, ServerProblem>> {
        Box::pin(async move {
            let text = std::fs::read_to_string(conf).expect("config written before launch");
            self.launches.lock().unwrap().push(text);
            *self.mediamtx.alive.lock().unwrap() = true;
            let (death, died) = oneshot::channel();
            self.deaths.lock().unwrap().push(death);
            Ok(Box::new(FakeChild {
                died,
                alive: Arc::clone(&self.mediamtx.alive),
                stops: Arc::clone(&self.stops),
            }) as Box<dyn RunningChild>)
        })
    }
}

struct FakeChild {
    died: oneshot::Receiver<()>,
    alive: Arc<Mutex<bool>>,
    stops: Arc<Mutex<usize>>,
}

impl RunningChild for FakeChild {
    fn exited(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            // Polled by reference: the supervisor drops this future on every tick.
            let _ = (&mut self.died).await;
            *self.alive.lock().unwrap() = false;
        })
    }

    fn stop(self: Box<Self>) -> BoxFuture<'static, ()> {
        *self.alive.lock().unwrap() = false;
        *self.stops.lock().unwrap() += 1;
        Box::pin(async {})
    }
}

/// Settings the test sets; `None` reads as unreadable.
#[derive(Clone, Default)]
pub struct FakeSettings(pub Arc<Mutex<Option<VideoSetup>>>);

impl FakeSettings {
    pub fn set(&self, setup: Option<VideoSetup>) {
        *self.0.lock().unwrap() = setup;
    }
}

impl VideoSettingsSource for FakeSettings {
    fn video(&self) -> BoxFuture<'_, Option<VideoSetup>> {
        let setup = *self.0.lock().unwrap();
        Box::pin(async move { setup })
    }
}

/// Sessions by cookie value. A session the test ends stops identifying and resolves its waiters.
#[derive(Clone, Default)]
pub struct FakeSessions {
    sessions: Arc<Mutex<HashMap<String, FakeSession>>>,
}

#[derive(Clone)]
pub enum FakeSession {
    Operator(Arc<Notify>),
    MustChangePassword,
}

struct PasswordChangeRequired;

impl DomainError for PasswordChangeRequired {
    fn code(&self) -> &'static str {
        "password_change_required"
    }

    fn status(&self) -> StatusCode {
        StatusCode::FORBIDDEN
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

impl FakeSessions {
    pub fn operator(&self, cookie: &str) {
        self.sessions.lock().unwrap().insert(
            cookie.to_owned(),
            FakeSession::Operator(Arc::new(Notify::new())),
        );
    }

    pub fn must_change(&self, cookie: &str) {
        self.sessions
            .lock()
            .unwrap()
            .insert(cookie.to_owned(), FakeSession::MustChangePassword);
    }

    pub fn end(&self, cookie: &str) {
        if let Some(FakeSession::Operator(ended)) = self.sessions.lock().unwrap().remove(cookie) {
            ended.notify_one();
        }
    }

    fn cookie(headers: &HeaderMap) -> Option<String> {
        let text = headers.get(header::COOKIE)?.to_str().ok()?;
        text.strip_prefix("simi_session=").map(str::to_owned)
    }
}

pub fn operator_actor() -> Actor {
    Actor::User {
        id: 1,
        username: "op".to_owned(),
        role: Role::Operator,
    }
}

pub fn cookie_header(value: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::COOKIE,
        format!("theme=dark; simi_session={value}").parse().unwrap(),
    );
    headers
}

impl Authenticator for FakeSessions {
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let found = Self::cookie(headers)
            .and_then(|cookie| self.sessions.lock().unwrap().get(&cookie).cloned());
        Box::pin(async move {
            match found {
                None => Ok(None),
                Some(FakeSession::Operator(_)) => Ok(Some(operator_actor())),
                Some(FakeSession::MustChangePassword) => Err(PasswordChangeRequired.into()),
            }
        })
    }

    fn session_ended(&self, _actor: &Actor, headers: &HeaderMap) -> BoxFuture<'static, ()> {
        let found = Self::cookie(headers)
            .and_then(|cookie| self.sessions.lock().unwrap().get(&cookie).cloned());
        Box::pin(async move {
            if let Some(FakeSession::Operator(ended)) = found {
                ended.notified().await;
            }
        })
    }
}

pub fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}
