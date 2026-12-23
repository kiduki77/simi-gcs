//! A-5 (land_here) and A-22 (pad order) through the real `Commander`, a fleet fed with frames,
//! and a link manager that records what was sent.

use std::time::Duration;

use ops_api::{FieldGroup, IdentityState, PadHold, PadOrderId, RejectReason, SendError};
use ops_vehicle::{Command, CommandSource, Commander, IssueError, Lat, Layer, Lon};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    GLOBAL_POSITION_INT_DATA, MISSION_CURRENT_DATA, MavCmd, MavMessage,
};

use super::support;

use support::*;

const HOME_LAT_E7: i32 = 375_000_000;
/// About 55.7 m north of home.
const TARGET_LAT_E7: i32 = HOME_LAT_E7 + 5_000;
const BRAKE: u32 = 17;
const AUTO: u32 = 3;
const RTL: u32 = 6;

/// A position report at `lat_e7`, `alt_m` above home, at `ground_cms` ground speed.
fn report(lat_e7: i32, alt_m: f64, ground_cms: i16) -> MavMessage {
    MavMessage::GLOBAL_POSITION_INT(GLOBAL_POSITION_INT_DATA {
        lat: lat_e7,
        lon: 1_270_000_000,
        relative_alt: (alt_m * 1000.0) as i32,
        vx: ground_cms,
        hdg: 9_000,
        ..GLOBAL_POSITION_INT_DATA::DEFAULT
    })
}

fn flying(rig: &Rig, id: u8) -> Pulse {
    rig.identity(id, IdentityState::Ok);
    let pulse = rig.pulse(L1, id, GUIDED);
    rig.send(L1, id, home(HOME_LAT_E7));
    rig.send(L1, id, report(HOME_LAT_E7, 20.0, 0));
    pulse
}

fn land_here() -> Command {
    Command::LandHere {
        lat: Lat::new(f64::from(TARGET_LAT_E7) / 1e7).unwrap(),
        lon: Lon::new(127.0).unwrap(),
    }
}

fn lands(link: &FakeControl) -> usize {
    link.messages()
        .iter()
        .filter(
            |m| matches!(m, MavMessage::COMMAND_LONG(c) if c.command == MavCmd::MAV_CMD_NAV_LAND),
        )
        .count()
}

fn waiting(rig: &Rig, id: u8) -> bool {
    rig.vehicle(id).pending.land_here.is_some()
}

async fn operator(commander: &Commander, id: u8, command: Command) -> Result<(), IssueError> {
    commander
        .issue(sysid(id), command, CommandSource::Operator)
        .await
        .map(drop)
}

#[tokio::test(start_paused = true)]
async fn a05_land_here_rejects_stale_position() {
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    rig.identity(1, IdentityState::Ok);
    let _pulse = rig.pulse(L1, 1, GUIDED);
    settle().await;
    assert_eq!(
        operator(&commander, 1, land_here()).await,
        Err(IssueError::Rejected(RejectReason::Unknown(
            FieldGroup::Position
        ))),
        "never seen"
    );

    rig.send(L1, 1, report(HOME_LAT_E7, 20.0, 0));
    settle().await;
    advance(Duration::from_secs(3)).await;
    assert_eq!(
        operator(&commander, 1, land_here()).await,
        Err(IssueError::Rejected(RejectReason::Stale(
            FieldGroup::Position
        ))),
        "exactly 3 s old is stale"
    );
    assert!(link.sent().is_empty(), "nothing went out");
    assert!(!waiting(&rig, 1));
}

