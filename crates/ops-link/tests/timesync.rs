//! TIMESYNC clock anchors (design G6-18, rows T1, T2 and the manager half of T4). Time is tokio's
//! paused clock, so a round trip is exactly the time the test holds the reply.

mod support;

use std::time::{Duration, Instant};

use ops_api::{AnchorFeed, ClockAnchor, IdentityState, LinkControl, LinkId, LinkRole};
use ops_link::{LINK_TASK_COMPONENT_ID, LinkManager};
use simi_mavlink::mavlink::MavHeader;
use simi_mavlink::mavlink::dialects::ardupilotmega::{MavMessage, TIMESYNC_DATA};
use support::fleet::*;
use support::*;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::TryRecvError;

const MS: u64 = 1_000_000;
/// The FC boot time an autopilot answers with.
const TC1: i64 = 123_456_789_000;

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

/// TIMESYNC frames the GCS sent on `fake` after `mark`.
fn timesyncs(fake: &FakeLink, mark: usize) -> Vec<(Instant, MavHeader, TIMESYNC_DATA)> {
    fake.sent()
        .into_iter()
        .skip(mark)
        .filter_map(|(at, header, message)| match message {
            MavMessage::TIMESYNC(sync) => Some((at, header, sync)),
            _ => None,
        })
        .collect()
}

/// The newest TIMESYNC request on `fake` after `mark` that targets `vehicle`.
fn request_to(fake: &FakeLink, mark: usize, vehicle: u8) -> Option<(Instant, TIMESYNC_DATA)> {
    timesyncs(fake, mark)
        .into_iter()
        .rev()
        .find(|(_, _, sync)| sync.tc1 == 0 && sync.target_system == vehicle)
        .map(|(at, _, sync)| (at, sync))
}

fn timesync(sysid: u8, component: u8, tc1: i64, ts1: i64, target_system: u8) -> Vec<u8> {
    from(
        sysid,
        component,
        &MavMessage::TIMESYNC(TIMESYNC_DATA {
            tc1,
            ts1,
            target_system,
            target_component: 0,
        }),
    )
}

/// An autopilot's answer to a request with `ts1`.
fn reply(sysid: u8, ts1: i64) -> Vec<u8> {
    timesync(sysid, 1, TC1, ts1, 255)
}

/// Everything the feed holds now.
fn drain(feed: &mut broadcast::Receiver<AnchorFeed>) -> Vec<AnchorFeed> {
    let mut items = Vec::new();
    loop {
        match feed.try_recv() {
            Ok(item) => items.push(item),
            Err(TryRecvError::Empty) => return items,
            Err(error) => panic!("the anchor feed: {error:?}"),
        }
    }
}

fn anchors(items: &[AnchorFeed]) -> Vec<ClockAnchor> {
    items
        .iter()
        .filter_map(|item| match item {
            AnchorFeed::Anchor(anchor) => Some(*anchor),
            AnchorFeed::Reset(_) => None,
        })
        .collect()
}

/// Runs `count` one-second steps, each delivering an autopilot HEARTBEAT of `vehicle` on every
/// link in `fakes`.
async fn beat(fakes: &[&FakeLink], vehicle: u8, count: u64) {
    let start = now();
    for s in 1..=count {
        run_until(start + Duration::from_secs(s)).await;
        for fake in fakes {
            fake.deliver(autopilot_heartbeat(vehicle));
        }
        settle_all().await;
    }
}

/// A manager with one primary link on which `vehicle` is heard.
async fn one_vehicle(vehicle: u8) -> (FakeNet, LinkManager, FakeLink, LinkId) {
    let net = FakeNet::default();
    let manager = net.manager();
    let at = endpoint("10.0.0.1", 14550);
    let id = manager
        .add_link(spec(at.clone(), LinkRole::Primary))
        .await
        .unwrap();
    settle_all().await;
    let fake = net.link(&at);
    fake.deliver(autopilot_heartbeat(vehicle));
    settle_all().await;
    assert!(route_link(&manager, sysid(vehicle)).is_some());
    (net, manager, fake, id)
}

