//! G4-09 design row B8a, first half: only the kept board's HOME_POSITION is the vehicle's home.

use ops_api::{BoardId, IdentityState, LinkId, MavlinkFrame, Stamp, Sysid};
use simi_mavlink::mavlink::MavHeader;
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    HEARTBEAT_DATA, HOME_POSITION_DATA, MavMessage,
};

use super::home_reading;

const KEPT: LinkId = LinkId::new(1);
const DROPPED: LinkId = LinkId::new(2);

fn sysid(value: u8) -> Sysid {
    Sysid::new(value).unwrap()
}

fn frame(link: LinkId, system_id: u8, component_id: u8, message: MavMessage) -> MavlinkFrame {
    MavlinkFrame {
        link,
        header: MavHeader {
            system_id: u32::from(system_id),
            component_id,
            sequence: 0,
        },
        message,
        signed: false,
        received: Stamp::now(),
    }
}

/// HOME_POSITION at 37.5 N 127.44 E, 100 m above sea level, from component 1 of sysid 1.
fn home_on(link: LinkId) -> MavlinkFrame {
    home_from(link, 1, 1)
}

fn home_from(link: LinkId, system_id: u8, component_id: u8) -> MavlinkFrame {
    let home = HOME_POSITION_DATA {
        latitude: 375_000_000,
        longitude: 1_274_400_000,
        altitude: 100_000,
        ..HOME_POSITION_DATA::DEFAULT
    };
    frame(
        link,
        system_id,
        component_id,
        MavMessage::HOME_POSITION(home),
    )
}

fn is_home(reading: Option<(ops_mission::plan::PlanPoint, f64)>) -> bool {
    reading.is_some_and(|(at, amsl_m)| {
        (at.lat_deg - 37.5).abs() < 1e-9
            && (at.lon_deg - 127.44).abs() < 1e-9
            && (amsl_m - 100.0).abs() < 1e-9
    })
}

#[test]
fn c7_home_from_dropped_board_is_ignored() {
    let restricted = IdentityState::Restricted {
        kept: BoardId::Uid(7),
        routable: vec![KEPT],
    };
    assert!(is_home(home_reading(&home_on(KEPT), sysid(1), &restricted)));
    assert_eq!(
        home_reading(&home_on(DROPPED), sysid(1), &restricted),
        None,
        "the dropped board's home"
    );
    assert_eq!(
        home_reading(&home_from(KEPT, 1, 191), sysid(1), &restricted),
        None,
        "not the autopilot"
    );
    assert_eq!(
        home_reading(&home_from(KEPT, 2, 1), sysid(1), &restricted),
        None,
        "another vehicle"
    );
    let conflict = IdentityState::Conflict {
        links: vec![KEPT, DROPPED],
    };
    assert_eq!(
        home_reading(&home_on(KEPT), sysid(1), &conflict),
        None,
        "either board may be speaking"
    );
    assert_eq!(
        home_reading(
            &home_on(KEPT),
            sysid(1),
            &IdentityState::Restricted {
                kept: BoardId::Uid(7),
                routable: Vec::new(),
            }
        ),
        None,
        "no link carries the kept board"
    );
    assert!(is_home(home_reading(
        &home_on(DROPPED),
        sysid(1),
        &IdentityState::Ok
    )));
    let heartbeat = frame(KEPT, 1, 1, MavMessage::HEARTBEAT(HEARTBEAT_DATA::DEFAULT));
    assert_eq!(home_reading(&heartbeat, sysid(1), &IdentityState::Ok), None);
}
