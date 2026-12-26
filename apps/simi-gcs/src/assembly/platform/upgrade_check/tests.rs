//! G8-06 frozen acceptance tests, server side: design rows C1 to C4 on an in-process router. The
//! vehicles, the link start and its watch, the registry names, the booted listen address and the
//! peer address are injected. The guard's clock is fixed, so a fresh sample stays fresh however
//! slow the machine is, and a settling link start lies in the future, so it cannot settle while
//! a test runs.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use ops_api::{
    Armed, ArmedBasis, ArmedGuard, Availabilities, Availability, Clock, FleetSnapshot, Fresh,
    IdentityState, LinkId, LinkState, Priority, RouteSummary, Stamp, Sysid, VehicleOrigin,
    VehicleSnapshot, VehicleStates,
};
use ops_link::{FIRST_HEARTBEAT_TIMEOUT, VehicleLinks, VehicleNamer};
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture};
use simi_store::Store;
use tempfile::TempDir;
use tokio::sync::watch;
use tokio::time::Instant;
use tower::ServiceExt as _;

use super::*;
use crate::assembly::PLATFORM_API;

/// Nobody is logged in: the request carries no session.
struct Nobody;

impl Authenticator for Nobody {
    fn identify<'a>(&'a self, _: &'a HeaderMap) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        Box::pin(async { Ok(None) })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

struct FixedClock(Stamp);

impl Clock for FixedClock {
    fn now(&self) -> Stamp {
        self.0
    }
}

/// The vehicles the guard sees. `now` is the fixed clock's time; `old` is 60 s before it.
struct Vehicles {
    fleet: watch::Sender<FleetSnapshot>,
    now: Stamp,
    old: Stamp,
}

impl Vehicles {
    fn new() -> Arc<Vehicles> {
        let old = Stamp::now();
        let now = Stamp {
            wall: old.wall + Duration::from_secs(60),
            mono: old.mono + Duration::from_secs(60),
        };
        Arc::new(Vehicles {
            fleet: watch::channel(FleetSnapshot::default()).0,
            now,
            old,
        })
    }

    fn put(
        &self,
        id: u8,
        link_alive: bool,
        identity: IdentityState,
        armed: Option<(Armed, Stamp)>,
    ) {
        let sysid = Sysid::new(id).unwrap();
        let route = RouteSummary {
            link: LinkId::new(1),
            autopilot_component: 1,
            priority: Priority(10),
            signed: false,
        };
        let link = if link_alive {
            LinkState::Alive {
                route,
                last_heartbeat: self.now,
            }
        } else {
            LinkState::Lost {
                since: self.now,
                last_route: route,
            }
        };
        let unobserved = VehicleSnapshot::unobserved(
            sysid,
            VehicleOrigin::Real,
            link,
            identity,
            Availabilities::from_fn(|_| Availability::Allowed),
            self.now,
        );
        let vehicle = match armed {
            Some((armed, at)) => VehicleSnapshot {
                armed: Fresh::observed((armed, ArmedBasis::Telemetry), at),
                ..unobserved
            },
            None => unobserved,
        };
        self.fleet.send_modify(|fleet| {
            let mut next: BTreeMap<_, _> = (**fleet).clone();
            next.insert(sysid, Arc::new(vehicle));
            *fleet = Arc::new(next);
        });
    }

    fn armed(&self, id: u8) {
        self.put(id, true, IdentityState::Ok, Some((Armed::Armed, self.now)));
    }

    fn never_observed(&self, id: u8) {
        self.put(id, true, IdentityState::Ok, None);
    }

    fn stale(&self, id: u8) {
        self.put(
            id,
            true,
            IdentityState::Ok,
            Some((Armed::Disarmed, self.old)),
        );
    }

    fn lost(&self, id: u8) {
        self.put(
            id,
            false,
            IdentityState::Ok,
            Some((Armed::Disarmed, self.now)),
        );
    }

    fn disarmed(&self, id: u8) {
        self.put(
            id,
            true,
            IdentityState::Ok,
            Some((Armed::Disarmed, self.now)),
        );
    }

    fn conflicted_disarmed(&self, id: u8) {
        let identity = IdentityState::Conflict {
            links: vec![LinkId::new(1), LinkId::new(2)],
        };
        self.put(id, true, identity, Some((Armed::Disarmed, self.now)));
    }
}

impl VehicleStates for Vehicles {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.fleet.borrow().get(&sysid).cloned()
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.fleet.subscribe()
    }
}