#[tokio::test(start_paused = true)]
async fn timesync_reply_becomes_anchor() {
    let (_net, manager, fake, link) = one_vehicle(3).await;
    let mut feed = manager.clock_anchors();
    let mark = fake.sent().len();
    beat(&[&fake], 3, 5).await;

    let sent = timesyncs(&fake, mark);
    let (sent_at, header, request) = sent
        .last()
        .cloned()
        .expect("a TIMESYNC request in the first 5 s");
    assert_eq!(header.component_id, LINK_TASK_COMPONENT_ID);
    assert_eq!(request.tc1, 0, "a request");
    assert!(request.ts1 > 0, "ts1 is the wall send time");
    assert_eq!(request.target_system, 3, "targeted, never broadcast");
    assert_eq!(request.target_component, 1, "the route's autopilot");
    assert!(
        sent.iter().all(|(_, _, sync)| sync.target_system == 3),
        "every request names the one heard sysid"
    );

    run_until(sent_at + ms(60)).await;
    fake.deliver(reply(3, request.ts1));
    settle_all().await;
    let items = drain(&mut feed);
    let got = anchors(&items);
    assert_eq!(got.len(), 1, "one anchor: {items:?}");
    let anchor = got[0];
    assert_eq!(
        (
            anchor.sysid,
            anchor.link,
            anchor.fc_boot_ns,
            anchor.utc_ns,
            anchor.sigma_ns
        ),
        (
            sysid(3),
            link,
            TC1 as u64,
            request.ts1 + 30 * MS as i64,
            30 * MS
        ),
        "fc_boot = tc1, utc = send wall + rtt/2, sigma = rtt/2 on the monotonic clock"
    );
    assert_eq!(anchor.received.mono, sent_at + ms(60));

    fake.deliver(reply(3, request.ts1));
    settle_all().await;
    assert!(
        anchors(&drain(&mut feed)).is_empty(),
        "a second reply to the same request makes no second anchor"
    );
}

#[tokio::test(start_paused = true)]
async fn foreign_timesync_is_ignored() {
    let (_net, manager, fake, _link) = one_vehicle(3).await;
    let mut feed = manager.clock_anchors();
    let mark = fake.sent().len();

    beat(&[&fake], 3, 5).await;
    let (_, first) = request_to(&fake, mark, 3).expect("a first request");
    // Each wrong in one way, answered at once.
    for frame in [
        timesync(3, 1, TC1, first.ts1 + 1, 255),
        timesync(3, 191, TC1, first.ts1, 255),
        timesync(3, 1, 0, first.ts1, 255),
        timesync(3, 1, TC1, first.ts1, 7),
    ] {
        fake.deliver(frame);
    }
    settle_all().await;

    let after_first = fake.sent().len();
    beat(&[&fake], 3, 5).await;
    let (second_at, second) = request_to(&fake, after_first, 3).expect("a second request");
    run_until(second_at + ms(1_500)).await;
    fake.deliver(reply(3, second.ts1));
    settle_all().await;

    assert!(
        anchors(&drain(&mut feed)).is_empty(),
        "unknown ts1, a companion, an FC's own request, a reply to another system, rtt over 1 s"
    );
    assert!(
        timesyncs(&fake, mark)
            .iter()
            .all(|(_, _, sync)| sync.tc1 == 0),
        "the GCS never answers an FC's TIMESYNC request"
    );

    let after_second = fake.sent().len();
    beat(&[&fake], 3, 5).await;
    let (third_at, third) = request_to(&fake, after_second, 3).expect("a third request");
    run_until(third_at + ms(10)).await;
    fake.deliver(timesync(3, 1, TC1, third.ts1, 0));
    settle_all().await;
    let got = anchors(&drain(&mut feed));
    assert_eq!(got.len(), 1, "a good reply, target 0, still anchors");
    assert_eq!(got[0].utc_ns, third.ts1 + 5 * MS as i64);
}

struct TwoLinks {
    manager: LinkManager,
    primary: FakeLink,
    second: FakeLink,
    primary_id: LinkId,
    secondary_id: LinkId,
}

async fn two_links() -> TwoLinks {
    let net = FakeNet::default();
    let manager = net.manager();
    let (a, b) = (endpoint("10.0.0.1", 14550), endpoint("10.0.0.2", 14550));
    let primary_id = manager
        .add_link(spec(a.clone(), LinkRole::Primary))
        .await
        .unwrap();
    let secondary_id = manager
        .add_link(spec(b.clone(), LinkRole::Secondary))
        .await
        .unwrap();
    settle_all().await;
    let (primary, second) = (net.link(&a), net.link(&b));
    primary.deliver(autopilot_heartbeat(11));
    second.deliver(autopilot_heartbeat(11));
    settle_all().await;
    TwoLinks {
        manager,
        primary,
        second,
        primary_id,
        secondary_id,
    }
}

