//! Copies, repeats and late ACKs at the link once the queuing source is known (design 104,
//! section 3.7; spec A-17, A-19, A-26), through the real `LinkManager`.
//!
//! A different request to the vehicle marks an earlier command `stopped`, so the operator's repeat
//! of a resendable command or a goto goes out again instead of waiting for the earlier one's ACK.
//! A different autopilot command that went out marks it `contradicted`, so its late ACK never
//! answers the repeat cleanly: the repeat ends `ack_ambiguous` and telemetry decides.

mod support;

use std::time::{Duration, Instant};

use ops_api::{EarlierCopies, LinkControl, LinkRole, QueuedBy, SendError, TargetComponent};
use ops_link::{ACK_TIMEOUT, LinkManager};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    HEARTBEAT_DATA, MavAutopilot, MavCmd, MavMessage, MavModeFlag, MavResult, MavType,
};
use simi_mavlink::{
    CommandAltitude, CommandInt, CommandLong, Firmware, GlobalPoint, MavCommand, MotorTest,
    mode_table,
};
use support::fleet::*;
use support::*;
use tokio::task::JoinHandle;

const LOITER: u32 = 5;
const RTL: MavCmd = MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH;
const SET_MODE: MavCmd = MavCmd::MAV_CMD_DO_SET_MODE;
const REPOSITION: MavCmd = MavCmd::MAV_CMD_DO_REPOSITION;

/// Queues `command` to vehicle 11's autopilot and waits for its answer.
fn queue(
    manager: &LinkManager,
    command: impl Into<MavCommand>,
    by: QueuedBy,
    earlier: EarlierCopies,
) -> JoinHandle<Result<(), SendError>> {
    let manager = manager.clone();
    let command = command.into();
    tokio::spawn(async move {
        manager
            .queue_command(sysid(11), TargetComponent::Autopilot, command, by, earlier)
            .await
            .await
    })
}

/// An operator flight request.
fn operator(
    manager: &LinkManager,
    command: impl Into<MavCommand>,
) -> JoinHandle<Result<(), SendError>> {
    queue(manager, command, QueuedBy::Operator, EarlierCopies::Stop)
}

fn accepted(command: MavCmd) -> Vec<u8> {
    command_ack(11, 1, command, MavResult::MAV_RESULT_ACCEPTED, (255, 0))
}

/// An armed ArduCopter HEARTBEAT from vehicle 11 in LOITER.
fn loiter() -> Vec<u8> {
    let message = MavMessage::HEARTBEAT(HEARTBEAT_DATA {
        autopilot: MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
        mavtype: MavType::MAV_TYPE_QUADROTOR,
        base_mode: MavModeFlag::MAV_MODE_FLAG_CUSTOM_MODE_ENABLED
            | MavModeFlag::MAV_MODE_FLAG_SAFETY_ARMED,
        custom_mode: LOITER,
        ..HEARTBEAT_DATA::DEFAULT
    });
    frame(11, 1, &message)
}

/// Runs the clock to `until` while the vehicle heartbeats in LOITER every 500 ms.
async fn beating_until(fake: &FakeLink, until: Instant) {
    let step = Duration::from_millis(500);
    while now() + step <= until {
        fake.deliver(loiter());
        run_until(now() + step).await;
    }
    fake.deliver(loiter());
    run_until(until).await;
}

async fn one_link() -> (LinkManager, FakeLink) {
    let net = FakeNet::default();
    let manager = net.manager();
    let at = endpoint("10.0.0.1", 14550);
    manager
        .add_link(spec(at.clone(), LinkRole::Primary))
        .await
        .unwrap();
    let fake = net.link(&at);
    settle_all().await;
    fake.deliver(loiter());
    settle_all().await;
    (manager, fake)
}

/// The `confirmation` of each operator COMMAND_LONG with `command` sent on `fake`, in order.
fn copies(fake: &FakeLink, command: MavCmd) -> Vec<u8> {
    fake.sent()
        .into_iter()
        .filter(|(_, header, _)| header.component_id == simi_mavlink::GCS_COMPONENT_ID)
        .filter_map(|(_, _, message)| match message {
            MavMessage::COMMAND_LONG(long) if long.command == command => Some(long.confirmation),
            _ => None,
        })
        .collect()
}

