//! The parameter list, its fetch, and the descriptions over HTTP (spec FLT-28, FLT-29).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use fleet_setup::params::Params;
use ops_api::link::CommandAnswer;
use ops_api::{
    Availabilities, Availability, FleetSnapshot, IdentityState, LinkAdminError, LinkControl,
    LinkEpoch, LinkId, LinkSpec, LinkState, LinkStatus, LinkUnavailable, MavlinkFrame, ParamError,
    ParamName, ParamReading, Priority, RouteSummary, Stamp, Sysid, TargetComponent, VehicleOrigin,
    VehicleSnapshot, VehicleStates,
};
use serde_json::Value;
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_mavlink::mavlink::MavHeader;
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    AUTOPILOT_VERSION_DATA, MavMessage, MavParamType, PARAM_VALUE_DATA,
};
use simi_mavlink::{Firmware, IntType, MavCommand, ParamType, ParamValue, Profile};
use simi_store::Store;
use tempfile::TempDir;
use tokio::sync::{Mutex, broadcast, mpsc, oneshot, watch};
use tower::ServiceExt;

const PREFIX: &str = "/api/fleet/v1";
const ADMIN: &str = "admin";
const OPERATOR: &str = "operator";
const WAIT: Duration = Duration::from_secs(5);

struct FakeAuth;

impl Authenticator for FakeAuth {
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let actor = headers
            .get("x-test-actor")
            .and_then(|value| value.to_str().ok())
            .map(|name| Actor::User {
                id: 1,
                username: name.to_owned(),
                role: if name == ADMIN {
                    Role::Admin
                } else {
                    Role::Operator
                },
            });
        Box::pin(async move { Ok(actor) })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

type FetchReply = oneshot::Sender<Result<Vec<ParamReading>, ParamError>>;

/// A link that hands each fetch to the test, which answers it.
struct FakeLink {
    fetches: mpsc::UnboundedSender<(Sysid, FetchReply)>,
}

impl LinkControl for FakeLink {
    fn add_link(&self, _: LinkSpec) -> BoxFuture<'_, Result<LinkId, LinkAdminError>> {
        unreachable!("not used by params")
    }

    fn remove_link(&self, _: LinkId) -> BoxFuture<'_, Result<(), LinkAdminError>> {
        unreachable!("not used by params")
    }

    fn link_statuses(&self) -> Vec<LinkStatus> {
        Vec::new()
    }

    fn queue_command(
        &self,
        _: Sysid,
        _: TargetComponent,
        _: MavCommand,
        _: ops_api::QueuedBy,
        _: ops_api::EarlierCopies,
    ) -> BoxFuture<'_, CommandAnswer> {
        unreachable!("params never send commands")
    }

    fn stop_resends(&self, _: Sysid, _: Option<MavCommand>) -> BoxFuture<'_, ()> {
        unreachable!("params never send commands")
    }

    fn read_param(
        &self,
        _: Sysid,
        _: ParamName,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
        unreachable!("params fetch whole lists")
    }

    fn write_param(
        &self,
        _: Sysid,
        _: ParamName,
        _: f64,
        _: ParamType,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
        unreachable!("G5-15 never writes")
    }

    fn fetch_params(&self, sysid: Sysid) -> BoxFuture<'_, Result<Vec<ParamReading>, ParamError>> {
        let (reply, answer) = oneshot::channel();
        let _ = self.fetches.send((sysid, reply));
        Box::pin(async move { answer.await.unwrap_or(Err(ParamError::NoResponse)) })
    }
}

struct FakeFleet {
    fleet: watch::Sender<FleetSnapshot>,
}

impl VehicleStates for FakeFleet {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.fleet.borrow().get(&sysid).cloned()
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.fleet.subscribe()
    }
}

/// What a fake vehicle looks like to the fleet.
#[derive(Clone, Copy)]
struct Shape {
    profile: Profile,
    alive: bool,
    trusted: bool,
    epoch: LinkEpoch,
}

impl Shape {
    fn connected(firmware: Firmware) -> Shape {
        Shape {
            profile: Profile::Resolved { firmware },
            alive: true,
            trusted: true,
            epoch: LinkEpoch::fresh(),
        }
    }
}

