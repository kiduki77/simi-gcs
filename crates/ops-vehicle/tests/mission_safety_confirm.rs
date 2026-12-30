//! G4-22 with design 111: a mission entry runs the safety check first, and its telemetry
//! confirmation window starts when it is sent after the check, not when it arrived.

mod support;

use std::time::Duration;

use ops_api::{IdentityState, SendError};
use ops_vehicle::{Command, CommandSource, IssueError, ModeName};
use simi_mavlink::mavlink::dialects::ardupilotmega::{GLOBAL_POSITION_INT_DATA, MavMessage};
use support::*;

const HOME_LAT_E7: i32 = 375_000_000;
const AUTO: u32 = 3;

fn set_mode_auto() -> Command {
    Command::SetMode {
        mode: ModeName::new("AUTO").unwrap(),
    }
}

/// The check takes 10 s, longer than the confirmation window, and the mode change's ACK is lost.
/// The vehicle shows AUTO a second after the send, so telemetry confirms it.
#[tokio::test(start_paused = true)]
async fn mission_entry_window_starts_at_send() {
    let rig = Rig::new();
    rig.identity(1, IdentityState::Ok);
    let pulse = rig.pulse(L1, 1, GUIDED);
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
    let _mission = rig.mission_reports(&link, 1, 5);
    settle().await;
    let safety = FakeSafety::default();
    let release = safety.hold();
    let commander = commander_safety(&rig, &link, None, &safety);
    link.answer(Some(Err(SendError::NoAck)));

    let entry = tokio::spawn({
        let commander = commander.clone();
        async move {
            commander
                .issue(sysid(1), set_mode_auto(), CommandSource::Operator)
                .await
                .map(drop)
        }
    });
    settle().await;
    assert_eq!(safety.calls().len(), 1, "the check runs first");
    tokio::time::advance(Duration::from_secs(10)).await;
    settle().await;
    assert!(link.sent().is_empty(), "nothing goes out during the check");

    release.notify_one();
    settle().await;
    assert_eq!(
        link.sent().len(),
        1,
        "the mode change goes out after the check"
    );
    tokio::time::advance(Duration::from_secs(1)).await;
    pulse.set(AUTO);
    tokio::time::advance(Duration::from_secs(2)).await;
    settle().await;
    let result: Result<(), IssueError> = entry.await.unwrap();
    assert_eq!(result, Ok(()), "telemetry after the send confirms it");
}
