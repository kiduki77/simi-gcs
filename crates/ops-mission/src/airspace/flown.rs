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
use crate::safety::ReturnTarget;

const CASES: u64 = 4_000;
const SEED: u64 = 0x5eed_a1b2_c3d4_e5f6;

/// Where the vehicle is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum At {
    Home,
    /// Home, not known to the judge.
    UnknownHome,
    /// Where a return goes after a `DO_SET_HOME`, or a landing sequence a `DO_LAND_START` marks.
    MovedHome,
    Item(usize),
    /// Anywhere: the item at this index is a command the reference does not follow, or a jump to
    /// no item.
    Lost(usize),
    /// The return target at this index of the targets besides home.
    Target(usize),
}

/// Returns go home only.
static NO_TARGETS: ReturnTargets = ReturnTargets {
    candidates: Vec::new(),
};

/// Every stretch flown when ArduCopter runs `items` from home. A takeoff climbs where the vehicle
/// is, wherever that is. A return to launch flies home, a jump goes to its target while its
/// counter allows (a repeat of -1 is forever), and a setting or a command without a position
/// stays where the vehicle is. With `zero_counters`, a jump's counter goes back to 0 when its loop
/// completes, as ArduPilot master does unless `MIS_OPTIONS` sets DontZeroCounter.
fn fly(items: &[WireItem], home_known: bool, zero_counters: bool) -> BTreeSet<(At, At)> {
    fly_to(items, home_known, zero_counters, &mut || None)
}

/// [`fly`], where each return to launch goes where `pick` says: home for `None`, or the return
/// target at that index.
fn fly_to(
    items: &[WireItem],
    home_known: bool,
    zero_counters: bool,
    pick: &mut dyn FnMut() -> Option<usize>,
) -> BTreeSet<(At, At)> {
    use MavCmd::*;
    let mut home = if home_known {
        At::Home
    } else {
        At::UnknownHome
    };
    let mut at = home;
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
            MAV_CMD_NAV_TAKEOFF | MAV_CMD_DO_CHANGE_SPEED | MAV_CMD_CONDITION_YAW => None,
            MAV_CMD_NAV_WAYPOINT
            | MAV_CMD_NAV_LOITER_TIME
            | MAV_CMD_NAV_LOITER_TURNS
            | MAV_CMD_NAV_LOITER_UNLIM
            | MAV_CMD_NAV_LAND => placed.then_some(At::Item(here)),
            MAV_CMD_NAV_RETURN_TO_LAUNCH => Some(pick().map_or(home, At::Target)),
            MAV_CMD_DO_JUMP => {
                let target = item.params[0];
                let repeat = item.params[1] as i64;
                if target.fract() != 0.0 || !(0.0..items.len() as f32).contains(&target) {
                    Some(At::Lost(here))
                } else if repeat == -1 || jumps_run[here] < repeat {
                    jumps_run[here] += 1;
                    index = target as usize;
                    None
                } else {
                    if zero_counters {
                        jumps_run[here] = 0;
                    }
                    None
                }
            }
            MAV_CMD_DO_SET_HOME | MAV_CMD_DO_LAND_START => {
                home = At::MovedHome;
                None
            }
            MAV_CMD_NAV_SPLINE_WAYPOINT | MAV_CMD_NAV_GUIDED_ENABLE => Some(At::Lost(here)),
            other => panic!("the reference does not fly {other:?}"),
        };
        if let Some(to) = to {
            if to != at {
                flown.insert((at, to));
            }
            at = to;
        }
        if item.command == MAV_CMD_NAV_LOITER_UNLIM {
            break;
        }
    }
    flown
}

