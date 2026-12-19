use std::time::Instant;

use ops_api::{Airborne, Altitude, Armed, ArmedBasis, Fresh, Stamp, VehicleStatus};
use simi_mavlink::{Mode, ModeCategory};

use crate::fresh::{fresh_value, offline};

/// Armed and higher than this above home is flying. Same threshold as the old GCS.
pub const AIRBORNE_ALT_M: f64 = 1.0;

/// The one verdict of whether the vehicle flies, for every operation that must not run in the
/// air (MIS-22, spec appendix A-1, A-2). `Yes`: the last armed is armed and the last altitude above
/// home is over [`AIRBORNE_ALT_M`], at any age. `No`: a fresh disarmed, or a fresh armed with a
/// fresh altitude at or below it. `Unknown` otherwise. Freshness is read at the caller's `now`.
pub fn airborne(
    armed: &Fresh<(Armed, ArmedBasis)>,
    altitude: &Fresh<Altitude>,
    now: Instant,
) -> Airborne {
    let high = |altitude: &Altitude| altitude.above_home_m > AIRBORNE_ALT_M;
    if matches!(armed.value(), Some((Armed::Armed, _))) && altitude.value().is_some_and(high) {
        return Airborne::Yes;
    }
    match (fresh_value(armed, now), fresh_value(altitude, now)) {
        (Some((Armed::Disarmed, _)), _) => Airborne::No,
        (Some((Armed::Armed, _)), Some(altitude)) if !high(altitude) => Airborne::No,
        _ => Airborne::Unknown,
    }
}

/// The old GCS rule (`backend/telemetry/vehicle_status.py`) applied to fresh observations only.
/// A stale armed, mode or altitude is unknown here, as it is to commands (spec A-2).
pub fn derive_status(
    armed: &Fresh<(Armed, ArmedBasis)>,
    mode: &Fresh<Mode>,
    altitude: &Fresh<Altitude>,
    last_heard: Option<Stamp>,
    now: Instant,
) -> VehicleStatus {
    if offline(last_heard, now) {
        return VehicleStatus::Offline;
    }
    let altitude = fresh_value(altitude, now).map(|altitude| altitude.above_home_m);
    match fresh_value(armed, now) {
        None => VehicleStatus::Unknown,
        // Above the threshold a disarmed vehicle cannot be told apart from one disarmed in the
        // air. Without an altitude it is on its stand before the first position report.
        Some((Armed::Disarmed, _)) if altitude.is_some_and(|alt| alt > AIRBORNE_ALT_M) => {
            VehicleStatus::Unknown
        }
        Some((Armed::Disarmed, _)) => VehicleStatus::Landed,
        Some((Armed::Armed, _)) => match fresh_value(mode, now).and_then(|mode| mode.category()) {
            Some(ModeCategory::Return) => VehicleStatus::Returning,
            Some(ModeCategory::Landing | ModeCategory::Takeoff) => VehicleStatus::Flying,
            _ => match altitude {
                None => VehicleStatus::Unknown,
                Some(alt) if alt > AIRBORNE_ALT_M => VehicleStatus::Flying,
                Some(_) => VehicleStatus::Ready,
            },
        },
    }
}