fn snapshot(sysid: Sysid, shape: Shape) -> VehicleSnapshot {
    let route = RouteSummary {
        link: LinkId::new(1),
        autopilot_component: 1,
        priority: Priority(0),
        signed: false,
    };
    let link = if shape.alive {
        LinkState::Alive {
            route,
            last_heartbeat: Stamp::now(),
        }
    } else {
        LinkState::Lost {
            since: Stamp::now(),
            last_route: route,
        }
    };
    let identity = if shape.trusted {
        IdentityState::Ok
    } else {
        IdentityState::Conflict {
            links: vec![LinkId::new(1), LinkId::new(2)],
        }
    };
    let mut snapshot = VehicleSnapshot::unobserved(
        sysid,
        VehicleOrigin::Real,
        link,
        identity,
        Availabilities::from_fn(|_| Availability::Allowed),
        Stamp::now(),
    );
    snapshot.link_epoch = shape.epoch;
    snapshot.profile = shape.profile;
    snapshot
}

struct Server {
    router: Router,
    params: Params,
    fleet: watch::Sender<FleetSnapshot>,
    frames: broadcast::Sender<MavlinkFrame>,
    fetches: Mutex<mpsc::UnboundedReceiver<(Sysid, FetchReply)>>,
    _dir: TempDir,
}

fn sysid(value: u8) -> Sysid {
    Sysid::new(value).unwrap()
}

impl Server {
    async fn new() -> Server {
        let dir = TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store.migrate(&[simi_http::MIGRATIONS]).await.unwrap();
        let (fleet, _) = watch::channel(FleetSnapshot::default());
        let (frames, frames_rx) = broadcast::channel(1024);
        let (fetches_tx, fetches) = mpsc::unbounded_channel();
        let params = Params::spawn(
            Arc::new(FakeLink {
                fetches: fetches_tx,
            }),
            Arc::new(FakeFleet {
                fleet: fleet.clone(),
            }),
            frames_rx,
        );
        let (router, _) = Api::new(ApiContext::new(store, Arc::new(FakeAuth)))
            .nest(PREFIX, params.routes())
            .into_parts();
        Server {
            router,
            params,
            fleet,
            frames,
            fetches: Mutex::new(fetches),
            _dir: dir,
        }
    }

    fn put(&self, sysid: Sysid, shape: Shape) {
        self.fleet.send_modify(|fleet| {
            let mut vehicles = BTreeMap::clone(fleet);
            vehicles.insert(sysid, Arc::new(snapshot(sysid, shape)));
            *fleet = Arc::new(vehicles);
        });
    }

    async fn call(&self, actor: &str, method: &str, path: &str) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(format!("{PREFIX}{path}"))
            .header(header::HOST, "localhost")
            .header("x-test-actor", actor)
            .body(Body::empty())
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn list(&self, sysid: Sysid) -> Value {
        let (status, body) = self
            .call(
                OPERATOR,
                "GET",
                &format!("/vehicles/{}/params", sysid.get()),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn fetch(&self, sysid: Sysid) -> (StatusCode, Value) {
        self.call(
            ADMIN,
            "POST",
            &format!("/vehicles/{}/params/fetch", sysid.get()),
        )
        .await
    }

    /// The next fetch the link was asked for.
    async fn next_fetch(&self) -> (Sysid, FetchReply) {
        let mut fetches = self.fetches.lock().await;
        tokio::time::timeout(WAIT, fetches.recv())
            .await
            .expect("a fetch reached the link")
            .unwrap()
    }

    async fn no_fetch_pending(&self) -> bool {
        self.fetches.lock().await.try_recv().is_err()
    }

    async fn until(&self, sysid: Sysid, what: &str, done: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            let (status, body) = self
                .call(
                    OPERATOR,
                    "GET",
                    &format!("/vehicles/{}/params", sysid.get()),
                )
                .await;
            if status == StatusCode::OK && done(&body) {
                return body;
            }
            assert!(Instant::now() < deadline, "{what}: last {body}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn frame(&self, sysid: Sysid, message: MavMessage) {
        let _ = self.frames.send(MavlinkFrame {
            link: LinkId::new(1),
            header: MavHeader {
                system_id: u32::from(sysid.get()),
                component_id: 1,
                sequence: 0,
            },
            message,
            signed: false,
            received: Stamp::now(),
        });
    }

    fn param_value(&self, sysid: Sysid, name: &str, index: u16, count: u16) {
        self.frame(
            sysid,
            MavMessage::PARAM_VALUE(PARAM_VALUE_DATA {
                param_value: 1.0,
                param_count: count,
                param_index: index,
                param_id: name.into(),
                param_type: MavParamType::MAV_PARAM_TYPE_REAL32,
            }),
        );
    }
}

fn reading(name: &str, value: ParamValue, ty: ParamType, index: u16, count: u16) -> ParamReading {
    ParamReading {
        name: ParamName::new(name).unwrap(),
        value,
        ty,
        index,
        count,
    }
}

fn readings() -> Vec<ParamReading> {
    vec![
        reading(
            "WPNAV_SPEED",
            ParamValue::Real(0.1),
            ParamType::Real32,
            0,
            3,
        ),
        reading(
            "GPS_TYPE",
            ParamValue::Int(1),
            ParamType::Int(IntType::I8),
            1,
            3,
        ),
        reading(
            "FENCE_ENABLE",
            ParamValue::Int(0),
            ParamType::Int(IntType::I8),
            2,
            3,
        ),
    ]
}

fn state(body: &Value) -> &str {
    body["fetch"]["state"].as_str().unwrap_or_default()
}

#[tokio::test]
async fn operators_read_the_list_an_admin_fetched_with_progress_and_sections() {
    let server = Server::new().await;
    let one = sysid(1);
    server.put(
        one,
        Shape {
            profile: Profile::Resolved {
                firmware: Firmware::ArduPilot,
            },
            alive: false,
            trusted: true,
            epoch: LinkEpoch::fresh(),
        },
    );
    let body = server
        .until(one, "known, nothing fetched", |b| state(b) == "not_fetched")
        .await;
    assert!(body["list"].is_null(), "{body}");

    let (status, body) = server
        .call(OPERATOR, "POST", "/vehicles/1/params/fetch")
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, body) = server.fetch(one).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, Some("link_down")),
        "{body}"
    );

