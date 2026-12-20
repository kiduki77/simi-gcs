//! The server's own command sequencers (spec OPS-09, FLT-11, MIS-26): land_here waits for a goto
//! to arrive and lands, a pad order holds vehicles so that they climb and land in layer order, and
//! a resume flies a landed PX4 vehicle's mission again from the item judged. Each
//! waits on the fleet `watch` and issues through the [`Commander`](crate::Commander) with its own
//! [`CommandSource`](crate::CommandSource).

pub mod http;
pub(crate) mod land_here;
pub(crate) mod pad_order;
pub(crate) mod resume;

use std::time::Instant;

use ops_api::{Armed, MissionCurrent, Position, VehicleSnapshot};
use simi_mavlink::{Firmware, ModeCategory, Profile};

use crate::fresh::fresh_value;

const METRES_PER_DEGREE_LAT: f64 = 111_320.0;

/// Horizontal distance on an equirectangular approximation, as the old sequencers measured it.
pub(crate) fn horizontal_distance_m(from: Position, to: Position) -> f64 {
    let north = (to.lat_deg - from.lat_deg) * METRES_PER_DEGREE_LAT;
    let east =
        (to.lon_deg - from.lon_deg) * METRES_PER_DEGREE_LAT * from.lat_deg.to_radians().cos();
    north.hypot(east)
}

/// What a sequencer may read of one vehicle at one instant: fresh values only, and nothing at
/// all from a vehicle whose observations are not trusted (spec A-15).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Seen {
    pub armed: Option<Armed>,
    /// The last armed value however old, for a vehicle that went quiet after landing.
    pub armed_last: Option<Armed>,
    pub alt_m: Option<f64>,
    pub position: Option<Position>,
    pub speed: Speed,
    pub mode: Option<ModeCategory>,
    pub mission: Option<MissionProgress>,
    pub home: Option<Position>,
}

/// Where a vehicle is in a mission of at least two items, in MISSION_CURRENT's numbering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MissionProgress {
    pub seq: u16,
    /// The number of the last item.
    pub last: u16,
}

impl MissionProgress {
    /// ArduPilot keeps home as item 0 and leaves it out of `total`, so its items are numbered
    /// 1 to `total`; PX4 numbers them 0 to `total - 1`.
    fn of(mission: MissionCurrent, profile: Profile) -> Option<Self> {
        let total = mission.total.filter(|total| *total >= 2)?;
        let last = match profile {
            Profile::Resolved {
                firmware: Firmware::ArduPilot,
            } => total,
            Profile::Resolved {
                firmware: Firmware::Px4,
            } => total - 1,
            Profile::Unresolved | Profile::Unsupported { .. } => return None,
        };
        Some(Self {
            seq: mission.seq,
            last,
        })
    }
}

/// Ground speed: never reported is unknown, which is not the same as reported long ago.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) enum Speed {
    #[default]
    Unknown,
    Stale,
    Fresh(f64),
}

impl Seen {
    pub fn of(vehicle: &VehicleSnapshot, now: Instant) -> Self {
        if !vehicle.identity.observations_trusted() {
            return Self::default();
        }
        let speed = match (
            vehicle.velocity.value(),
            fresh_value(&vehicle.velocity, now),
        ) {
            (_, Some(v)) => Speed::Fresh(v.ground_mps),
            (Some(_), None) => Speed::Stale,
            (None, _) => Speed::Unknown,
        };
        Self {
            armed: fresh_value(&vehicle.armed, now).map(|(armed, _)| *armed),
            armed_last: vehicle.armed.value().map(|(armed, _)| *armed),
            alt_m: fresh_value(&vehicle.altitude, now).map(|alt| alt.above_home_m),
            position: fresh_value(&vehicle.position, now).copied(),
            speed,
            mode: fresh_value(&vehicle.mode, now).and_then(|mode| mode.category()),
            mission: fresh_value(&vehicle.mission, now)
                .and_then(|mission| MissionProgress::of(*mission, vehicle.profile)),
            home: vehicle.home.map(|home| home.position),
        }
    }
}

#[cfg(test)]
mod tests {
    use ops_api::MissionState;

    use super::*;

    #[test]
    fn the_last_item_follows_each_firmware_numbering() {
        let profile = |firmware| Profile::Resolved { firmware };
        // Home, takeoff, waypoint, land: ArduPilot says total 3 and lands on item 3.
        let ardupilot = MissionProgress::of(
            MissionCurrent {
                seq: 1,
                total: Some(3),
                state: MissionState::Unknown,
            },
            profile(Firmware::ArduPilot),
        );
        assert_eq!(ardupilot, Some(MissionProgress { seq: 1, last: 3 }));
        let px4 = MissionProgress::of(
            MissionCurrent {
                seq: 1,
                total: Some(3),
                state: MissionState::Unknown,
            },
            profile(Firmware::Px4),
        );
        assert_eq!(px4, Some(MissionProgress { seq: 1, last: 2 }));
        let one_item = MissionCurrent {
            seq: 0,
            total: Some(1),
            state: MissionState::Unknown,
        };
        assert_eq!(MissionProgress::of(one_item, profile(Firmware::Px4)), None);
        let unknown = MissionCurrent {
            seq: 1,
            total: Some(3),
            state: MissionState::Unknown,
        };
        assert_eq!(MissionProgress::of(unknown, Profile::Unresolved), None);
    }

    #[test]
    fn distance_matches_the_old_approximation() {
        let a = Position {
            lat_deg: 37.5,
            lon_deg: 127.0,
        };
        let north = Position {
            lat_deg: 37.5 + 0.0005,
            ..a
        };
        assert!((horizontal_distance_m(a, north) - 55.66).abs() < 0.01);
        let east = Position {
            lon_deg: 127.0 + 0.001,
            ..a
        };
        let expected = 111.32 * 37.5f64.to_radians().cos();
        assert!((horizontal_distance_m(a, east) - expected).abs() < 1e-6);
    }
}
