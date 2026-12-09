//! Links an operator adds and removes, saved in a real database, on fake transports and the real
//! clock (the database answers from its own thread, so a paused clock would run ahead of it).

mod support;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ops_api::{
    Armed, ArmedBasis, ArmedGuard, FleetSnapshot, Fresh, IdentityState, LinkAdminError,
    LinkControl, LinkEndpoint, LinkId, LinkOrigin, LinkRole, LinkState, RouteSummary, Stamp, Sysid,
    SystemClock, VehicleOrigin, VehicleSnapshot, VehicleStates,
};
use ops_link::{
    BookError, LinkBook, LinkManager, LinkStore, ManagerConfig, StreamRate, StreamRates,
    VehicleNamer,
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
            armed: Fresh::observed((armed, ArmedBasis::Telemetry), now),
            ..VehicleSnapshot::unobserved(
                sysid(id),
                VehicleOrigin::Real,
                LinkState::Alive {
                    route,
                    last_heartbeat: now,
                },
                IdentityState::Ok,
                ops_api::Availabilities::from_fn(|_| ops_api::Availability::Allowed),
                now,
            )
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
    let names: VehicleNamer = Arc::new(|sysid: Sysid| format!("drone {}", sysid.get()));
    let book = LinkBook::open(manager.clone(), links, guard, names)
        .await
        .unwrap();
    Gcs {
        book,
        manager,
        store,
    }
}

async fn eventually(what: &str, done: impl FnMut() -> bool) {
    eventually_within(what, Duration::from_secs(2), done).await;
}

