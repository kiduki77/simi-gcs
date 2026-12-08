#![allow(dead_code)]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use accounts::{Accounts, Config};
use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode, header};
use simi_http::{Api, ApiContext, ErrorEnvelope, Routes};
use simi_store::Store;
use tempfile::TempDir;
use tower::ServiceExt;

pub const HOST: &str = "gcs.local:8000";
pub const INSTALL_TOKEN: &str = "Zq3v0rjZf6pVwJ1kq9mQ2A";
pub const HOME: &str = "10.0.0.7:50000";

pub struct TestServer {
    pub router: Router,
    pub db: PathBuf,
    pub install_token: PathBuf,
    _dir: TempDir,
}

/// The accounts routes under `/api/auth/v1`, plus `extra` under
/// `/api/test/v1`, gated by a real [`Accounts`].
pub async fn server(resync_every: Duration, extra: Routes) -> TestServer {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("gcs.db");
    let install_token = dir.path().join("install-token");
    std::fs::write(&install_token, format!("{INSTALL_TOKEN}\n")).unwrap();
    let store = Store::open(&db).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, accounts::MIGRATIONS])
        .await
        .unwrap();
    let accounts = Accounts::new(
        store.clone(),
        Config {
            install_token: install_token.clone(),
            secure_cookie: false,
            resync_every,
        },
    );
    let ctx = ApiContext::new(store, Arc::new(accounts.clone()));
    let (router, _) = Api::new(ctx)
        .nest("/api/auth/v1", accounts.routes())
        .nest("/api/test/v1", extra)
        .into_parts();
    TestServer {
        router,
        db,
        install_token,
        _dir: dir,
    }
}

pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn json<T: serde::de::DeserializeOwned>(&self) -> T {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }

    pub fn envelope(&self) -> ErrorEnvelope {
        self.json()
    }

    /// `simi_session=<value>` from `Set-Cookie`, ready for a `Cookie` header.
    pub fn session_cookie(&self) -> String {
        let set = self
            .headers
            .get(header::SET_COOKIE)
            .expect("a Set-Cookie header")
            .to_str()
            .unwrap();
        set.split(';').next().unwrap().to_owned()
    }
}

pub async fn call(
    router: &Router,
    method: &str,
    path: &str,
    from: &str,
    cookie: Option<&str>,
    body: Option<serde_json::Value>,
) -> Reply {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, HOST)
        .extension(ConnectInfo(from.parse::<SocketAddr>().unwrap()));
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
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    Reply {
        status,
        headers,
        body,
    }
}

pub async fn create_first_admin(router: &Router, username: &str, password: &str) -> Reply {
    call(
        router,
        "POST",
        "/api/auth/v1/first-admin",
        HOME,
        None,
        Some(serde_json::json!({
            "username": username,
            "password": password,
            "install_token": INSTALL_TOKEN,
        })),
    )
    .await
}

pub async fn login(router: &Router, from: &str, username: &str, password: &str) -> Reply {
    call(
        router,
        "POST",
        "/api/auth/v1/login",
        from,
        None,
        Some(serde_json::json!({ "username": username, "password": password })),
    )
    .await
}
