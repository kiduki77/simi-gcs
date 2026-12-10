//! Spec A-5. ArduCopter accepts NAV_LAND with a position and lands where it is, so land_here goes
//! out as a goto and the server lands the vehicle once it has arrived. The wait lives here: one
//! per vehicle, started by an accepted land_here, ended by arrival, a fresh disarm, the deadline,
//! or the next command to the vehicle, which cancels it before anything else. A command that
//! comes while the land_here itself still waits for its ACK keeps the wait from starting.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use ops_api::{Armed, LandHereWait, Position, Stamp, Sysid, VehicleStates};
use tokio::task::AbortHandle;

use super::{Seen, Speed, horizontal_distance_m};
use crate::actor::{Input, now};
use crate::command::issue::{CommandSource, Commander, Internal};
use crate::command::lane::InternalKind;
use crate::command::types::Command;
use crate::fleet::Fleet;

/// Inside this the vehicle is at the point. Tighter than GPS noise never arrives; wider lands
/// away from the point the operator chose.
pub const ARRIVAL_RADIUS_M: f64 = 3.0;
/// Faster than this it is still passing through the point.
pub const SETTLED_MPS: f64 = 1.0;
/// The deadline is this plus the distance at the crawl speed below. It is where the server gives
/// up, so it divides by a speed well under cruise and never cuts off a vehicle slowed by wind.
pub const ALLOWANCE: Duration = Duration::from_secs(60);
pub const CRAWL_MPS: f64 = 2.0;

/// How long a wait for a move from `from` to `target` may last. 60 s without a position.
pub fn allowance(from: Option<Position>, target: Position) -> Duration {
    let travel_m = from.map_or(0.0, |from| horizontal_distance_m(from, target));
    ALLOWANCE + Duration::from_secs_f64(travel_m / CRAWL_MPS)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Arrived,
    /// Seen disarmed just now: the wait ends without a landing.
    Grounded,
    Waiting,
}

/// A fresh position within 3 m of `target`, and a ground speed never reported or fresh and at
/// most 1 m/s. A stale speed is not taken as stopped.
pub(crate) fn progress(seen: &Seen, target: Position) -> Progress {
    if seen.armed == Some(Armed::Disarmed) {
        return Progress::Grounded;
    }
    let near = seen
        .position
        .is_some_and(|here| horizontal_distance_m(here, target) <= ARRIVAL_RADIUS_M);
    let settled = match seen.speed {
        Speed::Unknown => true,
        Speed::Stale => false,
        Speed::Fresh(mps) => mps <= SETTLED_MPS,
    };
    if near && settled {
        Progress::Arrived
    } else {
        Progress::Waiting
    }
}

/// Every vehicle's land_here wait.
#[derive(Debug, Default)]
pub(crate) struct LandHere(Mutex<HashMap<Sysid, Slot>>);

#[derive(Debug, Default)]
struct Slot {
    /// Counts the inputs to the vehicle. A wait starts only if none came after its own command.
    generation: u64,
    wait: Option<AbortHandle>,
}

/// The vehicle's input count right after a command's own cancel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Generation(u64);

impl LandHere {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Sysid, Slot>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The vehicle's input count now. A landing goes out only while it is still the one its wait
    /// started at.
    pub fn generation(&self, sysid: Sysid) -> Generation {
        Generation(self.lock().get(&sysid).map_or(0, |slot| slot.generation))
    }

    /// Records an input to the vehicle and ends its wait, if any, without landing.
    pub fn cancel(&self, fleet: &Fleet, sysid: Sysid) -> Generation {
        let mut slots = self.lock();
        let slot = slots.entry(sysid).or_default();
        slot.generation += 1;
        if let Some(task) = slot.wait.take() {
            task.abort();
            tracing::info!(
                sysid = sysid.get(),
                "land_here wait cancelled by the next command"
            );
            fleet.try_input(sysid, Input::LandHere(None));
        }
        Generation(slot.generation)
    }

    /// Waits for the vehicle to arrive at `target`, the point it was sent to, and then lands it.
    /// `from` is its position now. Nothing starts if another input reached the vehicle after
    /// `after`, the land_here's own cancel: that input is the operator's later intent.
    pub fn start(
        &self,
        commander: &Commander,
        sysid: Sysid,
        after: Generation,
        from: Option<Position>,
        target: Position,
    ) -> bool {
        let allowance = allowance(from, target);
        let at = now();
        let deadline = Stamp {
            wall: at.wall + allowance,
            mono: at.mono + allowance,
        };
        // The task looks itself up under this lock, so it is inserted before the task can end.
        let mut slots = self.lock();
        let slot = slots.entry(sysid).or_default();
        if slot.generation != after.0 {
            tracing::info!(
                sysid = sysid.get(),
                "land_here accepted after a later command; no wait, no landing"
            );
            return false;
        }
        let task = tokio::spawn(run(commander.clone(), sysid, target, deadline, after));
        slot.wait = Some(task.abort_handle());
        commander.fleet().try_input(
            sysid,
            Input::LandHere(Some(LandHereWait { target, deadline })),
        );
        true
    }

    /// Ends wait `id` if it is still the vehicle's. False when a later input cancelled it.
    fn finish(&self, fleet: &Fleet, sysid: Sysid, id: Generation) -> bool {
        let mut slots = self.lock();
        let Some(slot) = slots.get_mut(&sysid) else {
            return false;
        };
        if slot.generation != id.0 || slot.wait.take().is_none() {
            return false;
        }
        fleet.try_input(sysid, Input::LandHere(None));
        true
    }
}

async fn run(
    commander: Commander,
    sysid: Sysid,
    target: Position,
    deadline: Stamp,
    id: Generation,
) {
    let mut fleet = commander.fleet().subscribe();
    let give_up = tokio::time::Instant::from_std(deadline.mono);
    loop {
        // An arrival seen in the same wake as the deadline is too late.
        if now().mono >= deadline.mono {
            if commander.land_here().finish(commander.fleet(), sysid, id) {
                tracing::warn!(
                    sysid = sysid.get(),
                    "land_here deadline passed; no landing, the vehicle stays where it is"
                );
            }
            return;
        }
        let progress = fleet
            .borrow_and_update()
            .get(&sysid)
            .map_or(Progress::Waiting, |vehicle| {
                progress(&Seen::of(vehicle, now().mono), target)
            });
        match progress {
            Progress::Waiting => {}
            Progress::Grounded => {
                if commander.land_here().finish(commander.fleet(), sysid, id) {
                    tracing::info!(
                        sysid = sysid.get(),
                        "land_here wait ended: the vehicle disarmed"
                    );
                }
                return;
            }
            Progress::Arrived => {
                // Ended first, so the vehicle no longer shows a wait once it lands. The landing
                // still goes out only if no input came since, checked when it is handed to the
                // link.
                if commander.land_here().finish(commander.fleet(), sysid, id) {
                    let landed = commander
                        .issue(
                            sysid,
                            Command::Land,
                            CommandSource::Internal(Internal(InternalKind::LandHere { wait: id })),
                        )
                        .await;
                    match landed {
                        Ok(_) => tracing::info!(sysid = sysid.get(), "land_here arrived; landing"),
                        Err(error) => {
                            tracing::warn!(
                                sysid = sysid.get(),
                                ?error,
                                "land_here arrived; the landing failed"
                            );
                        }
                    }
                }
                return;
            }
        }
        tokio::select! {
            changed = fleet.changed() => {
                if changed.is_err() {
                    commander.land_here().finish(commander.fleet(), sysid, id);
                    return;
                }
            }
            () = tokio::time::sleep_until(give_up) => {}
        }
    }
}
