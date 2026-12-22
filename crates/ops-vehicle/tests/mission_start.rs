//! #125: an ArduCopter mission_start is two frames. DO_SET_MISSION_CURRENT(0) puts the current
//! item on the first item, and MISSION_START(0, 0) goes only after that frame's clean answer, while
//! the request would still be admitted (spec A-11, A-17, A-19). Every mission_start goes only while
//! a fresh mode says the vehicle flies no mission.
//!
//! #126: PX4 arms on MISSION_START, so a PX4 start never sends it. MISSION_SET_CURRENT moves the
//! current item through the mission transfer, MISSION_CURRENT shows it, and DO_SET_MODE(MISSION)
//! goes after that, judged again as the item frame of an ArduCopter start is. The test sends
//! MISSION_CURRENT itself at the points the fake transfer's calls mark.

mod support;

use std::time::Duration;

use ops_api::{
    EarlierCopies, FieldGroup, IdentityState, LinkUnavailable, MissionError, Onboard, ParamFault,
    QueuedBy, RejectReason, SendError, TargetComponent, VehicleResult,
};
use ops_vehicle::{
    AfterItem, Command, CommandOutcome, CommandSource, Commander, Confirmation, HeadingDeg,
    IssueError, ItemNo, StartStage, YawTarget,
};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    GLOBAL_POSITION_INT_DATA, MavCmd, MavMessage, MavMissionResult,
};
use simi_mavlink::{CodecError, FlightMode, Mode, mode_table};
use support::*;
use tokio::task::JoinHandle;

const HOME_LAT_E7: i32 = 375_000_000;
const AUTO: u32 = 3;
const RTL: u32 = 6;
const BRAKE: u32 = 17;
const AUTO_RTL: u32 = 27;
const PX4_LOITER: u32 = (4 << 16) | (3 << 24);
const PX4_POSCTL: u32 = 3 << 16;

const ITEM: (MavCmd, [f32; 7]) = (MavCmd::MAV_CMD_DO_SET_MISSION_CURRENT, [0.0; 7]);
const START: (MavCmd, [f32; 7]) = (MavCmd::MAV_CMD_MISSION_START, [0.0; 7]);

fn report(alt_m: f64) -> MavMessage {
    MavMessage::GLOBAL_POSITION_INT(GLOBAL_POSITION_INT_DATA {
        lat: HOME_LAT_E7,
        lon: 1_270_000_000,
        relative_alt: (alt_m * 1000.0) as i32,
        hdg: 9_000,
        ..GLOBAL_POSITION_INT_DATA::DEFAULT
    })
}

/// ArduCopter 1, its identity trusted, armed in `custom_mode` at `alt_m` above home and
/// heartbeating once a second.
async fn arducopter(rig: &Rig, custom_mode: u32, alt_m: f64) -> Pulse {
    rig.identity(1, IdentityState::Ok);
    let pulse = rig.pulse(L1, 1, custom_mode);
    rig.send(L1, 1, home(HOME_LAT_E7));
    rig.send(L1, 1, report(alt_m));
    settle().await;
    pulse
}

fn ardupilot_mode(name: &str) -> &'static FlightMode {
    mode_table(simi_mavlink::Firmware::ArduPilot)
        .by_name(name)
        .unwrap()
}

fn shown_mode(rig: &Rig) -> Option<&'static str> {
    rig.vehicle(1).mode.value().copied().and_then(Mode::name)
}

fn mission_start(first_item: u16) -> Command {
    Command::MissionStart {
        first_item: ItemNo(first_item),
    }
}

async fn operator(commander: &Commander, command: Command) -> Result<CommandOutcome, IssueError> {
    commander
        .issue(sysid(1), command, CommandSource::Operator)
        .await
}

async fn start(commander: &Commander, first_item: u16) -> Result<(), IssueError> {
    operator(commander, mission_start(first_item))
        .await
        .map(drop)
}

fn start_later(commander: &Commander, first_item: u16) -> JoinHandle<Result<(), IssueError>> {
    let commander = commander.clone();
    tokio::spawn(async move { start(&commander, first_item).await })
}

fn partly(stage: StartStage, cause: AfterItem) -> Result<(), IssueError> {
    Err(IssueError::PartlySent { stage, cause })
}

fn rejected(reason: RejectReason) -> Result<(), IssueError> {
    Err(IssueError::Rejected(reason))
}

/// Every command the link got, as its MAVLink command and its seven params.
fn wire(link: &FakeControl) -> Vec<(MavCmd, [f32; 7])> {
    link.messages()
        .into_iter()
        .map(|message| match message {
            MavMessage::COMMAND_LONG(c) => (
                c.command,
                [
                    c.param1, c.param2, c.param3, c.param4, c.param5, c.param6, c.param7,
                ],
            ),
            MavMessage::COMMAND_INT(c) => (
                c.command,
                [
                    c.param1, c.param2, c.param3, c.param4, c.x as f32, c.y as f32, c.z,
                ],
            ),
            other => panic!("not a command: {other:?}"),
        })
        .collect()
}

