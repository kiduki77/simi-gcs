//! G6-14 frozen acceptance tests: the relay against a fake MediaMTX control API on loopback, and
//! the stall watch against path lists. A pass is one `Relay::reconcile` call the test makes.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;

use ops_api::Sysid;
use serde_json::{Value, json};

use super::*;
use crate::fake::{ConfigCall, FILE_PATH, FakeMediaMtx, ListAnswer};
use crate::streams::{VideoStreams, WhepBase};

const BODY_KEYS: [&str; 3] = ["rtspTransport", "source", "sourceOnDemand"];

fn sysid(n: u8) -> Sysid {
    Sysid::new(n).unwrap()
}

fn at(text: &str) -> SocketAddr {
    text.parse().unwrap()
}

struct Bench {
    fake: FakeMediaMtx,
    api: MediaApi,
    relay: Relay,
}

/// A relay on a fake MediaMTX that answers.
async fn bench() -> Bench {
    let fake = FakeMediaMtx::default();
    let (api, _) = fake.serve().await;
    *fake.alive.lock().unwrap() = true;
    let relay = Relay::new(api.clone());
    Bench { fake, api, relay }
}

/// A relay whose MediaMTX is not there: nothing listens on its port.
fn unreachable_relay() -> Relay {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    Relay::new(MediaApi::new(format!("http://127.0.0.1:{port}")))
}

impl Bench {
    /// Method and path name of each config change call, refused ones included.
    fn changes(&self) -> Vec<(String, String)> {
        self.fake
            .config_calls()
            .into_iter()
            .map(|call| (call.method, call.name))
            .collect()
    }

    fn source_of(&self, name: &str) -> Option<Value> {
        self.fake.config_of(name).map(|conf| conf["source"].clone())
    }
}

fn change(method: &str, name: &str) -> (String, String) {
    (method.to_owned(), name.to_owned())
}

fn assert_body_is_typed(call: &ConfigCall) {
    let keys: BTreeSet<&str> = call
        .body
        .as_object()
        .unwrap_or_else(|| panic!("a JSON object body: {call:?}"))
        .keys()
        .map(String::as_str)
        .collect();
    assert!(
        keys.iter().all(|key| BODY_KEYS.contains(key)),
        "only source, rtspTransport and sourceOnDemand are ever sent: {call:?}"
    );
    assert!(
        !keys.iter().any(|key| key.starts_with("runOn")),
        "no command key: {call:?}"
    );
}

fn paths(items: Value) -> PathList {
    let mut list = serde_json::Map::new();
    list.insert("items".to_owned(), items);
    serde_json::from_value(Value::Object(list)).unwrap()
}

/// A publishing path with `inboundBytes` and, when given, an H264 picture size.
fn path(name: &str, inbound: u64, size: Option<(u32, u32)>) -> Value {
    let tracks = match size {
        Some((width, height)) => json!([
            { "codec": "H264", "codecProps": { "width": width, "height": height } },
        ]),
        None => json!([]),
    };
    json!({
        "name": name,
        "available": true,
        "ready": true,
        "inboundBytes": inbound,
        "tracks2": tracks,
    })
}

fn warns(warnings: &BTreeMap<Sysid, Vec<VideoWarning>>, n: u8) -> Vec<VideoWarning> {
    warnings.get(&sysid(n)).cloned().unwrap_or_default()
}

#[tokio::test]
async fn relay_adds_pull_path() {
    let b = bench().await;
    b.relay.register(sysid(7), at("192.168.0.20:47106"));
    b.relay.reconcile().await.unwrap();

    let calls = b.fake.config_calls();
    assert_eq!(calls.len(), 1, "one add: {calls:?}");
    let add = &calls[0];
    assert_eq!(
        (add.method.as_str(), add.name.as_str()),
        ("POST", "vehicle-7")
    );
    assert_eq!(
        add.body,
        json!({
            "source": "rtsp://192.168.0.20:47106/main.264",
            "rtspTransport": "tcp",
            "sourceOnDemand": false,
        })
    );
    let token = add
        .authorization
        .strip_prefix("Bearer ")
        .expect("the add carries the API secret");
    assert!(b.api.secret().admits(token), "the secret the hook admits");
    assert_eq!(add.status, 200);
    assert_eq!(
        b.source_of("vehicle-7"),
        Some(json!("rtsp://192.168.0.20:47106/main.264"))
    );
}

