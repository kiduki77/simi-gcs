//! G3-08 acceptance tests (frozen). The inbox, its stream frames and its read marks over a real
//! store, real accounts and a real recorder. Ordering comes from `recorder.flush()`,
//! `Inbox::poll()` and the signup forwarder's watch; an absent frame is shown by the next frame
//! being a later notice.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime};

use accounts::Accounts;
use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::extract::ws::Message;
use axum::http::{Request, StatusCode, header};
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use ops_api::{
    Armed, Breach, ClearReason, FenceKind, FenceName, Mode, Position, PositionBasis, Source, Stamp,
    SwitchReason, Sysid, VehicleStatus,
};
use ops_records::check::CheckDepth;
use ops_records::{EventKind, EventKindName, GcsEvent, RecordOrigin, Recorder};
use serde_json::{Value, json};
use simi_http::{Api, ApiContext, Role};
use simi_store::Store;
use simi_store::rusqlite::{Connection, params};
use tempfile::TempDir;
use tower::ServiceExt as _;

use super::{Inbox, MIGRATIONS, notice_messages};
use crate::assembly::stream::CLOSE_RESYNC;

const PASSWORD: &str = "correct horse battery";
const HOME: &str = "127.0.0.1:50000";
const INBOX: &str = "/api/platform/v1/inbox";
const PREFS: &str = "/api/auth/v1/me/preferences";
const EVENTS: &str = "/api/ops/v1/events";
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// Signups are throttled per address, so each one comes from its own.
static PEERS: AtomicU32 = AtomicU32::new(0);

fn fresh_peer() -> String {
    let n = PEERS.fetch_add(1, Ordering::Relaxed);
    format!("10.{}.{}.1:40000", (n / 250) % 250, n % 250)
}

#[derive(Clone)]
struct User {
    id: i64,
    username: String,
    role: Role,
    cookie: String,
}

struct Gcs {
    http: Router,
    store: Store,
    accounts: Accounts,
    recorder: Recorder,
    inbox: Inbox,
    admin: User,
    operator: User,
    dir: TempDir,
}

struct Reply {
    status: StatusCode,
    body: Value,
    cookie: Option<String>,
}

async fn call(
    http: &Router,
    method: &str,
    path: &str,
    cookie: Option<&str>,
    body: Option<Value>,
    peer: &str,
) -> Reply {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "localhost")
        .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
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
    let response = http.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let cookie = response.headers().get(header::SET_COOKIE).map(|value| {
        let text = value.to_str().unwrap();
        text.split(';').next().unwrap().to_owned()
    });
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Reply {
        status,
        body,
        cookie,
    }
}

async fn open_store(dir: &TempDir) -> Store {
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
    store
}

fn accounts_on(store: &Store, dir: &TempDir) -> Accounts {
    Accounts::new(
        store.clone(),
        accounts::Config {
            install_token: dir.path().join("install-token"),
            secure_cookie: false,
            resync_every: accounts::RESYNC_EVERY,
        },
    )
}

fn auth_router(store: &Store, accounts: &Accounts) -> Router {
    Api::new(ApiContext::new(store.clone(), Arc::new(accounts.clone())))
        .nest("/api/auth/v1", accounts.routes())
        .into_parts()
        .0
}

fn router(store: &Store, accounts: &Accounts, inbox: &Inbox) -> Router {
    Api::new(ApiContext::new(store.clone(), Arc::new(accounts.clone())))
        .nest("/api/auth/v1", accounts.routes())
        .nest("/api/ops/v1", ops_records::routes(store.clone()))
        .nest("/api/platform/v1", inbox.routes())
        .into_parts()
        .0
}

