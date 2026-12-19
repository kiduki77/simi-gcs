//! Implementer-owned G3-08 rows: the gate, the `limit` clamp, a bad path id, and a failed poll
//! that retries from the same cursor.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, header};
use ops_api::{Breach, FenceKind, FenceName, Position, PositionBasis, Source, Stamp, Sysid};
use serde_json::json;
use simi_http::{Api, ApiContext};
use tempfile::TempDir;
use tower::ServiceExt as _;

use super::*;

const PASSWORD: &str = "correct horse battery";
const HOME: &str = "127.0.0.1:50000";

struct Rig {
    dir: TempDir,
    http: Router,
    recorder: Recorder,
    inbox: Inbox,
    accounts: Accounts,
    cookie: String,
}

async fn call(
    http: &Router,
    method: &str,
    path: &str,
    cookie: Option<&str>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "localhost")
        .extension(ConnectInfo(HOME.parse::<SocketAddr>().unwrap()));
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    let response = http
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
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

async fn rig() -> Rig {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[
            simi_http::MIGRATIONS,
            accounts::MIGRATIONS,
            ops_records::MIGRATIONS,
            MIGRATIONS,
        ])
        .await
        .unwrap();
    let token_path = dir.path().join("install-token");
    crate::install_token::ensure(&token_path).unwrap();
    let accounts = Accounts::new(
        store.clone(),
        accounts::Config {
            install_token: token_path.clone(),
            secure_cookie: false,
            resync_every: accounts::RESYNC_EVERY,
        },
    );
    let recorder = Recorder::spawn(store.clone());
    let inbox = Inbox::open(store.clone(), accounts.clone(), recorder.clone())
        .await
        .unwrap();
    let http = Api::new(ApiContext::new(store.clone(), Arc::new(accounts.clone())))
        .nest("/api/auth/v1", accounts.routes())
        .nest("/api/platform/v1", inbox.routes())
        .into_parts()
        .0;
    let token = std::fs::read_to_string(&token_path).unwrap();
    let body = json!({ "username": "admin", "password": PASSWORD, "install_token": token.trim() });
    let request = Request::builder()
        .method("POST")
        .uri("/api/auth/v1/first-admin")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .extension(ConnectInfo(HOME.parse::<SocketAddr>().unwrap()))
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = http.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    Rig {
        dir,
        http,
        recorder,
        inbox,
        accounts,
        cookie,
    }
}

fn breach(vehicle: u8) -> GcsEvent {
    let at = Stamp::now();
    GcsEvent {
        at,
        sysid: Some(Sysid::new(vehicle).unwrap()),
        origin: RecordOrigin::Real,
        kind: EventKind::GeofenceBreached(Breach {
            fence: FenceName::new("north").unwrap(),
            kind: FenceKind::KeepIn,
            basis: PositionBasis {
                position: Position {
                    lat_deg: 37.5,
                    lon_deg: 127.0,
                },
                at,
                source: Source::Mavlink,
                gps: None,
            },
            distance_m: 4.0,
        }),
    }
}

impl Rig {
    async fn record(&self, count: usize) {
        for n in 0..count {
            self.recorder
                .record(breach(u8::try_from(n % 250).unwrap() + 1));
        }
        self.recorder.flush().await;
    }

    fn sql(&self, batch: &str) {
        let conn = Connection::open(self.dir.path().join("gcs.db")).unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        conn.execute_batch(batch).unwrap();
    }
}

#[tokio::test]
async fn the_inbox_needs_a_session() {
    let rig = rig().await;
    let (status, _) = call(&rig.http, "GET", "/api/platform/v1/inbox", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = call(&rig.http, "POST", "/api/platform/v1/inbox/1/read", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn limit_is_clamped_to_one_through_two_hundred() {
    let rig = rig().await;
    rig.record(205).await;
    for (limit, listed) in [("0", 1), ("1000", 200), ("7", 7)] {
        let (status, page) = call(
            &rig.http,
            "GET",
            &format!("/api/platform/v1/inbox?limit={limit}"),
            Some(&rig.cookie),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(
            page["notices"].as_array().unwrap().len(),
            listed,
            "limit={limit}"
        );
        assert_eq!(page["unread"], 205);
    }
}

#[tokio::test]
async fn a_bad_notice_id_is_a_bad_request() {
    let rig = rig().await;
    let (status, _) = call(
        &rig.http,
        "POST",
        "/api/platform/v1/inbox/abc/read",
        Some(&rig.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_failed_poll_retries_from_the_same_cursor() {
    let rig = rig().await;
    let mut connection = notice_messages(rig.inbox.notices(), rig.accounts.clone(), 1, Role::Admin);
    rig.record(1).await;
    rig.sql("ALTER TABLE gcs_events RENAME TO gcs_events_away");
    rig.inbox.poll().await;
    assert_eq!(
        rig.inbox.notices().borrow().next_seq,
        0,
        "a failed poll publishes nothing"
    );
    rig.sql("ALTER TABLE gcs_events_away RENAME TO gcs_events");
    rig.inbox.poll().await;
    match connection.next().await {
        Some(Message::Text(text)) => {
            let frame: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(frame["data"]["data"]["notice"]["kind"], "geofence_breached");
        }
        other => panic!("expected the notice the failed poll missed, got {other:?}"),
    }
}
