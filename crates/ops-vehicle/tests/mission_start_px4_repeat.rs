//! #126 M53 (spec A-17). The same PX4 start again, while the first one waits for MISSION_CURRENT to
//! show its item, is a repeat: it answers `request_in_flight`, sends no second MISSION_SET_CURRENT,
//! stops no copies, and leaves the first start to go on.

mod support;

use std::time::Duration;

use ops_api::IdentityState;
use ops_vehicle::{Command, CommandSource, Commander, IssueError, ItemNo};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    GLOBAL_POSITION_INT_DATA, MavCmd, MavMessage,
};
use support::*;
use tokio::task::JoinHandle;

const HOME_LAT_E7: i32 = 375_000_000;
const PX4_LOITER: u32 = (4 << 16) | (3 << 24);

async fn start(commander: &Commander, first_item: u16) -> Result<(), IssueError> {
    commander
        .issue(
            sysid(1),
            Command::MissionStart {
                first_item: ItemNo(first_item),
            },
            CommandSource::Operator,
        )
        .await
        .map(drop)
}

fn start_later(commander: &Commander, first_item: u16) -> JoinHandle<Result<(), IssueError>> {
    let commander = commander.clone();
    tokio::spawn(async move { start(&commander, first_item).await })
}

fn stops(link: &FakeControl) -> usize {
    link.calls()
        .iter()
        .filter(|call| matches!(call, Call::Stop { .. }))
        .count()
}

fn mission_modes(link: &FakeControl) -> usize {
    link.messages()
        .iter()
        .filter(|message| {
            matches!(message, MavMessage::COMMAND_LONG(c)
                if c.command == MavCmd::MAV_CMD_DO_SET_MODE && (c.param2, c.param3) == (4.0, 4.0))
        })
        .count()
}

#[tokio::test(start_paused = true)]
async fn a17_the_same_px4_start_between_steps_is_a_repeat() {
    for first_item in [0, 3] {
        let rig = Rig::new();
        rig.identity(1, IdentityState::Ok);
        let _pulse = rig.pulse_px4(L1, 1, PX4_LOITER);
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
        let link = FakeControl::default();
        let transfer = FakeTransfer::default();
        let commander = commander_transfer(&rig, &link, &FakeSafety::default(), &transfer);

        let first = start_later(&commander, first_item);
        tokio::time::timeout(Duration::from_secs(60), transfer.until_called(1))
            .await
            .expect("the first MISSION_SET_CURRENT");
        let stopped = stops(&link);
        assert_eq!(
            start(&commander, first_item).await,
            Err(IssueError::Repeat),
            "first_item {first_item}"
        );
        assert_eq!(stops(&link), stopped, "a repeat stops no copies");
        assert_eq!(transfer.calls(), [(sysid(1), first_item)], "one message");
        assert!(link.sent().is_empty(), "no start frame yet");

        rig.send(L1, 1, mission_at(first_item));
        assert_eq!(first.await.unwrap(), Ok(()), "first_item {first_item}");
        assert_eq!(mission_modes(&link), 1, "first_item {first_item}");
    }
}
