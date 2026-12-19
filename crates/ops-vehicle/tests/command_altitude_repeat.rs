//! Spec C-9 with A-17 and A-19. The approval number is part of an altitude request: the same
//! goto with the same number while the first still decides is a repeat, and with another number
//! it is a new request that overtakes the first.

mod support;

use ops_api::{IdentityState, Permit};
use ops_vehicle::{AltM, Command, CommandSource, IssueError, Lat, Lon};
use simi_mavlink::mavlink::dialects::ardupilotmega::{GLOBAL_POSITION_INT_DATA, MavMessage};

use support::*;

const HOME_LAT_E7: i32 = 375_000_000;

fn goto(number: &str) -> Command {
    Command::Goto {
        lat: Lat::new(37.5003).unwrap(),
        lon: Lon::new(127.0).unwrap(),
        alt_m: AltM::new(200.0).unwrap(),
        permit: Some(Permit::new(number, None).unwrap()),
    }
}

#[tokio::test]
async fn a_permit_number_tells_a_repeat_from_a_new_request() {
    let rig = Rig::new();
    let link = FakeControl::default();
    let altitude = FakeAltitude::limit(150);
    let commander = commander_altitude(&rig, &link, &altitude);
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, heartbeat(GUIDED, true));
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

    let read = altitude.hold();
    let first = tokio::spawn({
        let commander = commander.clone();
        async move {
            commander
                .issue(sysid(1), goto("2026-0142"), CommandSource::Operator)
                .await
        }
    });
    settle().await;
    assert!(read.reached(), "the first goto waits in the limit read");

    assert_eq!(
        commander
            .issue(sysid(1), goto("2026-0142"), CommandSource::Operator)
            .await,
        Err(IssueError::Repeat),
        "the same number repeats the request still deciding"
    );

    let second = commander
        .issue(sysid(1), goto("2026-0143"), CommandSource::Operator)
        .await;
    assert!(
        second.is_ok(),
        "another number is a new request: {second:?}"
    );

    read.release();
    assert_eq!(first.await.unwrap(), Err(IssueError::Overtaken));
    assert_eq!(link.sent().len(), 1, "only the second goto went out");
}
