//! Links an operator adds and removes, saved in a real database, on fake transports and the real
//! clock (the database answers from its own thread, so a paused clock would run ahead of it).

mod support;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ops_api::{
    Armed, ArmedBasis, ArmedGuard, FleetSnapshot, Fresh, IdentityState, LinkAdminError,
    LinkControl, LinkEndpoint, LinkId, LinkOrigin, LinkRole, LinkState, Profile, RouteSummary,
    Stamp, Sysid, SystemClock, VehicleOrigin, VehicleSnapshot, VehicleStates,
};
use ops_link::{
    BookError, LinkBook, LinkManager, LinkStore, ManagerConfig, StreamRate, StreamRates,
};
use simi_store::Store;
use support::fleet::{FakeNet, endpoint, sysid};
use support::{autopilot_heartbeat, is_stream_request_to, requested_rate};
use tokio::sync::watch;

struct Vehicles(watch::Sender<FleetSnapshot>);

impl Vehicles {
    fn new() -> Arc<Self> {
        Arc::new(Self(watch::channel(FleetSnapshot::default()).0))
    }

    fn set(&self, id: u8, armed: Armed) {
        let now = Stamp::now();
        let route = RouteSummary {
            link: LinkId::new(1),
            autopilot_component: 1,
            priority: ops_api::Priority(10),
            signed: false,
        };
        let vehicle = VehicleSnapshot {
            sysid: sysid(id),
            origin: VehicleOrigin::Real,
            profile: Profile::Unresolved,
            link: LinkState::Alive {
                route,
                last_heartbeat: now,
            },
            identity: IdentityState::Ok,
            armed: Fresh::observed((armed, ArmedBasis::Telemetry), now),
            mode: Fresh::unknown(),
            updated: now,
        };
        self.0.send_modify(|fleet| {
            let mut next: BTreeMap<_, _> = (**fleet).clone();
            next.insert(sysid(id), Arc::new(vehicle));
            *fleet = Arc::new(next);
        });
    }
}

impl VehicleStates for Vehicles {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.0.borrow().get(&sysid).cloned()
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.0.subscribe()
    }
}

struct Gcs {
    book: LinkBook,
    manager: LinkManager,
    store: Store,
}

async fn open_store(dir: &std::path::Path) -> Store {
    let store = Store::open(&dir.join("gcs.db")).unwrap();
    store.migrate(&[ops_link::MIGRATIONS]).await.unwrap();
    store
}

async fn start(dir: &std::path::Path, net: &FakeNet, vehicles: Arc<Vehicles>) -> Gcs {
    let store = open_store(dir).await;
    let links = LinkStore::new(store.clone());
    let connect = net.clone();
    let manager = LinkManager::spawn_with(
        ManagerConfig {
            stream_rates: links.stream_rates().await.unwrap(),
            discovery: None,
            signing_timestamps: Arc::new(links.clone()),
        },
        move |endpoint: &LinkEndpoint| connect.link(endpoint),
    );
    let guard = ArmedGuard::new(vehicles, Arc::new(SystemClock));
    let book = LinkBook::open(manager.clone(), links, guard).await.unwrap();
    Gcs {
        book,
        manager,
        store,
    }
}

async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..200 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{what} did not happen within 2 s");
}

fn saved_view(manager: &LinkManager) -> Vec<(LinkEndpoint, LinkRole, LinkOrigin)> {
    manager
        .link_statuses()
        .into_iter()
        .map(|status| (status.endpoint, status.role, status.origin))
        .collect()
}

