//! A reference for the stretches [`Route`] judges. [`fly`] runs a mission the plain way
//! ArduCopter's mission runs it, one item at a time with jump counters, and keeps every stretch
//! the vehicle flies. The property test makes random missions and checks that the judge has a
//! stretch for each one flown. The judge may check more than is flown, never less.
//!
//! `FLOWN_CASES` and `FLOWN_SEED` set how many missions and which: CI runs the defaults, and a
//! longer local run is `FLOWN_CASES=200000 cargo test -p ops-mission flown`.

use std::collections::BTreeSet;

use simi_mavlink::WireItem;
use simi_mavlink::mavlink::dialects::ardupilotmega::{MavCmd, MavFrame};

use super::*;
use crate::plan::SlotRef;

const CASES: u64 = 4_000;
const SEED: u64 = 0x5eed_a1b2_c3d4_e5f6;

/// Where the vehicle is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum At {
    Home,
    /// Home, not known to the judge.
    UnknownHome,
    /// A home a `DO_SET_HOME` set.
    MovedHome,
    Item(usize),
}

/// Every stretch flown when ArduCopter runs `items` from home. A takeoff climbs where the vehicle
/// is, a return to launch flies home, a jump goes to its target while its counter allows, and a
/// command without a position stays where the vehicle is. With home unknown, a placed takeoff
/// before any move marks where the vehicle stands, as the judge assumes.
fn fly(items: &[WireItem], home_known: bool) -> BTreeSet<(At, At)> {
    use MavCmd::*;
    let mut home = if home_known {
        At::Home
    } else {
        At::UnknownHome
    };
    let mut at = home;
    let mut moved = false;
    let mut jumps_run = vec![0_i64; items.len()];
    let mut flown = BTreeSet::new();
    let mut index = 0;
    for _ in 0..10_000 {
        let Some(item) = items.get(index) else {
            break;
        };
        let here = index;
        index += 1;
        let placed = (item.x, item.y) != (0, 0);
        let to = match item.command {
            MAV_CMD_NAV_TAKEOFF => {
                if placed && !moved && !home_known {
                    at = At::Item(here);
                }
                None
            }
            MAV_CMD_NAV_WAYPOINT
            | MAV_CMD_NAV_LOITER_TIME
            | MAV_CMD_NAV_LOITER_TURNS
            | MAV_CMD_NAV_LOITER_UNLIM
            | MAV_CMD_NAV_LAND => placed.then_some(At::Item(here)),
            MAV_CMD_NAV_RETURN_TO_LAUNCH => Some(home),
            MAV_CMD_DO_JUMP => {
                let repeat = item.params[1] as i64;
                if repeat < 0 || jumps_run[here] < repeat {
                    jumps_run[here] += 1;
                    index = item.params[0] as usize;
                }
                None
            }
            MAV_CMD_DO_SET_HOME => {
                home = At::MovedHome;
                None
            }
            other => panic!("the reference does not fly {other:?}"),
        };
        if let Some(to) = to {
            if to != at {
                flown.insert((at, to));
            }
            at = to;
            moved = true;
        }
        if item.command == MAV_CMD_NAV_LOITER_UNLIM {
            break;
        }
    }
    flown
}

/// The first stretch flown that `route` does not check, if any.
fn unchecked(route: &Route, items: &[WireItem], home_known: bool) -> Option<(At, At)> {
    let stop_of = |at: At| match at {
        At::Home => home_known.then_some(0),
        At::Item(i) => route
            .stops
            .iter()
            .position(|stop| stop.item.as_ref().is_some_and(|(j, _)| *j == i)),
        At::UnknownHome | At::MovedHome => None,
    };
    let home_unknown = route.unknowns.contains(&UnverifiedReason::HomeUnknown);
    fly(items, home_known).into_iter().find(|&(a, b)| {
        let unknown = |at| matches!(at, At::UnknownHome | At::MovedHome);
        if unknown(a) || unknown(b) {
            return !home_unknown;
        }
        match (stop_of(a), stop_of(b)) {
            (Some(a), Some(b)) => !route.legs.contains(&(a, b)),
            _ => true,
        }
    })
}

