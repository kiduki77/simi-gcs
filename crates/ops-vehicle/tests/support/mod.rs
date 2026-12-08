#![allow(dead_code)]

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use ops_api::{
    IdentityState, LinkId, LinkState, MavlinkFrame, Priority, RouteSummary, Stamp, Sysid,
    VehicleSnapshot, VehicleStates,
};
use ops_vehicle::{Fences, Fleet, LinkView, LinkViews};
use simi_mavlink::mavlink::MavHeader;
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    GLOBAL_POSITION_INT_DATA, HEARTBEAT_DATA, HOME_POSITION_DATA, MavAutopilot, MavMessage,
    MavModeFlag, MavType,
};
use tokio::sync::{broadcast, watch};

pub const L1: LinkId = LinkId::new(1);
pub const L2: LinkId = LinkId::new(2);
pub const GUIDED: u32 = 4;

pub fn sysid(value: u8) -> Sysid {
    Sysid::new(value).unwrap()
}

/// The time the fleet's actors read, so a paused test clock moves both.
pub fn now() -> Stamp {
    Stamp {
        wall: SystemTime::now(),
        mono: tokio::time::Instant::now().into_std(),
    }
}

pub struct Rig {
    pub frames: broadcast::Sender<MavlinkFrame>,
    pub links: watch::Sender<LinkViews>,
    pub fences: watch::Sender<Fences>,
    pub fleet: Fleet,
}

impl Rig {
    pub fn new() -> Self {
        let (frames, frames_rx) = broadcast::channel(4_096);
        let (links, links_rx) = watch::channel(LinkViews::new());
        let (fences, fences_rx) = watch::channel(Fences::NotLoaded);
        let fleet = Fleet::spawn(frames_rx, links_rx, LinkViews::clone, fences_rx);
        Self {
            frames,
            links,
            fences,
            fleet,
        }
    }

    pub fn identity(&self, id: u8, identity: IdentityState) {
        self.links.send_modify(|views| {
            views.insert(
                sysid(id),
                LinkView {
                    link: alive(),
                    identity,
                },
            );
        });
    }

    pub fn send(&self, link: LinkId, id: u8, message: MavMessage) {
        self.send_from(link, id, 1, message);
    }

    pub fn send_from(&self, link: LinkId, id: u8, component: u8, message: MavMessage) {
        self.frames
            .send(MavlinkFrame {
                link,
                header: MavHeader {
                    system_id: u32::from(id),
                    component_id: component,
                    sequence: 0,
                },
                message,
                signed: false,
                received: now(),
            })
            .unwrap();
    }

    pub fn snapshot(&self, id: u8) -> Option<Arc<VehicleSnapshot>> {
        self.fleet.snapshot(sysid(id))
    }

    pub fn vehicle(&self, id: u8) -> Arc<VehicleSnapshot> {
        self.snapshot(id).expect("vehicle in the fleet")
    }
}

/// Lets every spawned task run to idle without moving the clock.
pub async fn settle() {
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
}

pub async fn advance(by: Duration) {
    tokio::time::advance(by).await;
    settle().await;
}

pub fn alive() -> LinkState {
    LinkState::Alive {
        route: RouteSummary {
            link: L1,
            autopilot_component: 1,
            priority: Priority(10),
            signed: false,
        },
        last_heartbeat: now(),
    }
}

pub fn heartbeat(custom_mode: u32, armed: bool) -> MavMessage {
    let mut base_mode = MavModeFlag::MAV_MODE_FLAG_CUSTOM_MODE_ENABLED;
    if armed {
        base_mode |= MavModeFlag::MAV_MODE_FLAG_SAFETY_ARMED;
    }
    MavMessage::HEARTBEAT(HEARTBEAT_DATA {
        custom_mode,
        mavtype: MavType::MAV_TYPE_QUADROTOR,
        autopilot: MavAutopilot::MAV_AUTOPILOT_ARDUPILOTMEGA,
        base_mode,
        ..HEARTBEAT_DATA::DEFAULT
    })
}

/// A position report `lat_e7` north, 20 m above home.
pub fn position(lat_e7: i32) -> MavMessage {
    MavMessage::GLOBAL_POSITION_INT(GLOBAL_POSITION_INT_DATA {
        lat: lat_e7,
        lon: 1_270_000_000,
        relative_alt: 20_000,
        hdg: 9_000,
        ..GLOBAL_POSITION_INT_DATA::DEFAULT
    })
}

pub fn home(lat_e7: i32) -> MavMessage {
    MavMessage::HOME_POSITION(HOME_POSITION_DATA {
        latitude: lat_e7,
        longitude: 1_270_000_000,
        altitude: 38_000,
        ..HOME_POSITION_DATA::DEFAULT
    })
}

pub fn lat_e7(snapshot: &VehicleSnapshot) -> Option<i64> {
    snapshot
        .position
        .value()
        .map(|position| (position.lat_deg * 1e7).round() as i64)
}