/// The first stretch flown, with jump counters zeroed or kept, that `route` does not check, if
/// any. A stretch to or from a place the judge cannot know is checked when the judge reports why.
fn unchecked(route: &Route, items: &[WireItem], home_known: bool) -> Option<(At, At)> {
    let stop_of = |at: At| match at {
        At::Home => home_known.then_some(0),
        At::Item(i) => route
            .stops
            .iter()
            .position(|stop| stop.item.as_ref().is_some_and(|(j, _)| *j == i)),
        At::UnknownHome | At::MovedHome | At::Lost(_) | At::Target(_) => None,
    };
    let reported = |at: At| {
        match at {
        At::UnknownHome | At::MovedHome => route.unknowns.contains(&UnverifiedReason::HomeUnknown),
        At::Lost(i) => route.unknowns.iter().any(|reason| {
            matches!(reason, UnverifiedReason::UnknownCommand { point_index, .. } if *point_index == i)
        }),
        At::Home | At::Item(_) | At::Target(_) => false,
    }
    };
    let flown = fly(items, home_known, false)
        .into_iter()
        .chain(fly(items, home_known, true));
    flown.into_iter().find(|&(a, b)| {
        if reported(a) || reported(b) {
            return false;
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

/// 2 to 12 items of takeoffs, waypoints, loiters, jumps, returns, landings, home sets, landing
/// sequences, settings and commands the judge does not know. A jump goes to any item, chains
/// included, or one item in eight to no item, and counts -2 to 3. One positioned item in six has
/// no position.
fn mission(rng: &mut Rng) -> Vec<Expanded> {
    use MavCmd::*;
    const COMMANDS: [MavCmd; 16] = [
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
        MAV_CMD_DO_LAND_START,
        MAV_CMD_DO_CHANGE_SPEED,
        MAV_CMD_CONDITION_YAW,
        MAV_CMD_NAV_SPLINE_WAYPOINT,
        MAV_CMD_NAV_GUIDED_ENABLE,
    ];
    let count = 2 + rng.below(11) as usize;
    (0..count)
        .map(|index| {
            let command = COMMANDS[rng.below(COMMANDS.len() as u64) as usize];
            let mut params = [0.0_f32; 4];
            let positioned = !matches!(
                command,
                MAV_CMD_DO_JUMP
                    | MAV_CMD_NAV_RETURN_TO_LAUNCH
                    | MAV_CMD_DO_CHANGE_SPEED
                    | MAV_CMD_CONDITION_YAW
                    | MAV_CMD_NAV_GUIDED_ENABLE
            );
            let (mut lon, mut lat) = (0.0, 0.0);
            if positioned && rng.below(6) != 0 {
                lon = 127.0 + rng.below(5_000) as f64 * 1e-5;
                lat = 37.0 + rng.below(3_000) as f64 * 1e-5;
            }
            if command == MAV_CMD_DO_JUMP {
                params[0] = if rng.below(8) == 0 {
                    [-1.0, count as f32, 0.5][rng.below(3) as usize]
                } else {
                    rng.below(count as u64) as f32
                };
                params[1] = rng.below(6) as f32 - 2.0;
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
                patrol: None,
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
            returns: ReturnTo::Read(&NO_TARGETS),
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

    let takeoff_taken_as_home = first_miss(CASES, SEED, |path| {
        let takeoff = path
            .items
            .iter()
            .map(|expanded| &expanded.item)
            .find(|item| item.command == MavCmd::MAV_CMD_NAV_TAKEOFF && (item.x, item.y) != (0, 0));
        let start = path.start.or(takeoff.map(|item| {
            let at = item_lonlat(item);
            PlanPoint {
                lon_deg: at.lon,
                lat_deg: at.lat,
            }
        }));
        Route::of(&ExpandedPath { start, ..*path })
    });
    assert!(
        takeoff_taken_as_home.is_some(),
        "a judge that puts an unknown home at a placed takeoff must fail"
    );
}

/// Home and 0 to 3 rally points, and one PX4 mission landing in three, at random places around
/// the missions.
fn targets(rng: &mut Rng) -> ReturnTargets {
    let place = |rng: &mut Rng| PlanPoint {
        lon_deg: 127.0 + rng.below(5_000) as f64 * 1e-5,
        lat_deg: 37.0 + rng.below(3_000) as f64 * 1e-5,
    };
    let mut candidates = vec![ReturnTarget {
        kind: TargetKind::Home,
        at: HOME,
        return_alt_m: 30.0,
        landing: None,
    }];
    let rally = rng.below(4) as usize;
    for index in 0..rally {
        candidates.push(ReturnTarget {
            kind: TargetKind::Rally { index },
            at: place(rng),
            return_alt_m: 30.0,
            landing: None,
        });
    }
    if rng.below(3) == 0 {
        let step = rng.below(12) as usize;
        candidates.push(ReturnTarget {
            kind: TargetKind::MissionLanding { step },
            at: place(rng),
            return_alt_m: 30.0,
            landing: None,
        });
    }
    ReturnTargets { candidates }
}

/// Runs `cases` random missions with random return targets, each flown several times with every
/// return going home or to a target picked at random, and returns the first stretch flown that
/// the judge does not check.
fn first_return_miss(cases: u64, seed: u64) -> Option<String> {
    let mut rng = Rng(seed.max(1));
    for case in 0..cases {
        let items = mission(&mut rng);
        let home_known = rng.below(2) == 0;
        let targets = targets(&mut rng);
        let kinds: Vec<TargetKind> = targets
            .candidates
            .iter()
            .map(|target| target.kind)
            .filter(|kind| *kind != TargetKind::Home)
            .collect();
        let path = ExpandedPath {
            start: home_known.then_some(HOME),
            items: &items,
            returns: ReturnTo::Read(&targets),
        };
        let route = Route::of(&path);
        let wire: Vec<WireItem> = items.iter().map(|expanded| expanded.item).collect();
        let stop_of = |at: At| match at {
            At::Home => home_known.then_some(0),
            At::Item(i) => route
                .stops
                .iter()
                .position(|stop| stop.item.as_ref().is_some_and(|(j, _)| *j == i)),
            At::Target(k) => route
                .stops
                .iter()
                .position(|stop| stop.target == Some(kinds[k])),
            At::UnknownHome | At::MovedHome | At::Lost(_) => None,
        };
        let reported = |at: At| {
            match at {
            At::UnknownHome | At::MovedHome => {
                route.unknowns.contains(&UnverifiedReason::HomeUnknown)
            }
            At::Lost(i) => route.unknowns.iter().any(|reason| {
                matches!(reason, UnverifiedReason::UnknownCommand { point_index, .. } if *point_index == i)
            }),
            At::Home | At::Item(_) | At::Target(_) => false,
        }
        };
        for _ in 0..4 {
            for zero_counters in [false, true] {
                let mut picks = Rng(rng.next().max(1));
                let mut pick = || (picks.below(kinds.len() as u64 + 1) as usize).checked_sub(1);
                let flown = fly_to(&wire, home_known, zero_counters, &mut pick);
                let missed = flown.into_iter().find(|&(a, b)| {
                    if reported(a) || reported(b) {
                        return false;
                    }
                    match (stop_of(a), stop_of(b)) {
                        (Some(a), Some(b)) => !route.legs.contains(&(a, b)),
                        _ => true,
                    }
                });
                if let Some(leg) = missed {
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
                        "case {case}: home known {home_known}, targets {kinds:?}, flown {leg:?} \
                         unchecked\n{}",
                        listed.join("\n")
                    ));
                }
            }
        }
    }
    None
}

/// issue-109 F1.
#[test]
fn every_return_target_stretch_is_judged() {
    let miss = first_return_miss(env("FLOWN_CASES", CASES), env("FLOWN_SEED", SEED));
    assert_eq!(miss, None);
}
