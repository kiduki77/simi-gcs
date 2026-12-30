//! #136, the implementer's rows of design section 3. A resume that runs on from the item it
//! stopped at, or from a later one, passes; a refused frame is not judged by its item; and a pad
//! order sends its member no pause while the resume's item is still being judged.

mod support;

use std::time::Duration;

use ops_api::{IdentityState, SendError, VehicleResult};
use ops_vehicle::{Command, CommandOutcome, CommandSource, Commander, IssueError, Layer};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    GLOBAL_POSITION_INT_DATA, MISSION_CURRENT_DATA, MavCmd, MavMessage, MissionState,
};
use support::*;
use tokio::task::JoinHandle;

const HOME_LAT_E7: i32 = 375_000_000;
const AUTO: u32 = 3;
const BRAKE: u32 = 17;
const AFTER_THE_ANSWER: Duration = Duration::from_millis(100);

fn mission(seq: u16, mission_state: MissionState) -> MavMessage {
    MavMessage::MISSION_CURRENT(MISSION_CURRENT_DATA {
        seq,
        total: 8,
        mission_state,
        ..MISSION_CURRENT_DATA::DEFAULT
    })
}

fn running(seq: u16) -> MavMessage {
    mission(seq, MissionState::MISSION_STATE_ACTIVE)
}

fn stopped(seq: u16) -> MavMessage {
    mission(seq, MissionState::MISSION_STATE_NOT_STARTED)
}

fn report(alt_m: f64) -> MavMessage {
    MavMessage::GLOBAL_POSITION_INT(GLOBAL_POSITION_INT_DATA {
        lat: HOME_LAT_E7,
        lon: 1_270_000_000,
        relative_alt: (alt_m * 1000.0) as i32,
        hdg: 9_000,
        ..GLOBAL_POSITION_INT_DATA::DEFAULT
    })
}

async fn flying(rig: &Rig, id: u8, custom_mode: u32, alt_m: f64) -> Pulse {
    rig.identity(id, IdentityState::Ok);
    let pulse = rig.pulse(L1, id, custom_mode);
    rig.send(L1, id, home(HOME_LAT_E7));
    rig.send(L1, id, report(alt_m));
    settle().await;
    pulse
}

fn issue(
    commander: &Commander,
    command: Command,
) -> JoinHandle<Result<CommandOutcome, IssueError>> {
    let commander = commander.clone();
    tokio::spawn(async move {
        commander
            .issue(sysid(1), command, CommandSource::Operator)
            .await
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

#[tokio::test(start_paused = true)]
async fn continue_past_the_paused_item_passes() {
    let rig = Rig::new();
    let _pulse = flying(&rig, 1, BRAKE, 20.0).await;
    rig.send(L1, 1, stopped(5));
    settle().await;
    let link = FakeControl::default();
    let resume = issue(&commander(&rig, &link, None), Command::Continue);
    link.until_queued(1).await;
    advance(AFTER_THE_ANSWER).await;
    rig.send(L1, 1, running(6));
    settle().await;
    resume
        .await
        .unwrap()
        .expect("a later item is a resume, not a restart");
}

#[tokio::test(start_paused = true)]
async fn continue_in_auto_passes_at_its_item() {
    let rig = Rig::new();
    let _pulse = flying(&rig, 1, AUTO, 20.0).await;
    rig.send(L1, 1, running(5));
    settle().await;
    let link = FakeControl::default();
    let resume = issue(&commander(&rig, &link, None), Command::Continue);
    link.until_queued(1).await;
    advance(AFTER_THE_ANSWER).await;
    rig.send(L1, 1, running(5));
    settle().await;
    resume
        .await
        .unwrap()
        .expect("the running mission's next report shows the same item");
}

#[tokio::test(start_paused = true)]
async fn refused_continue_is_not_judged_by_its_item() {
    let rig = Rig::new();
    let _pulse = flying(&rig, 1, BRAKE, 20.0).await;
    rig.send(L1, 1, stopped(5));
    settle().await;
    let link = FakeControl::default();
    let denied = SendError::VehicleRejected(VehicleResult::Denied);
    link.answer(Some(Err(denied)));
    let resume = issue(&commander(&rig, &link, None), Command::Continue);
    let before = tokio::time::Instant::now();
    assert_eq!(resume.await.unwrap(), Err(IssueError::Send(denied)));
    assert_eq!(
        tokio::time::Instant::now(),
        before,
        "the refusal answers without waiting for an item"
    );
}

/// The member's resume stays in flight while its item is judged, so the order sends it neither
/// a second resume nor a pause, even when the layer above comes back into the way.
#[tokio::test(start_paused = true)]
async fn pad_order_sends_nothing_more_while_the_item_is_judged() {
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    let mut pulses = Vec::new();
    for id in 1..=2 {
        pulses.push(flying(&rig, id, GUIDED, 5.0).await);
    }
    let layers = [(1, 60.0), (2, 40.0)].map(|(id, layer_m)| Layer {
        sysid: sysid(id),
        layer_m,
    });
    commander.register_pad_order(&layers, 15.0);
    settle().await;

    let reports = |alts_m: [f64; 2]| {
        for (id, alt_m) in (1..=2).zip(alts_m) {
            rig.send(L1, id, report(alt_m));
        }
    };
    reports([45.0, 38.0]);
    settle().await;
    assert_eq!(set_modes(&link, 2), [BRAKE], "2 held under 1");
    pulses[1].set(BRAKE);
    rig.send(L1, 2, stopped(5));
    reports([56.0, 38.0]);
    settle().await;
    link.until_queued(2).await;
    assert_eq!(set_modes(&link, 2), [BRAKE, AUTO], "the order resumes 2");

    for alts_m in [[56.0, 38.0], [45.0, 38.0]] {
        for _ in 0..10 {
            reports(alts_m);
            rig.send(L1, 2, stopped(5));
            advance(AFTER_THE_ANSWER).await;
        }
    }
    assert_eq!(
        set_modes(&link, 2),
        [BRAKE, AUTO],
        "neither a second resume nor a pause while the resume's item is judged"
    );
}
