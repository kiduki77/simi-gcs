//! The recorder and the message log, read back through `/api/ops/v1`.

use std::num::NonZeroU16;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use ops_api::{Armed, Stamp, Sysid, VehicleStatus};
use ops_records::{
    EventKind, EventKindName, EventPage, GcsEvent, MessagePage, RecordOrigin, Recorder, Severity,
    StatusText,
};
use serde::de::DeserializeOwned;
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::Store;
use tempfile::TempDir;
use tower::ServiceExt;

const PREFIX: &str = "/api/ops/v1";

/// Every request is from a logged-in operator.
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

struct Gcs {
    router: Router,
    recorder: Recorder,
    _dir: TempDir,
}

async fn gcs() -> Gcs {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, ops_records::MIGRATIONS])
        .await
        .unwrap();
    let recorder = Recorder::spawn(store.clone());
    let api = Api::new(ApiContext::new(
        store.clone(),
        std::sync::Arc::new(Operator),
    ))
    .nest(PREFIX, ops_records::routes(store));
    let (router, _) = api.into_parts();
    Gcs {
        router,
        recorder,
        _dir: dir,
    }
}

impl Gcs {
    async fn get_status(&self, path: &str) -> (StatusCode, Vec<u8>) {
        let request = Request::get(format!("{PREFIX}{path}"))
            .header("host", "localhost")
            .body(Body::empty())
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, body.to_vec())
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> T {
        let (status, body) = self.get_status(path).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        serde_json::from_slice(&body).unwrap()
    }

    async fn texts(&self, sysid: u8) -> Vec<String> {
        self.recorder.flush().await;
        let page: MessagePage = self.get(&format!("/vehicles/{sysid}/messages")).await;
        page.messages.into_iter().rev().map(|m| m.text).collect()
    }
}

fn sysid(value: u8) -> Sysid {
    Sysid::new(value).unwrap()
}

fn chunk(vehicle: u8, component: u8, severity: Severity, text: &str, id: u16) -> StatusText {
    let mut field = [0u8; 50];
    field[..text.len()].copy_from_slice(text.as_bytes());
    StatusText {
        sysid: sysid(vehicle),
        component,
        severity,
        text: field,
        chunk_id: NonZeroU16::new(id),
        at: Stamp::now(),
    }
}

fn autopilot(vehicle: u8, text: &str, id: u16) -> StatusText {
    chunk(vehicle, 1, Severity::Error, text, id)
}

fn at_unix_s(seconds: u64) -> Stamp {
    Stamp {
        wall: UNIX_EPOCH + Duration::from_secs(seconds),
        mono: Instant::now(),
    }
}

fn armed(vehicle: u8, at: Stamp) -> GcsEvent {
    GcsEvent {
        at,
        sysid: Some(sysid(vehicle)),
        origin: RecordOrigin::Real,
        kind: EventKind::ArmedChanged(Armed::Armed),
    }
}

#[tokio::test]
async fn statustext_chunks_joined() {
    let gcs = gcs().await;
    let head = "Arming denied: Resolve system health failures firs";
    assert_eq!(head.len(), 50);
    gcs.recorder.status_text(autopilot(1, head, 33));
    gcs.recorder.status_text(autopilot(1, "t", 33));
    gcs.recorder.status_text(autopilot(1, "short message", 7));
    gcs.recorder.status_text(autopilot(1, &"x".repeat(50), 8));
    gcs.recorder.status_text(autopilot(1, "next", 9));
    gcs.recorder.status_text(autopilot(2, "vehicle two", 0));
    assert_eq!(
        gcs.texts(1).await,
        [
            format!("{head}t"),
            "short message".to_owned(),
            "x".repeat(50),
            "next".to_owned()
        ]
    );
    assert_eq!(gcs.texts(2).await, ["vehicle two"]);
}

#[tokio::test]
async fn camera_warnings_kept_other_chatter_dropped() {
    let gcs = gcs().await;
    gcs.recorder
        .status_text(chunk(1, 154, Severity::Error, "gimbal chatter", 0));
    gcs.recorder.status_text(chunk(
        1,
        100,
        Severity::Warning,
        "Gimbal not moving - power-cycle the camera",
        0,
    ));
    gcs.recorder
        .status_text(chunk(1, 100, Severity::Info, "camera chatter", 0));
    assert_eq!(
        gcs.texts(1).await,
        ["Gimbal not moving - power-cycle the camera"]
    );
}

#[tokio::test]
async fn messages_page_newest_first() {
    let gcs = gcs().await;
    for i in 0..5 {
        gcs.recorder
            .status_text(autopilot(1, &format!("msg {i}"), 0));
    }
    gcs.recorder.flush().await;
    let first: MessagePage = gcs.get("/vehicles/1/messages?limit=3").await;
    let texts: Vec<_> = first.messages.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts, ["msg 4", "msg 3", "msg 2"]);
    assert_eq!(first.messages[0].severity, Severity::Error);
    let before = first.next_before.expect("a full page has a next page");
    let rest: MessagePage = gcs
        .get(&format!("/vehicles/1/messages?limit=3&before={before}"))
        .await;
    let texts: Vec<_> = rest.messages.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts, ["msg 1", "msg 0"]);
    assert_eq!(rest.next_before, None);
}