#[tokio::test]
async fn relay_body_has_no_command_keys() {
    let b = bench().await;
    b.relay.register(sysid(7), at("192.168.0.20:47106"));
    b.relay.reconcile().await.unwrap();
    b.relay.register(sysid(7), at("192.168.0.21:47106"));
    b.relay.reconcile().await.unwrap();

    let calls = b.fake.config_calls();
    let sent: Vec<&ConfigCall> = calls
        .iter()
        .filter(|call| call.method == "POST" || call.method == "PATCH")
        .collect();
    assert!(
        sent.iter().any(|call| call.method == "POST")
            && sent.iter().any(|call| call.method == "PATCH"),
        "an add and a patch were sent: {calls:?}"
    );
    for call in sent {
        assert_body_is_typed(call);
    }
    let conf = b.fake.config_of("vehicle-7").unwrap();
    for (key, value) in conf.as_object().unwrap() {
        if key.starts_with("runOn") {
            assert_eq!(value, "", "{key} never set");
        }
    }
}

#[tokio::test]
async fn relay_source_brackets_ipv6() {
    let b = bench().await;
    b.relay.register(sysid(7), at("[fd00::5]:47102"));
    b.relay.register(sysid(8), at("[::1]:47102"));
    assert_eq!(
        b.relay.desired(),
        BTreeMap::from([
            (sysid(7), "rtsp://[fd00::5]:47102/main.264".to_owned()),
            (sysid(8), "rtsp://[::1]:47102/main.264".to_owned()),
        ])
    );

    b.relay.reconcile().await.unwrap();
    assert_eq!(
        b.source_of("vehicle-7"),
        Some(json!("rtsp://[fd00::5]:47102/main.264"))
    );
    assert_eq!(
        b.source_of("vehicle-8"),
        Some(json!("rtsp://[::1]:47102/main.264"))
    );
}

#[tokio::test]
async fn unregister_deletes_and_never_readds() {
    let b = bench().await;
    b.relay.register(sysid(7), at("192.168.0.20:47106"));
    b.relay.reconcile().await.unwrap();
    assert!(b.fake.config_of("vehicle-7").is_some());
    b.fake.clear_config_calls();

    b.relay.unregister(sysid(7)).await;
    assert_eq!(b.changes(), [change("DELETE", "vehicle-7")]);
    assert!(b.fake.config_of("vehicle-7").is_none());
    assert!(b.relay.desired().is_empty());

    for _ in 0..3 {
        b.relay.reconcile().await.unwrap();
    }
    assert_eq!(
        b.changes(),
        [change("DELETE", "vehicle-7")],
        "no pass adds it back"
    );
    assert!(b.fake.config_of("vehicle-7").is_none());
}

#[tokio::test]
async fn unregister_during_reconcile_leaves_no_path() {
    let b = bench().await;
    let hold = b.fake.hold_add("vehicle-7");
    b.relay.register(sysid(7), at("192.168.0.20:47106"));
    let mut pass = tokio::spawn({
        let relay = b.relay.clone();
        async move { relay.reconcile().await }
    });
    tokio::select! {
        () = hold.arrived.notified() => {}
        ended = &mut pass => panic!("the pass ended without adding vehicle-7: {ended:?}"),
    }

    let unregister = tokio::spawn({
        let relay = b.relay.clone();
        async move { relay.unregister(sysid(7)).await }
    });
    // Lets the unregister run as far as it can while the add is held. A correct relay parks it
    // on the pass; extra rounds only give a relay that does not wait the chance to finish.
    for _ in 0..64 {
        if unregister.is_finished() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        !b.relay.desired().contains_key(&sysid(7)),
        "unregister takes the path out of the wanted table before it waits"
    );

    hold.release.notify_one();
    let _ = pass.await.unwrap();
    unregister.await.unwrap();
    assert!(
        b.fake.config_of("vehicle-7").is_none(),
        "the held add never outlives the unregister: {:?}",
        b.fake.config_calls()
    );
}