async fn login(http: &Router, username: &str) -> String {
    let reply = call(
        http,
        "POST",
        "/api/auth/v1/login",
        None,
        Some(json!({ "username": username, "password": PASSWORD })),
        HOME,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{username} logs in");
    reply.cookie.expect("a session cookie")
}

/// Posts an anonymous signup for `username` from an address of its own.
async fn post_signup(http: &Router, username: &str) {
    let form = json!({
        "username": username,
        "password": PASSWORD,
        "name": "Kim Pilot",
        "contact": "010-0000-0000",
    });
    let reply = call(
        http,
        "POST",
        "/api/auth/v1/signup",
        None,
        Some(form),
        &fresh_peer(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
}

/// The id of `username`'s waiting signup request.
async fn request_id(http: &Router, admin: &User, username: &str) -> i64 {
    let reply = call(
        http,
        "GET",
        "/api/auth/v1/users",
        Some(&admin.cookie),
        None,
        HOME,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    reply.body["signup_requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|request| request["username"] == username)
        .expect("the request is listed")["id"]
        .as_i64()
        .unwrap()
}

/// Signs `username` up, approves it, and logs it in.
async fn operator_account(http: &Router, admin: &User, username: &str) -> User {
    post_signup(http, username).await;
    let id = request_id(http, admin, username).await;
    let approved = call(
        http,
        "POST",
        &format!("/api/auth/v1/signup-requests/{id}/approve"),
        Some(&admin.cookie),
        None,
        HOME,
    )
    .await;
    assert_eq!(approved.status, StatusCode::CREATED, "{}", approved.body);
    User {
        id: approved.body["id"].as_i64().unwrap(),
        username: username.to_owned(),
        role: Role::Operator,
        cookie: login(http, username).await,
    }
}

/// An admin and an operator `pilot`, both made before the inbox opened, so neither signup is a
/// notice.
async fn start() -> Gcs {
    let dir = TempDir::new().unwrap();
    let store = open_store(&dir).await;
    let token_path = dir.path().join("install-token");
    crate::install_token::ensure(&token_path).unwrap();
    let accounts = accounts_on(&store, &dir);
    let setup = auth_router(&store, &accounts);
    let token = std::fs::read_to_string(&token_path).unwrap();
    let first = call(
        &setup,
        "POST",
        "/api/auth/v1/first-admin",
        None,
        Some(json!({ "username": "admin", "password": PASSWORD, "install_token": token.trim() })),
        HOME,
    )
    .await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.body);
    let admin = User {
        id: first.body["id"].as_i64().unwrap(),
        username: "admin".to_owned(),
        role: Role::Admin,
        cookie: first.cookie.expect("a session cookie"),
    };
    let operator = operator_account(&setup, &admin, "pilot").await;
    let recorder = Recorder::spawn(store.clone());
    let inbox = Inbox::open(store.clone(), accounts.clone(), recorder.clone())
        .await
        .unwrap();
    let http = router(&store, &accounts, &inbox);
    Gcs {
        http,
        store,
        accounts,
        recorder,
        inbox,
        admin,
        operator,
        dir,
    }
}

impl Gcs {
    /// Stops everything and opens the same database again, as a process restart would.
    async fn reopen(self) -> Gcs {
        let Gcs {
            http,
            store,
            accounts,
            recorder,
            inbox,
            admin,
            operator,
            dir,
        } = self;
        recorder.flush().await;
        drop((http, inbox, recorder, accounts));
        store.close().await.unwrap();
        let store = open_store(&dir).await;
        let accounts = accounts_on(&store, &dir);
        let recorder = Recorder::spawn(store.clone());
        let inbox = Inbox::open(store.clone(), accounts.clone(), recorder.clone())
            .await
            .unwrap();
        let http = router(&store, &accounts, &inbox);
        let admin = User {
            cookie: login(&http, &admin.username).await,
            ..admin
        };
        let operator = User {
            cookie: login(&http, &operator.username).await,
            ..operator
        };
        Gcs {
            http,
            store,
            accounts,
            recorder,
            inbox,
            admin,
            operator,
            dir,
        }
    }

    /// Writes `events` to `gcs_events`, without a poll.
    async fn record(&self, events: impl IntoIterator<Item = GcsEvent>) {
        for event in events {
            self.recorder.record(event);
        }
        self.recorder.flush().await;
    }

    /// Writes `events` and polls once, so their notices are published.
    async fn publish(&self, events: impl IntoIterator<Item = GcsEvent>) {
        self.record(events).await;
        self.inbox.poll().await;
    }

    /// An anonymous signup for `username`, forwarded to the recorder and written. Not polled.
    async fn signup(&self, username: &str) -> i64 {
        post_signup(&self.http, username).await;
        let id = request_id(&self.http, &self.admin, username).await;
        let mut forwarded = self.inbox.signups_forwarded();
        forwarded
            .wait_for(|last| *last >= Some(id))
            .await
            .expect("the forwarder runs while the inbox does");
        self.recorder.flush().await;
        id
    }

    fn connect(&self, user: &User) -> BoxStream<'static, Message> {
        notice_messages(
            self.inbox.notices(),
            self.accounts.clone(),
            user.id,
            user.role,
        )
    }

    async fn page(&self, user: &User, query: &str) -> Value {
        let reply = call(
            &self.http,
            "GET",
            &format!("{INBOX}{query}"),
            Some(&user.cookie),
            None,
            HOME,
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        reply.body
    }

    async fn mark_read(&self, user: &User, id: i64) -> Reply {
        call(
            &self.http,
            "POST",
            &format!("{INBOX}/{id}/read"),
            Some(&user.cookie),
            None,
            HOME,
        )
        .await
    }

    async fn set_notifications(&self, user: &User, notifications: Value) {
        let reply = call(
            &self.http,
            "PATCH",
            PREFS,
            Some(&user.cookie),
            Some(json!({ "notifications": notifications })),
            HOME,
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    }

    async fn events(&self, user: &User, query: &str) -> Value {
        let reply = call(
            &self.http,
            "GET",
            &format!("{EVENTS}{query}"),
            Some(&user.cookie),
            None,
            HOME,
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        reply.body
    }

    /// A second connection to the database.
    fn sql(&self) -> Connection {
        let conn = Connection::open(self.dir.path().join("gcs.db")).unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        conn
    }

    fn count(&self, query: &str, params: impl simi_store::rusqlite::Params) -> i64 {
        self.sql()
            .query_row(query, params, |row| row.get(0))
            .unwrap()
    }

    /// The id of the newest recorded event of `kind`.
    fn newest_event(&self, kind: &str) -> i64 {
        self.sql()
            .query_row(
                "SELECT MAX(id) FROM gcs_events WHERE kind = ?1",
                [kind],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn break_preferences(&self) {
        self.sql()
            .execute_batch("DROP TABLE user_preferences")
            .unwrap();
    }
}

fn sysid(value: u8) -> Sysid {
    Sysid::new(value).unwrap()
}

fn vehicle_event(vehicle: u8, kind: EventKind) -> GcsEvent {
    GcsEvent {
        at: Stamp::now(),
        sysid: Some(sysid(vehicle)),
        origin: RecordOrigin::Real,
        kind,
    }
}

fn gcs_event(kind: EventKind) -> GcsEvent {
    GcsEvent {
        at: Stamp::now(),
        sysid: None,
        origin: RecordOrigin::Real,
        kind,
    }
}

fn status(vehicle: u8, from: VehicleStatus, to: VehicleStatus) -> GcsEvent {
    vehicle_event(vehicle, EventKind::StatusChanged { from, to })
}

fn offline(vehicle: u8) -> GcsEvent {
    status(vehicle, VehicleStatus::Landed, VehicleStatus::Offline)
}

fn breach(vehicle: u8) -> GcsEvent {
    let at = Stamp::now();
    vehicle_event(
        vehicle,
        EventKind::GeofenceBreached(Breach {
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
    )
}

fn armed(vehicle: u8) -> GcsEvent {
    vehicle_event(vehicle, EventKind::ArmedChanged(Armed::Armed))
}

fn archive_problems() -> GcsEvent {
    gcs_event(EventKind::ArchiveProblemsFound {
        depth: CheckDepth::Quick,
        files_missing: 1,
        hash_mismatch: 0,
        orphans: 0,
    })
}

fn days_ago(event: GcsEvent, days: u32) -> GcsEvent {
    GcsEvent {
        at: Stamp {
            wall: SystemTime::now() - DAY * days,
            mono: Instant::now(),
        },
        ..event
    }
}

/// Vehicles 1 to 250 in turn, as many breaches as asked.
fn breaches(count: usize) -> Vec<GcsEvent> {
    (0..count)
        .map(|n| breach(u8::try_from(n % 250).unwrap() + 1))
        .collect()
}

/// The next notice frame's `data`: `{notice, toast, sound}`.
async fn next_frame(connection: &mut BoxStream<'static, Message>) -> Value {
    match connection.next().await {
        Some(Message::Text(text)) => {
            let message: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(message["type"], "platform", "{message}");
            assert_eq!(message["data"]["type"], "notice", "{message}");
            message["data"]["data"].clone()
        }
        other => panic!("expected a notice frame, got {other:?}"),
    }
}

/// The close code the connection ends with, past any frames before it.
async fn close_code(connection: &mut BoxStream<'static, Message>) -> u16 {
    loop {
        match connection.next().await {
            Some(Message::Close(Some(frame))) => return frame.code,
            Some(Message::Text(_)) => {}
            other => panic!("expected a close frame, got {other:?}"),
        }
    }
}

fn notices(page: &Value) -> &Vec<Value> {
    page["notices"].as_array().expect("notices is a list")
}

fn kinds(page: &Value) -> Vec<String> {
    notices(page)
        .iter()
        .map(|notice| notice["kind"].as_str().unwrap().to_owned())
        .collect()
}

fn ids(page: &Value) -> Vec<i64> {
    notices(page)
        .iter()
        .map(|notice| notice["id"].as_i64().unwrap())
        .collect()
}

fn toast_and_sound(frame: &Value) -> (bool, bool) {
    (
        frame["toast"].as_bool().expect("toast is a bool"),
        frame["sound"].as_bool().expect("sound is a bool"),
    )
}

#[tokio::test]
async fn notice_respects_preferences() {
    let gcs = start().await;
    gcs.set_notifications(
        &gcs.operator,
        json!({ "kinds": { "link_lost": { "toast": false } } }),
    )
    .await;
    let mut operator = gcs.connect(&gcs.operator);
    gcs.publish([offline(3), breach(3)]).await;

    let lost = next_frame(&mut operator).await;
    assert_eq!(lost["notice"]["kind"], "link_lost");
    assert_eq!(lost["notice"]["sysid"], 3);
    assert_eq!(
        toast_and_sound(&lost),
        (false, false),
        "a kind whose toast is off neither toasts nor sounds"
    );
    let breached = next_frame(&mut operator).await;
    assert_eq!(breached["notice"]["kind"], "geofence_breached");
    assert_eq!(toast_and_sound(&breached), (true, true));

    let page = gcs.page(&gcs.operator, "").await;
    assert_eq!(
        kinds(&page),
        ["geofence_breached", "link_lost"],
        "the list keeps a kind whose toast is off"
    );
    assert_eq!(page["unread"], 2);
}

#[tokio::test]
async fn notice_sound_follows_severity() {
    let gcs = start().await;
    let mut admin = gcs.connect(&gcs.admin);

    gcs.publish([archive_problems()]).await;
    let quiet = next_frame(&mut admin).await;
    assert_eq!(quiet["notice"]["kind"], "archive_problems_found");
    assert_eq!(quiet["notice"]["severity"], "warning");
    assert_eq!(
        toast_and_sound(&quiet),
        (true, false),
        "warning sound is off by default"
    );

    gcs.set_notifications(&gcs.admin, json!({ "sound": { "warning": true } }))
        .await;
    gcs.publish([archive_problems()]).await;
    let loud = next_frame(&mut admin).await;
    assert_eq!(loud["notice"]["kind"], "archive_problems_found");
    assert_eq!(toast_and_sound(&loud), (true, true));

    gcs.signup("newpilot").await;
    gcs.inbox.poll().await;
    let signup = next_frame(&mut admin).await;
    assert_eq!(signup["notice"]["kind"], "signup_requested");
    assert_eq!(signup["notice"]["severity"], "info");
    assert_eq!(
        toast_and_sound(&signup),
        (true, false),
        "info never sounds, with critical and warning sound both on"
    );
}

#[tokio::test]
async fn inbox_switch_hides_kind() {
    let gcs = start().await;
    gcs.set_notifications(
        &gcs.operator,
        json!({ "kinds": { "geofence_breached": { "inbox": false, "toast": false } } }),
    )
    .await;
    let mut operator = gcs.connect(&gcs.operator);
    gcs.publish([breach(1), offline(2)]).await;
    let first = next_frame(&mut operator).await;
    assert_eq!(
        first["notice"]["kind"], "link_lost",
        "a kind with inbox and toast off gets no frame"
    );
    let page = gcs.page(&gcs.operator, "").await;
    assert_eq!(kinds(&page), ["link_lost"], "nor a place in the list");
    assert_eq!(page["unread"], 1, "nor a count");

    gcs.set_notifications(
        &gcs.operator,
        json!({ "kinds": { "geofence_breached": { "inbox": false, "toast": true } } }),
    )
    .await;
    gcs.publish([breach(1)]).await;
    let toasted = next_frame(&mut operator).await;
    assert_eq!(toasted["notice"]["kind"], "geofence_breached");
    assert_eq!(toast_and_sound(&toasted), (true, true));
    let page = gcs.page(&gcs.operator, "").await;
    assert_eq!(
        kinds(&page),
        ["link_lost"],
        "a toast does not put an inbox-off kind in the list"
    );
    assert_eq!(page["unread"], 1);
}

#[tokio::test]
async fn signup_request_reaches_admins_only() {
    let gcs = start().await;
    let mut admin = gcs.connect(&gcs.admin);
    let mut operator = gcs.connect(&gcs.operator);
    let request = gcs.signup("newpilot").await;
    gcs.inbox.poll().await;

    let framed = next_frame(&mut admin).await;
    assert_eq!(framed["notice"]["kind"], "signup_requested");
    assert_eq!(framed["notice"]["params"], json!({ "request_id": request }));
    let page = gcs.page(&gcs.admin, "").await;
    assert_eq!(kinds(&page), ["signup_requested"]);
    let notice = &notices(&page)[0];
    assert_eq!(notice["params"], json!({ "request_id": request }));
    assert_eq!(notice["sysid"], Value::Null);
    let notice_id = notice["id"].as_i64().unwrap();

    let page = gcs.page(&gcs.operator, "").await;
    assert!(
        kinds(&page).is_empty(),
        "an operator is not listed a signup"
    );
    assert_eq!(page["unread"], 0);
    gcs.publish([offline(5)]).await;
    let next = next_frame(&mut operator).await;
    assert_eq!(
        next["notice"]["kind"], "link_lost",
        "an operator gets no signup frame"
    );
    let refused = gcs.mark_read(&gcs.operator, notice_id).await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND);
    assert_eq!(refused.body["code"], "notice_not_found");

    let stored: Vec<String> = gcs
        .sql()
        .prepare("SELECT params_json FROM gcs_events WHERE kind = 'signup_requested'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(stored.len(), 1, "one event per signup request");
    assert!(
        !stored[0].contains("newpilot"),
        "the event holds no username: {}",
        stored[0]
    );
}

#[tokio::test]
async fn operator_event_log_hides_signups() {
    let gcs = start().await;
    gcs.record([armed(1)]).await;
    let request = gcs.signup("newpilot").await;
    let signup_rows = |page: &Value| -> Vec<Value> {
        page["events"]
            .as_array()
            .expect("events is a list")
            .iter()
            .filter(|event| event["kind"] == "signup_requested")
            .cloned()
            .collect()
    };

    let all = gcs.events(&gcs.operator, "").await;
    assert!(
        signup_rows(&all).is_empty(),
        "an operator's event log has no signup row: {all}"
    );
    assert!(
        !all["events"].as_array().unwrap().is_empty(),
        "the operator still sees other events"
    );
    let filtered = gcs.events(&gcs.operator, "?kind=signup_requested").await;
    assert_eq!(filtered["events"], json!([]), "nor through the kind filter");

    let all = gcs.events(&gcs.admin, "").await;
    let rows = signup_rows(&all);
    assert_eq!(rows.len(), 1, "an admin sees the signup row: {all}");
    assert_eq!(rows[0]["params"], json!({ "request_id": request }));
    let filtered = gcs.events(&gcs.admin, "?kind=signup_requested").await;
    assert_eq!(signup_rows(&filtered).len(), 1);
    assert_eq!(filtered["events"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn link_loss_reaches_every_user() {
    let gcs = start().await;
    let mut admin = gcs.connect(&gcs.admin);
    let mut operator = gcs.connect(&gcs.operator);
    gcs.publish([
        status(4, VehicleStatus::Landed, VehicleStatus::Offline),
        status(4, VehicleStatus::Offline, VehicleStatus::Landed),
        breach(4),
    ])
    .await;

    for (who, connection) in [(&gcs.admin, &mut admin), (&gcs.operator, &mut operator)] {
        let lost = next_frame(connection).await;
        assert_eq!(lost["notice"]["kind"], "link_lost", "{}", who.username);
        assert_eq!(lost["notice"]["sysid"], 4);
        assert_eq!(lost["notice"]["origin"], "real");
        assert_eq!(lost["notice"]["severity"], "critical");
        let next = next_frame(connection).await;
        assert_eq!(
            next["notice"]["kind"], "geofence_breached",
            "coming back is no notice ({})",
            who.username
        );

        let page = gcs.page(who, "").await;
        assert_eq!(
            kinds(&page),
            ["geofence_breached", "link_lost"],
            "{}",
            who.username
        );
        let listed = &notices(&page)[1];
        assert_eq!(listed["sysid"], 4);
        assert_eq!(listed["origin"], "real");
        assert_eq!(listed["read_at"], Value::Null);
    }
}

#[tokio::test]
async fn sim_link_loss_is_marked_sim() {
    let gcs = start().await;
    let mut operator = gcs.connect(&gcs.operator);
    gcs.publish([GcsEvent {
        origin: RecordOrigin::Sim,
        ..offline(7)
    }])
    .await;

    let lost = next_frame(&mut operator).await;
    assert_eq!(lost["notice"]["kind"], "link_lost");
    assert_eq!(lost["notice"]["origin"], "sim");
    assert_eq!(lost["notice"]["sysid"], 7);
    let page = gcs.page(&gcs.operator, "").await;
    assert_eq!(kinds(&page), ["link_lost"]);
    assert_eq!(notices(&page)[0]["origin"], "sim");
}

#[tokio::test]
async fn every_notice_kind_is_listed() {
    let every_kind: BTreeSet<&str> = set(&[
        "armed_changed",
        "mode_changed",
        "source_switched",
        "status_changed",
        "geofence_breached",
        "geofence_cleared",
        "events_dropped",
        "messages_dropped",
        "video_server_restarted",
        "archive_problems_found",
        "storage_low",
        "storage_recovered",
        "signup_requested",
        "clock_anchor",
    ]);
    let names: BTreeSet<String> = EventKindName::ALL
        .iter()
        .map(|name| {
            serde_json::to_value(name)
                .unwrap()
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(
        names,
        every_kind
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<BTreeSet<String>>(),
        "this test records one event of every kind the recorder knows"
    );

    let gcs = start().await;
    let recorded = [
        ("armed_changed", armed(1)),
        (
            "mode_changed",
            vehicle_event(
                1,
                EventKind::ModeChanged(Mode::Unknown {
                    custom_mode: Some(99),
                }),
            ),
        ),
        (
            "source_switched",
            vehicle_event(
                1,
                EventKind::SourceSwitched {
                    to: Source::Companion,
                    reason: SwitchReason::CompanionHeard,
                },
            ),
        ),
        (
            "status_changed",
            status(1, VehicleStatus::Landed, VehicleStatus::Flying),
        ),
        ("status_changed", offline(1)),
        ("geofence_breached", breach(1)),
        (
            "geofence_cleared",
            vehicle_event(
                1,
                EventKind::GeofenceCleared {
                    fence: "north".to_owned(),
                    reason: ClearReason::Returned,
                },
            ),
        ),
        (
            "events_dropped",
            gcs_event(EventKind::EventsDropped { count: 3 }),
        ),
        (
            "messages_dropped",
            gcs_event(EventKind::MessagesDropped { count: 4 }),
        ),
        (
            "video_server_restarted",
            gcs_event(EventKind::VideoServerRestarted { restarts: 1 }),
        ),
        ("archive_problems_found", archive_problems()),
        (
            "storage_low",
            gcs_event(EventKind::StorageLow {
                free_bytes: 1,
                threshold_bytes: 2,
            }),
        ),
        (
            "storage_recovered",
            gcs_event(EventKind::StorageRecovered { free_bytes: 3 }),
        ),
        (
            "clock_anchor",
            vehicle_event(
                1,
                EventKind::ClockAnchor {
                    fc_boot_ns: 1,
                    utc_ns: 2,
                    sigma_ns: 3,
                },
            ),
        ),
    ];
    let mut covered: BTreeSet<&str> = recorded.iter().map(|(name, _)| *name).collect();
    covered.insert("signup_requested");
    assert_eq!(covered, every_kind);
    gcs.record(recorded.into_iter().map(|(_, event)| event))
        .await;
    let request = gcs.signup("newpilot").await;
    gcs.inbox.poll().await;

    let page = gcs.page(&gcs.admin, "").await;
    let mut listed: Vec<(String, String)> = notices(&page)
        .iter()
        .map(|notice| {
            (
                notice["kind"].as_str().unwrap().to_owned(),
                notice["severity"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    listed.sort();
    let expected: Vec<(String, String)> = [
        ("archive_problems_found", "warning"),
        ("geofence_breached", "critical"),
        ("link_lost", "critical"),
        ("records_dropped", "warning"),
        ("records_dropped", "warning"),
        ("signup_requested", "info"),
        ("video_server_restarted", "warning"),
    ]
    .iter()
    .map(|(kind, severity)| ((*kind).to_owned(), (*severity).to_owned()))
    .collect();
    assert_eq!(
        listed, expected,
        "exactly the six notice kinds; armed, mode, source, cleared, storage, clock anchors and a \
         non-offline status change never appear"
    );
    assert_eq!(page["unread"], 7);

    let mut dropped: Vec<(String, u64)> = notices(&page)
        .iter()
        .filter(|notice| notice["kind"] == "records_dropped")
        .map(|notice| {
            (
                notice["params"]["dropped"].as_str().unwrap().to_owned(),
                notice["params"]["count"].as_u64().unwrap(),
            )
        })
        .collect();
    dropped.sort();
    assert_eq!(
        dropped,
        [("events".to_owned(), 3), ("messages".to_owned(), 4)]
    );
    let signup = notices(&page)
        .iter()
        .find(|notice| notice["kind"] == "signup_requested")
        .unwrap();
    assert_eq!(signup["params"], json!({ "request_id": request }));

    let page = gcs.page(&gcs.operator, "").await;
    let mut operator_kinds = kinds(&page);
    operator_kinds.sort();
    assert_eq!(
        operator_kinds,
        ["geofence_breached", "link_lost"],
        "an operator sees only the kinds every user gets"
    );
}

#[tokio::test]
async fn read_marks_are_per_user_and_idempotent() {
    let gcs = start().await;
    gcs.publish([breach(1), breach(2)]).await;
    let page = gcs.page(&gcs.operator, "").await;
    let newest = ids(&page)[0];

    let first = gcs.mark_read(&gcs.operator, newest).await;
    assert_eq!(first.status, StatusCode::NO_CONTENT, "{}", first.body);
    gcs.sql()
        .execute(
            "UPDATE inbox SET read_at = 1000 WHERE user_id = ?1 AND event_id = ?2",
            (gcs.operator.id, newest),
        )
        .unwrap();
    let again = gcs.mark_read(&gcs.operator, newest).await;
    assert_eq!(again.status, StatusCode::NO_CONTENT, "{}", again.body);
    assert_eq!(
        gcs.count(
            "SELECT read_at FROM inbox WHERE user_id = ?1 AND event_id = ?2",
            (gcs.operator.id, newest),
        ),
        1000,
        "marking again keeps the first read_at"
    );

    let page = gcs.page(&gcs.operator, "").await;
    assert_eq!(notices(&page)[0]["id"], newest);
    assert_eq!(notices(&page)[0]["read_at"], 1000);
    assert_eq!(notices(&page)[1]["read_at"], Value::Null);
    assert_eq!(page["unread"], 1);

    let page = gcs.page(&gcs.admin, "").await;
    assert_eq!(notices(&page)[0]["id"], newest);
    assert_eq!(
        notices(&page)[0]["read_at"],
        Value::Null,
        "another user's read mark is not the admin's"
    );
    assert_eq!(page["unread"], 2);
    assert_eq!(gcs.count("SELECT COUNT(*) FROM inbox", params![]), 1);
}

#[tokio::test]
async fn read_marks_survive_restart() {
    let gcs = start().await;
    gcs.publish([breach(1)]).await;
    let id = ids(&gcs.page(&gcs.operator, "").await)[0];
    let marked = gcs.mark_read(&gcs.operator, id).await;
    assert_eq!(marked.status, StatusCode::NO_CONTENT, "{}", marked.body);

    let gcs = gcs.reopen().await;
    let page = gcs.page(&gcs.operator, "").await;
    assert_eq!(ids(&page), [id]);
    assert!(
        notices(&page)[0]["read_at"].is_i64(),
        "still read after a restart: {page}"
    );
    assert_eq!(page["unread"], 0);
}

#[tokio::test]
async fn read_needs_a_visible_notice() {
    let gcs = start().await;
    gcs.publish([armed(1)]).await;
    let armed_id = gcs.newest_event("armed_changed");

    for user in [&gcs.operator, &gcs.admin] {
        for id in [armed_id, armed_id + 1000] {
            let refused = gcs.mark_read(user, id).await;
            assert_eq!(
                refused.status,
                StatusCode::NOT_FOUND,
                "{} reads {id}",
                user.username
            );
            assert_eq!(refused.body["code"], "notice_not_found");
        }
    }
    assert_eq!(
        gcs.count("SELECT COUNT(*) FROM inbox", params![]),
        0,
        "a refused read writes no row"
    );
}

#[tokio::test]
async fn read_checks_audience_only() {
    let gcs = start().await;
    gcs.set_notifications(
        &gcs.operator,
        json!({ "kinds": { "link_lost": { "inbox": false } } }),
    )
    .await;
    gcs.publish([days_ago(breach(1), 8), offline(2)]).await;
    let old = gcs.newest_event("geofence_breached");
    let hidden = gcs.newest_event("status_changed");

    for id in [old, hidden] {
        let marked = gcs.mark_read(&gcs.operator, id).await;
        assert_eq!(
            marked.status,
            StatusCode::NO_CONTENT,
            "{id}: {}",
            marked.body
        );
    }
    assert_eq!(
        gcs.count(
            "SELECT COUNT(*) FROM inbox WHERE user_id = ?1",
            [gcs.operator.id],
        ),
        2,
        "neither the window nor preferences refuse a read mark"
    );
}

#[tokio::test]
async fn deleted_users_read_marks_go_with_the_account() {
    let gcs = start().await;
    gcs.publish([breach(1)]).await;
    let id = ids(&gcs.page(&gcs.operator, "").await)[0];
    let marked = gcs.mark_read(&gcs.operator, id).await;
    assert_eq!(marked.status, StatusCode::NO_CONTENT, "{}", marked.body);

    let deleted = call(
        &gcs.http,
        "DELETE",
        &format!("/api/auth/v1/users/{}", gcs.operator.id),
        Some(&gcs.admin.cookie),
        None,
        HOME,
    )
    .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{}", deleted.body);
    assert_eq!(
        gcs.count(
            "SELECT COUNT(*) FROM inbox WHERE user_id = ?1",
            [gcs.operator.id],
        ),
        0,
        "no read mark outlives its user"
    );

    let next = operator_account(&gcs.http, &gcs.admin, "pilot2").await;
    assert!(
        next.id > gcs.operator.id,
        "the new account never takes the deleted id (#137)"
    );
    let page = gcs.page(&next, "").await;
    assert_eq!(ids(&page), [id]);
    assert_eq!(notices(&page)[0]["read_at"], Value::Null);
    assert_eq!(page["unread"], 1);
}

#[tokio::test]
async fn inbox_window_and_paging() {
    let gcs = start().await;
    let mut events = vec![days_ago(breach(1), 8)];
    events.extend(breaches(60));
    gcs.publish(events).await;
    let old = gcs
        .sql()
        .query_row(
            "SELECT MIN(id) FROM gcs_events WHERE kind = 'geofence_breached'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();

    let first = gcs.page(&gcs.operator, "").await;
    let first_ids = ids(&first);
    assert_eq!(first_ids.len(), 50, "a page holds 50 by default");
    assert!(
        first_ids.windows(2).all(|pair| pair[0] > pair[1]),
        "newest first: {first_ids:?}"
    );
    assert_eq!(first["next_before"], *first_ids.last().unwrap());
    assert_eq!(first["unread"], 60, "the old notice is not counted");

    let second = gcs
        .page(&gcs.operator, &format!("?before={}", first["next_before"]))
        .await;
    let second_ids = ids(&second);
    assert_eq!(second_ids.len(), 10);
    assert_eq!(second["next_before"], Value::Null, "the last page");
    assert_eq!(second["unread"], 60);
    assert!(
        second_ids.iter().all(|id| *id < *first_ids.last().unwrap()),
        "the next page is older"
    );
    assert!(
        !first_ids.contains(&old) && !second_ids.contains(&old),
        "a notice 8 days old is not listed"
    );
}

#[tokio::test]
async fn restart_does_not_toast_old_events() {
    let gcs = start().await;
    gcs.record([offline(1), breach(1)]).await;
    let gcs = gcs.reopen().await;
    let mut operator = gcs.connect(&gcs.operator);
    gcs.publish([breach(2)]).await;

    let first = next_frame(&mut operator).await;
    assert_eq!(
        first["notice"]["sysid"], 2,
        "events recorded before the inbox started get no frame"
    );
    let page = gcs.page(&gcs.operator, "").await;
    assert_eq!(
        kinds(&page),
        ["geofence_breached", "geofence_breached", "link_lost"],
        "they are still listed"
    );
}

#[tokio::test]
async fn connect_does_not_replay() {
    let gcs = start().await;
    gcs.publish([breach(1)]).await;
    let mut late = gcs.connect(&gcs.operator);
    gcs.publish([breach(2)]).await;
    let first = next_frame(&mut late).await;
    assert_eq!(
        first["notice"]["sysid"], 2,
        "a connection gets nothing published before it opened"
    );

    let mut behind = gcs.connect(&gcs.operator);
    gcs.publish(breaches(300)).await;
    assert_eq!(close_code(&mut behind).await, CLOSE_RESYNC);
    let mut reconnected = gcs.connect(&gcs.operator);
    gcs.publish([offline(9)]).await;
    let first = next_frame(&mut reconnected).await;
    assert_eq!(
        first["notice"]["kind"], "link_lost",
        "a reconnect after a resync replays nothing"
    );
    assert_eq!(first["notice"]["sysid"], 9);

    let page = gcs.page(&gcs.operator, "").await;
    assert_eq!(page["unread"], 303, "every notice is still listed");
    assert_eq!(notices(&page)[0]["kind"], "link_lost");
}

#[tokio::test]
async fn gapped_event_ids_do_not_resync() {
    let gcs = start().await;
    let mut operator = gcs.connect(&gcs.operator);

    gcs.publish([breach(1), armed(1), armed(1)]).await;
    assert_eq!(next_frame(&mut operator).await["notice"]["sysid"], 1);
    gcs.publish([armed(2), armed(2), breach(2)]).await;
    assert_eq!(next_frame(&mut operator).await["notice"]["sysid"], 2);
    gcs.publish([breach(3), armed(3), breach(4)]).await;
    assert_eq!(next_frame(&mut operator).await["notice"]["sysid"], 3);
    assert_eq!(next_frame(&mut operator).await["notice"]["sysid"], 4);

    let mut gap: Vec<GcsEvent> = (0..300).map(|_| armed(5)).collect();
    gap.push(breach(5));
    gcs.publish(gap).await;
    assert_eq!(
        next_frame(&mut operator).await["notice"]["sysid"],
        5,
        "300 other events between two notices are no missed notice"
    );
}

#[tokio::test]
async fn behind_connection_is_resynced() {
    let gcs = start().await;
    let mut operator = gcs.connect(&gcs.operator);
    gcs.publish(breaches(300)).await;
    assert_eq!(
        close_code(&mut operator).await,
        CLOSE_RESYNC,
        "a connection whose next notice left the book is closed to resync"
    );
}

#[tokio::test]
async fn unreadable_preferences_toast_everything() {
    let gcs = start().await;
    gcs.set_notifications(
        &gcs.operator,
        json!({
            "kinds": { "geofence_breached": { "toast": false } },
            "sound": { "critical": false },
        }),
    )
    .await;
    let mut operator = gcs.connect(&gcs.operator);
    gcs.break_preferences();
    gcs.publish([breach(1)]).await;

    let frame = next_frame(&mut operator).await;
    assert_eq!(frame["notice"]["kind"], "geofence_breached");
    assert_eq!(
        toast_and_sound(&frame),
        (true, true),
        "unknown preferences over-notify"
    );
}

#[tokio::test]
async fn unreadable_preferences_list_everything() {
    let gcs = start().await;
    gcs.set_notifications(
        &gcs.operator,
        json!({ "kinds": { "geofence_breached": { "inbox": false } } }),
    )
    .await;
    gcs.break_preferences();
    gcs.publish([breach(1), archive_problems()]).await;

    let page = gcs.page(&gcs.operator, "").await;
    assert_eq!(
        kinds(&page),
        ["geofence_breached"],
        "every kind of the audience, and only those"
    );
    assert_eq!(page["unread"], 1);
    let page = gcs.page(&gcs.admin, "").await;
    assert_eq!(
        kinds(&page),
        ["archive_problems_found", "geofence_breached"]
    );
    assert_eq!(page["unread"], 2);
}

fn openapi(package: &str) -> Value {
    let path = format!(
        "{}/../../web/packages/{package}/openapi.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn schema<'a>(doc: &'a Value, name: &str) -> &'a Value {
    let schema = &doc["components"]["schemas"][name];
    assert!(schema.is_object(), "{name} is in components.schemas");
    schema
}

fn refers_to(value: &Value, name: &str) -> bool {
    let target = format!("#/components/schemas/{name}");
    match value {
        Value::Object(map) => {
            map.get("$ref").and_then(Value::as_str) == Some(target.as_str())
                || map.values().any(|inner| refers_to(inner, name))
        }
        Value::Array(items) => items.iter().any(|inner| refers_to(inner, name)),
        _ => false,
    }
}

fn required(schema: &Value) -> BTreeSet<&str> {
    schema["required"]
        .as_array()
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

fn set<'a>(items: &[&'a str]) -> BTreeSet<&'a str> {
    items.iter().copied().collect()
}

fn enum_values(schema: &Value) -> BTreeSet<&str> {
    schema["enum"]
        .as_array()
        .map(|values| values.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// The `oneOf` branch of a `type`/`data` tagged enum whose tag is `tag`.
fn tagged<'a>(schema: &'a Value, tag: &str) -> &'a Value {
    schema["oneOf"]
        .as_array()
        .expect("a tagged enum")
        .iter()
        .find(|branch| enum_values(&branch["properties"]["type"]).contains(tag))
        .unwrap_or_else(|| panic!("no `{tag}` branch"))
}

#[test]
fn notices_openapi_is_typed() {
    const SIX: [&str; 6] = [
        "link_lost",
        "geofence_breached",
        "signup_requested",
        "archive_problems_found",
        "video_server_restarted",
        "records_dropped",
    ];

    let platform = openapi("api-platform");
    let list = &platform["paths"][INBOX]["get"];
    assert!(refers_to(&list["responses"]["200"], "InboxPage"));
    let read = &platform["paths"][&format!("{INBOX}/{{id}}/read")]["post"]["responses"];
    assert!(read["204"].is_object() && read["404"].is_object(), "{read}");
    let page = schema(&platform, "InboxPage");
    assert_eq!(required(page), set(&["next_before", "notices", "unread"]));
    assert!(refers_to(&page["properties"]["notices"], "NoticeView"));
    let view = schema(&platform, "NoticeView");
    assert_eq!(
        required(view),
        set(&[
            "at_wall", "id", "kind", "origin", "params", "read_at", "severity", "sysid"
        ])
    );
    assert!(refers_to(&view["properties"]["kind"], "NoticeKind"));
    assert_eq!(
        enum_values(schema(&platform, "NoticeKind")),
        set(&SIX),
        "six notice kinds"
    );

    let gcs = openapi("api-gcs");
    let message = tagged(schema(&gcs, "GcsStreamMessage"), "platform");
    assert!(refers_to(&message["properties"]["data"], "PlatformMessage"));
    let notice = tagged(schema(&gcs, "PlatformMessage"), "notice");
    assert!(refers_to(&notice["properties"]["data"], "NoticeFrame"));
    let frame = schema(&gcs, "NoticeFrame");
    assert_eq!(required(frame), set(&["notice", "sound", "toast"]));
    assert!(refers_to(&frame["properties"]["notice"], "NoticeView"));

    let auth = openapi("api-auth");
    let whole = schema(&auth, "UserPreferences");
    assert!(required(whole).contains("notifications"));
    assert!(refers_to(
        &whole["properties"]["notifications"],
        "NotificationPreferences"
    ));
    let notifications = schema(&auth, "NotificationPreferences");
    assert_eq!(required(notifications), set(&["kinds", "sound"]));
    assert!(refers_to(
        &notifications["properties"]["kinds"],
        "NoticeKindPreferences"
    ));
    assert!(refers_to(
        &notifications["properties"]["sound"],
        "NotificationSound"
    ));
    let kinds = schema(&auth, "NoticeKindPreferences");
    assert_eq!(required(kinds), set(&SIX), "every kind is always present");
    for kind in SIX {
        assert!(refers_to(&kinds["properties"][kind], "NoticePreference"));
    }
    assert_eq!(
        required(schema(&auth, "NoticePreference")),
        set(&["inbox", "toast"])
    );
    assert_eq!(
        required(schema(&auth, "NotificationSound")),
        set(&["critical", "warning"])
    );
    let patch = schema(&auth, "UserPreferencesPatch");
    assert_eq!(patch["additionalProperties"], Value::Bool(false));
    assert!(
        patch["properties"]["notifications"].is_object(),
        "the patch takes notifications: {patch}"
    );

    let ops = openapi("api-ops");
    assert!(enum_values(schema(&ops, "EventKindName")).contains("signup_requested"));
}