/// Every operator command sent on `fake`, in order.
fn wire_order(fake: &FakeLink) -> Vec<MavCmd> {
    fake.sent()
        .into_iter()
        .filter(|(_, header, _)| header.component_id == simi_mavlink::GCS_COMPONENT_ID)
        .filter_map(|(_, _, message)| match message {
            MavMessage::COMMAND_LONG(long) => Some(long.command),
            MavMessage::COMMAND_INT(int) => Some(int.command),
            _ => None,
        })
        .collect()
}

fn repositions(fake: &FakeLink) -> usize {
    wire_order(fake)
        .into_iter()
        .filter(|command| *command == REPOSITION)
        .count()
}

fn guided() -> CommandLong {
    CommandLong::set_mode(mode_table(Firmware::ArduPilot).settable("GUIDED").unwrap())
}

fn hold() -> CommandLong {
    CommandLong::set_mode(mode_table(Firmware::ArduPilot).hold().unwrap())
}

fn goto() -> CommandInt {
    let at = GlobalPoint::from_degrees(37.5003, 127.0).unwrap();
    let alt = CommandAltitude::above_home(Firmware::ArduPilot, 30.0, None).unwrap();
    CommandInt::reposition(at, alt)
}

async fn answer(command: JoinHandle<Result<(), SendError>>) -> Result<(), SendError> {
    settle_all().await;
    assert!(command.is_finished(), "still waiting for its answer");
    command.await.unwrap()
}

/// Spec A-19, A-26. The operator returns, the return's frame is lost, the operator switches to
/// GUIDED and returns again within 3 s. The second return goes out with its own copies; the
/// first return's caller hears `superseded`. The first return's ACK could still come, so an ACK
/// on the link answers the second `ack_ambiguous` and telemetry decides. A goto, which has no
/// copies, goes out again the same way. After a request that sent nothing (it did not parse),
/// the earlier return is not contradicted, and an ACK answers the second return cleanly.
#[tokio::test(start_paused = true)]
async fn a_repeat_after_a_contradicting_command_goes_out() {
    let (manager, fake) = one_link().await;
    let t0 = now();
    let first = operator(&manager, CommandLong::rtl());
    run_until(t0 + Duration::from_millis(300)).await;
    let switch = operator(&manager, guided());
    settle_all().await;
    fake.deliver(accepted(SET_MODE));
    assert_eq!(answer(switch).await, Ok(()));
    let second = operator(&manager, CommandLong::rtl());
    settle_all().await;
    assert!(!second.is_finished(), "the second return went out");
    assert_eq!(answer(first).await, Err(SendError::Superseded));
    beating_until(&fake, now() + Duration::from_millis(2500)).await;
    assert_eq!(
        copies(&fake, RTL),
        [0, 0, 1, 2],
        "the second return's copies"
    );
    fake.deliver(accepted(RTL));
    assert_eq!(answer(second).await, Err(SendError::AckAmbiguous));

    let (manager, fake) = one_link().await;
    let t0 = now();
    let first = operator(&manager, goto());
    run_until(t0 + Duration::from_millis(300)).await;
    let rtl = operator(&manager, CommandLong::rtl());
    settle_all().await;
    fake.deliver(accepted(RTL));
    assert_eq!(answer(rtl).await, Ok(()));
    let second = operator(&manager, goto());
    settle_all().await;
    assert!(!second.is_finished(), "the second goto went out");
    assert_eq!(answer(first).await, Err(SendError::Superseded));
    assert_eq!(repositions(&fake), 2);
    fake.deliver(accepted(REPOSITION));
    assert_eq!(
        answer(second).await,
        Err(SendError::AckAmbiguous),
        "a goto has no witness: 504 ack_ambiguous"
    );

    let (manager, fake) = one_link().await;
    let t0 = now();
    let first = operator(&manager, CommandLong::rtl());
    run_until(t0 + Duration::from_millis(300)).await;
    manager.stop_resends(sysid(11), None).await;
    let second = operator(&manager, CommandLong::rtl());
    settle_all().await;
    assert!(
        !second.is_finished(),
        "the return after the unparsed request went out"
    );
    assert_eq!(answer(first).await, Err(SendError::Superseded));
    beating_until(&fake, now() + Duration::from_millis(2500)).await;
    assert_eq!(copies(&fake, RTL), [0, 0, 1, 2]);
    fake.deliver(accepted(RTL));
    assert_eq!(
        answer(second).await,
        Ok(()),
        "nothing went out between them, so either ACK means the same"
    );
}