fn heard(manager: &LinkManager, link: LinkId) -> Vec<Sysid> {
    manager
        .link_statuses()
        .into_iter()
        .find(|status| status.id == link)
        .map(|status| status.vehicles)
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn links_survive_restart() {
    let dir = tempfile::tempdir().unwrap();
    let radio = endpoint("10.0.0.1", 14550);
    let sitl = LinkEndpoint::TcpClient {
        host: ops_api::Host::new("127.0.0.1").unwrap(),
        port: support::fleet::port(5762),
    };
    let rates = StreamRates {
        radio: StreamRate::new(2).unwrap(),
        ip: StreamRate::new(5).unwrap(),
    };
    let before = {
        let gcs = start(dir.path(), &FakeNet::default(), Vehicles::new()).await;
        gcs.book
            .add(radio.clone(), LinkRole::Primary, "user:admin")
            .await
            .unwrap();
        gcs.book
            .add(sitl.clone(), LinkRole::Secondary, "user:admin")
            .await
            .unwrap();
        gcs.book.set_stream_rates(rates).await.unwrap();
        let view = saved_view(&gcs.manager);
        drop(gcs.book);
        drop(gcs.manager);
        gcs.store.close().await.unwrap();
        view
    };
    assert_eq!(before.len(), 2);

    let net = FakeNet::default();
    let gcs = start(dir.path(), &net, Vehicles::new()).await;
    assert_eq!(saved_view(&gcs.manager), before, "the same links came back");
    assert_eq!(gcs.book.stream_rates().await.unwrap(), rates);

    let fake = net.link(&sitl);
    eventually("the restored link opened", || fake.connects() > 0).await;
    fake.deliver(autopilot_heartbeat(11));
    eventually("streams requested at the saved IP rate", || {
        fake.sent().iter().any(|(_, _, message)| {
            is_stream_request_to(message, 11) && requested_rate(message) == Some(5)
        })
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stream_rates_default_to_4_hz_radio_and_10_hz_ip_and_apply_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let net = FakeNet::default();
    let gcs = start(dir.path(), &net, Vehicles::new()).await;
    assert_eq!(gcs.book.stream_rates().await.unwrap(), StreamRates::DEFAULT);
    assert_eq!(StreamRates::DEFAULT.radio.hz(), 4);
    assert_eq!(StreamRates::DEFAULT.ip.hz(), 10);

    let at = endpoint("10.0.0.1", 14550);
    gcs.book
        .add(at.clone(), LinkRole::Primary, "user:admin")
        .await
        .unwrap();
    let fake = net.link(&at);
    eventually("the link opened", || fake.connects() > 0).await;
    fake.deliver(autopilot_heartbeat(11));
    let asked = |hz: u16| {
        let fake = fake.clone();
        move || {
            fake.sent()
                .iter()
                .any(|(_, _, m)| is_stream_request_to(m, 11) && requested_rate(m) == Some(hz))
        }
    };
    eventually("10 Hz asked on an IP link", asked(10)).await;
    let rates = StreamRates {
        radio: StreamRate::new(4).unwrap(),
        ip: StreamRate::new(7).unwrap(),
    };
    gcs.book.set_stream_rates(rates).await.unwrap();
    eventually("7 Hz asked again without waiting 30 s", asked(7)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn b_site_link_remove_sole_route() {
    let dir = tempfile::tempdir().unwrap();
    let net = FakeNet::default();
    let vehicles = Vehicles::new();
    let gcs = start(dir.path(), &net, vehicles.clone()).await;
    let a_at = endpoint("10.0.0.1", 14550);
    let b_at = endpoint("10.0.0.2", 14550);
    let a = gcs
        .book
        .add(a_at.clone(), LinkRole::Primary, "user:admin")
        .await
        .unwrap();
    let b = gcs
        .book
        .add(b_at.clone(), LinkRole::Secondary, "user:admin")
        .await
        .unwrap();
    let (a_fake, b_fake) = (net.link(&a_at), net.link(&b_at));
    eventually("both links opened", || {
        a_fake.connects() > 0 && b_fake.connects() > 0
    })
    .await;
    for fake in [&a_fake, &b_fake] {
        fake.deliver(autopilot_heartbeat(12));
    }
    a_fake.deliver(autopilot_heartbeat(11));
    eventually("A hears 11 and 12, B hears 12", || {
        heard(&gcs.manager, a) == [sysid(11), sysid(12)] && heard(&gcs.manager, b) == [sysid(12)]
    })
    .await;
    vehicles.set(11, Armed::Armed);
    vehicles.set(12, Armed::Armed);

    let recorded = Arc::new(Mutex::new(Vec::<String>::new()));
    let record = || {
        let recorded = recorded.clone();
        move |_: &simi_store::rusqlite::Transaction<'_>, name: &str| {
            recorded.lock().unwrap().push(name.to_owned());
            Ok(())
        }
    };
    for confirm in [None, Some("12"), Some("11, 12")] {
        match gcs.book.remove(a, confirm, record()).await {
            Err(BookError::ConfirmRequired { vehicle_name }) => assert_eq!(vehicle_name, "11"),
            other => panic!("{confirm:?}: expected confirm_required, got {other:?}"),
        }
    }
    assert!(
        gcs.manager
            .link_statuses()
            .iter()
            .any(|status| status.id == a),
        "an unconfirmed removal leaves the link"
    );
    gcs.book.remove(a, Some("11"), record()).await.unwrap();
    assert_eq!(
        *recorded.lock().unwrap(),
        ["11"],
        "the confirmed override is recorded"
    );
    assert!(
        !gcs.manager
            .link_statuses()
            .iter()
            .any(|status| status.id == a)
    );
    let saved = LinkStore::new(gcs.store.clone()).links().await.unwrap();
    assert_eq!(
        saved.iter().map(|link| &link.endpoint).collect::<Vec<_>>(),
        [&b_at]
    );

    vehicles.set(12, Armed::Disarmed);
    gcs.book.remove(b, None, record()).await.unwrap();
    assert_eq!(
        *recorded.lock().unwrap(),
        ["11"],
        "a vehicle the guard clears needs no confirmation and leaves no override record"
    );

    match gcs.book.remove(b, None, record()).await {
        Err(BookError::Admin(LinkAdminError::UnknownLink(link))) => assert_eq!(link, b),
        other => panic!("expected unknown_link, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_with_no_sole_vehicle_needs_no_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let net = FakeNet::default();
    let vehicles = Vehicles::new();
    let gcs = start(dir.path(), &net, vehicles.clone()).await;
    let a_at = endpoint("10.0.0.1", 14550);
    let b_at = endpoint("10.0.0.2", 14550);
    let a = gcs
        .book
        .add(a_at.clone(), LinkRole::Primary, "user:admin")
        .await
        .unwrap();
    gcs.book
        .add(b_at.clone(), LinkRole::Secondary, "user:admin")
        .await
        .unwrap();
    let (a_fake, b_fake) = (net.link(&a_at), net.link(&b_at));
    eventually("both links opened", || {
        a_fake.connects() > 0 && b_fake.connects() > 0
    })
    .await;
    a_fake.deliver(autopilot_heartbeat(11));
    b_fake.deliver(autopilot_heartbeat(11));
    eventually("both links hear 11", || {
        heard(&gcs.manager, a) == [sysid(11)]
    })
    .await;
    vehicles.set(11, Armed::Armed);
    gcs.book.remove(a, None, |_, _| Ok(())).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn signing_timestamps_persist_per_stream_and_never_move_back() {
    use ops_api::{SigningStream, SigningTimestampStore, SigningTimestamps};

    let dir = tempfile::tempdir().unwrap();
    let at = endpoint("10.0.0.1", 14550);
    let elsewhere = endpoint("10.0.0.2", 14550);
    let vehicle = SigningStream {
        link_id: 0,
        system: 11,
        component: 1,
    };
    let companion = SigningStream {
        component: 191,
        ..vehicle
    };
    let store = open_store(dir.path()).await;
    let links = LinkStore::new(store.clone());
    let (written, other) = {
        let (at, elsewhere) = (at.clone(), elsewhere.clone());
        tokio::task::spawn_blocking(move || {
            links.save(
                &at,
                &SigningTimestamps::from([(vehicle, 1_000), (companion, 5)]),
            );
            links.save(&at, &SigningTimestamps::from([(vehicle, 900)]));
            (links.load(&at), links.load(&elsewhere))
        })
        .await
        .unwrap()
    };
    let expected = SigningTimestamps::from([(vehicle, 1_000), (companion, 5)]);
    assert_eq!(
        written, expected,
        "an older save does not move a stream back"
    );
    assert!(other.is_empty(), "timestamps belong to their endpoint");
    store.close().await.unwrap();

    let links = LinkStore::new(open_store(dir.path()).await);
    let reloaded = tokio::task::spawn_blocking(move || links.load(&at))
        .await
        .unwrap();
    assert_eq!(reloaded, expected, "kept across a restart");
}
