use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fleet_agent::collect_hub::{
    ChannelRate, ChannelStreamMessage, ChannelSubscriber, ChannelSubscription, CollectHub,
    CollectUpstream, HubTimings, OUTBOX_CAPACITY, SubscribeRefusal, UpstreamError, UpstreamFrame,
    UpstreamSend, UpstreamSocket, UpstreamState,
};
use futures_util::{sink, stream};
use hyper::body::Bytes;
use ops_api::Sysid;
use serde_json::{Value, json};
use simi_http::BoxFuture;
use tokio::sync::mpsc;
use tokio::time::Instant;

const TIMINGS: HubTimings = HubTimings {
    linger: Duration::from_secs(5),
    backoff_min: Duration::from_millis(100),
    backoff_max: Duration::from_millis(400),
};

/// The agent's side of one collect stream.
struct AgentSide {
    sysid: u8,
    to_hub: mpsc::UnboundedSender<Result<UpstreamFrame, UpstreamError>>,
    subscribes: mpsc::UnboundedReceiver<Value>,
}

impl AgentSide {
    fn send(&self, message: &Value) {
        let frame = UpstreamFrame::Message(Bytes::from(message.to_string()));
        self.to_hub.send(Ok(frame)).unwrap();
    }

    fn hello(&self, sysid: u8) {
        self.send(&json!({
            "type": "hello", "schema_version": 1, "sysid": sysid, "device_id": "dx-TEST",
            "descriptors": [descriptor("vehicle.position")],
        }));
    }

    fn samples(&self, channel: &str, seqs: std::ops::RangeInclusive<u64>) {
        let samples: Vec<Value> = seqs.map(sample).collect();
        self.send(&json!({"type": "samples", "channel": channel, "samples": samples}));
    }

    /// The channels and rates of the next subscribe the hub sent.
    async fn asked(&mut self) -> Vec<(String, f64)> {
        let subscribe = self
            .subscribes
            .recv()
            .await
            .expect("the hub sent a subscribe");
        assert_eq!(subscribe["type"], "subscribe");
        subscribe["channels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| {
                (
                    entry["channel"].as_str().unwrap().to_owned(),
                    entry["max_hz"].as_f64().unwrap(),
                )
            })
            .collect()
    }
}

fn descriptor(name: &str) -> Value {
    json!({
        "schema_version": 1, "name": name,
        "schema": {"lat": {"unit": "deg", "reference": "WGS84", "type": "float"}},
        "clock_domain": "fc_boot", "nominal_rate_hz": 10.0,
    })
}

fn sample(seq: u64) -> Value {
    json!({
        "seq": seq,
        "t": {"t_ns": 1_000_000 * seq, "domain": "fc_boot", "method": "fc_telemetry", "sigma_ns": null},
        "fc_boot_ns": 1_000_000 * seq,
        "v": {"lat": 37.5},
    })
}

#[derive(Default)]
struct FakeUpstream {
    connects: Mutex<HashMap<u8, usize>>,
    /// Errors the next connects return, in order, before one succeeds.
    failures: Mutex<VecDeque<UpstreamError>>,
    opened: Mutex<Option<mpsc::UnboundedSender<AgentSide>>>,
}

impl FakeUpstream {
    fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<AgentSide>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let upstream = Self::default();
        *upstream.opened.lock().unwrap() = Some(tx);
        (Arc::new(upstream), rx)
    }

    fn connects(&self, sysid: u8) -> usize {
        self.connects
            .lock()
            .unwrap()
            .get(&sysid)
            .copied()
            .unwrap_or(0)
    }
}