    let epoch = LinkEpoch::fresh();
    server.put(
        one,
        Shape {
            epoch,
            ..Shape::connected(Firmware::ArduPilot)
        },
    );
    // A connected vehicle fetches by itself once.
    let (asked, reply) = server.next_fetch().await;
    assert_eq!(asked, one);
    server.frame(
        one,
        MavMessage::AUTOPILOT_VERSION(AUTOPILOT_VERSION_DATA {
            flight_sw_version: u32::from_be_bytes([4, 5, 7, 255]),
            ..AUTOPILOT_VERSION_DATA::default()
        }),
    );
    server.param_value(one, "WPNAV_SPEED", 0, 3);
    server.param_value(one, "GPS_TYPE", 1, 3);
    let body = server
        .until(one, "progress 2 of 3", |b| {
            state(b) == "fetching" && b["fetch"]["received"] == 2
        })
        .await;
    assert_eq!(body["fetch"]["count"], 3, "{body}");

    let (status, body) = server.fetch(one).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::CONFLICT, Some("param_list_busy")),
        "{body}"
    );

    reply.send(Ok(readings())).unwrap();
    let body = server
        .until(one, "fetched", |b| state(b) == "fetched")
        .await;
    assert_eq!(body["fetch"]["count"], 3, "{body}");
    let list = &body["list"];
    assert_eq!(list["firmware"], "ardupilot", "{body}");
    assert_eq!(list["firmware_version"], "4.5.7", "{body}");
    assert_eq!(list["metadata"]["set"], "ardupilot-4.5", "{body}");
    assert_eq!(list["metadata"]["support"], "supported", "{body}");
    let names: Vec<&str> = list["params"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["FENCE_ENABLE", "GPS_TYPE", "WPNAV_SPEED"]);
    let speed = &list["params"][2];
    assert_eq!(speed["value"], serde_json::json!(0.1), "{speed}");
    assert_eq!(speed["type"], "real32");
    let gps = &list["params"][1];
    assert_eq!(
        (
            gps["value"].clone(),
            gps["type"].clone(),
            gps["index"].clone()
        ),
        (serde_json::json!(1), "int8".into(), 1.into())
    );
    let groups: Vec<(&str, &str)> = list["sections"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["groups"].as_array().unwrap())
        .flat_map(|g| g["items"].as_array().unwrap())
        .map(|i| (i["key"].as_str().unwrap(), i["param"].as_str().unwrap()))
        .collect();
    assert_eq!(
        groups,
        [
            ("gps.type", "GPS_TYPE"),
            ("fence.enable", "FENCE_ENABLE"),
            ("flight_speed.wp_speed", "WPNAV_SPEED")
        ]
    );

    // The same epoch never fetches by itself again.
    server.put(
        one,
        Shape {
            epoch,
            ..Shape::connected(Firmware::ArduPilot)
        },
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(server.no_fetch_pending().await);
}

