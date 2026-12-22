//! Test doubles: a MediaMTX control API on loopback, a launcher whose children the test ends,
//! settings the test sets, and an authenticator with sessions the test ends.

use std::collections::{BTreeMap, HashMap};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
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
    /// Config paths by name, as `/v3/config/paths/list` shows them.
    pub config: Arc<Mutex<BTreeMap<String, Value>>>,
    /// Each config add, patch and delete in the order it was applied or refused.
    pub config_calls: Arc<Mutex<Vec<ConfigCall>>>,
    pub config_list: Arc<Mutex<ListAnswer>>,
    hold_add: Arc<Mutex<Option<AddHold>>>,
}

/// One config add, patch or delete.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigCall {
    pub method: String,
    pub name: String,
    /// `Value::Null` when the call carried no JSON.
    pub body: Value,
    pub authorization: String,
    pub status: u16,
}

/// How `/v3/config/paths/list` answers while the child is alive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ListAnswer {
    #[default]
    Ok,
    Unavailable,
    /// Never answers; the client's call timeout ends it.
    Hang,
    /// 200 with JSON cut short.
    Garbage,
}

/// An add for `name` that waits: `arrived` fires when it reaches the fake, and the add is applied
/// only after the test notifies `release`.
#[derive(Clone)]
pub struct AddHold {
    pub name: String,
    pub arrived: Arc<Notify>,
    pub release: Arc<Notify>,
}

/// The config path `mediamtx.yml` declares, which survives a restart.
pub const FILE_PATH: &str = "~^vehicle-[0-9]+$";

/// What MediaMTX 1.22 lists for a path conf field the GCS never set.
fn conf_defaults() -> Value {
    serde_json::json!({
        "source": "publisher",
        "sourceOnDemand": false,
        "rtspTransport": "automatic",
        "record": false,
        "runOnInit": "",
        "runOnReady": "",
    })
}

impl FakeMediaMtx {
    /// Serves on a loopback port; returns the API client and the port.
    pub async fn serve(&self) -> (MediaApi, u16) {
        *self.paths.lock().unwrap() = serde_json::json!({ "items": [] });
        self.restart();
        let router = axum::Router::new()
            .route("/v3/paths/list", get(list))
            .route("/v3/{kind}/sessions/kick/{id}", post(kick))
            .route("/v3/config/paths/list", get(config_list))
            .route("/v3/config/paths/add/{name}", post(config_add))
            .route("/v3/config/paths/patch/{name}", patch(config_patch))
            .route("/v3/config/paths/delete/{name}", delete(config_delete))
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

    /// MediaMTX started again: only the paths its file declares are left.
    pub fn restart(&self) {
        *self.config.lock().unwrap() =
            BTreeMap::from([(FILE_PATH.to_owned(), serde_json::json!({}))]);
    }

    /// Puts a config path in place as if someone had added it earlier.
    pub fn seed_config(&self, name: &str, conf: Value) {
        self.config.lock().unwrap().insert(name.to_owned(), conf);
    }

    /// The listed conf of `name`, defaults included.
    pub fn config_of(&self, name: &str) -> Option<Value> {
        let config = self.config.lock().unwrap();
        config.get(name).map(|conf| listed(name, conf))
    }

    pub fn config_names(&self) -> Vec<String> {
        self.config.lock().unwrap().keys().cloned().collect()
    }

    pub fn config_calls(&self) -> Vec<ConfigCall> {
        self.config_calls.lock().unwrap().clone()
    }

    pub fn clear_config_calls(&self) {
        self.config_calls.lock().unwrap().clear();
    }

    pub fn answer_list(&self, answer: ListAnswer) {
        *self.config_list.lock().unwrap() = answer;
    }

    /// Holds the next add of `name` until the returned hold is released.
    pub fn hold_add(&self, name: &str) -> AddHold {
        let hold = AddHold {
            name: name.to_owned(),
            arrived: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        };
        *self.hold_add.lock().unwrap() = Some(hold.clone());
        hold
    }

    fn record(&self, method: &str, name: &str, body: Value, headers: &HeaderMap, status: u16) {
        let authorization = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        self.config_calls.lock().unwrap().push(ConfigCall {
            method: method.to_owned(),
            name: name.to_owned(),
            body,
            authorization,
            status,
        });
    }
}

fn listed(name: &str, conf: &Value) -> Value {
    let mut item = conf_defaults();
    if let (Some(item), Some(conf)) = (item.as_object_mut(), conf.as_object()) {
        for (key, value) in conf {
            item.insert(key.clone(), value.clone());
        }
        item.insert("name".to_owned(), Value::String(name.to_owned()));
    }
    item
}

async fn config_list(State(fake): State<FakeMediaMtx>) -> Response {
    if !*fake.alive.lock().unwrap() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let answer = *fake.config_list.lock().unwrap();
    match answer {
        ListAnswer::Ok => {
            let items: Vec<Value> = fake
                .config
                .lock()
                .unwrap()
                .iter()
                .map(|(name, conf)| listed(name, conf))
                .collect();
            Json(serde_json::json!({
                "itemCount": items.len(),
                "pageCount": 1,
                "items": items,
            }))
            .into_response()
        }
        ListAnswer::Unavailable => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        ListAnswer::Hang => std::future::pending::<Response>().await,
        ListAnswer::Garbage => (
            [(header::CONTENT_TYPE, "application/json")],
            r#"{"itemCount":1,"pageCount":1,"items":[{"name":"vehic"#,
        )
            .into_response(),
    }
}

fn json_body(bytes: &[u8]) -> Value {
    if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(bytes).unwrap_or(Value::String("not json".to_owned()))
    }
}