impl CollectUpstream for FakeUpstream {
    fn connect(&self, sysid: Sysid) -> BoxFuture<'_, Result<UpstreamSocket, UpstreamError>> {
        *self
            .connects
            .lock()
            .unwrap()
            .entry(sysid.get())
            .or_default() += 1;
        let failure = self.failures.lock().unwrap().pop_front();
        let result = match failure {
            Some(error) => Err(error),
            None => {
                let (to_hub, frames) = mpsc::unbounded_channel();
                let (to_agent, subscribes) = mpsc::unbounded_channel();
                let side = AgentSide {
                    sysid: sysid.get(),
                    to_hub,
                    subscribes,
                };
                let opened = self.opened.lock().unwrap();
                opened.as_ref().unwrap().send(side).ok().unwrap();
                let frames = stream::unfold(frames, |mut frames| async move {
                    frames.recv().await.map(|frame| (frame, frames))
                });
                let sink = sink::unfold(to_agent, |to_agent, send: UpstreamSend| async move {
                    if let UpstreamSend::Subscribe(text) = send {
                        let _ = to_agent.send(serde_json::from_str(&text).unwrap());
                    }
                    Ok(to_agent)
                });
                Ok(UpstreamSocket {
                    frames: Box::pin(frames),
                    sink: Box::pin(sink),
                })
            }
        };
        Box::pin(async move { result })
    }
}

fn sysid(n: u8) -> Sysid {
    Sysid::new(n).unwrap()
}

fn subscription(entries: &[(&str, f64)]) -> ChannelSubscription {
    ChannelSubscription {
        channels: entries
            .iter()
            .map(|(channel, max_hz)| ChannelRate {
                channel: (*channel).to_owned(),
                max_hz: *max_hz,
            })
            .collect(),
    }
}

async fn next(subscriber: &ChannelSubscriber) -> ChannelStreamMessage {
    tokio::time::timeout(Duration::from_secs(60), subscriber.next())
        .await
        .expect("a message within a minute")
}

/// The seqs of the next samples message, skipping every other kind.
async fn next_samples(subscriber: &ChannelSubscriber) -> (String, Vec<u64>) {
    loop {
        if let ChannelStreamMessage::Samples { channel, samples } = next(subscriber).await {
            return (channel, samples.iter().map(|s| s.seq.get()).collect());
        }
    }
}

async fn next_upstream(subscriber: &ChannelSubscriber) -> UpstreamState {
    loop {
        if let ChannelStreamMessage::Upstream { upstream } = next(subscriber).await {
            return upstream;
        }
    }
}

async fn until_upstream(subscriber: &ChannelSubscriber, wanted: UpstreamState) {
    while next_upstream(subscriber).await != wanted {}
}

#[tokio::test(start_paused = true)]
async fn hub_one_upstream_per_vehicle() {
    let (upstream, mut opened) = FakeUpstream::new();
    let hub = CollectHub::new(upstream.clone(), TIMINGS);

    let fast = hub.join(sysid(1));
    let slow = hub.join(sysid(1));
    let other = hub.join(sysid(2));
    fast.subscribe(subscription(&[("vehicle.position", 10.0)]));
    slow.subscribe(subscription(&[
        ("vehicle.position", 2.0),
        ("battery.*", 1.0),
    ]));
    other.subscribe(subscription(&[("vehicle.position", 1.0)]));

    let mut first = opened.recv().await.unwrap();
    let mut second = opened.recv().await.unwrap();
    if first.sysid == 2 {
        std::mem::swap(&mut first, &mut second);
    }
    assert_eq!((first.sysid, second.sysid), (1, 2));
    first.hello(1);
    assert_eq!(
        first.asked().await,
        [
            ("battery.*".to_owned(), 1.0),
            ("vehicle.position".to_owned(), 10.0)
        ],
        "one subscribe asks for every screen's channels at the highest rate"
    );

    first.samples("vehicle.position", 1..=1);
    assert_eq!(
        next_samples(&fast).await,
        ("vehicle.position".to_owned(), vec![1])
    );
    assert_eq!(
        next_samples(&slow).await,
        ("vehicle.position".to_owned(), vec![1])
    );
    let start = Instant::now();
    first.samples("vehicle.position", 2..=2);
    tokio::time::sleep(Duration::from_millis(150)).await;
    first.samples("vehicle.position", 3..=3);
    assert_eq!(
        next_samples(&fast).await.1,
        [2],
        "10 Hz holds a sample until its 100 ms are up"
    );
    assert_eq!(next_samples(&fast).await.1, [3]);
    assert_eq!(
        next_samples(&slow).await.1,
        [3],
        "2 Hz holds only the newest, and sends it when the interval ends"
    );
    assert!(start.elapsed() >= Duration::from_millis(500));
    assert_eq!(upstream.connects(1), 1, "two screens share one stream");
    assert_eq!(upstream.connects(2), 1);

    drop(fast);
    drop(slow);
    tokio::time::sleep(TIMINGS.linger / 2).await;
    let back = hub.join(sysid(1));
    assert!(
        !first.to_hub.is_closed(),
        "a screen back within the linger keeps the stream"
    );
    drop(back);
    let left = Instant::now();
    first.to_hub.closed().await;
    assert!(
        left.elapsed() >= TIMINGS.linger,
        "the stream closes a linger after the last screen leaves"
    );
    assert!(!second.to_hub.is_closed(), "another vehicle's stream stays");

    let again = hub.join(sysid(1));
    let reopened = opened.recv().await.unwrap();
    assert_eq!(reopened.sysid, 1);
    assert_eq!(
        upstream.connects(1),
        2,
        "a new screen opens the stream again"
    );
    drop(again);
}