#[tokio::test]
async fn sysid_out_of_range_is_unknown_vehicle() {
    let gcs = gcs().await;
    let (status, body) = gcs.get_status("/vehicles/251/messages").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let envelope: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(envelope["code"], "unknown_vehicle");
}

#[tokio::test]
async fn events_dropped_count_recorded() {
    let gcs = gcs().await;
    gcs.recorder.missed(7);
    gcs.recorder.flush().await;
    let page: EventPage = gcs.get("/events?kind=events_dropped").await;
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].sysid, None);
    assert_eq!(page.events[0].params["count"], 7);
}

#[test]
fn a_full_queue_counts_what_it_refused() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let gcs = gcs().await;
        // On one thread the recorder cannot run between these sends, so the queue fills.
        let sent = 1_100;
        for _ in 0..sent {
            gcs.recorder.record(armed(1, Stamp::now()));
            gcs.recorder.status_text(autopilot(1, "noise", 0));
        }
        gcs.recorder.flush().await;
        let dropped: EventPage = gcs.get("/events?kind=events_dropped").await;
        let lost_events = dropped.events[0].params["count"].as_u64().unwrap();
        let lost_texts: EventPage = gcs.get("/events?kind=messages_dropped").await;
        let lost_texts = lost_texts.events[0].params["count"].as_u64().unwrap();
        assert!(lost_events > 0 && lost_texts > 0);
        let kept: EventPage = gcs.get("/events?kind=armed_changed&limit=500").await;
        let mut kept_events = kept.events.len() as u64;
        let mut before = kept.next_before;
        while let Some(id) = before {
            let page: EventPage = gcs
                .get(&format!("/events?kind=armed_changed&limit=500&before={id}"))
                .await;
            kept_events += page.events.len() as u64;
            before = page.next_before;
        }
        assert_eq!(kept_events + lost_events, sent);
        let mut kept_texts = 0;
        let mut page: MessagePage = gcs.get("/vehicles/1/messages?limit=500").await;
        loop {
            kept_texts += page.messages.len() as u64;
            let Some(id) = page.next_before else { break };
            page = gcs
                .get(&format!("/vehicles/1/messages?limit=500&before={id}"))
                .await;
        }
        assert_eq!(kept_texts + lost_texts, sent);
    });
}

#[tokio::test]
async fn events_filter_by_time_kind_and_vehicle() {
    let gcs = gcs().await;
    gcs.recorder.record(armed(1, at_unix_s(100)));
    gcs.recorder.record(armed(2, at_unix_s(200)));
    gcs.recorder.record(GcsEvent {
        at: at_unix_s(300),
        sysid: Some(sysid(1)),
        origin: RecordOrigin::Sim,
        kind: EventKind::StatusChanged {
            from: VehicleStatus::Ready,
            to: VehicleStatus::Flying,
        },
    });
    gcs.recorder.flush().await;
    let all: EventPage = gcs.get("/events").await;
    let kinds: Vec<_> = all.events.iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds,
        [
            EventKindName::StatusChanged,
            EventKindName::ArmedChanged,
            EventKindName::ArmedChanged
        ]
    );
    assert_eq!(all.events[0].params["from"], "ready");
    assert_eq!(all.events[0].params["to"], "flying");
    assert_eq!(all.events[0].at_wall, 300_000);
    let origins: Vec<_> = all.events.iter().map(|e| e.origin).collect();
    assert_eq!(
        origins,
        [RecordOrigin::Sim, RecordOrigin::Real, RecordOrigin::Real],
        "a sim vehicle's events are recorded as sim"
    );

    let window: EventPage = gcs.get("/events?from=100000&to=300000").await;
    let walls: Vec<_> = window.events.iter().map(|e| e.at_wall).collect();
    assert_eq!(walls, [200_000, 100_000]);

    let armed: EventPage = gcs.get("/events?kind=armed_changed&sysid=1").await;
    assert_eq!(armed.events.len(), 1);
    assert_eq!(armed.events[0].params["armed"], "armed");

    let (status, _) = gcs.get_status("/events?kind=no_such_kind").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn recorded_times_survive_the_round_trip() {
    let gcs = gcs().await;
    let before = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    gcs.recorder.record(armed(3, Stamp::now()));
    gcs.recorder.flush().await;
    let page: EventPage = gcs.get("/events?sysid=3").await;
    let event = &page.events[0];
    assert!(event.at_wall >= before && event.at_wall < before + 60_000);
    assert!(event.at_mono >= 0);
}