#[tokio::test]
async fn fetch_refusals_say_why() {
    let server = Server::new().await;
    let (status, body) = server.fetch(sysid(9)).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::NOT_FOUND, Some("unknown_vehicle")),
        "{body}"
    );
    let (status, body) = server.call(ADMIN, "POST", "/vehicles/0/params/fetch").await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_sysid")),
        "{body}"
    );
    let (status, body) = server.call(OPERATOR, "GET", "/vehicles/9/params").await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::NOT_FOUND, Some("unknown_vehicle")),
        "{body}"
    );

    server.put(
        sysid(2),
        Shape {
            profile: Profile::Unresolved,
            ..Shape::connected(Firmware::Px4)
        },
    );
    server
        .until(sysid(2), "known", |b| state(b) == "not_fetched")
        .await;
    let (status, body) = server.fetch(sysid(2)).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::CONFLICT, Some("profile_unresolved")),
        "{body}"
    );

    server.put(
        sysid(3),
        Shape {
            trusted: false,
            ..Shape::connected(Firmware::Px4)
        },
    );
    server
        .until(sysid(3), "known", |b| state(b) == "not_fetched")
        .await;
    let (status, body) = server.fetch(sysid(3)).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::CONFLICT, Some("identity_unverified")),
        "{body}"
    );

    server.put(
        sysid(4),
        Shape {
            profile: Profile::Unsupported { mav_type: 1 },
            ..Shape::connected(Firmware::ArduPilot)
        },
    );
    server
        .until(sysid(4), "known", |b| state(b) == "not_fetched")
        .await;
    let (status, body) = server.fetch(sysid(4)).await;
    assert_eq!(
        (
            status,
            body["code"].as_str(),
            body["params"]["mav_type"].as_u64()
        ),
        (StatusCode::CONFLICT, Some("vehicle_unsupported"), Some(1)),
        "{body}"
    );
    assert!(
        server.no_fetch_pending().await,
        "no refused fetch reached the link"
    );
}

#[tokio::test]
async fn a_failed_fetch_keeps_the_list_it_had_and_says_why() {
    let server = Server::new().await;
    let one = sysid(1);
    server.put(one, Shape::connected(Firmware::Px4));
    let (_, reply) = server.next_fetch().await;
    reply.send(Ok(readings())).unwrap();
    server
        .until(one, "fetched", |b| state(b) == "fetched")
        .await;

    let (status, body) = server.fetch(one).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["fetch"]["state"], "fetching", "{body}");
    let (_, reply) = server.next_fetch().await;
    reply
        .send(Err(ParamError::Incomplete {
            received: 2,
            count: 3,
        }))
        .unwrap();
    let body = server.until(one, "failed", |b| state(b) == "failed").await;
    assert_eq!(
        body["fetch"]["reason"]["code"], "param_list_incomplete",
        "{body}"
    );
    assert_eq!(body["fetch"]["reason"]["received"], 2, "{body}");
    assert_eq!(
        body["list"]["params"].as_array().map(Vec::len),
        Some(3),
        "{body}"
    );
    assert_eq!(
        body["list"]["metadata"]["support"], "unknown_version",
        "{body}"
    );
}

#[tokio::test]
async fn a_new_link_epoch_drops_the_list_and_fetches_again() {
    let server = Server::new().await;
    let one = sysid(1);
    server.put(one, Shape::connected(Firmware::ArduPilot));
    let (_, reply) = server.next_fetch().await;
    reply.send(Ok(readings())).unwrap();
    server
        .until(one, "fetched", |b| state(b) == "fetched")
        .await;

    server.put(
        one,
        Shape {
            alive: false,
            ..Shape::connected(Firmware::ArduPilot)
        },
    );
    let body = server
        .until(one, "dropped", |b| state(b) == "not_fetched")
        .await;
    assert!(
        body["list"].is_null(),
        "a list from another epoch is gone: {body}"
    );
    assert!(
        server.no_fetch_pending().await,
        "a lost vehicle is not fetched"
    );

    server.put(one, Shape::connected(Firmware::ArduPilot));
    let (asked, _reply) = server.next_fetch().await;
    assert_eq!(asked, one);
}