#[tokio::test]
async fn restart_restores_sim_paths() {
    let b = bench().await;
    b.relay.register(sysid(7), at("192.168.0.20:47106"));
    b.relay.register(sysid(8), at("192.168.0.20:47110"));
    b.relay.reconcile().await.unwrap();
    assert!(b.fake.config_of("vehicle-7").is_some());
    assert!(b.fake.config_of("vehicle-8").is_some());

    b.fake.restart();
    b.fake.clear_config_calls();
    b.relay.reconcile().await.unwrap();

    let changes: BTreeSet<_> = b.changes().into_iter().collect();
    assert_eq!(
        changes,
        BTreeSet::from([change("POST", "vehicle-7"), change("POST", "vehicle-8")])
    );
    assert_eq!(
        b.source_of("vehicle-7"),
        Some(json!("rtsp://192.168.0.20:47106/main.264"))
    );
    assert_eq!(
        b.source_of("vehicle-8"),
        Some(json!("rtsp://192.168.0.20:47110/main.264"))
    );
}

#[tokio::test]
async fn stale_vehicle_path_deleted_others_kept() {
    let b = bench().await;
    b.fake.seed_config(
        "vehicle-9",
        json!({ "source": "rtsp://10.0.0.9:47102/main.264", "rtspTransport": "tcp" }),
    );
    b.fake
        .seed_config("other", json!({ "source": "publisher" }));
    b.relay.register(sysid(7), at("192.168.0.20:47106"));
    b.relay.reconcile().await.unwrap();

    let changes: BTreeSet<_> = b.changes().into_iter().collect();
    assert_eq!(
        changes,
        BTreeSet::from([change("DELETE", "vehicle-9"), change("POST", "vehicle-7")])
    );
    let names: BTreeSet<String> = b.fake.config_names().into_iter().collect();
    assert_eq!(
        names,
        BTreeSet::from([FILE_PATH, "other", "vehicle-7"].map(str::to_owned)),
        "the regex path and other names stay"
    );
}

#[tokio::test]
async fn same_source_untouched_changed_source_patched() {
    let b = bench().await;
    b.relay.register(sysid(7), at("192.168.0.20:47106"));
    b.relay.reconcile().await.unwrap();
    b.fake.clear_config_calls();

    b.relay.register(sysid(7), at("192.168.0.20:47106"));
    b.relay.reconcile().await.unwrap();
    assert_eq!(b.changes(), [], "the same source again calls nothing");

    b.relay.register(sysid(7), at("192.168.0.21:47106"));
    b.relay.reconcile().await.unwrap();
    assert_eq!(b.changes(), [change("PATCH", "vehicle-7")]);
    assert_eq!(
        b.source_of("vehicle-7"),
        Some(json!("rtsp://192.168.0.21:47106/main.264"))
    );

    b.fake.clear_config_calls();
    b.relay.reconcile().await.unwrap();
    assert_eq!(b.changes(), [], "a patched path stays as it is");
}

#[tokio::test]
async fn unreadable_config_changes_nothing() {
    for answer in [
        ListAnswer::Unavailable,
        ListAnswer::Garbage,
        ListAnswer::Hang,
    ] {
        let b = bench().await;
        b.fake.seed_config(
            "vehicle-9",
            json!({ "source": "rtsp://10.0.0.9:47102/main.264" }),
        );
        b.relay.register(sysid(7), at("192.168.0.20:47106"));
        b.fake.answer_list(answer);

        assert!(b.relay.reconcile().await.is_err(), "{answer:?}");
        assert_eq!(b.changes(), [], "{answer:?}");
        assert!(b.fake.config_of("vehicle-9").is_some(), "{answer:?}");
        assert!(b.fake.config_of("vehicle-7").is_none(), "{answer:?}");
    }
}

