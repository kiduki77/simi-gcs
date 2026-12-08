#![allow(dead_code)]

use std::time::{Duration, Instant, SystemTime};

use ops_api::{
    Altitude, Armed, ArmedBasis, Availabilities, Availability, BoardId, FenceBlock, FenceName,
    Fresh, Heading, Home, IdentityState, LinkId, LinkState, Position, Priority, Profile,
    RouteSummary, Stamp, Sysid, VehicleOrigin, VehicleSnapshot,
};
use ops_vehicle::{Clamp, FenceCheck, FenceRefusal, MoveCheck, MoveRefusal};
use simi_mavlink::{Firmware, Mode, VehicleClass};

pub const ARDUCOPTER: Profile = Profile::Resolved {
    firmware: Firmware::ArduPilot,
    class: VehicleClass::Multicopter,
};
pub const ARDUPLANE: Profile = Profile::Resolved {
    firmware: Firmware::ArduPilot,
    class: VehicleClass::FixedWing,
};
pub const PX4: Profile = Profile::Resolved {
    firmware: Firmware::Px4,
    class: VehicleClass::Multicopter,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Age {
    Fresh,
    Stale,
}

/// A snapshot taken 10 s after `base`. A fresh field was observed at that moment, a stale one at
/// `base`, 10 s earlier.
#[derive(Debug, Clone)]
pub struct Snap {
    base: Stamp,
    snapshot: VehicleSnapshot,
}

impl Snap {
    pub fn new(profile: Profile) -> Self {
        let base = Stamp {
            wall: SystemTime::now(),
            mono: Instant::now(),
        };
        let updated = at(base, Age::Fresh);
        let mut snapshot = VehicleSnapshot::unobserved(
            Sysid::new(1).unwrap(),
            VehicleOrigin::Real,
            LinkState::Alive {
                route: RouteSummary {
                    link: LinkId::new(1),
                    autopilot_component: 1,
                    priority: Priority(10),
                    signed: false,
                },
                last_heartbeat: updated,
            },
            IdentityState::Ok,
            Availabilities::from_fn(|_| Availability::Allowed),
            updated,
        );
        snapshot.profile = profile;
        Self { base, snapshot }
    }

    /// An ArduCopter flying in GUIDED at 20 m, everything fresh.
    pub fn flying() -> Self {
        Self::new(ARDUCOPTER)
            .armed(Armed::Armed, Age::Fresh)
            .alt(20.0, Age::Fresh)
            .mode(ARDUCOPTER, "GUIDED", Age::Fresh)
            .position(Age::Fresh)
            .heading(90.0, Age::Fresh)
    }

    fn at(&self, age: Age) -> Stamp {
        at(self.base, age)
    }

    pub fn armed(mut self, armed: Armed, age: Age) -> Self {
        self.snapshot.armed = Fresh::observed((armed, ArmedBasis::Telemetry), self.at(age));
        self
    }

    pub fn armed_unknown(mut self) -> Self {
        self.snapshot.armed = Fresh::unknown();
        self
    }

    pub fn alt(mut self, above_home_m: f64, age: Age) -> Self {
        self.snapshot.altitude = Fresh::observed(Altitude { above_home_m }, self.at(age));
        self
    }

    pub fn alt_unknown(mut self) -> Self {
        self.snapshot.altitude = Fresh::unknown();
        self
    }

    pub fn mode(self, profile: Profile, name: &str, age: Age) -> Self {
        let mode = profile.mode_table().unwrap().by_name(name).unwrap();
        self.mode_value(Mode::Known(mode), age)
    }

    pub fn mode_value(mut self, mode: Mode, age: Age) -> Self {
        self.snapshot.mode = Fresh::observed(mode, self.at(age));
        self
    }

    pub fn position(self, age: Age) -> Self {
        self.position_at(37.5, 127.0, age)
    }

    pub fn position_at(mut self, lat_deg: f64, lon_deg: f64, age: Age) -> Self {
        self.snapshot.position = Fresh::observed(Position { lat_deg, lon_deg }, self.at(age));
        self
    }

    pub fn position_unknown(mut self) -> Self {
        self.snapshot.position = Fresh::unknown();
        self
    }

    pub fn heading(mut self, deg: f64, age: Age) -> Self {
        self.snapshot.heading = Fresh::observed(Heading { deg }, self.at(age));
        self
    }

    pub fn heading_unknown(mut self) -> Self {
        self.snapshot.heading = Fresh::unknown();
        self
    }

    pub fn home(mut self, amsl_m: f64) -> Self {
        self.snapshot.home = Some(Home {
            position: Position {
                lat_deg: 37.5,
                lon_deg: 127.0,
            },
            amsl_m,
        });
        self
    }

    pub fn profile(mut self, profile: Profile) -> Self {
        self.snapshot.profile = profile;
        self
    }

    pub fn identity(mut self, identity: IdentityState) -> Self {
        self.snapshot.identity = identity;
        self
    }

    pub fn link(mut self, link: LinkState) -> Self {
        self.snapshot.link = link;
        self
    }

    pub fn build(self) -> VehicleSnapshot {
        self.snapshot
    }
}

fn at(base: Stamp, age: Age) -> Stamp {
    match age {
        Age::Stale => base,
        Age::Fresh => Stamp {
            wall: base.wall + Duration::from_secs(10),
            mono: base.mono + Duration::from_secs(10),
        },
    }
}

pub fn conflict() -> IdentityState {
    IdentityState::Conflict {
        links: vec![LinkId::new(1), LinkId::new(2)],
    }
}

pub fn restricted(routable: Vec<LinkId>) -> IdentityState {
    IdentityState::Restricted {
        kept: BoardId::Uid(7),
        routable,
    }
}

/// Fences validation can be run against in tests.
#[derive(Debug, Clone)]
pub enum TestFences {
    NotLoaded,
    /// Read, and no fence touches any move.
    None,
    Blocks(FenceName),
    /// Pulls every target to this point.
    Clamps(Position, FenceName),
}

impl FenceCheck for TestFences {
    fn moves(&self) -> Option<&dyn MoveCheck> {
        match self {
            Self::NotLoaded => None,
            _ => Some(self),
        }
    }
}

impl MoveCheck for TestFences {
    fn applies_to(&self, _: Sysid) -> bool {
        matches!(self, Self::Blocks(_) | Self::Clamps(..))
    }

    fn check_move(
        &self,
        _: Sysid,
        _: Option<Position>,
        target: Position,
    ) -> Result<Option<Clamp>, MoveRefusal> {
        match self {
            Self::NotLoaded | Self::None => Ok(None),
            Self::Blocks(fence) => Err(MoveRefusal::Fence(FenceRefusal {
                fence: fence.clone(),
                why: FenceBlock::PathCrosses,
            })),
            Self::Clamps(applied, fence) => Ok(Some(Clamp {
                requested: target,
                applied: *applied,
                fence: fence.clone(),
            })),
        }
    }
}

pub fn fence(name: &str) -> FenceName {
    FenceName::new(name).unwrap()
}