#[tokio::test]
async fn a_new_epoch_does_not_inherit_the_old_boards_version() {
    let server = Server::new().await;
    let one = sysid(1);
    server.put(one, Shape::connected(Firmware::ArduPilot));
    let (_, reply) = server.next_fetch().await;
    server.frame(
        one,
        MavMessage::AUTOPILOT_VERSION(AUTOPILOT_VERSION_DATA {
            flight_sw_version: u32::from_be_bytes([4, 5, 7, 255]),
            ..AUTOPILOT_VERSION_DATA::default()
        }),
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    reply.send(Ok(readings())).unwrap();
    let body = server
        .until(one, "fetched", |b| state(b) == "fetched")
        .await;
    assert_eq!(body["list"]["firmware_version"], "4.5.7", "{body}");

    server.put(
        one,
        Shape {
            alive: false,
            ..Shape::connected(Firmware::ArduPilot)
        },
    );
    server
        .until(one, "dropped", |b| state(b) == "not_fetched")
        .await;
    // Another board on the same sysid that never sends AUTOPILOT_VERSION.
    server.put(one, Shape::connected(Firmware::ArduPilot));
    let (_, reply) = server.next_fetch().await;
    reply.send(Ok(readings())).unwrap();
    let body = server
        .until(one, "fetched again", |b| state(b) == "fetched")
        .await;
    let list = &body["list"];
    assert!(list["firmware_version"].is_null(), "{body}");
    assert_eq!(list["metadata"]["support"], "unknown_version", "{body}");
}

#[tokio::test]
async fn a_fetch_that_ends_after_its_epoch_is_dropped() {
    let server = Server::new().await;
    let one = sysid(1);
    server.put(one, Shape::connected(Firmware::ArduPilot));
    let (_, old) = server.next_fetch().await;
    server.put(
        one,
        Shape {
            alive: false,
            ..Shape::connected(Firmware::ArduPilot)
        },
    );
    server
        .until(one, "new epoch", |b| state(b) == "not_fetched")
        .await;
    old.send(Ok(readings())).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let body = server.list(one).await;
    assert_eq!(state(&body), "not_fetched", "{body}");
    assert!(body["list"].is_null(), "{body}");
}

#[tokio::test]
async fn an_automatic_fetch_the_route_was_not_ready_for_tries_again() {
    let server = Server::new().await;
    let one = sysid(1);
    let epoch = LinkEpoch::fresh();
    let shape = Shape {
        epoch,
        ..Shape::connected(Firmware::ArduPilot)
    };
    server.put(one, shape);
    let (_, reply) = server.next_fetch().await;
    reply
        .send(Err(ParamError::LinkUnavailable(
            LinkUnavailable::SigningPending,
        )))
        .unwrap();
    server
        .until(one, "waiting to try again", |b| state(b) == "not_fetched")
        .await;
    tokio::time::sleep(Duration::from_millis(2100)).await;
    server.put(one, shape);
    let (_, reply) = server.next_fetch().await;
    reply.send(Err(ParamError::NoResponse)).unwrap();
    let body = server.until(one, "failed", |b| state(b) == "failed").await;
    assert_eq!(
        body["fetch"]["reason"]["code"], "param_list_timeout",
        "{body}"
    );
    server.put(one, shape);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        server.no_fetch_pending().await,
        "a timeout is not retried by itself"
    );
}

#[tokio::test]
async fn progress_goes_out_on_the_fetch_feed() {
    let server = Server::new().await;
    let one = sysid(1);
    let mut feed = server.params.subscribe();
    server.put(one, Shape::connected(Firmware::Px4));
    let (_, reply) = server.next_fetch().await;
    server.param_value(one, "A", 0, 2);
    let saw = |feed: &watch::Receiver<_>, want: &str| {
        Params::fetch_views(&feed.borrow())
            .iter()
            .any(|view| serde_json::to_value(view).unwrap()["fetch"]["state"] == want)
    };
    tokio::time::timeout(WAIT, async {
        while !saw(&feed, "fetching") {
            feed.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    reply.send(Ok(readings())).unwrap();
    tokio::time::timeout(WAIT, async {
        while !saw(&feed, "fetched") {
            feed.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn param_metadata_serves_each_embedded_set() {
    let server = Server::new().await;
    let (status, body) = server
        .call(OPERATOR, "GET", "/param-metadata/ardupilot-4.6")
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["set"], "ardupilot-4.6");
    assert!(
        body["parameters"]["ARMING_CHECK"]["summary"].is_string(),
        "{}",
        body["parameters"]["ARMING_CHECK"]
    );
    let (status, body) = server
        .call(OPERATOR, "GET", "/param-metadata/px4-9.9")
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::NOT_FOUND, Some("metadata_unavailable")),
        "{body}"
    );
}