fn starts(link: &FakeControl) -> usize {
    wire(link)
        .iter()
        .filter(|(command, _)| *command == MavCmd::MAV_CMD_MISSION_START)
        .count()
}

fn stops(link: &FakeControl) -> usize {
    link.calls()
        .iter()
        .filter(|call| matches!(call, Call::Stop { .. }))
        .count()
}

/// How many PX4 DO_SET_MODE(MISSION) frames the link got.
fn mission_modes(link: &FakeControl) -> usize {
    wire(link)
        .iter()
        .filter(|(command, params)| {
            *command == MavCmd::MAV_CMD_DO_SET_MODE && (params[1], params[2]) == (4.0, 4.0)
        })
        .count()
}

/// #126 I1. No PX4 start puts MISSION_START, which arms, or command 224, which PX4 refuses, on
/// the wire.
fn never_arms(link: &FakeControl, case: &str) {
    for (command, _) in wire(link) {
        assert!(
            !matches!(
                command,
                MavCmd::MAV_CMD_MISSION_START | MavCmd::MAV_CMD_DO_SET_MISSION_CURRENT
            ),
            "{case}: {command:?} went to a PX4 vehicle"
        );
    }
}

/// The `keep` of every copy stop the link got, in order.
fn stop_keeps(link: &FakeControl) -> Vec<Option<simi_mavlink::Wire>> {
    link.calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::Stop { keep, .. } => Some(keep),
            Call::Queue(_) => None,
        })
        .collect()
}

/// Waits for `step` on the paused clock. The clock moves only while every task idles, so a step
/// that never comes fails the test instead of hanging it, and a slow machine never trips it.
async fn reach<T>(what: &str, step: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), step)
        .await
        .unwrap_or_else(|_| panic!("{what} never came"))
}

/// Lets the pulse send its next heartbeat and the fleet read it.
async fn next_heartbeat() {
    run_for(Duration::from_millis(1_100)).await;
}

/// S1, S2, S5.
#[tokio::test(start_paused = true)]
async fn a11_ardupilot_start_sets_the_first_item_then_starts() {
    for (case, custom_mode, alt_m, first_item) in [
        ("paused in BRAKE", BRAKE, 20.0, 0),
        ("armed on the ground in GUIDED", GUIDED, 0.0, 0),
        ("first_item 1, ArduPilot's first item", BRAKE, 20.0, 1),
    ] {
        let rig = Rig::new();
        let _pulse = arducopter(&rig, custom_mode, alt_m).await;
        let link = FakeControl::default();
        let commander = commander(&rig, &link, None);

        let outcome = operator(&commander, mission_start(first_item))
            .await
            .unwrap_or_else(|error| panic!("{case}: {error:?}"));
        assert_eq!(outcome.confirmed_by, Confirmation::Ack, "{case}");
        assert_eq!(
            wire(&link),
            [ITEM, START],
            "{case}: the item frame first, then a start frame that carries no item"
        );
        for sent in link.sent() {
            assert_eq!(sent.sysid, sysid(1), "{case}");
            assert_eq!(sent.component, TargetComponent::Autopilot, "{case}");
            assert_eq!(sent.by, QueuedBy::Operator, "{case}");
            assert_eq!(sent.earlier, EarlierCopies::Stop, "{case}: A-19");
        }
    }
}

/// S3.
#[tokio::test(start_paused = true)]
async fn a11_ardupilot_start_past_the_first_item_sends_nothing() {
    let rig = Rig::new();
    let _pulse = arducopter(&rig, BRAKE, 20.0).await;
    let link = FakeControl::default();
    let safety = FakeSafety::default();
    let commander = commander_safety(&rig, &link, None, &safety);

    for first_item in [2, 3, u16::MAX] {
        assert_eq!(
            start(&commander, first_item).await,
            rejected(RejectReason::InvalidParam(ParamFault::FirstItemUnsupported)),
            "first_item {first_item}"
        );
    }
    assert!(
        link.sent().is_empty(),
        "nothing went out: {:?}",
        wire(&link)
    );
    assert!(
        safety.calls().is_empty(),
        "refused before the safety check: {:?}",
        safety.calls()
    );
    assert_eq!(
        stops(&link),
        3,
        "each refused request still stopped the copies of earlier commands (A-19)"
    );
}

