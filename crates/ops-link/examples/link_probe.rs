//! Opens one TCP client link and prints what the link task reports.
//!
//!     cargo run -p ops-link --example link_probe -- 127.0.0.1 5760 20

use std::num::NonZeroU16;
use std::time::Duration;

use ops_api::{Host, LinkEndpoint, LinkId};
use ops_link::{EndpointConnector, LinkEvent, StreamRate, spawn_link};
use tokio::sync::mpsc;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args = std::env::args().skip(1);
    let host = Host::new(&args.next().unwrap_or_else(|| "127.0.0.1".into())).expect("host");
    let port: NonZeroU16 = args
        .next()
        .as_deref()
        .unwrap_or("5760")
        .parse()
        .expect("port");
    let seconds: u64 = args
        .next()
        .as_deref()
        .unwrap_or("20")
        .parse()
        .expect("seconds");

    let (events, mut rx) = mpsc::channel(1024);
    let endpoint = LinkEndpoint::TcpClient { host, port };
    let rate = StreamRate::new(10).expect("rate");
    let link = spawn_link(
        LinkId::new(1),
        EndpointConnector::new(endpoint),
        ops_link::LinkConfig {
            stream_rate: rate,
            signing: Default::default(),
            timestamps: Default::default(),
            accept_from: None,
        },
        events,
    );

    let mut frames = std::collections::BTreeMap::<String, usize>::new();
    let mut alive = false;
    let deadline = tokio::time::sleep(Duration::from_secs(seconds));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            () = &mut deadline => break,
            event = rx.recv() => match event {
                Some(LinkEvent::Frame(frame)) => {
                    let name = format!("{:?}", frame.message);
                    let name = name.split(['(', ' ', '{']).next().unwrap_or("?").to_owned();
                    *frames.entry(format!("{}:{} {name}", frame.header.system_id, frame.header.component_id)).or_default() += 1;
                }
                Some(LinkEvent::Phase { phase, .. }) => {
                    let now_alive = matches!(phase, ops_api::LinkPhase::Alive { .. });
                    if !(alive && now_alive) {
                        println!("phase {phase:?}");
                    }
                    alive = now_alive;
                }
                Some(other) => println!("{other:?}"),
                None => break,
            },
        }
    }
    link.close().await;
    for (key, count) in frames {
        println!("{count:6} {key}");
    }
}