#[tokio::test(start_paused = true)]
async fn a05_land_here_arrival_3m_deadline() {
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    let _pulse = flying(&rig, 1);
    settle().await;

    operator(&commander, 1, land_here()).await.unwrap();
    let [MavMessage::COMMAND_INT(goto)] = &link.messages()[..] else {
        panic!("one reposition, got {:?}", link.messages());
    };
    assert_eq!(goto.command, MavCmd::MAV_CMD_DO_REPOSITION);
    assert_eq!(goto.x, TARGET_LAT_E7);
    assert_eq!(goto.z, 20.0, "the transit keeps the altitude flown now");
    settle().await;
    let wait = rig
        .vehicle(1)
        .pending
        .land_here
        .expect("waiting for arrival");
    let allowance = wait.deadline.mono - rig.vehicle(1).updated.mono;
    assert!(
        (allowance.as_secs_f64() - (60.0 + 55.66 / 2.0)).abs() < 0.5,
        "60 s plus the distance at 2 m/s: {allowance:?}"
    );

    // 3.4 m short is outside the radius; inside it, still passing through at 1.5 m/s.
    rig.send(L1, 1, report(TARGET_LAT_E7 - 305, 20.0, 0));
    settle().await;
    rig.send(L1, 1, report(TARGET_LAT_E7 - 200, 20.0, 150));
    settle().await;
    assert_eq!(lands(&link), 0);
    assert!(waiting(&rig, 1));

    rig.send(L1, 1, report(TARGET_LAT_E7 - 200, 20.0, 80));
    settle().await;
    assert_eq!(lands(&link), 1, "2.2 m away at 0.8 m/s has arrived");
    assert!(!waiting(&rig, 1));

    // A second wait never arrives and gives up at its deadline without landing.
    rig.send(L1, 1, report(HOME_LAT_E7, 20.0, 0));
    settle().await;
    operator(&commander, 1, land_here()).await.unwrap();
    settle().await;
    run_for(Duration::from_secs(87)).await;
    assert!(waiting(&rig, 1), "the deadline is not yet reached");
    run_for(Duration::from_secs(2)).await;
    assert!(!waiting(&rig, 1), "gave up");
    rig.send(L1, 1, report(TARGET_LAT_E7, 20.0, 0));
    settle().await;
    assert_eq!(lands(&link), 1, "no landing after the deadline");
}

#[tokio::test(start_paused = true)]
async fn a05_land_here_cancelled_by_next_command() {
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    let _pulse = flying(&rig, 1);
    settle().await;

    operator(&commander, 1, land_here()).await.unwrap();
    settle().await;
    assert!(waiting(&rig, 1));
    assert_eq!(
        operator(&commander, 1, Command::Disarm).await,
        Err(IssueError::Rejected(RejectReason::Airborne)),
    );
    settle().await;
    assert!(!waiting(&rig, 1), "a refused command cancels too");
    rig.send(L1, 1, report(TARGET_LAT_E7, 20.0, 0));
    settle().await;
    assert_eq!(lands(&link), 0);

    // A vehicle that refuses the move leaves nothing waiting.
    link.answer(Some(Err(SendError::NoAck)));
    rig.send(L1, 1, report(HOME_LAT_E7, 20.0, 0));
    settle().await;
    assert!(operator(&commander, 1, land_here()).await.is_err());
    settle().await;
    assert!(!waiting(&rig, 1));

    // The HTTP layer cancels even for a body that does not parse.
    operator(&commander, 1, land_here()).await.unwrap();
    settle().await;
    commander.interrupt(sysid(1)).await;
    settle().await;
    assert!(!waiting(&rig, 1));
}

/// The move is accepted only after the vehicle's ACK, and any input in the meantime is the
/// operator's later intent: no wait may start after it.
#[tokio::test(start_paused = true)]
async fn a05_land_here_input_during_the_ack_cancels() {
    for input in ["pause", "refused disarm", "unparsed request"] {
        let rig = Rig::new();
        let link = FakeControl::default();
        let commander = commander(&rig, &link, None);
        let _pulse = flying(&rig, 1);
        settle().await;

        link.delay(Duration::from_secs(2));
        let issuing = commander.clone();
        let move_sent = tokio::spawn(async move { operator(&issuing, 1, land_here()).await });
        until_sent(&link, 1).await;
        advance(Duration::from_millis(500)).await;
        link.delay(Duration::ZERO);
        match input {
            "pause" => operator(&commander, 1, Command::Pause).await.unwrap(),
            "refused disarm" => assert_eq!(
                operator(&commander, 1, Command::Disarm).await,
                Err(IssueError::Rejected(RejectReason::Airborne)),
            ),
            _ => commander.interrupt(sysid(1)).await,
        }
        run_for(Duration::from_secs(2)).await;
        move_sent.await.unwrap().unwrap();
        settle().await;
        assert!(!waiting(&rig, 1), "{input}: no wait after the ACK");

        rig.send(L1, 1, report(TARGET_LAT_E7, 20.0, 0));
        settle().await;
        assert_eq!(lands(&link), 0, "{input}: landed against the later input");
    }
}