/// S44, S50.
#[tokio::test(start_paused = true)]
async fn a11_a_start_in_the_mission_mode_sends_nothing() {
    let rig = Rig::new();
    let pulse = arducopter(&rig, AUTO, 20.0).await;
    let link = FakeControl::default();
    let safety = FakeSafety::default();
    let commander = commander_safety(&rig, &link, None, &safety);

    assert_eq!(
        start(&commander, 0).await,
        rejected(RejectReason::InMissionMode {
            mode: ardupilot_mode("AUTO")
        })
    );
    assert!(
        link.sent().is_empty(),
        "nothing went out: {:?}",
        wire(&link)
    );
    assert!(
        safety.calls().is_empty(),
        "the mode refuses before the safety check"
    );

    pulse.set(BRAKE);
    next_heartbeat().await;
    assert_eq!(shown_mode(&rig), Some("BRAKE"), "the operator paused");
    assert_eq!(start(&commander, 0).await, Ok(()));
    assert_eq!(wire(&link), [ITEM, START]);
}

/// S12.
#[tokio::test(start_paused = true)]
async fn a11_start_waits_for_the_item_ack() {
    let rig = Rig::new();
    let _pulse = arducopter(&rig, BRAKE, 20.0).await;
    let link = FakeControl::default();
    let item = link.answer_held(Some(Ok(())));
    let commander = commander(&rig, &link, None);

    let started = start_later(&commander, 0);
    reach("the item frame", link.until_queued(1)).await;
    settle().await;
    assert_eq!(
        wire(&link),
        [ITEM],
        "the start frame waits for the item frame's answer"
    );
    item.release();
    assert_eq!(started.await.unwrap(), Ok(()));
    assert_eq!(wire(&link), [ITEM, START]);
}

/// S13.
#[tokio::test(start_paused = true)]
async fn a11_a_refused_item_frame_never_starts() {
    for result in [VehicleResult::Denied, VehicleResult::Failed] {
        let rig = Rig::new();
        let _pulse = arducopter(&rig, BRAKE, 20.0).await;
        let link = FakeControl::default();
        link.answer(Some(Err(SendError::VehicleRejected(result))));
        let commander = commander(&rig, &link, None);

        assert_eq!(
            start(&commander, 0).await,
            partly(
                StartStage::SetCurrent,
                AfterItem::Send(SendError::VehicleRejected(result))
            ),
            "{result:?}"
        );
        assert_eq!(wire(&link), [ITEM], "{result:?}");
    }
}

/// S14.
#[tokio::test(start_paused = true)]
async fn a11_an_unanswered_item_frame_never_starts() {
    for error in [SendError::NoAck, SendError::AckAmbiguous] {
        let rig = Rig::new();
        let _pulse = arducopter(&rig, BRAKE, 20.0).await;
        let link = FakeControl::default();
        link.answer(Some(Err(error)));
        let commander = commander(&rig, &link, None);

        assert_eq!(
            start(&commander, 0).await,
            partly(StartStage::SetCurrent, AfterItem::Send(error)),
            "{error:?}: no telemetry proves a current item"
        );
        assert_eq!(wire(&link), [ITEM], "{error:?}");
    }
}

/// S15. The link refused the item frame before it queued it, so nothing reached the vehicle and
/// the answer carries no stage.
#[tokio::test(start_paused = true)]
async fn a11_a_link_refusal_of_the_item_frame_never_starts() {
    for error in [
        SendError::LinkUnavailable(LinkUnavailable::Congested),
        SendError::RequestInFlight {
            by: Some(QueuedBy::Operator),
        },
        SendError::LinkUnavailable(LinkUnavailable::IdentityRestricted),
        SendError::LinkUnavailable(LinkUnavailable::SigningPending),
    ] {
        let rig = Rig::new();
        let _pulse = arducopter(&rig, BRAKE, 20.0).await;
        let link = FakeControl::default();
        link.answer(Some(Err(error)));
        let commander = commander(&rig, &link, None);

        assert_eq!(
            start(&commander, 0).await,
            Err(IssueError::Send(error)),
            "{error:?}"
        );
        assert_eq!(wire(&link), [ITEM], "{error:?}");
    }
}

/// S61. The link cannot tell whether the item frame went out before these, so the answer names
/// the stage.
#[tokio::test(start_paused = true)]
async fn a11_an_item_frame_lost_to_the_link_names_its_stage() {
    for error in [
        SendError::LinkUnavailable(LinkUnavailable::IdentityConflict),
        SendError::LinkUnavailable(LinkUnavailable::NoRoute),
    ] {
        let rig = Rig::new();
        let _pulse = arducopter(&rig, BRAKE, 20.0).await;
        let link = FakeControl::default();
        link.answer(Some(Err(error)));
        let commander = commander(&rig, &link, None);

        assert_eq!(
            start(&commander, 0).await,
            partly(StartStage::SetCurrent, AfterItem::Send(error)),
            "{error:?}"
        );
        assert_eq!(wire(&link), [ITEM], "{error:?}");
    }
}