async fn config_add(
    State(fake): State<FakeMediaMtx>,
    UrlPath(name): UrlPath<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> StatusCode {
    let held = fake
        .hold_add
        .lock()
        .unwrap()
        .take_if(|hold| hold.name == name);
    if let Some(hold) = held {
        hold.arrived.notify_one();
        hold.release.notified().await;
    }
    let body = json_body(&body);
    let status = if !*fake.alive.lock().unwrap() {
        StatusCode::SERVICE_UNAVAILABLE
    } else if !body.is_object() {
        StatusCode::BAD_REQUEST
    } else {
        let mut config = fake.config.lock().unwrap();
        if config.contains_key(&name) {
            StatusCode::BAD_REQUEST
        } else {
            config.insert(name.clone(), body.clone());
            StatusCode::OK
        }
    };
    fake.record("POST", &name, body, &headers, status.as_u16());
    status
}

async fn config_patch(
    State(fake): State<FakeMediaMtx>,
    UrlPath(name): UrlPath<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> StatusCode {
    let body = json_body(&body);
    let status = if !*fake.alive.lock().unwrap() {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        let mut config = fake.config.lock().unwrap();
        match (config.get_mut(&name), body.as_object()) {
            (None, _) => StatusCode::NOT_FOUND,
            (Some(_), None) => StatusCode::BAD_REQUEST,
            (Some(conf), Some(changes)) => {
                if let Some(conf) = conf.as_object_mut() {
                    for (key, value) in changes {
                        conf.insert(key.clone(), value.clone());
                    }
                }
                StatusCode::OK
            }
        }
    };
    fake.record("PATCH", &name, body, &headers, status.as_u16());
    status
}

async fn config_delete(
    State(fake): State<FakeMediaMtx>,
    UrlPath(name): UrlPath<String>,
    headers: HeaderMap,
) -> StatusCode {
    let status = if !*fake.alive.lock().unwrap() {
        StatusCode::SERVICE_UNAVAILABLE
    } else if fake.config.lock().unwrap().remove(&name).is_some() {
        StatusCode::OK
    } else {
        StatusCode::NOT_FOUND
    };
    fake.record("DELETE", &name, Value::Null, &headers, status.as_u16());
    status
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
