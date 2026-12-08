//! Spec A-5. ArduCopter accepts NAV_LAND with a position and lands where it is, so land_here goes
//! out as a goto and the server lands the vehicle once it has arrived. The wait lives here: one
//! per vehicle, started by an accepted land_here, ended by arrival, a fresh disarm, the deadline,
//! or the next command to the vehicle, which cancels it before anything else.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use ops_api::{Armed, LandHereWait, Position, Stamp, Sysid, VehicleStates};
use tokio::task::AbortHandle;

use super::{Seen, Speed, horizontal_distance_m};
use crate::actor::{Input, now};
use crate::command::issue::{CommandSource, Commander};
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
pub(crate) struct LandHere {
    waits: Mutex<HashMap<Sysid, Wait>>,
    next: AtomicU64,
}

#[derive(Debug)]
struct Wait {
    id: u64,
    task: AbortHandle,
}

impl LandHere {
    /// Ends the vehicle's wait, if any, without landing.
    pub fn cancel(&self, fleet: &Fleet, sysid: Sysid) {
        let mut waits = self.waits.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(wait) = waits.remove(&sysid) {
            wait.task.abort();
            tracing::info!(
                sysid = sysid.get(),
                "land_here wait cancelled by the next command"
            );
            fleet.try_input(sysid, Input::LandHere(None));
        }
    }

    /// Waits for the vehicle to arrive at `target`, the point it was sent to, and then lands it.
    /// `from` is its position now.
    pub fn start(
        &self,
        commander: &Commander,
        sysid: Sysid,
        from: Option<Position>,
        target: Position,
    ) {
        let allowance = allowance(from, target);
        let at = now();
        let deadline = Stamp {
            wall: at.wall + allowance,
            mono: at.mono + allowance,
        };
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        // The task looks itself up under this lock, so it is inserted before the task can end.
        let mut waits = self.waits.lock().unwrap_or_else(PoisonError::into_inner);
        let task = tokio::spawn(run(commander.clone(), sysid, target, deadline, id));
        if let Some(previous) = waits.insert(
            sysid,
            Wait {
                id,
                task: task.abort_handle(),
            },
        ) {
            previous.task.abort();
        }
        commander.fleet().try_input(
            sysid,
            Input::LandHere(Some(LandHereWait { target, deadline })),
        );
    }

    /// Removes wait `id` if it is still the vehicle's. False when a command cancelled it.
    fn finish(&self, fleet: &Fleet, sysid: Sysid, id: u64) -> bool {
        let mut waits = self.waits.lock().unwrap_or_else(PoisonError::into_inner);
        if waits.get(&sysid).is_none_or(|wait| wait.id != id) {
            return false;
        }
        waits.remove(&sysid);
        fleet.try_input(sysid, Input::LandHere(None));
        true
    }
}

async fn run(commander: Commander, sysid: Sysid, target: Position, deadline: Stamp, id: u64) {
    let mut fleet = commander.fleet().subscribe();
    let give_up = tokio::time::Instant::from_std(deadline.mono);
    loop {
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
                // Removed first: the landing is the next command, and would cancel this wait.
                if commander.land_here().finish(commander.fleet(), sysid, id) {
                    let landed = commander
                        .issue(sysid, Command::Land, CommandSource::LandHere)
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
            () = tokio::time::sleep_until(give_up) => {
                if commander.land_here().finish(commander.fleet(), sysid, id) {
                    tracing::warn!(
                        sysid = sysid.get(),
                        "land_here deadline passed; no landing, the vehicle stays where it is"
                    );
                }
                return;
            }
        }
    }
}
