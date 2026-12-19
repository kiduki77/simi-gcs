#![allow(dead_code)]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use accounts::{Accounts, Clock, Config, ManualClock};
use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode, header};
use simi_http::{Api, ApiContext, ErrorEnvelope, Routes};
use simi_store::Store;
use tempfile::TempDir;
use tower::ServiceExt;

pub const HOST: &str = "gcs.local:8000";
pub const INSTALL_TOKEN: &str = "6f1c0e2a9b7d4c3e8a5f1b2c3d4e5f60";
pub const HOME: &str = "10.0.0.7:50000";

pub struct TestServer {
    pub router: Router,
    pub accounts: Accounts,
    /// Stands still until a test advances it.
    pub clock: ManualClock,
    pub db: PathBuf,
    pub install_token: PathBuf,
    store: Store,
    dir: TempDir,
}

/// The accounts routes under `/api/auth/v1`, plus `extra` under
/// `/api/test/v1`, gated by a real [`Accounts`].
pub async fn server(resync_every: Duration, extra: Routes) -> TestServer {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("install-token"),
        format!("{INSTALL_TOKEN}\n"),
    )
    .unwrap();
    open(dir, ManualClock::new(), resync_every, extra).await
}

impl TestServer {
    /// Stops this server and starts a new one on the same database, as a
    /// process restart would.
    pub async fn restart(self) -> TestServer {
        let TestServer {
            router,
            accounts,
            clock,
            store,
            dir,
            ..
        } = self;
        drop(router);
        drop(accounts);
        store.close().await.unwrap();
        open(dir, clock, accounts::RESYNC_EVERY, Routes::new()).await
    }

    /// Waits for every store write queued before this call, such as the
    /// second phase of an audit row, which the gate queues as it answers.
    pub async fn settle_writes(&self) {
        self.store
            .write(simi_store::Durability::Normal, |_| {
                Ok::<_, simi_store::StoreError>(())
            })
            .await
            .unwrap();
    }

    /// A second connection to the database, as the account CLI would open.
    pub fn cli(&self) -> simi_store::rusqlite::Connection {
        let conn = simi_store::rusqlite::Connection::open(&self.db).unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        conn
    }
}

async fn open(
    dir: TempDir,
    clock: ManualClock,
    resync_every: Duration,
    extra: Routes,
) -> TestServer {
    let db = dir.path().join("gcs.db");
    let install_token = dir.path().join("install-token");
    let store = Store::open(&db).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, accounts::MIGRATIONS])
        .await
        .unwrap();
    let accounts = Accounts::with_clock(
        store.clone(),
        Config {
            install_token: install_token.clone(),
            secure_cookie: false,
            resync_every,
        },
        Clock::from(clock.clone()),
    );
    let ctx = ApiContext::new(store.clone(), Arc::new(accounts.clone()));
    let (router, _) = Api::new(ctx)
        .nest("/api/auth/v1", accounts.routes())
        .nest("/api/platform/v1", accounts.service_token_routes())
        .nest("/api/test/v1", extra)
        .into_parts();
    TestServer {
        router,
        accounts,
        clock,
        db,
        install_token,
        store,
        dir,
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

/// A session row written straight into the table, `age` after login and
/// `idle` after last use, and the cookie that names it.
pub fn plant_session(server: &TestServer, age: Duration, idle: Duration) -> String {
    use sha2::Digest;
    let token = format!("{:064x}", rand_u128());
    let id_hash = hex::encode(sha2::Sha256::digest(token.as_bytes()));
    let now_ms = i64::try_from(
        Clock::from(server.clock.clone())
            .wall()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    let ms = |d: Duration| i64::try_from(d.as_millis()).unwrap();
    server
        .cli()
        .execute(
            "INSERT INTO sessions (id_hash, user_id, created_at, last_seen)
             SELECT ?1, id, ?2, ?3 FROM users WHERE role = 'admin'",
            (id_hash, now_ms - ms(age), now_ms - ms(idle)),
        )
        .unwrap();
    format!("simi_session={token}")
}

fn rand_u128() -> u128 {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).unwrap();
    u128::from_le_bytes(bytes)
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
