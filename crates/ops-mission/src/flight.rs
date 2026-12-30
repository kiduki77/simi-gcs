//! Where a mission can take the vehicle: what each item does to its position, and every stretch
//! it may fly from one place to another. The airspace check (MIS-37), terrain following (MIS-35),
//! the return checks and the altitude limit judge the same stretches.
//!
//! Every item goes on to the next. A jump also goes to its target, whatever its repeat count:
//! ArduPilot skips a jump of count 0 and PX4 counts differently, so both ways stay open. A return
//! to launch flies home and goes on from there. From each place the walk passes every item that
//! leaves the vehicle where it is and stops at each place it reaches, so a chain of jumps is
//! followed to its end and a loop of them ends at the first item seen twice. A takeoff is a place
//! that the walk also passes: airborne, ArduCopter climbs where it is and flies on, and PX4 flies
//! to the takeoff point first, so both stretches are kept.
//!
//! A command this module does not know, or one that hands the vehicle to something else, is
//! [`Step::Unknown`]. The walk passes it, and the caller decides what an unknown means.

use std::collections::BTreeMap;

use simi_mavlink::WireItem;
use simi_mavlink::mavlink::dialects::ardupilotmega::MavCmd;

use crate::expand::Expanded;

/// What one item does to where the vehicle is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Step {
    /// Flies to the item's position.
    Fly,
    /// A takeoff with a position: climbs where the vehicle is, or flies to the position.
    Takeoff,
    /// Flies home.
    Return,
    /// Goes to the item at `target` or on to the next.
    Jump { target: usize },
    /// Leaves the vehicle where it is: a setting, a wait, or a flying command without a position,
    /// which ArduPilot reads as the vehicle's own.
    Stay,
    /// A command not known here, a loiter without a position (it circles wherever the vehicle
    /// is), or a jump to no item. Its effect on the path is unknown.
    Unknown,
}

/// Where a stretch starts or ends: home, or the position of the item at an index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Place {
    Home,
    Item(usize),
}

/// One stretch the vehicle may fly.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Leg {
    pub from: Place,
    pub to: Place,
    /// The first jump or takeoff between the two places, which makes the stretch one that
    /// flying the items in order would not have.
    pub via: Option<usize>,
}

pub(crate) struct Flight {
    /// One per item.
    pub steps: Vec<Step>,
    /// Every stretch, each once, ordered by where it starts and then where it ends.
    pub legs: Vec<Leg>,
}

impl Flight {
    pub fn of(items: &[Expanded]) -> Flight {
        let steps: Vec<Step> = items
            .iter()
            .map(|expanded| step(&expanded.item, items.len()))
            .collect();
        let mut flight = Flight {
            steps,
            legs: Vec::new(),
        };
        let origins =
            std::iter::once((Place::Home, 0)).chain(flight.steps.iter().enumerate().filter_map(
                |(index, step)| match step {
                    Step::Fly | Step::Takeoff => Some((Place::Item(index), index + 1)),
                    Step::Return => Some((Place::Home, index + 1)),
                    _ => None,
                },
            ));
        let mut legs = BTreeMap::new();
        for (from, next) in origins {
            for (to, via) in flight.reached(next) {
                legs.entry((from, to)).or_insert(via);
            }
        }
        flight.legs = legs
            .into_iter()
            .map(|((from, to), via)| Leg { from, to, via })
            .collect();
        flight
    }

    /// Every place the vehicle can fly to next with control at item `next`, and the first jump or
    /// takeoff passed on the way there. A takeoff reached is passed as well.
    pub(crate) fn reached(&self, next: usize) -> Vec<(Place, Option<usize>)> {
        let mut seen = vec![false; self.steps.len()];
        let mut places = Vec::new();
        let mut todo = vec![(next, None)];
        while let Some((index, via)) = todo.pop() {
            if index >= self.steps.len() || std::mem::replace(&mut seen[index], true) {
                continue;
            }
            match self.steps[index] {
                Step::Fly => places.push((Place::Item(index), via)),
                Step::Takeoff => {
                    places.push((Place::Item(index), via));
                    todo.push((index + 1, via.or(Some(index))));
                }
                Step::Return => places.push((Place::Home, via)),
                Step::Jump { target } => {
                    let via = via.or(Some(index));
                    todo.extend([(index + 1, via), (target, via)]);
                }
                Step::Stay | Step::Unknown => todo.push((index + 1, via)),
            }
        }
        places
    }
}

fn step(item: &WireItem, count: usize) -> Step {
    use MavCmd::*;
    // 0,0 is the vehicle's own position on ArduPilot; the PX4 codec refuses such nav items.
    let placed = (item.x, item.y) != (0, 0);
    match item.command {
        MAV_CMD_NAV_TAKEOFF if placed => Step::Takeoff,
        MAV_CMD_NAV_LOITER_TIME
        | MAV_CMD_NAV_LOITER_TURNS
        | MAV_CMD_NAV_LOITER_UNLIM
        | MAV_CMD_NAV_LOITER_TO_ALT
            if !placed =>
        {
            Step::Unknown
        }
        command if moves_vehicle(command) => {
            if placed {
                Step::Fly
            } else {
                Step::Stay
            }
        }
        MAV_CMD_NAV_RETURN_TO_LAUNCH => Step::Return,
        MAV_CMD_DO_JUMP => {
            let target = f64::from(item.params[0]);
            if target.fract() == 0.0 && (0.0..count as f64).contains(&target) {
                Step::Jump {
                    target: target as usize,
                }
            } else {
                Step::Unknown
            }
        }
        command if stays(command) => Step::Stay,
        _ => Step::Unknown,
    }
}

/// Commands that fly to their position. A region of interest has one and the vehicle stays put.
pub(crate) fn moves_vehicle(command: MavCmd) -> bool {
    use MavCmd::*;
    matches!(
        command,
        MAV_CMD_NAV_TAKEOFF
            | MAV_CMD_NAV_WAYPOINT
            | MAV_CMD_NAV_LOITER_TIME
            | MAV_CMD_NAV_LOITER_TURNS
            | MAV_CMD_NAV_LOITER_UNLIM
            | MAV_CMD_NAV_LOITER_TO_ALT
            | MAV_CMD_NAV_LAND
    )
}

/// Commands known to leave the vehicle where it is, with or without a position. A home set or a
/// landing sequence marked here changes where a return to launch goes; the caller judges that.
#[expect(
    deprecated,
    reason = "DO_SET_ROI and DO_MOUNT_CONTROL are what expand and imported plans send"
)]
fn stays(command: MavCmd) -> bool {
    use MavCmd::*;
    matches!(
        command,
        MAV_CMD_NAV_DELAY
            | MAV_CMD_CONDITION_YAW
            | MAV_CMD_DO_CHANGE_SPEED
            | MAV_CMD_DO_SET_ROI
            | MAV_CMD_DO_SET_ROI_LOCATION
            | MAV_CMD_DO_SET_ROI_NONE
            | MAV_CMD_DO_MOUNT_CONTROL
            | MAV_CMD_DO_SET_CAM_TRIGG_DIST
            | MAV_CMD_VIDEO_START_CAPTURE
            | MAV_CMD_VIDEO_STOP_CAPTURE
            | MAV_CMD_IMAGE_START_CAPTURE
            | MAV_CMD_IMAGE_STOP_CAPTURE
            | MAV_CMD_DO_SET_HOME
            | MAV_CMD_DO_LAND_START
    )
}