/// S17.
#[tokio::test(start_paused = true)]
async fn a11_a_refused_start_frame_names_its_stage() {
    let rig = Rig::new();
    let _pulse = arducopter(&rig, GUIDED, 0.0).await;
    let link = FakeControl::default();
    link.answer(Some(Ok(())));
    link.answer(Some(Err(SendError::VehicleRejected(VehicleResult::Failed))));
    let commander = commander(&rig, &link, None);

    assert_eq!(
        start(&commander, 0).await,
        partly(
            StartStage::Start,
            AfterItem::Send(SendError::VehicleRejected(VehicleResult::Failed))
        )
    );
    assert_eq!(wire(&link), [ITEM, START]);
}

/// S18.
#[tokio::test(start_paused = true)]
async fn a11_an_unanswered_start_frame_is_504() {
    let rig = Rig::new();
    let pulse = arducopter(&rig, BRAKE, 20.0).await;
    let link = FakeControl::default();
    link.answer(Some(Ok(())));
    let lost = link.answer_held(Some(Err(SendError::NoAck)));
    let commander = commander(&rig, &link, None);

    let started = start_later(&commander, 0);
    reach("the start frame", link.until_queued(2)).await;
    pulse.set(AUTO);
    next_heartbeat().await;
    assert_eq!(shown_mode(&rig), Some("AUTO"));
    lost.release();
    assert_eq!(
        started.await.unwrap(),
        partly(StartStage::Start, AfterItem::Send(SendError::NoAck)),
        "the mode alone never proves that this start started the mission"
    );
}

/// S20.
#[tokio::test(start_paused = true)]
async fn a19_a_start_whose_client_left_still_sends_its_start_frame() {
    let rig = Rig::new();
    let _pulse = arducopter(&rig, BRAKE, 20.0).await;
    let link = FakeControl::default();
    let item = link.answer_held(Some(Ok(())));
    let commander = commander(&rig, &link, None);

    let started = start_later(&commander, 0);
    reach("the item frame", link.until_queued(1)).await;
    started.abort();
    assert!(started.await.unwrap_err().is_cancelled());
    item.release();
    reach("the start frame", link.until_queued(2)).await;
    assert_eq!(wire(&link), [ITEM, START]);
}

enum Newer {
    Flight(Command, Result<(), IssueError>),
    Unparsed,
}

/// S22, S23, S26.
#[tokio::test(start_paused = true)]
async fn a19_a_newer_request_between_start_frames_wins() {
    let set_yaw = Command::SetYaw {
        target: YawTarget::Absolute(HeadingDeg::new(90.0).unwrap()),
    };
    for (case, newer) in [
        ("rtl", Newer::Flight(Command::Rtl, Ok(()))),
        (
            "a set_yaw refused outside GUIDED",
            Newer::Flight(set_yaw, rejected(RejectReason::ModeNotGuided)),
        ),
        ("a request that does not parse", Newer::Unparsed),
    ] {
        let rig = Rig::new();
        let _pulse = arducopter(&rig, BRAKE, 20.0).await;
        let link = FakeControl::default();
        let item = link.answer_held(Some(Ok(())));
        let commander = commander(&rig, &link, None);

        let started = start_later(&commander, 0);
        reach("the item frame", link.until_queued(1)).await;
        match newer {
            Newer::Flight(command, expected) => assert_eq!(
                operator(&commander, command).await.map(drop),
                expected,
                "{case}"
            ),
            Newer::Unparsed => commander.interrupt(sysid(1)).await,
        }
        item.release();
        assert_eq!(
            started.await.unwrap(),
            partly(StartStage::Start, AfterItem::Overtaken),
            "{case}"
        );
        assert_eq!(starts(&link), 0, "{case}: {:?}", wire(&link));
    }
}

/// S24, S25a.
#[tokio::test(start_paused = true)]
async fn a17_a_repeat_between_start_frames_is_refused() {
    for (case, first, second) in [
        ("the same start", 0, 0),
        ("first_item 1 after 0, the same first frame", 0, 1),
        ("first_item 0 after 1, the same first frame", 1, 0),
    ] {
        let rig = Rig::new();
        let _pulse = arducopter(&rig, BRAKE, 20.0).await;
        let link = FakeControl::default();
        let item = link.answer_held(Some(Ok(())));
        let commander = commander(&rig, &link, None);

        let started = start_later(&commander, first);
        reach("the item frame", link.until_queued(1)).await;
        let stopped = stops(&link);
        assert_eq!(
            start(&commander, second).await,
            Err(IssueError::Repeat),
            "{case}"
        );
        assert_eq!(stops(&link), stopped, "{case}: a repeat stops no copies");
        assert_eq!(wire(&link), [ITEM], "{case}");
        item.release();
        assert_eq!(started.await.unwrap(), Ok(()), "{case}");
        assert_eq!(wire(&link), [ITEM, START], "{case}");
    }
}