#[tokio::test]
async fn register_while_server_down_applies_later() {
    let gone = unreachable_relay();
    gone.register(sysid(7), at("192.168.0.20:47106"));
    assert!(gone.desired().contains_key(&sysid(7)));
    assert!(gone.reconcile().await.is_err());
    assert!(gone.desired().contains_key(&sysid(7)), "kept for later");

    let b = bench().await;
    *b.fake.alive.lock().unwrap() = false;
    b.relay.register(sysid(7), at("192.168.0.20:47106"));
    assert!(b.relay.reconcile().await.is_err());
    assert_eq!(b.changes(), []);

    *b.fake.alive.lock().unwrap() = true;
    b.relay.reconcile().await.unwrap();
    assert_eq!(b.changes(), [change("POST", "vehicle-7")]);
    assert_eq!(
        b.source_of("vehicle-7"),
        Some(json!("rtsp://192.168.0.20:47106/main.264"))
    );
}

#[tokio::test]
async fn unregister_while_down_cleans_later() {
    let b = bench().await;
    b.relay.register(sysid(7), at("192.168.0.20:47106"));
    b.relay.reconcile().await.unwrap();

    *b.fake.alive.lock().unwrap() = false;
    b.relay.unregister(sysid(7)).await;
    assert!(
        b.relay.desired().is_empty(),
        "out of the wanted table at once"
    );
    assert!(b.fake.config_of("vehicle-7").is_some());

    *b.fake.alive.lock().unwrap() = true;
    b.fake.clear_config_calls();
    b.relay.reconcile().await.unwrap();
    assert!(b.fake.config_of("vehicle-7").is_none());
    assert_eq!(b.changes(), [change("DELETE", "vehicle-7")]);
}

#[tokio::test]
async fn stalled_after_three_polls_clears_on_change() {
    let relay = unreachable_relay();
    relay.register(sysid(7), at("192.168.0.20:47106"));
    let relayed = relay.relayed();
    let mut watch = RelayWatch::default();
    let poll = |inbound| paths(json!([path("vehicle-7", inbound, Some((1280, 720)))]));

    assert_eq!(warns(&watch.warnings(&relayed, &poll(1000)), 7), []);
    for unchanged in 1..3 {
        assert_eq!(
            warns(&watch.warnings(&relayed, &poll(1000)), 7),
            [],
            "{unchanged} unchanged polls"
        );
    }
    assert_eq!(
        warns(&watch.warnings(&relayed, &poll(1000)), 7),
        [VideoWarning::Stalled],
        "three unchanged polls"
    );
    assert_eq!(
        warns(&watch.warnings(&relayed, &poll(1000)), 7),
        [VideoWarning::Stalled]
    );
    assert_eq!(warns(&watch.warnings(&relayed, &poll(1001)), 7), []);
}

#[tokio::test]
async fn above_720p_warns() {
    let relay = unreachable_relay();
    for n in [7, 8, 9] {
        relay.register(
            sysid(n),
            at(&format!("192.168.0.20:{}", 47100 + 4 * u16::from(n))),
        );
    }
    let list = paths(json!([
        path("vehicle-7", 100, Some((1920, 1080))),
        path("vehicle-8", 200, Some((1280, 720))),
        path("vehicle-9", 300, None),
    ]));
    let warnings = RelayWatch::default().warnings(&relay.relayed(), &list);
    assert_eq!(warns(&warnings, 7), [VideoWarning::AboveDefaultSize]);
    assert_eq!(warns(&warnings, 8), []);
    assert_eq!(warns(&warnings, 9), []);

    let whep = WhepBase::new("192.168.0.10".parse().unwrap(), 8889);
    let board = serde_json::to_value(VideoStreams::ready(&list, &whep, &warnings)).unwrap();
    let carried: Vec<(u64, Value)> = board["streams"]
        .as_array()
        .unwrap()
        .iter()
        .map(|stream| {
            (
                stream["sysid"].as_u64().unwrap(),
                stream["warnings"].clone(),
            )
        })
        .collect();
    assert_eq!(
        carried,
        [
            (7, json!(["above_default_size"])),
            (8, json!([])),
            (9, json!([])),
        ]
    );
}