/// Spec A-19. The first return's copy reached the vehicle and its ACK is late; the operator's
/// GUIDED went out after it; the second return's frame is lost. The first return's late ACK never
/// answers the second cleanly, whether the first still waited or had timed out into quarantine,
/// and the same holds for a goto.
#[tokio::test(start_paused = true)]
async fn a_late_ack_of_an_overtaken_command_never_confirms_its_repeat() {
    for quarantined in [false, true] {
        let (manager, fake) = one_link().await;
        let t0 = now();
        let first = operator(&manager, CommandLong::rtl());
        let switch_at = if quarantined {
            beating_until(&fake, t0 + ACK_TIMEOUT).await;
            assert_eq!(answer(first).await, Err(SendError::NoAck));
            t0 + ACK_TIMEOUT + Duration::from_millis(200)
        } else {
            t0 + Duration::from_millis(1200)
        };
        beating_until(&fake, switch_at).await;
        let switch = operator(&manager, guided());
        settle_all().await;
        fake.deliver(accepted(SET_MODE));
        assert_eq!(answer(switch).await, Ok(()));
        let second = operator(&manager, CommandLong::rtl());
        run_until(now() + Duration::from_millis(300)).await;
        fake.deliver(accepted(RTL));
        assert_eq!(
            answer(second).await,
            Err(SendError::AckAmbiguous),
            "quarantined {quarantined}: the ACK may be the first return's"
        );
    }

    let (manager, fake) = one_link().await;
    let t0 = now();
    let _first = operator(&manager, goto());
    run_until(t0 + Duration::from_millis(300)).await;
    let rtl = operator(&manager, CommandLong::rtl());
    settle_all().await;
    fake.deliver(accepted(RTL));
    assert_eq!(answer(rtl).await, Ok(()));
    let second = operator(&manager, goto());
    run_until(now() + Duration::from_millis(300)).await;
    fake.deliver(accepted(REPOSITION));
    assert_eq!(answer(second).await, Err(SendError::AckAmbiguous));
}

/// Spec A-19. The operator flips between return and GUIDED while the return's frame is lost. The
/// wire carries the requests in order and ends on the last one, whose copies go on.
#[tokio::test(start_paused = true)]
async fn a_flip_flop_ends_on_the_last_request() {
    let (manager, fake) = one_link().await;
    let t0 = now();
    let _first = operator(&manager, CommandLong::rtl());
    run_until(t0 + Duration::from_millis(300)).await;
    let switch = operator(&manager, guided());
    settle_all().await;
    fake.deliver(accepted(SET_MODE));
    assert_eq!(answer(switch).await, Ok(()));
    let _last = operator(&manager, CommandLong::rtl());
    beating_until(&fake, now() + Duration::from_millis(2500)).await;
    assert_eq!(wire_order(&fake), [RTL, SET_MODE, RTL, RTL, RTL]);
    assert_eq!(copies(&fake, RTL), [0, 0, 1, 2]);
}

