//! The snapshot's availability: the verb verdict of [`validate`](super::validate::validate) for
//! every verb, so the screen shows what issuing would decide (spec OPS-07).

use std::time::Instant;

use ops_api::{Availabilities, Availability, VehicleSnapshot};

use crate::command::validate::{FenceCheck, Reading, verdict};

/// Ignores `vehicle.availability`, so it can fill a snapshot built without one.
pub fn availability(
    vehicle: &VehicleSnapshot,
    fences: &dyn FenceCheck,
    now: Instant,
) -> Availabilities {
    let reading = Reading::of(vehicle, now);
    Availabilities::from_fn(|verb| match verdict(&reading, verb, fences) {
        Ok(()) => Availability::Allowed,
        Err(reason) => Availability::Blocked(reason),
    })
}