/// S53, S54.
#[tokio::test(start_paused = true)]
async fn a19_a_set_current_between_start_frames() {
    for n in [0, 3] {
        let set_current = Command::SetCurrent { item: ItemNo(n) };
        let moved = (MavCmd::MAV_CMD_DO_SET_MISSION_CURRENT, {
            let mut params = [0.0; 7];
            params[0] = f32::from(n);
            params
        });

        // S53: the item frame was answered before the set_current reached the link.
        let rig = Rig::new();
        let _pulse = arducopter(&rig, BRAKE, 20.0).await;
        let link = FakeControl::default();
        let item = link.answer_held(Some(Ok(())));
        let commander = commander(&rig, &link, None);
        let started = start_later(&commander, 0);
        reach("the item frame", link.until_queued(1)).await;
        let arriving = link.hold_stop(sysid(1));
        let moving = tokio::spawn({
            let commander = commander.clone();
            let set_current = set_current.clone();
            async move { operator(&commander, set_current).await.map(drop) }
        });
        reach("the set_current's arrival", arriving.until_reached()).await;
        item.release();
        settle().await;
        arriving.release();
        assert_eq!(moving.await.unwrap(), Ok(()), "set_current {n} is newer");
        assert_eq!(
            started.await.unwrap(),
            partly(StartStage::Start, AfterItem::Overtaken),
            "set_current {n} answered"
        );
        assert_eq!(wire(&link), [ITEM, moved], "set_current {n} answered");

        // S54: the item frame still waits for its answer, so the link refuses the set_current.
        let rig = Rig::new();
        let _pulse = arducopter(&rig, BRAKE, 20.0).await;
        let link = FakeControl::default();
        let item = link.answer_held(Some(Ok(())));
        let in_flight = SendError::RequestInFlight {
            by: Some(QueuedBy::Operator),
        };
        link.answer(Some(Err(in_flight)));
        let commander = support::commander(&rig, &link, None);
        let started = start_later(&commander, 0);
        reach("the item frame", link.until_queued(1)).await;
        assert_eq!(
            operator(&commander, set_current).await.map(drop),
            Err(IssueError::Send(in_flight)),
            "set_current {n} is no repeat of the start; the link refuses it"
        );
        item.release();
        assert_eq!(
            started.await.unwrap(),
            partly(StartStage::Start, AfterItem::Overtaken),
            "set_current {n} refused"
        );
        assert_eq!(wire(&link), [ITEM, moved], "set_current {n} refused");
    }
}

enum Change {
    Disarmed,
    IdentityConflict,
    Mode(u32),
    Silent,
    Px4,
}

/// S29, S30, S56, S57, S58, S59.
#[tokio::test(start_paused = true)]
async fn a11_the_start_frame_is_judged_again() {
    let judged = |reason| partly(StartStage::Start, AfterItem::Rejected(reason));
    for (case, change, expected) in [
        (
            "seen disarmed",
            Change::Disarmed,
            judged(RejectReason::Disarmed),
        ),
        (
            "an identity conflict",
            Change::IdentityConflict,
            judged(RejectReason::IdentityUnverified),
        ),
        (
            "RC took it to AUTO",
            Change::Mode(AUTO),
            judged(RejectReason::InMissionMode {
                mode: ardupilot_mode("AUTO"),
            }),
        ),
        (
            "a failsafe took it to AUTO_RTL",
            Change::Mode(AUTO_RTL),
            judged(RejectReason::InMissionMode {
                mode: ardupilot_mode("AUTO_RTL"),
            }),
        ),
        (
            "a failsafe RTL, not a mission mode",
            Change::Mode(RTL),
            Ok(()),
        ),
        (
            "the heartbeat stopped",
            Change::Silent,
            judged(RejectReason::Stale(FieldGroup::Mode)),
        ),
        (
            "the firmware changed under a trusted identity",
            Change::Px4,
            judged(RejectReason::IdentityUnverified),
        ),
    ] {
        let rig = Rig::new();
        let mut pulse = Some(arducopter(&rig, BRAKE, 20.0).await);
        let link = FakeControl::default();
        let item = link.answer_held(Some(Ok(())));
        let commander = commander(&rig, &link, None);

        let started = start_later(&commander, 1);
        reach("the item frame", link.until_queued(1)).await;
        let _px4 = match change {
            Change::Disarmed => {
                pulse.as_ref().unwrap().set_armed(false);
                next_heartbeat().await;
                None
            }
            Change::IdentityConflict => {
                rig.identity(
                    1,
                    IdentityState::Conflict {
                        links: vec![L1, L2],
                    },
                );
                settle().await;
                None
            }
            Change::Mode(custom_mode) => {
                pulse.as_ref().unwrap().set(custom_mode);
                next_heartbeat().await;
                None
            }
            Change::Silent => {
                pulse = None;
                run_for(Duration::from_secs(3)).await;
                None
            }
            Change::Px4 => {
                pulse = None;
                let px4 = rig.pulse_px4(L1, 1, PX4_LOITER);
                settle().await;
                Some(px4)
            }
        };
        item.release();
        assert_eq!(started.await.unwrap(), expected, "{case}");
        let sent = if expected.is_ok() {
            vec![ITEM, START]
        } else {
            vec![ITEM]
        };
        assert_eq!(wire(&link), sent, "{case}");
        drop(pulse);
    }

    // #126 M47. A PX4 start is judged again once MISSION_CURRENT shows its item, which the test
    // sends after the change.
    for (case, disarms, expected) in [
        ("PX4 seen disarmed", true, judged(RejectReason::Disarmed)),
        (
            "PX4 armed gone stale",
            false,
            judged(RejectReason::Stale(FieldGroup::Armed)),
        ),
    ] {
        let rig = Rig::new();
        rig.identity(1, IdentityState::Ok);
        rig.send(L1, 1, home(HOME_LAT_E7));
        rig.send(L1, 1, report(20.0));
        let pulse = if disarms {
            let pulse = rig.pulse_px4(L1, 1, PX4_LOITER);
            settle().await;
            Some(pulse)
        } else {
            rig.send(L1, 1, px4_heartbeat(PX4_LOITER, true));
            run_for(Duration::from_millis(2_500)).await;
            None
        };
        let link = FakeControl::default();
        let transfer = FakeTransfer::default();
        let commander = commander_transfer(&rig, &link, &FakeSafety::default(), &transfer);

        let started = start_later(&commander, 3);
        reach("MISSION_SET_CURRENT", transfer.until_called(1)).await;
        match &pulse {
            Some(pulse) => {
                pulse.set_armed(false);
                next_heartbeat().await;
            }
            None => run_for(Duration::from_millis(600)).await,
        }
        rig.send(L1, 1, mission_at(3));
        assert_eq!(started.await.unwrap(), expected, "{case}");
        assert!(wire(&link).is_empty(), "{case}: no start frame");
        assert_eq!(transfer.calls(), [(sysid(1), 3)], "{case}");
    }
}