async fn eventually_within(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let end = tokio::time::Instant::now() + limit;
    while tokio::time::Instant::now() < end {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{what} did not happen within {limit:?}");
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
            .add(
                radio.clone(),
                LinkRole::Primary,
                "user:admin",
                |_, _| Ok(()),
            )
            .await
            .unwrap();
        gcs.book
            .add(sitl.clone(), LinkRole::Secondary, "user:admin", |_, _| {
                Ok(())
            })
            .await
            .unwrap();
        gcs.book.set_stream_rates(rates, |_| Ok(())).await.unwrap();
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
async fn an_unreadable_saved_link_does_not_stop_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let good = endpoint("10.0.0.1", 14550);
    {
        let gcs = start(dir.path(), &FakeNet::default(), Vehicles::new()).await;
        gcs.book
            .add(good.clone(), LinkRole::Primary, "user:admin", |_, _| Ok(()))
            .await
            .unwrap();
        gcs.store
            .write(simi_store::Durability::Critical, |tx| {
                tx.execute(
                    "INSERT INTO links (origin, endpoint_json, role, created_by, created_at)
                     VALUES ('manual', '{\"transport\":\"carrier_pigeon\"}', 'primary', 'user:admin', 0)",
                    [],
                )?;
                Ok::<_, simi_store::StoreError>(())
            })
            .await
            .unwrap();
        drop(gcs.book);
        drop(gcs.manager);
        gcs.store.close().await.unwrap();
    }

    let gcs = start(dir.path(), &FakeNet::default(), Vehicles::new()).await;
    assert_eq!(
        saved_view(&gcs.manager),
        [(good, LinkRole::Primary, LinkOrigin::Manual)],
        "the readable link started"
    );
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
        .add(at.clone(), LinkRole::Primary, "user:admin", |_, _| Ok(()))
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
    gcs.book.set_stream_rates(rates, |_| Ok(())).await.unwrap();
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
        .add(a_at.clone(), LinkRole::Primary, "user:admin", |_, _| Ok(()))
        .await
        .unwrap();
    let b = gcs
        .book
        .add(b_at.clone(), LinkRole::Secondary, "user:admin", |_, _| {
            Ok(())
        })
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
    for confirm in [
        None,
        Some("drone 12"),
        Some("drone 11, drone 12"),
        Some("11"),
    ] {
        match gcs.book.remove(a, confirm, record()).await {
            Err(BookError::ConfirmRequired { vehicle_name }) => {
                assert_eq!(vehicle_name, "drone 11");
            }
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
    gcs.book
        .remove(a, Some("drone 11"), record())
        .await
        .unwrap();
    assert_eq!(
        *recorded.lock().unwrap(),
        ["drone 11"],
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
        ["drone 11"],
        "a vehicle the guard clears needs no confirmation and leaves no override record"
    );

    match gcs.book.remove(b, None, record()).await {
        Err(BookError::Admin(LinkAdminError::UnknownLink(link))) => assert_eq!(link, b),
        other => panic!("expected unknown_link, got {other:?}"),
    }

    let c_at = endpoint("10.0.0.3", 14550);
    let c = gcs
        .book
        .add(c_at.clone(), LinkRole::Primary, "user:admin", |_, _| Ok(()))
        .await
        .unwrap();
    let c_fake = net.link(&c_at);
    eventually("C opened", || c_fake.connects() > 0).await;
    c_fake.deliver(autopilot_heartbeat(13));
    eventually("C hears 13", || heard(&gcs.manager, c) == [sysid(13)]).await;
    eventually_within("13 went quiet and is lost", Duration::from_secs(8), || {
        let links = gcs.manager.vehicle_links();
        let lost = matches!(
            links.borrow().get(&sysid(13)).map(|vehicle| vehicle.link),
            Some(LinkState::Lost { last_route, .. }) if last_route.link == c
        );
        lost
    })
    .await;
    assert_eq!(heard(&gcs.manager, c), [], "a silent link hears nobody");
    match gcs.book.remove(c, None, record()).await {
        Err(BookError::ConfirmRequired { vehicle_name }) => assert_eq!(vehicle_name, "drone 13"),
        other => panic!("a lost vehicle's last route needs confirmation, got {other:?}"),
    }
    gcs.book
        .remove(c, Some("drone 13"), record())
        .await
        .unwrap();
    assert_eq!(*recorded.lock().unwrap(), ["drone 11", "drone 13"]);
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
        .add(a_at.clone(), LinkRole::Primary, "user:admin", |_, _| Ok(()))
        .await
        .unwrap();
    gcs.book
        .add(b_at.clone(), LinkRole::Secondary, "user:admin", |_, _| {
            Ok(())
        })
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
    use ops_api::{
        SigningSave, SigningStream, SigningTimestampStore, SigningTimestamps,
        SigningTimestampsUnreadable,
    };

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
                SigningSave::Durable,
            );
            let older = SigningTimestamps::from([(vehicle, 900)]);
            links.save(&at, &older, SigningSave::Periodic);
            (links.load(&at).unwrap(), links.load(&elsewhere).unwrap())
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

    let store = open_store(dir.path()).await;
    let links = LinkStore::new(store.clone());
    let (reloaded, links) = {
        let at = at.clone();
        tokio::task::spawn_blocking(move || (links.load(&at), links))
            .await
            .unwrap()
    };
    assert_eq!(reloaded, Ok(expected), "kept across a restart");

    store.close().await.unwrap();
    let unreadable = tokio::task::spawn_blocking(move || links.load(&at))
        .await
        .unwrap();
    assert_eq!(
        unreadable,
        Err(SigningTimestampsUnreadable),
        "a load that fails says so instead of reading as no timestamps"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn b_site_fixed_endpoint_remove() {
    let dir = tempfile::tempdir().unwrap();
    let net = FakeNet::default();
    let vehicles = Vehicles::new();
    let gcs = start(dir.path(), &net, vehicles.clone()).await;
    let a_at = endpoint("10.0.0.1", 14550);
    let b_at = endpoint("10.0.0.2", 14550);
    let fixed = gcs
        .book
        .set_fixed(&[a_at.clone(), b_at.clone(), a_at.clone()], "user:admin")
        .await
        .unwrap();
    let [a, b] = fixed[..] else {
        panic!("two fixed links, the repeated endpoint once: {fixed:?}")
    };
    let (a_fake, b_fake) = (net.link(&a_at), net.link(&b_at));
    eventually("both fixed links opened", || {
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
    let saved_endpoints = || async {
        LinkStore::new(gcs.store.clone())
            .links()
            .await
            .unwrap()
            .into_iter()
            .map(|link| (link.endpoint, link.origin))
            .collect::<Vec<_>>()
    };

    let blocked_sysids = |result: Result<Vec<LinkId>, BookError>| match result {
        Err(BookError::Blocked(blockers)) => blockers
            .iter()
            .map(|blocker| (blocker.sysid.get(), blocker.reason))
            .collect::<Vec<_>>(),
        other => panic!("expected the guard to refuse, got {other:?}"),
    };
    assert_eq!(
        blocked_sysids(
            gcs.book
                .set_fixed(std::slice::from_ref(&b_at), "user:admin")
                .await
        ),
        [(11, ops_api::BlockReason::Armed)],
        "12 keeps a route on B, 11 has none left"
    );
    assert_eq!(
        blocked_sysids(gcs.book.set_fixed(&[], "user:admin").await),
        [
            (11, ops_api::BlockReason::Armed),
            (12, ops_api::BlockReason::Armed)
        ],
        "removing both strands both"
    );
    assert_eq!(
        saved_endpoints().await,
        [
            (a_at.clone(), LinkOrigin::Fixed),
            (b_at.clone(), LinkOrigin::Fixed)
        ],
        "a refused change changes nothing"
    );
    assert!(heard(&gcs.manager, a).contains(&sysid(11)));

    match gcs.book.remove(a, None, |_, _| Ok(())).await {
        Err(BookError::Unmanaged(LinkOrigin::Fixed)) => {}
        other => panic!("the operator route must not remove a fixed link: {other:?}"),
    }

    vehicles.set(11, Armed::Disarmed);
    assert_eq!(
        gcs.book
            .set_fixed(std::slice::from_ref(&b_at), "user:admin")
            .await
            .unwrap(),
        [b]
    );
    assert_eq!(saved_endpoints().await, [(b_at.clone(), LinkOrigin::Fixed)]);
    assert!(
        !gcs.manager
            .link_statuses()
            .iter()
            .any(|status| status.id == a),
        "A stopped without a restart"
    );
    assert_eq!(
        gcs.book
            .set_fixed(std::slice::from_ref(&b_at), "user:admin")
            .await
            .unwrap(),
        [b],
        "the same set again changes nothing"
    );
}
