//! #125, S27, S28. Between the two frames of an ArduCopter mission start the request holds no
//! turn and no waiting place: a photo request goes out between them without taking the start's
//! place, and the start frame takes the turn again even when the lane's waiting places are full.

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
const BRAKE: u32 = 17;
/// `LANE_WAITING_MAX`.
const WAITING_MAX: usize = 16;

fn issue_later(commander: &Commander, command: Command) -> JoinHandle<Result<(), IssueError>> {
    let commander = commander.clone();
    tokio::spawn(async move {
        commander
            .issue(sysid(1), command, CommandSource::Operator)
            .await
            .map(drop)
    })
}

fn commands(link: &FakeControl) -> Vec<MavCmd> {
    link.messages()
        .into_iter()
        .map(|message| match message {
            MavMessage::COMMAND_LONG(c) => c.command,
            other => panic!("not a long command: {other:?}"),
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a19_a_start_between_frames_holds_no_waiting_place() {
    let rig = Rig::new();
    rig.identity(1, IdentityState::Ok);
    let _pulse = rig.pulse(L1, 1, BRAKE);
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
    settle().await;
    let link = FakeControl::default();
    let item = link.answer_held(Some(Ok(())));
    let commander = commander(&rig, &link, None);

    let started = issue_later(
        &commander,
        Command::MissionStart {
            first_item: ItemNo(0),
        },
    );
    tokio::time::timeout(Duration::from_secs(60), link.until_queued(1))
        .await
        .expect("the item frame went out");

    // A photo request holds the turn in its queueing while the waiting places fill up.
    let queueing = link.hold_queue(sysid(1));
    let photo = issue_later(&commander, Command::Capture);
    tokio::time::timeout(Duration::from_secs(60), queueing.until_reached())
        .await
        .expect("the photo reached the link");
    let waiting: Vec<_> = (0..WAITING_MAX)
        .map(|_| issue_later(&commander, Command::Capture))
        .collect();
    settle().await;
    assert_eq!(
        issue_later(&commander, Command::Capture).await.unwrap(),
        Err(IssueError::Busy),
        "every waiting place is taken"
    );

    item.release();
    settle().await;
    queueing.release();
    assert_eq!(photo.await.unwrap(), Ok(()));
    for request in waiting {
        assert_eq!(request.await.unwrap(), Ok(()));
    }
    assert_eq!(
        started.await.unwrap(),
        Ok(()),
        "a photo takes no place in the order, and the start frame needs no waiting place"
    );
    let sent = commands(&link);
    assert_eq!(sent.first(), Some(&MavCmd::MAV_CMD_DO_SET_MISSION_CURRENT));
    assert_eq!(sent.last(), Some(&MavCmd::MAV_CMD_MISSION_START));
    assert_eq!(
        sent.iter()
            .filter(|command| **command == MavCmd::MAV_CMD_IMAGE_START_CAPTURE)
            .count(),
        1 + WAITING_MAX
    );
}