/// PX4 1, its identity trusted, armed in `custom_mode` 20 m above home, heartbeating once a
/// second, its MISSION_CURRENT on item 5.
async fn px4_in(rig: &Rig, custom_mode: u32) -> Pulse {
    rig.identity(1, IdentityState::Ok);
    let pulse = rig.pulse_px4(L1, 1, custom_mode);
    rig.send(L1, 1, home(HOME_LAT_E7));
    rig.send(L1, 1, report(20.0));
    rig.send(L1, 1, mission_at(5));
    settle().await;
    pulse
}

/// #126 M44, I1. A PX4 start moves the current item with MISSION_SET_CURRENT, waits for
/// MISSION_CURRENT to show it, and then enters the mission with DO_SET_MODE(MISSION), which never
/// arms. The vehicle showed another item before the message and only shows the start's item after
/// it, so a start that never moved the item never goes.
#[tokio::test(start_paused = true)]
async fn a11_px4_start_sets_the_item_then_the_mission_mode() {
    for (custom_mode, first_item) in [(PX4_LOITER, 0), (PX4_LOITER, 3), (PX4_POSCTL, 3)] {
        let case = format!("custom mode {custom_mode:#x}, first_item {first_item}");
        let rig = Rig::new();
        let _pulse = px4_in(&rig, custom_mode).await;
        let link = FakeControl::default();
        let safety = FakeSafety::default();
        let transfer = FakeTransfer::default();
        let commander = commander_transfer(&rig, &link, &safety, &transfer);

        let started = tokio::spawn({
            let commander = commander.clone();
            async move { operator(&commander, mission_start(first_item)).await }
        });
        reach("MISSION_SET_CURRENT", transfer.until_called(1)).await;
        assert_eq!(transfer.calls(), [(sysid(1), first_item)], "{case}");
        rig.send(L1, 1, mission_at(1));
        settle().await;
        assert!(
            link.sent().is_empty(),
            "{case}: the start frame waits for MISSION_CURRENT to show the item: {:?}",
            wire(&link)
        );
        rig.send(L1, 1, mission_at(first_item));
        let outcome = started
            .await
            .unwrap()
            .unwrap_or_else(|error| panic!("{case}: {error:?}"));
        assert_eq!(outcome.confirmed_by, Confirmation::Ack, "{case}");
        assert_eq!(wire(&link).len(), 1, "{case}: one frame: {:?}", wire(&link));
        assert_eq!(mission_modes(&link), 1, "{case}: DO_SET_MODE(MISSION)");
        never_arms(&link, &case);
        let sent = &link.sent()[0];
        assert_eq!(sent.component, TargetComponent::Autopilot, "{case}");
        assert_eq!(sent.by, QueuedBy::Operator, "{case}");
        assert_eq!(sent.earlier, EarlierCopies::Stop, "{case}: A-19");
        assert_eq!(safety.calls().len(), 1, "{case}: one safety check (C-8)");
        assert_eq!(transfer.calls().len(), 1, "{case}: one message");
    }
}