fn resets(items: &[AnchorFeed]) -> usize {
    items
        .iter()
        .filter(|item| matches!(item, AnchorFeed::Reset(sysid) if sysid.get() == 11))
        .count()
}

#[tokio::test(start_paused = true)]
async fn timesync_respects_identity() {
    let fleet = two_links().await;
    let mut feed = fleet.manager.clock_anchors();
    let links = [&fleet.primary, &fleet.second];

    // Heard but not yet identified: requests go out on both links.
    beat(&links, 11, 5).await;
    let pending: Vec<TIMESYNC_DATA> = links
        .iter()
        .map(|fake| {
            request_to(fake, 0, 11)
                .expect("a request before the conflict")
                .1
        })
        .collect();

    // (1) A second board answers: conflict.
    fleet.primary.deliver(autopilot_version(11, 2));
    fleet.second.deliver(autopilot_version(11, 1));
    settle_all().await;
    assert!(matches!(
        identity(&fleet.manager, sysid(11)),
        Some(IdentityState::Conflict { .. })
    ));
    let items = drain(&mut feed);
    assert!(
        resets(&items) >= 1,
        "the gate change resets the sysid: {items:?}"
    );
    for (fake, request) in links.iter().zip(&pending) {
        fake.deliver(reply(11, request.ts1));
    }
    settle_all().await;
    let marks: Vec<usize> = links.iter().map(|fake| fake.sent().len()).collect();

    // (2) Board 1 answers the probes on the secondary link and board 2 only beats: board 2 is
    // dropped and board 1 kept, routable only on the secondary link. The first 9 s are still
    // the conflict.
    let start = now();
    for s in 1..=35u64 {
        run_until(start + Duration::from_secs(s)).await;
        fleet.primary.deliver(autopilot_heartbeat(11));
        fleet.second.deliver(autopilot_heartbeat(11));
        if s % 10 == 0 {
            fleet.second.deliver(autopilot_version(11, 1));
        }
        settle_all().await;
        if s == 9 {
            assert!(
                matches!(
                    identity(&fleet.manager, sysid(11)),
                    Some(IdentityState::Conflict { .. })
                ),
                "still the conflict"
            );
            assert!(
                anchors(&drain(&mut feed)).is_empty(),
                "replies from either board of a conflicted sysid make no anchor"
            );
            for (fake, mark) in links.iter().zip(&marks) {
                assert!(
                    request_to(fake, *mark, 11).is_none(),
                    "no TIMESYNC targets a conflicted sysid"
                );
            }
        }
    }
    assert_eq!(
        identity(&fleet.manager, sysid(11)),
        Some(IdentityState::Restricted {
            kept: ops_api::BoardId::Uid(1),
            routable: vec![fleet.secondary_id],
        })
    );
    let items = drain(&mut feed);
    assert!(
        resets(&items) >= 1,
        "the change to restricted resets the sysid: {items:?}"
    );
    assert!(anchors(&items).is_empty(), "{items:?}");

    let marks: Vec<usize> = links.iter().map(|fake| fake.sent().len()).collect();
    beat(&links, 11, 5).await;
    let (kept_at, kept) =
        request_to(&fleet.second, marks[1], 11).expect("a request on the routable link");
    let dropped_ts1 =
        request_to(&fleet.primary, marks[0], 11).map_or(kept.ts1, |(_, request)| request.ts1);
    run_until(kept_at + ms(20)).await;
    fleet.primary.deliver(reply(11, dropped_ts1));
    settle_all().await;
    assert!(
        anchors(&drain(&mut feed)).is_empty(),
        "a reply on the link the gate does not allow makes no anchor"
    );
    fleet.second.deliver(reply(11, kept.ts1));
    settle_all().await;
    let got = anchors(&drain(&mut feed));
    assert_eq!(got.len(), 1, "a reply on the routable link anchors");
    assert_eq!(got[0].link, fleet.secondary_id);
    assert_eq!(got[0].sysid, sysid(11));
    let _ = fleet.primary_id;
}
