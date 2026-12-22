use std::sync::Mutex;

use fleet_deploy::ai_status::AiStatus;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::*;

const VECTORS: &str = include_str!("../../../../crates/simi-wire/vectors/vectors-ai.json");

fn vector() -> Value {
    serde_json::from_str::<Value>(VECTORS).unwrap()["detection_message"].clone()
}

fn message(sysid: u8, frame_seq: u64) -> Bytes {
    let mut message = vector();
    message["sysid"] = json!(sysid);
    message["frame"]["frame_seq"] = json!(frame_seq);
    Bytes::from(serde_json::to_vec(&message).unwrap())
}

/// The agent side: each connect hands out a feed the test writes into.
#[derive(Default)]
struct FakeAgent {
    feeds: Mutex<Vec<mpsc::UnboundedSender<Result<Bytes, UpstreamError>>>>,
    refuse: Mutex<Option<UpstreamError>>,
}

impl FakeAgent {
    fn connects(&self) -> usize {
        self.feeds.lock().unwrap().len()
    }

    fn send(&self, bytes: Bytes) {
        let feeds = self.feeds.lock().unwrap();
        feeds.last().unwrap().send(Ok(bytes)).unwrap();
    }

    fn open(&self) -> bool {
        self.feeds
            .lock()
            .unwrap()
            .last()
            .is_some_and(|feed| !feed.is_closed())
    }
}

impl DetectionUpstream for FakeAgent {
    fn connect(&self, _: Sysid) -> BoxFuture<'_, Result<DetectionFeed, UpstreamError>> {
        if let Some(error) = *self.refuse.lock().unwrap() {
            return Box::pin(async move { Err(error) });
        }
        let (tx, rx) = mpsc::unbounded_channel();
        self.feeds.lock().unwrap().push(tx);
        let feed = stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        })
        .boxed();
        Box::pin(async move { Ok(feed) })
    }
}

#[derive(Default)]
struct FakeChips(Mutex<Option<AiChip>>);

impl AiChips for FakeChips {
    fn chip(&self, _: Sysid) -> BoxFuture<'_, Option<AiChip>> {
        let chip = self.0.lock().unwrap().clone();
        Box::pin(async move { chip })
    }
}

fn chip(enabled: bool) -> AiChip {
    AiChip {
        status: if enabled {
            AiStatus::Normal
        } else {
            AiStatus::AiOff
        },
        enabled,
        model_id: Some("people".to_owned()),
        version: None,
    }
}

fn hub(agent: &Arc<FakeAgent>, chips: &Arc<FakeChips>) -> Detections {
    Detections::new(
        agent.clone(),
        chips.clone(),
        HubTimings {
            linger: Duration::from_millis(50),
            backoff_min: Duration::from_millis(10),
            backoff_max: Duration::from_millis(40),
        },
    )
}

async fn until(probe: impl Fn() -> bool) {
    for _ in 0..2000 {
        if probe() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("never happened");
}

/// The next message that is not a status message.
async fn next_detections(watcher: &DetectionWatcher) -> DetectionMessage {
    loop {
        if let DetectionStreamMessage::Detections { message } = watcher.next().await {
            return message;
        }
    }
}

#[tokio::test]
async fn screens_of_one_vehicle_share_one_agent_stream() {
    let agent = Arc::new(FakeAgent::default());
    let chips = Arc::new(FakeChips::default());
    let hub = hub(&agent, &chips);
    let first = hub.join(Sysid::new(200).unwrap());
    let second = hub.join(Sysid::new(200).unwrap());
    assert_eq!(
        first.next().await,
        DetectionStreamMessage::Hello { sysid: 200 }
    );
    until(|| agent.open()).await;

    agent.send(message(200, 1));
    assert_eq!(next_detections(&first).await.frame.frame_seq, 1);
    assert_eq!(next_detections(&second).await.frame.frame_seq, 1);
    assert_eq!(agent.connects(), 1, "one agent stream per vehicle");
}

#[tokio::test]
async fn a_slow_screen_gets_only_the_newest_detections_of_its_own_vehicle() {
    let agent = Arc::new(FakeAgent::default());
    let chips = Arc::new(FakeChips::default());
    let hub = hub(&agent, &chips);
    let watcher = hub.join(Sysid::new(200).unwrap());
    until(|| agent.open()).await;

    agent.send(message(200, 1));
    agent.send(message(7, 2));
    agent.send(Bytes::from_static(b"not json"));
    agent.send(message(200, 3));
    agent.send(message(7, 4));
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert_eq!(next_detections(&watcher).await.frame.frame_seq, 3);
    agent.send(message(200, 5));
    assert_eq!(next_detections(&watcher).await.frame.frame_seq, 5);
}

#[tokio::test]
async fn the_ai_chip_follows_the_fleet_status() {
    let agent = Arc::new(FakeAgent::default());
    let chips = Arc::new(FakeChips(Mutex::new(Some(chip(true)))));
    let hub = hub(&agent, &chips);
    let watcher = hub.join(Sysid::new(200).unwrap());
    let mut seen = Vec::new();
    while seen.len() < 2 {
        if let DetectionStreamMessage::Ai { ai } = watcher.next().await {
            seen.push(ai);
        }
    }
    assert_eq!(seen, vec![None, Some(chip(true))]);

    *chips.0.lock().unwrap() = Some(chip(false));
    loop {
        if let DetectionStreamMessage::Ai { ai } = watcher.next().await {
            assert_eq!(ai, Some(chip(false)));
            break;
        }
    }
}

#[tokio::test]
async fn the_agent_stream_closes_a_linger_after_the_last_screen_leaves() {
    let agent = Arc::new(FakeAgent::default());
    let chips = Arc::new(FakeChips::default());
    let hub = hub(&agent, &chips);
    let watcher = hub.join(Sysid::new(200).unwrap());
    until(|| agent.open()).await;
    drop(watcher);
    until(|| !agent.open()).await;

    let again = hub.join(Sysid::new(200).unwrap());
    until(|| agent.open()).await;
    assert_eq!(agent.connects(), 2);
    drop(again);
}

#[tokio::test]
async fn an_unreachable_agent_is_retried_and_said() {
    let agent = Arc::new(FakeAgent::default());
    *agent.refuse.lock().unwrap() = Some(UpstreamError::DeviceNotPaired);
    let chips = Arc::new(FakeChips::default());
    let hub = hub(&agent, &chips);
    let watcher = hub.join(Sysid::new(200).unwrap());
    loop {
        if let DetectionStreamMessage::Upstream {
            upstream: UpstreamState::Retrying { error, .. },
        } = watcher.next().await
        {
            assert_eq!(error, UpstreamError::DeviceNotPaired);
            break;
        }
    }
    *agent.refuse.lock().unwrap() = None;
    loop {
        if watcher.next().await
            == (DetectionStreamMessage::Upstream {
                upstream: UpstreamState::Connected,
            })
        {
            break;
        }
    }
}

#[test]
fn the_openapi_shape_reads_every_detection_message() {
    let message = DetectionMessage::parse(&serde_json::to_vec(&vector()).unwrap()).unwrap();
    let frame = DetectionStreamMessage::Detections { message };
    let sent = serde_json::to_value(&frame).unwrap();
    assert_eq!(sent["type"], json!("detections"));
    serde_json::from_value::<DetectionMessageSchema>(sent["message"].clone())
        .expect("the schema names every field the stream sends, and only those");
}