/// #126 M45, I6. A transfer that refused MISSION_SET_CURRENT before anything reached the vehicle
/// names no stage, and one that may have sent it names `set_current`. Either way no start frame
/// goes. Every `MissionError` maps by what the vehicle may hold.
#[tokio::test(start_paused = true)]
async fn a11_a_px4_item_refused_before_the_vehicle_never_starts() {
    let no_route = SendError::LinkUnavailable(LinkUnavailable::NoRoute);
    let congested = LinkUnavailable::Congested;
    let denied = MavMissionResult::MAV_MISSION_DENIED;
    let item_sent = |cause| partly(StartStage::SetCurrent, AfterItem::Send(cause));
    let cases = [
        (MissionError::Busy, Err(IssueError::Busy)),
        (
            MissionError::LinkUnavailable {
                reason: congested,
                onboard: Onboard::Untouched,
            },
            Err(IssueError::Send(SendError::LinkUnavailable(congested))),
        ),
        (
            MissionError::Codec(CodecError::ProfileUnresolved),
            Err(IssueError::Send(no_route)),
        ),
        (
            MissionError::NoResponse {
                onboard: Onboard::Untouched,
            },
            Err(IssueError::Send(no_route)),
        ),
        (
            MissionError::Rejected {
                result: denied,
                onboard: Onboard::Untouched,
            },
            Err(IssueError::Send(no_route)),
        ),
        (
            MissionError::IncompleteAck {
                onboard: Onboard::Untouched,
            },
            Err(IssueError::Send(no_route)),
        ),
        (
            MissionError::LinkUnavailable {
                reason: LinkUnavailable::IdentityConflict,
                onboard: Onboard::Unknown,
            },
            item_sent(SendError::LinkUnavailable(
                LinkUnavailable::IdentityConflict,
            )),
        ),
        (
            MissionError::NoResponse {
                onboard: Onboard::Unknown,
            },
            item_sent(SendError::NoAck),
        ),
        (
            MissionError::Rejected {
                result: denied,
                onboard: Onboard::Unknown,
            },
            item_sent(SendError::NoAck),
        ),
        (
            MissionError::IncompleteAck {
                onboard: Onboard::Unknown,
            },
            item_sent(SendError::NoAck),
        ),
    ];
    for (fault, expected) in cases {
        let rig = Rig::new();
        let _pulse = px4_in(&rig, PX4_LOITER).await;
        let link = FakeControl::default();
        let transfer = FakeTransfer::default();
        transfer.fail(fault);
        let commander = commander_transfer(&rig, &link, &FakeSafety::default(), &transfer);

        assert_eq!(start(&commander, 3).await, expected, "{fault:?}");
        assert!(
            link.sent().is_empty(),
            "{fault:?}: nothing went out: {:?}",
            wire(&link)
        );
        assert_eq!(transfer.calls(), [(sysid(1), 3)], "{fault:?}");
    }
}

/// #126 M46. MISSION_CURRENT never shows the start's item: the start ends 504 at `set_current`
/// and no start frame goes.
#[tokio::test(start_paused = true)]
async fn a11_an_unshown_px4_item_never_starts() {
    let rig = Rig::new();
    let _pulse = px4_in(&rig, PX4_LOITER).await;
    let link = FakeControl::default();
    let transfer = FakeTransfer::default();
    let commander = commander_transfer(&rig, &link, &FakeSafety::default(), &transfer);

    let started = start_later(&commander, 3);
    reach("MISSION_SET_CURRENT", transfer.until_called(1)).await;
    rig.send(L1, 1, mission_at(5));
    assert_eq!(
        started.await.unwrap(),
        partly(StartStage::SetCurrent, AfterItem::Send(SendError::NoAck))
    );
    assert!(link.sent().is_empty(), "no start frame: {:?}", wire(&link));
}