/// The registry's names: registered sysids have one, any other is named by its number.
fn names() -> VehicleNamer {
    let registered: BTreeMap<u8, &str> =
        BTreeMap::from([(2, "정찰2"), (3, "정찰3"), (4, "정찰4"), (7, "정찰7")]);
    Arc::new(move |sysid: Sysid| {
        registered
            .get(&sysid.get())
            .map_or_else(|| sysid.get().to_string(), |name| (*name).to_owned())
    })
}

#[derive(Clone, Copy)]
enum Links {
    /// Started a full first-heartbeat timeout ago; the manager runs.
    Settled,
    /// Started just now, by a start that lies in the future.
    Settling,
    /// Started long enough ago, but the manager has stopped: its watch is closed.
    Stopped,
}

/// An upgrade-check router over `vehicles`. Holds the link manager's sending half while it runs.
struct World {
    router: Router,
    _manager: Option<watch::Sender<VehicleLinks>>,
    _dir: TempDir,
}

impl World {
    fn new(vehicles: &Arc<Vehicles>, links: Links) -> World {
        World::listening(vehicles, links, IpAddr::V4(Ipv4Addr::LOCALHOST))
    }

    fn listening(vehicles: &Arc<Vehicles>, links: Links, listen: IpAddr) -> World {
        let dir = TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        let (manager, watched) = watch::channel(VehicleLinks::default());
        let since = match links {
            Links::Settled | Links::Stopped => {
                Instant::now().checked_sub(FIRST_HEARTBEAT_TIMEOUT).unwrap()
            }
            Links::Settling => Instant::now() + Duration::from_secs(3600),
        };
        let manager = match links {
            Links::Stopped => None,
            Links::Settled | Links::Settling => Some(manager),
        };
        let checker = UpgradeChecker::new(UpgradeCheckParts {
            guard: ArmedGuard::new(
                Arc::clone(vehicles) as Arc<dyn VehicleStates>,
                Arc::new(FixedClock(vehicles.now)),
            ),
            links: LinksHeard::new(watched, since),
            name_of: names(),
            listen,
        });
        let (router, _) = Api::new(ApiContext::new(store, Arc::new(Nobody)))
            .nest(PLATFORM_API, routes(checker))
            .into_parts();
        World {
            router,
            _manager: manager,
            _dir: dir,
        }
    }

    async fn get_from(&self, peer: &str) -> (StatusCode, Value) {
        let peer: SocketAddr = peer.parse().unwrap();
        let mut request = Request::builder()
            .method("GET")
            .uri(format!("{PLATFORM_API}/upgrade-check"))
            .header(header::HOST, "127.0.0.1")
            .body(Body::empty())
            .unwrap();
        request.extensions_mut().insert(ConnectInfo(peer));
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = serde_json::from_slice(&body).unwrap_or_else(|_| {
            panic!(
                "{status}: the body is not JSON: {}",
                String::from_utf8_lossy(&body)
            )
        });
        (status, body)
    }

    async fn get(&self) -> (StatusCode, Value) {
        self.get_from("127.0.0.1:50000").await
    }
}

fn fixture(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../deploy/windows/upgrader/tests/fixtures/upgrade-check")
        .join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    serde_json::from_str(&text).unwrap()
}

/// C1, invariant I1: every appendix B `Maintenance` blocker, named, in sysid order; `clear`
/// only with settled links and every vehicle fresh and disarmed.
#[tokio::test]
async fn b_site_upgrade() {
    let vehicles = Vehicles::new();
    vehicles.conflicted_disarmed(7);
    vehicles.disarmed(6);
    vehicles.lost(5);
    vehicles.stale(4);
    vehicles.never_observed(3);
    vehicles.armed(2);
    let world = World::new(&vehicles, Links::Settled);

    let (status, body) = world.get().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({
            "verdict": "blocked",
            "blockers": [
                {"sysid": 2, "name": "정찰2", "reason": "armed"},
                {"sysid": 3, "name": "정찰3", "reason": "armed_unknown"},
                {"sysid": 4, "name": "정찰4", "reason": "stale"},
                {"sysid": 5, "name": "5", "reason": "link_lost"},
                {"sysid": 7, "name": "정찰7", "reason": "armed_unknown"},
            ],
            "links_settling": false,
        })
    );

    let vehicles = Vehicles::new();
    vehicles.disarmed(6);
    vehicles.disarmed(8);
    let world = World::new(&vehicles, Links::Settled);
    assert_eq!(
        world.get().await,
        (StatusCode::OK, json!({"verdict": "clear"})),
        "every vehicle fresh and disarmed"
    );

    let empty = World::new(&Vehicles::new(), Links::Settled);
    assert_eq!(
        empty.get().await,
        (StatusCode::OK, json!({"verdict": "clear"})),
        "an empty fleet once the links have settled"
    );
}