/// An arrival seen in the same wake as the deadline is past the deadline.
#[tokio::test(start_paused = true)]
async fn a05_land_here_no_landing_past_the_deadline() {
    // The old wake picked arrival or deadline at random; five runs catch that 31 times in 32.
    for _ in 0..5 {
        let rig = Rig::new();
        let link = FakeControl::default();
        let commander = commander(&rig, &link, None);
        let _pulse = flying(&rig, 1);
        settle().await;
        operator(&commander, 1, land_here()).await.unwrap();
        settle().await;
        let wait = rig.vehicle(1).pending.land_here.expect("waiting");
        let left = wait.deadline.mono - tokio::time::Instant::now().into_std();
        run_for(left - Duration::from_millis(20)).await;
        tokio::time::advance(Duration::from_millis(19)).await;
        assert!(waiting(&rig, 1));

        rig.send(L1, 1, report(TARGET_LAT_E7, 20.0, 0));
        tokio::time::advance(Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(lands(&link), 0, "landed after the deadline");
    }
}

fn mission_at(seq: u16, total: u16) -> MavMessage {
    MavMessage::MISSION_CURRENT(MISSION_CURRENT_DATA {
        seq,
        total,
        ..MISSION_CURRENT_DATA::DEFAULT
    })
}

fn set_modes(link: &FakeControl, id: u8) -> Vec<u32> {
    link.sent()
        .iter()
        .filter(|sent| sent.sysid == sysid(id))
        .filter_map(|sent| match sent.message() {
            MavMessage::COMMAND_LONG(c) if c.command == MavCmd::MAV_CMD_DO_SET_MODE => {
                Some(c.param2 as u32)
            }
            _ => None,
        })
        .collect()
}

/// Vehicle 1 flies the higher layer at 40 m, vehicle 2 the lower at 20 m.
async fn two_on_one_pad(rig: &Rig, commander: &Commander) -> (Pulse, Pulse, PadOrderId) {
    let pulses = (flying(rig, 1), flying(rig, 2));
    rig.send(L1, 1, report(HOME_LAT_E7, 5.0, 0));
    rig.send(L1, 2, report(HOME_LAT_E7, 5.0, 0));
    settle().await;
    let layers = [
        Layer {
            sysid: sysid(1),
            layer_m: 40.0,
        },
        Layer {
            sysid: sysid(2),
            layer_m: 20.0,
        },
    ];
    let id = commander.register_pad_order(&layers, 15.0);
    settle().await;
    (pulses.0, pulses.1, id)
}

fn hold(rig: &Rig, id: u8) -> Option<PadHold> {
    rig.vehicle(id).pending.pad_order.and_then(|wait| wait.hold)
}

/// #125, S31, S32. The pad order's gate runs again before the start frame. A hold that came
/// between the two frames refuses the start frame and stays; a vehicle the order still holds on the
/// ground gets both frames and stays in the order.
#[tokio::test(start_paused = true)]
async fn a22_a_hold_between_start_frames_stops_the_start() {
    let start = || Command::MissionStart {
        first_item: ops_vehicle::ItemNo(0),
    };
    let frames = |link: &FakeControl, id: u8| -> Vec<MavCmd> {
        link.messages()
            .iter()
            .zip(link.sent())
            .filter(|(_, sent)| sent.sysid == sysid(id))
            .filter_map(|(message, _)| match message {
                MavMessage::COMMAND_LONG(c) => Some(c.command),
                _ => None,
            })
            .collect()
    };
    let item = MavCmd::MAV_CMD_DO_SET_MISSION_CURRENT;
    let mission_start = MavCmd::MAV_CMD_MISSION_START;

    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    let (_p1, _p2, _order) = two_on_one_pad(&rig, &commander).await;
    let answer = link.answer_held(Some(Ok(())));
    let started = tokio::spawn({
        let commander = commander.clone();
        async move { operator(&commander, 2, start()).await }
    });
    link.until_queued(1).await;
    assert_eq!(frames(&link, 2), [item], "the item frame went out");

    // The low vehicle reaches its layer while the high one is still below 35 m: it is paused.
    rig.send(L1, 1, report(HOME_LAT_E7, 25.0, 0));
    rig.send(L1, 2, report(HOME_LAT_E7, 18.0, 0));
    settle().await;
    assert_eq!(hold(&rig, 2), Some(PadHold::Held));
    answer.release();
    assert_eq!(
        started.await.unwrap(),
        Err(IssueError::PartlySent {
            stage: ops_vehicle::StartStage::Start,
            cause: ops_vehicle::AfterItem::Rejected(RejectReason::PadOrderHeld {
                waiting_for: Some(sysid(1)),
            }),
        })
    );
    assert!(
        !frames(&link, 2).contains(&mission_start),
        "no start frame: {:?}",
        frames(&link, 2)
    );
    assert_eq!(hold(&rig, 2), Some(PadHold::Held), "the hold stays");

    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = support::commander(&rig, &link, None);
    let (_p1, _p2, _order) = two_on_one_pad(&rig, &commander).await;
    operator(&commander, 2, start()).await.unwrap();
    assert_eq!(frames(&link, 2), [item, mission_start]);
    let waiting = rig.vehicle(2).pending.pad_order;
    assert!(
        waiting.is_some_and(|wait| wait.hold.is_none()),
        "a vehicle that never left stays in the order: {waiting:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a22_pad_order_held_rejects_mission_start() {
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    let (_p1, _p2, _order) = two_on_one_pad(&rig, &commander).await;
    assert!(rig.vehicle(2).pending.pad_order.is_some());

    // The low vehicle reaches its layer while the high one is still below 35 m: it is paused.
    rig.send(L1, 1, report(HOME_LAT_E7, 25.0, 0));
    rig.send(L1, 2, report(HOME_LAT_E7, 18.0, 0));
    settle().await;
    assert_eq!(set_modes(&link, 2), vec![BRAKE]);
    assert_eq!(hold(&rig, 2), Some(PadHold::Held));
    assert!(
        set_modes(&link, 1).is_empty(),
        "the top layer is never held on the way up"
    );

    let refused = operator(
        &commander,
        2,
        Command::MissionStart {
            first_item: ops_vehicle::ItemNo(0),
        },
    )
    .await;
    assert_eq!(
        refused,
        Err(IssueError::Rejected(RejectReason::PadOrderHeld {
            waiting_for: Some(sysid(1)),
        }))
    );
    assert_eq!(set_modes(&link, 2), vec![BRAKE], "nothing else went to it");
    // Neutral commands keep the order.
    operator(
        &commander,
        2,
        Command::ChangeSpeed {
            mps: ops_vehicle::Mps::new(3.0).unwrap(),
        },
    )
    .await
    .unwrap();
    assert_eq!(hold(&rig, 2), Some(PadHold::Held));

    // The high vehicle clears 35 m: the low one resumes.
    rig.send(L1, 1, report(HOME_LAT_E7, 36.0, 0));
    settle().await;
    assert_eq!(set_modes(&link, 2), vec![BRAKE, AUTO]);
    assert_eq!(hold(&rig, 2), None);

    // Landing: the high one on its last item waits for the low one. ArduPilot leaves home out of
    // `total`, so the last of five items is item 5.
    rig.send(L1, 1, report(HOME_LAT_E7, 40.0, 0));
    rig.send(L1, 1, mission_at(5, 5));
    rig.send(L1, 2, mission_at(2, 5));
    settle().await;
    assert_eq!(set_modes(&link, 1), vec![BRAKE]);
    rig.send(L1, 2, mission_at(5, 5));
    settle().await;
    assert_eq!(
        set_modes(&link, 1),
        vec![BRAKE, AUTO],
        "lower one at its end: land"
    );
}

#[tokio::test(start_paused = true)]
async fn a22_operator_command_releases_hold() {
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    let (_p1, _p2, order) = two_on_one_pad(&rig, &commander).await;
    rig.send(L1, 1, report(HOME_LAT_E7, 25.0, 0));
    rig.send(L1, 2, report(HOME_LAT_E7, 18.0, 0));
    settle().await;
    assert_eq!(hold(&rig, 2), Some(PadHold::Held));

    // A command the GCS refuses does not release it.
    assert!(operator(&commander, 2, Command::Disarm).await.is_err());
    assert_eq!(hold(&rig, 2), Some(PadHold::Held));

    // A flight command that goes out does, even when the vehicle refuses it.
    link.answer(Some(Err(SendError::NoAck)));
    assert!(operator(&commander, 2, Command::Rtl).await.is_err());
    settle().await;
    assert_eq!(rig.vehicle(2).pending.pad_order, None);
    rig.send(L1, 1, report(HOME_LAT_E7, 36.0, 0));
    settle().await;
    assert_eq!(
        set_modes(&link, 2),
        vec![BRAKE],
        "the order no longer resumes it"
    );

    // Deleting the order leaves the rest as they are.
    assert!(commander.delete_pad_order(order));
    settle().await;
    assert_eq!(rig.vehicle(1).pending.pad_order, None);
    assert!(!commander.delete_pad_order(order));
}

fn layers3() -> [Layer; 3] {
    [(1, 20.0), (2, 30.0), (3, 60.0)].map(|(id, layer_m)| Layer {
        sysid: sysid(id),
        layer_m,
    })
}

/// Three vehicles on one pad; vehicle 2 is held under vehicle 3.
async fn three_with_two_held(rig: &Rig, commander: &Commander) -> [Pulse; 3] {
    let pulses = [flying(rig, 1), flying(rig, 2), flying(rig, 3)];
    for id in 1..=3 {
        rig.send(L1, id, report(HOME_LAT_E7, 5.0, 0));
    }
    settle().await;
    let _order = commander.register_pad_order(&layers3(), 15.0);
    settle().await;
    rig.send(L1, 3, report(HOME_LAT_E7, 40.0, 0));
    rig.send(L1, 2, report(HOME_LAT_E7, 28.0, 0));
    settle().await;
    assert_eq!(hold(rig, 2), Some(PadHold::Held));
    pulses
}

/// One fleet change makes vehicle 1 need a pause and vehicle 2 a resume, and every ACK is slow.
/// Vehicle 2's resume does not wait behind vehicle 1's ACK, and once vehicle 2's failsafe RTL is
/// seen nothing more from the order reaches it.
#[tokio::test(start_paused = true)]
async fn a22_pad_order_never_resumes_over_a_failsafe() {
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    let pulses = three_with_two_held(&rig, &commander).await;

    link.delay(Duration::from_millis(2500));
    rig.send(L1, 1, report(HOME_LAT_E7, 18.0, 0));
    rig.send(L1, 3, report(HOME_LAT_E7, 50.0, 0));
    rig.send(L1, 2, report(HOME_LAT_E7, 28.0, 0));
    settle().await;
    let before_rtl = set_modes(&link, 2);

    pulses[1].set(RTL);
    for _ in 0..40 {
        advance(Duration::from_millis(50)).await;
        for (id, alt) in [(1, 18.0), (2, 28.0), (3, 50.0)] {
            rig.send(L1, id, report(HOME_LAT_E7, alt, 0));
        }
        settle().await;
    }
    run_for(Duration::from_secs(6)).await;
    assert_eq!(set_modes(&link, 1), vec![BRAKE]);
    assert_eq!(
        set_modes(&link, 2),
        before_rtl,
        "a mode change reached vehicle 2 after its failsafe RTL"
    );
    assert_eq!(
        before_rtl,
        vec![BRAKE, AUTO],
        "vehicle 2's resume waited for vehicle 1's ACK"
    );
    assert_eq!(
        rig.vehicle(2).pending.pad_order,
        None,
        "released to the failsafe"
    );
}

/// #126 M20, I4. A PX4 vehicle the pad order holds, its armed gone stale. The start is refused
/// stale before the pad order's gate, and the order and the hold stay as they were.
#[tokio::test(start_paused = true)]
async fn a11_px4_refused_start_keeps_pad_order() {
    const PX4_MISSION: u32 = (4 << 16) | (4 << 24);
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    let mut pulses = Vec::new();
    for id in [1, 2] {
        rig.identity(id, IdentityState::Ok);
        pulses.push(rig.pulse_px4(L1, id, PX4_MISSION));
        rig.send(L1, id, home(HOME_LAT_E7));
        rig.send(L1, id, report(HOME_LAT_E7, 5.0, 0));
    }
    settle().await;
    commander.register_pad_order(
        &[
            Layer {
                sysid: sysid(1),
                layer_m: 40.0,
            },
            Layer {
                sysid: sysid(2),
                layer_m: 20.0,
            },
        ],
        15.0,
    );
    settle().await;
    rig.send(L1, 1, report(HOME_LAT_E7, 25.0, 0));
    rig.send(L1, 2, report(HOME_LAT_E7, 18.0, 0));
    settle().await;
    assert_eq!(hold(&rig, 2), Some(PadHold::Held));

    drop(pulses.pop());
    run_for(Duration::from_secs(3)).await;
    let sent = link.sent().len();
    let refused = operator(
        &commander,
        2,
        Command::MissionStart {
            first_item: ops_vehicle::ItemNo(0),
        },
    )
    .await;
    assert_eq!(
        refused,
        Err(IssueError::Rejected(RejectReason::Stale(FieldGroup::Armed)))
    );
    assert_eq!(link.sent().len(), sent, "nothing went out");
    assert_eq!(hold(&rig, 2), Some(PadHold::Held), "the hold stays");
    assert!(
        rig.vehicle(2).pending.pad_order.is_some(),
        "the vehicle stays in the order"
    );
}