/// xorshift64*: enough to spread missions, and the same on every machine.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// 2 to 12 items of takeoffs, waypoints, loiters, jumps (to any item, chains included, counts
/// -1 to 3), returns, landings and home sets. One positioned item in six has no position.
fn mission(rng: &mut Rng) -> Vec<Expanded> {
    use MavCmd::*;
    let count = 2 + rng.below(11) as usize;
    (0..count)
        .map(|index| {
            let command = [
                MAV_CMD_NAV_TAKEOFF,
                MAV_CMD_NAV_WAYPOINT,
                MAV_CMD_NAV_WAYPOINT,
                MAV_CMD_NAV_LOITER_TIME,
                MAV_CMD_NAV_LOITER_TURNS,
                MAV_CMD_NAV_LOITER_UNLIM,
                MAV_CMD_DO_JUMP,
                MAV_CMD_DO_JUMP,
                MAV_CMD_NAV_RETURN_TO_LAUNCH,
                MAV_CMD_NAV_LAND,
                MAV_CMD_DO_SET_HOME,
            ][rng.below(11) as usize];
            let mut params = [0.0_f32; 4];
            let positioned = !matches!(command, MAV_CMD_DO_JUMP | MAV_CMD_NAV_RETURN_TO_LAUNCH);
            let (mut lon, mut lat) = (0.0, 0.0);
            if positioned && rng.below(6) != 0 {
                lon = 127.0 + rng.below(5_000) as f64 * 1e-5;
                lat = 37.0 + rng.below(3_000) as f64 * 1e-5;
            }
            if command == MAV_CMD_DO_JUMP {
                params[0] = rng.below(count as u64) as f32;
                params[1] = rng.below(5) as f32 - 1.0;
            }
            if matches!(command, MAV_CMD_NAV_LOITER_TURNS | MAV_CMD_NAV_LOITER_TIME) {
                params[2] = rng.below(3) as f32 * 50.0;
            }
            Expanded {
                item: WireItem {
                    frame: MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT,
                    command,
                    current: 0,
                    autocontinue: 1,
                    params,
                    x: (lat * 1e7).round() as i32,
                    y: (lon * 1e7).round() as i32,
                    z: 30.0,
                },
                from: StepRef {
                    slot: SlotRef::Head,
                    index,
                },
            }
        })
        .collect()
}

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

const HOME: PlanPoint = PlanPoint {
    lon_deg: 127.025,
    lat_deg: 37.015,
};

/// Runs `cases` random missions through `judge` and returns the first one with a stretch flown
/// that it does not check.
fn first_miss(
    cases: u64,
    seed: u64,
    mut judge: impl FnMut(&ExpandedPath<'_>) -> Route,
) -> Option<String> {
    let mut rng = Rng(seed.max(1));
    for case in 0..cases {
        let items = mission(&mut rng);
        let home_known = rng.below(2) == 0;
        let path = ExpandedPath {
            start: home_known.then_some(HOME),
            items: &items,
            default_loiter_radius_m: Some(20.0),
        };
        let route = judge(&path);
        let wire: Vec<WireItem> = items.iter().map(|expanded| expanded.item).collect();
        if let Some(leg) = unchecked(&route, &wire, home_known) {
            let listed: Vec<String> = wire
                .iter()
                .map(|item| {
                    format!(
                        "{:?} {:?} ({}, {})",
                        item.command, item.params, item.y, item.x
                    )
                })
                .collect();
            return Some(format!(
                "case {case}: home known {home_known}, flown {leg:?} unchecked\n{}",
                listed.join("\n")
            ));
        }
    }
    None
}

#[test]
fn every_flown_stretch_is_judged() {
    let miss = first_miss(
        env("FLOWN_CASES", CASES),
        env("FLOWN_SEED", SEED),
        Route::of,
    );
    assert_eq!(miss, None);
}

#[test]
fn the_reference_catches_a_judge_that_drops_jumps_back() {
    let backward_dropped = first_miss(CASES, SEED, |path| {
        let mut route = Route::of(path);
        route.legs.retain(|&(a, b)| a < b);
        route
    });
    assert!(
        backward_dropped.is_some(),
        "a judge that misses jumps back must fail"
    );

    let returns_dropped = first_miss(CASES, SEED, |path| {
        let mut route = Route::of(path);
        route.legs.retain(|&(_, b)| b != 0 || path.start.is_none());
        route
    });
    assert!(
        returns_dropped.is_some(),
        "a judge that misses returns home must fail"
    );

    let takeoffs_not_skipped = first_miss(CASES, SEED, |path| {
        let mut route = Route::of(path);
        let takeoff = |s: usize| {
            route.stops[s]
                .item
                .as_ref()
                .is_some_and(|(i, _)| path.items[*i].item.command == MavCmd::MAV_CMD_NAV_TAKEOFF)
        };
        let skipping: Vec<(usize, usize)> = route
            .legs
            .iter()
            .copied()
            .filter(|&(a, b)| b == a + 2 && takeoff(a + 1))
            .collect();
        route.legs.retain(|leg| !skipping.contains(leg));
        route
    });
    assert!(
        takeoffs_not_skipped.is_some(),
        "a judge that misses the stretch past a takeoff must fail"
    );
}
