//! Spec A-15, issue #130. During an identity conflict the manager names each link only one of the
//! two boards was heard on, so telemetry confirmation can tell whose reports a link carries.
//! Outside a conflict it names none. Time is tokio's paused clock.

mod support;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ops_api::{BoardId, IdentityState, LinkControl, LinkId, LinkRole};
use ops_link::{HEARTBEAT_TIMEOUT, LinkManager};
use simi_mavlink::mavlink::dialects::ardupilotmega::MavMessage;
use support::fleet::*;
use support::*;

const SYSID: u8 = 11;
const A: BoardId = BoardId::Uid(1);
const B: BoardId = BoardId::Uid(2);

/// A manager with `count` primary links, each to its own fake, every fake hearing sysid 11.
async fn links(count: u8) -> (LinkManager, Vec<LinkId>, Vec<FakeLink>) {
    let net = FakeNet::default();
    let manager = net.manager();
    let mut ids = Vec::new();
    let mut fakes = Vec::new();
    for host in 1..=count {
        let at = endpoint(&format!("10.0.0.{host}"), 14550);
        ids.push(
            manager
                .add_link(spec(at.clone(), LinkRole::Primary))
                .await
                .unwrap(),
        );
        fakes.push(net.link(&at));
    }
    settle_all().await;
    for fake in &fakes {
        fake.deliver(autopilot_heartbeat(SYSID));
    }
    settle_all().await;
    (manager, ids, fakes)
}

fn board_uid(board: BoardId) -> u64 {
    match board {
        BoardId::Uid(uid) => uid,
        BoardId::Uid2(_) => unreachable!("these tests name boards by uid"),
    }
}

/// `fake` carries an AUTOPILOT_VERSION naming `board` as sysid 11.
fn answers(fake: &FakeLink, board: BoardId) {
    fake.deliver(autopilot_version(SYSID, board_uid(board)));
}

fn sole_boards(manager: &LinkManager) -> BTreeMap<LinkId, BoardId> {
    vehicle(manager, sysid(SYSID))
        .expect("the manager lists sysid 11")
        .sole_boards
}

/// Moves the clock `span` in whole seconds, every fake in `beating` hearing sysid 11 each second.
async fn beat_for(span: Duration, beating: &[&FakeLink]) {
    let from = now();
    for second in 1..=span.as_secs() {
        run_until(from + Duration::from_secs(second)).await;
        for fake in beating {
            fake.deliver(autopilot_heartbeat(SYSID));
        }
        settle_all().await;
    }
}

#[tokio::test(start_paused = true)]
async fn sole_boards_are_empty_outside_a_conflict() {
    let (manager, ids, fakes) = links(2).await;
    let (l1, l2) = (ids[0], ids[1]);
    answers(&fakes[0], A);
    settle_all().await;
    assert_eq!(identity(&manager, sysid(SYSID)), Some(IdentityState::Ok));
    assert_eq!(sole_boards(&manager), BTreeMap::new(), "open: one board");

    answers(&fakes[1], B);
    settle_all().await;
    assert!(matches!(
        identity(&manager, sysid(SYSID)),
        Some(IdentityState::Conflict { .. })
    ));
    assert_eq!(
        sole_boards(&manager),
        BTreeMap::from([(l1, A), (l2, B)]),
        "a conflict names the links each board alone was heard on"
    );

    beat_for(HEARTBEAT_TIMEOUT + Duration::from_secs(1), &[&fakes[0]]).await;
    assert!(
        matches!(
            identity(&manager, sysid(SYSID)),
            Some(IdentityState::Restricted { kept, .. }) if kept == A
        ),
        "board b went silent, so board a is kept"
    );
    assert_eq!(sole_boards(&manager), BTreeMap::new(), "kept: no conflict");
}

#[tokio::test(start_paused = true)]
async fn sole_boards_name_each_link_only_one_board_was_heard_on() {
    let (manager, ids, fakes) = links(3).await;
    let (l1, l2, l3) = (ids[0], ids[1], ids[2]);
    answers(&fakes[0], A);
    answers(&fakes[2], A);
    answers(&fakes[1], B);
    settle_all().await;
    assert_eq!(
        sole_boards(&manager),
        BTreeMap::from([(l1, A), (l2, B), (l3, A)])
    );

    answers(&fakes[0], B);
    settle_all().await;
    assert_eq!(
        sole_boards(&manager),
        BTreeMap::from([(l2, B), (l3, A)]),
        "both boards answered on L1"
    );

    beat_for(
        HEARTBEAT_TIMEOUT + Duration::from_secs(1),
        &[&fakes[0], &fakes[1]],
    )
    .await;
    assert!(
        matches!(
            identity(&manager, sysid(SYSID)),
            Some(IdentityState::Conflict { .. })
        ),
        "board a is still heard on L1"
    );
    assert_eq!(
        sole_boards(&manager),
        BTreeMap::from([(l2, B)]),
        "L3 stopped hearing the sysid"
    );
}

/// A frame the manager forwarded: its link, whether it is a HEARTBEAT, and the sole boards
/// published when it was received.
type Forwarded = (LinkId, bool, BTreeMap<LinkId, BoardId>);

#[tokio::test(start_paused = true)]
async fn an_attribution_change_is_published_before_the_next_frame() {
    let (manager, ids, fakes) = links(2).await;
    let (l1, l2) = (ids[0], ids[1]);
    answers(&fakes[0], A);
    answers(&fakes[1], B);
    settle_all().await;
    assert_eq!(sole_boards(&manager), BTreeMap::from([(l1, A), (l2, B)]));

    let seen: Arc<Mutex<Vec<Forwarded>>> = Arc::default();
    let mut frames = manager.subscribe_frames();
    let views = manager.vehicle_links();
    let recorder = tokio::spawn({
        let seen = Arc::clone(&seen);
        async move {
            while let Ok(frame) = frames.recv().await {
                let sole = views
                    .borrow()
                    .get(&sysid(SYSID))
                    .map(|vehicle| vehicle.sole_boards.clone())
                    .unwrap_or_default();
                let heartbeat = matches!(frame.message, MavMessage::HEARTBEAT(_));
                seen.lock().unwrap().push((frame.link, heartbeat, sole));
            }
        }
    });
    answers(&fakes[0], B);
    fakes[0].deliver(autopilot_heartbeat(SYSID));
    settle_all().await;
    recorder.abort();

    let seen = seen.lock().unwrap();
    let (_, _, sole) = seen
        .iter()
        .find(|(link, heartbeat, _)| *link == l1 && *heartbeat)
        .expect("the HEARTBEAT after the AUTOPILOT_VERSION was forwarded");
    assert_eq!(
        *sole,
        BTreeMap::from([(l2, B)]),
        "the frame after the change is forwarded with the new attribution already published"
    );
}
