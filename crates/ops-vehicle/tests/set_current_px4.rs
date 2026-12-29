//! G4-12 r6, appendix A judgement step 6. PX4 refuses DO_SET_MISSION_CURRENT (224) as unsupported,
//! so an operator set_current to PX4 is one MISSION_SET_CURRENT, which MISSION_CURRENT confirms.

mod support;

use ops_api::{IdentityState, MissionError, SendError};
use ops_vehicle::{Command, CommandSource, Commander, IssueError, ItemNo};
use simi_mavlink::mavlink::dialects::ardupilotmega::{GLOBAL_POSITION_INT_DATA, MavMessage};
use support::*;

const HOME_LAT_E7: i32 = 375_000_000;
const PX4_LOITER: u32 = (4 << 16) | (3 << 24);

async fn set_current(commander: &Commander, item: u16) -> Result<(), IssueError> {
    commander
        .issue(
            sysid(1),
            Command::SetCurrent { item: ItemNo(item) },
            CommandSource::Operator,
        )
        .await
        .map(drop)
}

/// A PX4 flying in LOITER at item 5. Keep the pulse alive for the test.
async fn px4(rig: &Rig) -> Pulse {
    rig.identity(1, IdentityState::Ok);
    let pulse = rig.pulse_px4(L1, 1, PX4_LOITER);
    rig.send(L1, 1, home(HOME_LAT_E7));
    rig.send(
        L1,
        1,
        MavMessage::GLOBAL_POSITION_INT(GLOBAL_POSITION_INT_DATA {
            lat: HOME_LAT_E7,
            lon: 1_270_000_000,
            relative_alt: 20_000,
            ..GLOBAL_POSITION_INT_DATA::DEFAULT
        }),
    );
    rig.send(L1, 1, mission_at(5));
    settle().await;
    pulse
}

#[tokio::test(start_paused = true)]
async fn px4_set_current_is_one_mission_set_current_confirmed_by_mission_current() {
    let rig = Rig::new();
    let _pulse = px4(&rig).await;
    let link = FakeControl::default();
    let transfer = FakeTransfer::taking(&rig, L1);
    let commander = commander_transfer(&rig, &link, &FakeSafety::default(), &transfer);

    assert_eq!(set_current(&commander, 3).await, Ok(()));
    assert_eq!(transfer.calls(), [(sysid(1), 3)], "one MISSION_SET_CURRENT");
    assert!(
        link.sent().is_empty(),
        "no command goes out: PX4 refuses DO_SET_MISSION_CURRENT"
    );
}

#[tokio::test(start_paused = true)]
async fn px4_set_current_that_mission_current_never_shows_answers_no_ack() {
    let rig = Rig::new();
    let _pulse = px4(&rig).await;
    let link = FakeControl::default();
    let transfer = FakeTransfer::default();
    let commander = commander_transfer(&rig, &link, &FakeSafety::default(), &transfer);

    assert_eq!(
        set_current(&commander, 3).await,
        Err(IssueError::Send(SendError::NoAck))
    );
    assert_eq!(transfer.calls(), [(sysid(1), 3)]);
    assert!(link.sent().is_empty());
}

#[tokio::test(start_paused = true)]
async fn px4_set_current_while_a_transfer_holds_the_mission_slot_is_busy() {
    let rig = Rig::new();
    let _pulse = px4(&rig).await;
    let link = FakeControl::default();
    let transfer = FakeTransfer::taking(&rig, L1);
    transfer.fail(MissionError::Busy);
    let commander = commander_transfer(&rig, &link, &FakeSafety::default(), &transfer);

    assert_eq!(set_current(&commander, 3).await, Err(IssueError::Busy));
    assert!(link.sent().is_empty());
}