#[tokio::test]
async fn pushed_paths_carry_no_relay_warning() {
    let relay = unreachable_relay();
    relay.register(sysid(7), at("192.168.0.20:47128"));
    let relayed = relay.relayed();
    let mut watch = RelayWatch::default();
    let list = paths(json!([
        path("vehicle-7", 500, Some((1920, 1080))),
        path("vehicle-9", 500, Some((1920, 1080))),
        path("~^vehicle-[0-9]+$", 500, Some((1920, 1080))),
    ]));
    let mut last = BTreeMap::new();
    for _ in 0..6 {
        last = watch.warnings(&relayed, &list);
        assert_eq!(warns(&last, 9), [], "a pushed path never warns");
    }
    assert!(
        warns(&last, 7).contains(&VideoWarning::AboveDefaultSize),
        "the relayed path in the same list does"
    );

    let whep = WhepBase::new("192.168.0.10".parse().unwrap(), 8889);
    let board = serde_json::to_value(VideoStreams::ready(&list, &whep, &last)).unwrap();
    let pushed = board["streams"]
        .as_array()
        .unwrap()
        .iter()
        .find(|stream| stream["sysid"] == 9)
        .unwrap();
    assert_eq!(pushed["warnings"], json!([]));
}

#[tokio::test]
async fn stall_history_resets_on_counter_drop_and_reattach() {
    let relay = unreachable_relay();
    relay.register(sysid(7), at("192.168.0.20:47128"));
    let relayed = relay.relayed();
    let mut watch = RelayWatch::default();
    let poll = |inbound| paths(json!([path("vehicle-7", inbound, Some((1280, 720)))]));
    for inbound in [1_000_000_000, 1_000_000_000, 1_000_000_000, 500, 900] {
        assert_eq!(
            warns(&watch.warnings(&relayed, &poll(inbound)), 7),
            [],
            "{inbound}: a counter that drops has moved"
        );
    }

    let source = at("192.168.0.20:47132");
    relay.register(sysid(8), source);
    let mut watch = RelayWatch::default();
    let poll = || paths(json!([path("vehicle-8", 4242, Some((1280, 720)))]));
    let before = relay.relayed();
    for _ in 0..3 {
        assert_eq!(warns(&watch.warnings(&before, &poll()), 8), []);
    }
    relay.unregister(sysid(8)).await;
    relay.register(sysid(8), source);
    let after = relay.relayed();
    assert_ne!(
        before[&sysid(8)],
        after[&sysid(8)],
        "a new registration is a new generation"
    );
    for again in 0..3 {
        assert_eq!(
            warns(&watch.warnings(&after, &poll()), 8),
            [],
            "poll {again} after re-attach carries no earlier count"
        );
    }
}

#[tokio::test]
async fn register_returns_while_add_is_held() {
    let b = bench().await;
    let hold = b.fake.hold_add("vehicle-7");
    b.relay.register(sysid(7), at("192.168.0.20:47106"));
    let mut pass = tokio::spawn({
        let relay = b.relay.clone();
        async move { relay.reconcile().await }
    });
    tokio::select! {
        () = hold.arrived.notified() => {}
        ended = &mut pass => panic!("the pass ended without adding vehicle-7: {ended:?}"),
    }

    b.relay.register(sysid(8), at("192.168.0.20:47110"));
    assert_eq!(
        b.relay.desired().keys().copied().collect::<Vec<_>>(),
        [sysid(7), sysid(8)],
        "register finished while the add is held"
    );

    hold.release.notify_one();
    let _ = pass.await.unwrap();
    b.relay.reconcile().await.unwrap();
    assert_eq!(
        b.source_of("vehicle-7"),
        Some(json!("rtsp://192.168.0.20:47106/main.264"))
    );
    assert_eq!(
        b.source_of("vehicle-8"),
        Some(json!("rtsp://192.168.0.20:47110/main.264"))
    );
}