/// Spec A-17. A command whose repeat acts again keeps single flight even after a different
/// command went out: a second mission_start, takeoff or motor test waits for the first's answer.
#[tokio::test(start_paused = true)]
async fn an_overtaken_one_shot_command_still_blocks_its_repeat() {
    let takeoff = || {
        CommandLong::takeoff(CommandAltitude::above_home(Firmware::ArduPilot, 10.0, None).unwrap())
    };
    let motor_test = || {
        CommandLong::motor_test(
            Firmware::ArduPilot,
            MotorTest {
                motor: 1,
                throttle_pct: 10.0,
                duration_s: 1.0,
            },
        )
    };
    let cases = [
        ("mission_start", CommandLong::mission_start(0)),
        ("takeoff", takeoff()),
        ("motor_test", motor_test()),
    ];
    for (name, command) in cases {
        let (manager, fake) = one_link().await;
        let t0 = now();
        let first = operator(&manager, command);
        run_until(t0 + Duration::from_millis(300)).await;
        let rtl = operator(&manager, CommandLong::rtl());
        settle_all().await;
        fake.deliver(accepted(RTL));
        assert_eq!(answer(rtl).await, Ok(()), "{name}");
        let repeat = operator(&manager, command);
        assert_eq!(
            answer(repeat).await,
            Err(SendError::RequestInFlight {
                by: Some(QueuedBy::Operator)
            }),
            "{name}"
        );
        assert!(!first.is_finished(), "{name}: the first still waits");
    }
}

/// Spec A-15, A-19. Two boards answer as vehicle 11 on two links and the return's frames are lost.
/// One link is removed: the copies go on to the other while its board shows the first-send state.
#[tokio::test(start_paused = true)]
async fn during_a_conflict_removing_a_link_keeps_the_copies_on_the_other() {
    let net = FakeNet::default();
    let manager = net.manager();
    let (a, b) = (endpoint("10.0.0.1", 14550), endpoint("10.0.0.2", 14550));
    manager
        .add_link(spec(a.clone(), LinkRole::Primary))
        .await
        .unwrap();
    let removed = manager
        .add_link(spec(b.clone(), LinkRole::Primary))
        .await
        .unwrap();
    settle_all().await;
    let (kept, gone) = (net.link(&a), net.link(&b));
    for (fake, uid) in [(&kept, 1), (&gone, 2)] {
        fake.deliver(loiter());
        settle_all().await;
        fake.deliver(autopilot_version(11, uid));
        settle_all().await;
    }
    let t0 = now();
    let _rtl = operator(&manager, CommandLong::rtl());
    settle_all().await;
    gone.deliver(loiter());
    run_until(t0 + Duration::from_millis(500)).await;
    manager.remove_link(removed).await.unwrap();
    beating_until(&kept, t0 + ACK_TIMEOUT).await;
    assert_eq!(
        copies(&kept, RTL),
        [0, 1, 2],
        "the remaining board still shows LOITER"
    );
}

/// Spec A-17, A-22. A refusal for a command already in flight names who queued it: a pad order's
/// pause, a land_here landing. When the key also holds an earlier command kept only for its late
/// ACK, the refusal names the command that blocks, not that one.
#[tokio::test(start_paused = true)]
async fn a_refusal_names_who_queued_the_waiting_command() {
    for (command, by) in [
        (hold(), QueuedBy::PadOrder),
        (CommandLong::land(), QueuedBy::LandHere),
    ] {
        let (manager, _fake) = one_link().await;
        let _internal = queue(&manager, command, by, EarlierCopies::Keep);
        settle_all().await;
        manager
            .stop_resends(sysid(11), Some(MavCommand::from(command)))
            .await;
        assert_eq!(
            answer(operator(&manager, command)).await,
            Err(SendError::RequestInFlight { by: Some(by) }),
            "the operator's repeat arrived after the {by:?} command"
        );
    }

    let (manager, fake) = one_link().await;
    let pad_pause = queue(&manager, hold(), QueuedBy::PadOrder, EarlierCopies::Keep);
    settle_all().await;
    let rtl = operator(&manager, CommandLong::rtl());
    settle_all().await;
    fake.deliver(accepted(RTL));
    assert_eq!(answer(rtl).await, Ok(()));
    let operator_pause = operator(&manager, hold());
    settle_all().await;
    assert!(
        !operator_pause.is_finished(),
        "the operator's pause went out"
    );
    assert_eq!(answer(pad_pause).await, Err(SendError::Superseded));
    let again = queue(&manager, hold(), QueuedBy::PadOrder, EarlierCopies::Keep);
    assert_eq!(
        answer(again).await,
        Err(SendError::RequestInFlight {
            by: Some(QueuedBy::Operator)
        }),
        "the operator's pause blocks, not the pad pause kept for its late ACK"
    );
}