#[tokio::test(start_paused = true)]
async fn slow_screen_drops_its_oldest_and_counts_them_without_holding_up_others() {
    let (upstream, mut opened) = FakeUpstream::new();
    let hub = CollectHub::new(upstream, TIMINGS);
    let reader = hub.join(sysid(1));
    let stuck = hub.join(sysid(1));
    reader.subscribe(subscription(&[("events", 1.0)]));
    stuck.subscribe(subscription(&[("events", 1.0)]));
    let agent = opened.recv().await.unwrap();
    agent.hello(1);

    let batches = u64::try_from(OUTBOX_CAPACITY).unwrap() * 2;
    let read = tokio::spawn(async move {
        let mut seqs = Vec::new();
        while seqs.len() < usize::try_from(batches).unwrap() {
            seqs.extend(next_samples(&reader).await.1);
        }
        seqs
    });
    for seq in 1..=batches {
        agent.samples("events", seq..=seq);
        tokio::task::yield_now().await;
    }
    let seqs = read.await.unwrap();
    assert_eq!(
        seqs,
        (1..=batches).collect::<Vec<_>>(),
        "events are never thinned, and a reading screen gets every batch"
    );

    let ChannelStreamMessage::Dropped { total } = next(&stuck).await else {
        panic!("the screen that read nothing is told what it lost first");
    };
    assert!(total >= batches - u64::try_from(OUTBOX_CAPACITY).unwrap());
    let (_, first_kept) = next_samples(&stuck).await;
    let mut last = first_kept[0];
    assert!(last > 1, "the oldest batches went first");
    for _ in 1..OUTBOX_CAPACITY {
        let message = tokio::time::timeout(Duration::from_millis(10), stuck.next()).await;
        match message {
            Ok(ChannelStreamMessage::Samples { samples, .. }) => last = samples[0].seq.get(),
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert_eq!(last, batches, "the newest batch is kept");
}

#[tokio::test(start_paused = true)]
async fn upstream_reconnects_with_backoff_that_resets_after_hello() {
    let (upstream, mut opened) = FakeUpstream::new();
    upstream
        .failures
        .lock()
        .unwrap()
        .extend([UpstreamError::Unreachable, UpstreamError::Unreachable]);
    let hub = CollectHub::new(upstream.clone(), TIMINGS);
    let screen = hub.join(sysid(1));
    screen.subscribe(subscription(&[("vehicle.position", 5.0)]));

    let retrying = |error, retry_in_ms| UpstreamState::Retrying { error, retry_in_ms };
    assert_eq!(next_upstream(&screen).await, UpstreamState::Connecting);
    assert_eq!(
        next_upstream(&screen).await,
        retrying(UpstreamError::Unreachable, 100)
    );
    assert_eq!(next_upstream(&screen).await, UpstreamState::Connecting);
    assert_eq!(
        next_upstream(&screen).await,
        retrying(UpstreamError::Unreachable, 200),
        "the wait doubles"
    );
    let agent = opened.recv().await.unwrap();
    agent.hello(1);
    until_upstream(&screen, UpstreamState::Connected).await;

    drop(agent);
    assert_eq!(
        next_upstream(&screen).await,
        retrying(UpstreamError::Closed, 100),
        "a stream that said hello starts the backoff over"
    );
    let agent = opened.recv().await.unwrap();
    agent.hello(7);
    assert_eq!(next_upstream(&screen).await, UpstreamState::Connecting);
    assert_eq!(
        next_upstream(&screen).await,
        retrying(UpstreamError::WrongVehicle, 200),
        "an agent that flies as another sysid is refused"
    );
    assert_eq!(upstream.connects(1), 4);
}

#[tokio::test(start_paused = true)]
async fn a_refused_subscription_names_why_and_keeps_the_one_before() {
    let (upstream, mut opened) = FakeUpstream::new();
    let hub = CollectHub::new(upstream, TIMINGS);
    let screen = hub.join(sysid(1));
    let ChannelStreamMessage::Hello { sysid: 1, limits } = next(&screen).await else {
        panic!("hello first");
    };
    assert_eq!((limits.max_channels, limits.max_hz), (32, 20.0));

    screen.subscribe_text(r#"{"channels":[{"channel":"vehicle.position","max_hz":5}]}"#);
    let too_many: Vec<Value> = (0..33)
        .map(|n| json!({"channel": format!("c.n{n}"), "max_hz": 1}))
        .collect();
    let refusals = [
        ("not json".to_owned(), SubscribeRefusal::Malformed),
        (
            r#"{"channels":[],"extra":1}"#.to_owned(),
            SubscribeRefusal::Malformed,
        ),
        ("x".repeat(17 * 1024), SubscribeRefusal::Malformed),
        (
            json!({"channels": too_many}).to_string(),
            SubscribeRefusal::TooManyChannels,
        ),
        (
            r#"{"channels":[{"channel":"vehicle.position","max_hz":0}]}"#.to_owned(),
            SubscribeRefusal::RateOutOfRange,
        ),
        (
            r#"{"channels":[{"channel":"vehicle.position","max_hz":20.5}]}"#.to_owned(),
            SubscribeRefusal::RateOutOfRange,
        ),
        (
            r#"{"channels":[{"channel":"../etc","max_hz":1}]}"#.to_owned(),
            SubscribeRefusal::UnknownChannel,
        ),
        (
            r#"{"channels":[{"channel":"a","max_hz":1},{"channel":"a","max_hz":2}]}"#.to_owned(),
            SubscribeRefusal::RepeatedChannel,
        ),
    ];
    for (text, _) in &refusals {
        screen.subscribe_text(text);
    }

    let mut agent = opened.recv().await.unwrap();
    agent.hello(1);
    assert_eq!(
        agent.asked().await,
        [("vehicle.position".to_owned(), 5.0)],
        "refusals change nothing upstream"
    );
    let mut seen = Vec::new();
    while seen.len() < refusals.len() {
        match next(&screen).await {
            ChannelStreamMessage::SubscribeRefused { reason } => seen.push(reason),
            ChannelStreamMessage::Subscribed { channels } => {
                assert_eq!(
                    channels,
                    subscription(&[("vehicle.position", 5.0)]).channels
                );
            }
            _ => {}
        }
    }
    let expected: Vec<SubscribeRefusal> = refusals.iter().map(|(_, reason)| *reason).collect();
    assert_eq!(seen, expected);

    agent.samples("vehicle.position", 1..=1);
    assert_eq!(next_samples(&screen).await.1, [1]);
}