/// C2, invariant I1: an empty fleet is no answer while the links settle or once they stopped.
#[tokio::test]
async fn upgrade_check_blocks_while_links_settle() {
    let settling_only = json!({"verdict": "blocked", "blockers": [], "links_settling": true});
    for (links, case) in [
        (Links::Settling, "links started just now"),
        (Links::Stopped, "link manager stopped"),
    ] {
        let world = World::new(&Vehicles::new(), links);
        assert_eq!(
            world.get().await,
            (StatusCode::OK, settling_only.clone()),
            "{case}, empty fleet"
        );

        let vehicles = Vehicles::new();
        vehicles.armed(2);
        let world = World::new(&vehicles, links);
        assert_eq!(
            world.get().await,
            (
                StatusCode::OK,
                json!({
                    "verdict": "blocked",
                    "blockers": [{"sysid": 2, "name": "정찰2", "reason": "armed"}],
                    "links_settling": true,
                })
            ),
            "{case}, one armed vehicle"
        );
    }
}

/// C3: local peers only, with no session: loopback in either form, or the booted listen address
/// when it names one adapter. A refusal names no vehicle.
#[tokio::test]
async fn upgrade_check_is_local_only() {
    let vehicles = Vehicles::new();
    vehicles.armed(2);
    let refused = json!({"code": "upgrade_check_local_only", "status": 403, "params": {}});
    let answer = json!({
        "verdict": "blocked",
        "blockers": [{"sysid": 2, "name": "정찰2", "reason": "armed"}],
        "links_settling": false,
    });

    let world = World::new(&vehicles, Links::Settled);
    for peer in ["192.168.0.10:50000", "[::ffff:192.168.0.10]:50000"] {
        assert_eq!(
            world.get_from(peer).await,
            (StatusCode::FORBIDDEN, refused.clone()),
            "{peer}"
        );
    }
    for peer in ["[::ffff:127.0.0.1]:50000", "[::1]:50000", "127.0.0.1:50000"] {
        assert_eq!(
            world.get_from(peer).await,
            (StatusCode::OK, answer.clone()),
            "{peer}"
        );
    }

    let adapter = World::listening(&vehicles, Links::Settled, "192.168.0.5".parse().unwrap());
    assert_eq!(
        adapter.get_from("192.168.0.5:50000").await,
        (StatusCode::OK, answer.clone()),
        "the booted listen address"
    );
    assert_eq!(
        adapter.get_from("192.168.0.10:50000").await,
        (StatusCode::FORBIDDEN, refused.clone()),
        "another PC on that adapter's network"
    );

    let every = World::listening(&vehicles, Links::Settled, Ipv4Addr::UNSPECIFIED.into());
    assert_eq!(
        every.get_from("192.168.0.5:50000").await,
        (StatusCode::FORBIDDEN, refused),
        "0.0.0.0 names no adapter"
    );
}

/// C4: the server's answers are the fixtures the upgrader's tests read.
#[tokio::test]
async fn upgrade_check_wire_matches_fixtures() {
    let clear = Vehicles::new();
    clear.disarmed(6);
    let (status, body) = World::new(&clear, Links::Settled).get().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, fixture("clear.json"), "clear");

    let blocked = Vehicles::new();
    blocked.armed(2);
    blocked.lost(5);
    let (status, body) = World::new(&blocked, Links::Settled).get().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, fixture("blocked.json"), "blocked");

    let (status, body) = World::new(&Vehicles::new(), Links::Settling).get().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, fixture("settling.json"), "settling");
}