/// #126 M55 (spec A-19). A PX4 start's arrival stops the copies of every earlier command, the
/// copies of a continue whose bytes its own start frame repeats included: a continue's copy would
/// fly the old item. The same holds when the armed rule refuses the start.
#[tokio::test(start_paused = true)]
async fn a19_a_px4_start_stops_every_earlier_copy() {
    for (case, stale) in [
        ("a start that goes", false),
        ("a start refused stale", true),
    ] {
        let rig = Rig::new();
        let mut pulse = Some(px4_in(&rig, PX4_LOITER).await);
        let link = FakeControl::default();
        link.answer(None);
        let transfer = FakeTransfer::default();
        let commander = commander_transfer(&rig, &link, &FakeSafety::default(), &transfer);

        let continued = tokio::spawn({
            let commander = commander.clone();
            async move { operator(&commander, Command::Continue).await }
        });
        reach("the continue", link.until_queued(1)).await;
        let resend = link.sent()[0].command.wire();
        assert_eq!(
            link.copies(sysid(1)),
            [resend],
            "{case}: the lost continue's copies go on"
        );
        if stale {
            pulse = None;
            run_for(Duration::from_secs(3)).await;
        }
        let started = start_later(&commander, 3);
        let going = if stale {
            assert_eq!(
                started.await.unwrap(),
                rejected(RejectReason::Stale(FieldGroup::Armed)),
                "{case}"
            );
            assert!(transfer.calls().is_empty(), "{case}: no message");
            None
        } else {
            reach("MISSION_SET_CURRENT", transfer.until_called(1)).await;
            Some(started)
        };
        assert!(
            link.copies(sysid(1)).is_empty(),
            "{case}: no copy of the continue goes on: {:?}",
            link.copies(sysid(1))
        );
        assert_eq!(
            stop_keeps(&link).last(),
            Some(&None),
            "{case}: the start's arrival keeps no copy"
        );
        if let Some(started) = going {
            rig.send(L1, 1, mission_at(3));
            assert_eq!(started.await.unwrap(), Ok(()), "{case}");
            assert_eq!(
                mission_modes(&link),
                2,
                "{case}: the continue, then the start"
            );
        }
        never_arms(&link, case);
        continued.abort();
        drop(pulse);
    }
}

/// #126 M51 (#125 S25b). A start with another first item, between the steps of an earlier one, is
/// no repeat: PX4 compares no first frame. The newer start wins. The earlier one ends overtaken
/// when its item shows, or unconfirmed when the newer message moved the item first.
#[tokio::test(start_paused = true)]
async fn a19_a_newer_px4_start_between_steps_wins() {
    for (case, earlier_shows) in [
        ("the earlier item shows after the newer message", true),
        ("the newer message moved the item first", false),
    ] {
        let rig = Rig::new();
        let _pulse = px4_in(&rig, PX4_LOITER).await;
        let link = FakeControl::default();
        let transfer = FakeTransfer::default();
        let commander = commander_transfer(&rig, &link, &FakeSafety::default(), &transfer);

        let earlier = start_later(&commander, 3);
        reach("the earlier message", transfer.until_called(1)).await;
        let newer = start_later(&commander, 0);
        reach("the newer message", transfer.until_called(2)).await;
        assert_eq!(
            transfer.calls(),
            [(sysid(1), 3), (sysid(1), 0)],
            "{case}: the newer start is no repeat"
        );
        if earlier_shows {
            rig.send(L1, 1, mission_at(3));
            assert_eq!(
                earlier.await.unwrap(),
                partly(StartStage::Start, AfterItem::Overtaken),
                "{case}"
            );
            assert!(wire(&link).is_empty(), "{case}: no earlier start frame");
            rig.send(L1, 1, mission_at(0));
            assert_eq!(newer.await.unwrap(), Ok(()), "{case}");
        } else {
            rig.send(L1, 1, mission_at(0));
            assert_eq!(newer.await.unwrap(), Ok(()), "{case}");
            assert_eq!(
                earlier.await.unwrap(),
                partly(StartStage::SetCurrent, AfterItem::Send(SendError::NoAck)),
                "{case}"
            );
        }
        assert_eq!(wire(&link).len(), 1, "{case}: {:?}", wire(&link));
        assert_eq!(
            mission_modes(&link),
            1,
            "{case}: the newer start frame only"
        );
    }
}

/// #126 M52 (spec A-17). A mission or fence transfer holds the vehicle's mission slot: a PX4 start
/// is refused busy, names no stage and sends nothing. The next start, the slot free again, goes.
#[tokio::test(start_paused = true)]
async fn a17_a_px4_start_while_the_slot_is_held_is_busy() {
    let rig = Rig::new();
    let _pulse = px4_in(&rig, PX4_LOITER).await;
    let link = FakeControl::default();
    let transfer = FakeTransfer::default();
    transfer.fail(MissionError::Busy);
    let commander = commander_transfer(&rig, &link, &FakeSafety::default(), &transfer);

    assert_eq!(start(&commander, 3).await, Err(IssueError::Busy));
    assert!(link.sent().is_empty(), "{:?}", wire(&link));
    assert_eq!(transfer.calls(), [(sysid(1), 3)]);

    let started = start_later(&commander, 3);
    reach("MISSION_SET_CURRENT", transfer.until_called(2)).await;
    rig.send(L1, 1, mission_at(3));
    assert_eq!(started.await.unwrap(), Ok(()));
    assert_eq!(mission_modes(&link), 1);
}
