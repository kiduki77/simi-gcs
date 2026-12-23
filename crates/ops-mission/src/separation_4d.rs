//! 4D separation (spec MIS-46): the legs of several vehicles spread over time, the moments two of
//! them come closer than the minimum both horizontally and vertically, and a start delay or an
//! altitude layer that clears each. A planning check; nothing avoids anything in flight.
//!
//! Leg separation ([`crate::separation`]) and the fleet survey's time separation stay as they are.
//! This check comes after them: two legs that cross in space but pass the crossing at different
//! times are not in conflict here.
//!
//! - Each leg is the lane's expanded items, flown from its launch point by the endurance flight
//!   model: legs speed up at 2 m/s² to the leg's speed and slow at corners, climbs go at 3 m/s and
//!   descents at 1.5 m/s, holds and climbs in place stop the vehicle, and a return to launch flies
//!   home at the altitude it is at. A speed change in the mission replaces the leg's speed.
//! - A timeline is positions in time, flown in straight lines between samples. Speeding up and
//!   slowing down are sampled every second, so a straight line between two samples is less than
//!   0.25 m from the modelled position at 2 m/s².
//! - A vehicle is in the air from its start to its touchdown, and nowhere before or after.
//! - A leg the model cannot follow is not timed, and the check says which and why: an altitude not
//!   above home, an unknown command, a hold or loop without end, or a mission that never lands.

use std::collections::HashMap;
use std::f64::consts::TAU;

use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use simi_geo::{LonLat, Utmk, from_utmk, in_area, to_utmk};
use simi_mavlink::mavlink::dialects::ardupilotmega::{MavCmd, MavFrame};
use simi_mavlink::{Firmware, WireItem};
use utoipa::ToSchema;

use crate::expand::{Expanded, expand};
use crate::http::{MissionFirmware, blocking};
use crate::plan::{MissionPlan, PlanPoint};
use crate::separation::{LegRef, SeparationMinimum, dist};
use crate::survey::fleet::dynamics::{FlightDynamics, corner_speed, heading, straight_time};
use crate::validate::{PlanIssue, PlanIssueCode};

pub use crate::separation::MAX_LEGS;

/// The fastest leg speed accepted.
pub const MAX_SPEED_MPS: f64 = 30.0;
/// The latest start accepted, a day after the first.
pub const MAX_START_S: f64 = 86_400.0;
/// Samples one timeline may have, so a jump with a huge repeat count cannot fill the response.
pub const MAX_SAMPLES: usize = 50_000;
/// Items walked before giving up, as the endurance estimate.
const MAX_VISITS: usize = 1_000_000;
/// The longest stretch of speeding up or slowing down between two samples.
const RAMP_SAMPLE_S: f64 = 1.0;
/// Start delays are tried in steps this long, then second by second below the first that clears.
const DELAY_STEP_S: u32 = 10;
/// Points closer than this are one point: a mission item's 1e-7° position is up to about 1 cm from
/// where it was planned, so a waypoint over the launch is a leg of millimetres.
const SAME_POINT_M: f64 = 0.05;

/// One vehicle flying one lane: which lane, from where, how fast, and when it leaves.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = Separation4dLeg)]
pub struct LegTiming {
    /// The plan's index in the request.
    pub plan: usize,
    /// `null` for a plan without lanes.
    pub lane: Option<String>,
    pub firmware: MissionFirmware,
    pub launch: PlanPoint,
    /// Above 0 and at most 30. A speed change in the mission replaces it.
    pub speed_mps: f64,
    /// Seconds after the first leg's start, 0 to 86 400.
    pub start_s: f64,
}

/// Where the vehicle is at `t_s`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
#[schema(as = Separation4dSample)]
pub struct TimelineSample {
    pub t_s: f64,
    pub at: PlanPoint,
    /// Above home.
    pub alt_m: f64,
}

/// One leg in time, from its start on the ground to its touchdown.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[schema(as = Separation4dTimeline)]
pub struct Timeline {
    pub lane: LegRef,
    /// In time order. The vehicle flies straight between two samples.
    pub samples: Vec<TimelineSample>,
}

/// A stretch of time two legs are closer than the minimum both horizontally and vertically.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct Conflict4d {
    /// The two timelines, by index, the lower first.
    pub lanes: [usize; 2],
    pub from_s: f64,
    pub to_s: f64,
    /// When they are closest horizontally within the stretch.
    pub t_s: f64,
    /// Horizontal distance at `t_s`.
    pub distance_m: f64,
    /// Vertical distance at `t_s`.
    pub vertical_m: f64,
    /// Halfway between the two at `t_s`.
    pub at: PlanPoint,
}

/// A change that clears a lane's conflicts.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[schema(as = Separation4dSuggestion)]
pub enum Suggestion {
    /// Leave `s` seconds later. Checked against every other timeline: the fewest whole seconds
    /// found that leave the lane in conflict with none.
    StartDelay { lane: usize, s: u32 },
    /// Fly the lane's conflicting stretches at `alt_m` above home or higher: the minimum above the
    /// highest the other lanes fly there, in whole metres. Not checked again: a higher climb takes
    /// longer, so the check is run again after the change.
    AltitudeLayer { lane: usize, alt_m: f64 },
}

/// Why a leg has no timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[schema(as = Separation4dNotTimed)]
pub enum NotTimed {
    /// The mission does not start with a takeoff.
    NoTakeoff,
    /// An item's altitude is above sea level or the ground, not above home.
    AltitudeNotRelative {
        item: usize,
    },
    /// An item's position is outside the area distances are measured in (UTM-K around Korea).
    OutsideArea {
        item: usize,
    },
    CommandUnknown {
        item: usize,
        command: u32,
    },
    /// Holds or loops until stopped.
    Endless {
        item: usize,
    },
    /// The items run out with the vehicle in the air.
    NeverLands,
    /// Jumps make the flight longer than the walk follows or the timeline holds.
    TooLong,
}

/// Why there are no timelines. `leg` is the leg's index in the request, `None` for the request
/// as a whole.
#[derive(Debug, Clone, PartialEq)]
pub enum Refusal {
    Rejected {
        leg: Option<usize>,
        issues: Vec<PlanIssue>,
    },
    NotTimed {
        leg: usize,
        reason: NotTimed,
    },
}

/// Every leg's timeline, in the order of `legs`.
pub fn timelines(plans: &[MissionPlan], legs: &[LegTiming]) -> Result<Vec<Timeline>, Refusal> {
    if legs.len() > MAX_LEGS {
        return Err(Refusal::Rejected {
            leg: None,
            issues: vec![issue(
                PlanIssueCode::TooManyItems,
                json!({ "count": legs.len(), "max": MAX_LEGS }),
            )],
        });
    }
    legs.iter()
        .enumerate()
        .map(|(index, leg)| timeline(plans, leg).map_err(|refusal| refusal.of(index)))
        .collect()
}

enum LegRefusal {
    Rejected(Vec<PlanIssue>),
    NotTimed(NotTimed),
}

impl LegRefusal {
    fn of(self, leg: usize) -> Refusal {
        match self {
            Self::Rejected(issues) => Refusal::Rejected {
                leg: Some(leg),
                issues,
            },
            Self::NotTimed(reason) => Refusal::NotTimed { leg, reason },
        }
    }
}

fn issue(code: PlanIssueCode, params: Value) -> PlanIssue {
    PlanIssue::new(code, None, None, params)
}

fn out_of_range(field: &str, value: f64, min: f64, max: f64) -> PlanIssue {
    issue(
        PlanIssueCode::ValueOutOfRange,
        json!({ "field": field, "value": value, "min": min, "max": max }),
    )
}

fn timeline(plans: &[MissionPlan], leg: &LegTiming) -> Result<Timeline, LegRefusal> {
    let mut issues = Vec::new();
    let plan = plans.get(leg.plan);
    if plan.is_none() {
        issues.push(out_of_range(
            "plan",
            leg.plan as f64,
            0.0,
            plans.len() as f64 - 1.0,
        ));
    }
    if !(leg.speed_mps > 0.0 && leg.speed_mps <= MAX_SPEED_MPS) {
        issues.push(out_of_range("speed_mps", leg.speed_mps, 0.0, MAX_SPEED_MPS));
    }
    if !(0.0..=MAX_START_S).contains(&leg.start_s) {
        issues.push(out_of_range("start_s", leg.start_s, 0.0, MAX_START_S));
    }
    let launch = LonLat {
        lon: leg.launch.lon_deg,
        lat: leg.launch.lat_deg,
    };
    if !in_area(launch) {
        issues.push(issue(
            PlanIssueCode::OutsideFenceArea,
            json!({ "field": "launch" }),
        ));
    }
    let Some(plan) = plan.filter(|_| issues.is_empty()) else {
        return Err(LegRefusal::Rejected(issues));
    };
    let mission = expand(
        plan,
        Firmware::from(leg.firmware),
        leg.lane.as_deref(),
        leg.launch,
    )
    .map_err(LegRefusal::Rejected)?;
    let samples = fly(&mission.items, to_utmk(launch), leg.speed_mps, leg.start_s)
        .map_err(LegRefusal::NotTimed)?;
    let name = match &leg.lane {
        Some(id) => plan.lane(id).map_or(id, |lane| &lane.name),
        None => &plan.name,
    };
    Ok(Timeline {
        lane: LegRef {
            plan: leg.plan,
            lane: leg.lane.clone(),
            name: name.clone(),
        },
        samples: samples
            .into_iter()
            .map(|(t_s, p)| TimelineSample {
                t_s,
                at: plan_point(p.p),
                alt_m: p.z,
            })
            .collect(),
    })
}

fn plan_point(p: Utmk) -> PlanPoint {
    let LonLat { lon, lat } = from_utmk(p);
    PlanPoint {
        lat_deg: lat,
        lon_deg: lon,
    }
}

/// A position and its altitude above home.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Xyz {
    p: Utmk,
    z: f64,
}

/// The items in flight order as the endurance estimate follows them, with the vehicle's position
/// at each sample.
fn fly(
    items: &[Expanded],
    home: Utmk,
    speed: f64,
    start_s: f64,
) -> Result<Vec<(f64, Xyz)>, NotTimed> {
    if items
        .first()
        .is_none_or(|first| first.item.command != MavCmd::MAV_CMD_NAV_TAKEOFF)
    {
        return Err(NotTimed::NoTakeoff);
    }
    let here = Xyz { p: home, z: 0.0 };
    let mut flight = Flight {
        speed,
        here,
        run: Vec::new(),
        t: start_s,
        samples: vec![(start_s, here)],
    };
    let mut jumps_left = HashMap::new();
    let mut at = 0;
    for _ in 0..MAX_VISITS {
        let Some(expanded) = items.get(at) else {
            return Err(NotTimed::NeverLands);
        };
        let item = &expanded.item;
        let [p1, p2, p3, _] = item.params.map(f64::from);
        let target = |flight: &Flight| -> Result<Xyz, NotTimed> {
            Ok(Xyz {
                p: position(item, at)?.unwrap_or(flight.here.p),
                z: f64::from(item.z),
            })
        };
        match item.command {
            MavCmd::MAV_CMD_NAV_TAKEOFF => {
                position(item, at)?;
                flight.climb_to(f64::from(item.z).max(flight.here.z))?;
            }
            MavCmd::MAV_CMD_NAV_WAYPOINT | MavCmd::MAV_CMD_NAV_LOITER_TIME => {
                flight.fly_to(target(&flight)?);
                flight.hold(p1)?;
            }
            MavCmd::MAV_CMD_NAV_LOITER_TURNS => {
                flight.fly_to(target(&flight)?);
                flight.hold(p1.abs() * TAU * p3.abs() / flight.speed)?;
            }
            MavCmd::MAV_CMD_NAV_LOITER_TO_ALT => flight.fly_to(target(&flight)?),
            MavCmd::MAV_CMD_NAV_LOITER_UNLIM => return Err(NotTimed::Endless { item: at }),
            MavCmd::MAV_CMD_NAV_LAND => {
                let above = Xyz {
                    z: flight.here.z,
                    ..target(&flight)?
                };
                flight.fly_to(above);
                flight.climb_to(0.0)?;
                return Ok(flight.samples);
            }
            MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH => {
                let above_home = Xyz {
                    p: home,
                    z: flight.here.z,
                };
                flight.fly_to(above_home);
                flight.climb_to(0.0)?;
                return Ok(flight.samples);
            }
            MavCmd::MAV_CMD_NAV_DELAY if p1 >= 0.0 => flight.hold(p1)?,
            MavCmd::MAV_CMD_DO_CHANGE_SPEED => {
                if p2 > 0.0 {
                    flight.stop()?;
                    flight.speed = p2;
                }
            }
            MavCmd::MAV_CMD_DO_JUMP if p2 < 0.0 => return Err(NotTimed::Endless { item: at }),
            MavCmd::MAV_CMD_DO_JUMP if p1 >= 0.0 && (p1 as usize) < items.len() => {
                let left = jumps_left.entry(at).or_insert(p2 as u32);
                if *left > 0 {
                    *left -= 1;
                    at = p1 as usize;
                    continue;
                }
            }
            command if moves_nothing(command) => {}
            command => {
                return Err(NotTimed::CommandUnknown {
                    item: at,
                    command: command as u32,
                });
            }
        }
        at += 1;
    }
    Err(NotTimed::TooLong)
}

#[expect(deprecated, reason = "the missions Simi sends still use DO_SET_ROI")]
fn moves_nothing(command: MavCmd) -> bool {
    matches!(
        command,
        MavCmd::MAV_CMD_CONDITION_YAW
            | MavCmd::MAV_CMD_DO_SET_ROI
            | MavCmd::MAV_CMD_DO_MOUNT_CONTROL
            | MavCmd::MAV_CMD_DO_SET_CAM_TRIGG_DIST
            | MavCmd::MAV_CMD_IMAGE_START_CAPTURE
            | MavCmd::MAV_CMD_IMAGE_STOP_CAPTURE
            | MavCmd::MAV_CMD_VIDEO_START_CAPTURE
            | MavCmd::MAV_CMD_VIDEO_STOP_CAPTURE
    )
}

/// The item's position, `None` for an item that keeps the vehicle's.
fn position(item: &WireItem, at: usize) -> Result<Option<Utmk>, NotTimed> {
    if item.frame != MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT {
        return Err(NotTimed::AltitudeNotRelative { item: at });
    }
    if item.x == 0 && item.y == 0 {
        return Ok(None);
    }
    let ll = LonLat {
        lon: f64::from(item.y) / 1e7,
        lat: f64::from(item.x) / 1e7,
    };
    if !in_area(ll) {
        return Err(NotTimed::OutsideArea { item: at });
    }
    Ok(Some(to_utmk(ll)))
}

struct Flight {
    speed: f64,
    here: Xyz,
    /// Points flown through since the vehicle last stopped, from where it stopped.
    run: Vec<Xyz>,
    t: f64,
    samples: Vec<(f64, Xyz)>,
}

impl Flight {
    fn dynamics(&self) -> FlightDynamics {
        FlightDynamics::cruising(self.speed)
    }

    fn sample(&mut self, t: f64, p: Xyz) -> Result<(), NotTimed> {
        if self.samples.len() >= MAX_SAMPLES {
            return Err(NotTimed::TooLong);
        }
        self.samples.push((t, p));
        Ok(())
    }

    fn fly_to(&mut self, to: Xyz) {
        if self.run.is_empty() {
            self.run.push(self.here);
        }
        self.run.push(to);
        self.here = to;
    }

    /// A hold of 0 flies on without stopping.
    fn hold(&mut self, s: f64) -> Result<(), NotTimed> {
        if s > 0.0 {
            self.stop()?;
            self.t += s;
            self.sample(self.t, self.here)?;
        }
        Ok(())
    }

    fn climb_to(&mut self, z: f64) -> Result<(), NotTimed> {
        self.stop()?;
        self.t += self.vertical_s(z - self.here.z);
        self.here.z = z;
        self.sample(self.t, self.here)
    }

    fn vertical_s(&self, dz: f64) -> f64 {
        let dynamics = self.dynamics();
        let rate = if dz > 0.0 {
            dynamics.climb_speed_ms
        } else {
            dynamics.descent_speed_ms
        };
        dz.abs() / rate
    }

    /// Samples the run: level stretches with their corners, and each leg that changes altitude
    /// in a straight line over the longer of its horizontal and vertical time.
    fn stop(&mut self) -> Result<(), NotTimed> {
        let run = std::mem::take(&mut self.run);
        let mut level: Vec<Xyz> = Vec::new();
        for pair in run.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            if (b.z - a.z).abs() < 1e-6 {
                if level.is_empty() {
                    level.push(a);
                }
                level.push(b);
                continue;
            }
            self.sample_level(std::mem::take(&mut level))?;
            let horizontal = straight_time(&self.dynamics(), dist(a.p, b.p));
            self.t += horizontal.max(self.vertical_s(b.z - a.z));
            self.sample(self.t, b)?;
        }
        self.sample_level(level)
    }

    /// Each leg of a level run at the speeds the endurance estimate gives its corners. A point
    /// repeated in place is one point: a leg of no length has no heading, so it must not make the
    /// corner before it look straight and spare the vehicle its slow-down.
    fn sample_level(&mut self, mut run: Vec<Xyz>) -> Result<(), NotTimed> {
        run.dedup_by(|later, kept| dist(later.p, kept.p) < SAME_POINT_M);
        if run.len() < 2 {
            return Ok(());
        }
        let dynamics = self.dynamics();
        let legs = run.len() - 1;
        let headings: Vec<f64> = run.windows(2).map(|w| heading(w[0].p, w[1].p)).collect();
        let mut v = vec![0.0; legs + 1];
        for i in 1..legs {
            v[i] = corner_speed(&dynamics, headings[i - 1], headings[i]);
        }
        for i in 0..legs {
            let (a, b) = (run[i], run[i + 1]);
            let length = dist(a.p, b.p);
            let start = self.t;
            for (dt, s) in leg_profile(&dynamics, length, v[i], v[i + 1]) {
                let f = s / length;
                let p = Xyz {
                    p: Utmk {
                        x: a.p.x + f * (b.p.x - a.p.x),
                        y: a.p.y + f * (b.p.y - a.p.y),
                    },
                    z: a.z,
                };
                self.t = start + dt;
                self.sample(self.t, p)?;
            }
        }
        Ok(())
    }
}

/// Time and distance along one leg of `length`, entered at `v0` and left at most at `v_next`,
/// sampled every second while the speed changes. The times add up to the endurance estimate's
/// `leg_time`.
fn leg_profile(dynamics: &FlightDynamics, length: f64, v0: f64, v_next: f64) -> Vec<(f64, f64)> {
    if length <= 0.0 {
        return Vec::new();
    }
    let (v_max, acc) = (dynamics.cruise_speed_ms, dynamics.accel_ms2);
    let v1 = v_next.min((v0 * v0 + 2.0 * acc * length).sqrt());
    let d_acc = (v_max * v_max - v0 * v0) / (2.0 * acc);
    let d_dec = (v_max * v_max - v1 * v1) / (2.0 * acc);
    let (peak, cruise) = if d_acc + d_dec <= length {
        (v_max, length - d_acc - d_dec)
    } else {
        (((2.0 * acc * length + v0 * v0 + v1 * v1) / 2.0).sqrt(), 0.0)
    };
    let mut out = Vec::new();
    let (mut t, mut s) = (0.0, 0.0);
    ramp(&mut out, (&mut t, &mut s), (v0, peak), acc);
    if cruise > 0.0 {
        t += cruise / peak;
        s += cruise;
        out.push((t, s));
    }
    ramp(&mut out, (&mut t, &mut s), (peak, v1), acc);
    if let Some(last) = out.last_mut() {
        last.1 = length;
    }
    out
}

/// Samples a change of speed from `from` to `to` at `acc`, after `t` seconds and `s` metres.
fn ramp(out: &mut Vec<(f64, f64)>, (t, s): (&mut f64, &mut f64), (from, to): (f64, f64), acc: f64) {
    let duration = (to - from).abs() / acc;
    if duration <= 0.0 {
        return;
    }
    let a = if to > from { acc } else { -acc };
    let steps = (duration / RAMP_SAMPLE_S).ceil().max(1.0);
    for k in 1..=steps as usize {
        let tau = duration * k as f64 / steps;
        out.push((*t + tau, *s + from * tau + 0.5 * a * tau * tau));
    }
    *t += duration;
    *s += (from + to) / 2.0 * duration;
}

/// A timeline on UTM-K, shifted in time by `offset`.
struct Track {
    t: Vec<f64>,
    p: Vec<Xyz>,
    offset: f64,
}

impl Track {
    fn of(timeline: &Timeline) -> Track {
        Track {
            t: timeline.samples.iter().map(|s| s.t_s).collect(),
            p: timeline
                .samples
                .iter()
                .map(|s| Xyz {
                    p: to_utmk(LonLat {
                        lon: s.at.lon_deg,
                        lat: s.at.lat_deg,
                    }),
                    z: s.alt_m,
                })
                .collect(),
            offset: 0.0,
        }
    }

    fn start(&self) -> f64 {
        self.t.first().map_or(f64::INFINITY, |t| t + self.offset)
    }

    fn end(&self) -> f64 {
        self.t.last().map_or(f64::NEG_INFINITY, |t| t + self.offset)
    }

    /// Where the vehicle is at `t`, between `start` and `end`.
    fn at(&self, t: f64) -> Xyz {
        let t = t - self.offset;
        let i = self.t.partition_point(|s| *s <= t);
        if i == 0 {
            return self.p[0];
        }
        if i == self.t.len() {
            return self.p[i - 1];
        }
        let (t0, t1) = (self.t[i - 1], self.t[i]);
        let f = if t1 > t0 { (t - t0) / (t1 - t0) } else { 1.0 };
        let (a, b) = (self.p[i - 1], self.p[i]);
        Xyz {
            p: Utmk {
                x: a.p.x + f * (b.p.x - a.p.x),
                y: a.p.y + f * (b.p.y - a.p.y),
            },
            z: a.z + f * (b.z - a.z),
        }
    }
}

/// The closest moment of a conflict so far.
#[derive(Clone, Copy)]
struct Closest {
    t: f64,
    horizontal: f64,
    vertical: f64,
    at: Utmk,
}

struct Episode {
    from: f64,
    to: f64,
    closest: Closest,
}

/// Every stretch of time `a` and `b` are closer than both minimums, in time order. With
/// `first_only` it stops at the first.
fn episodes(a: &Track, b: &Track, min_h: f64, min_v: f64, first_only: bool) -> Vec<Episode> {
    let (lo, hi) = (a.start().max(b.start()), a.end().min(b.end()));
    if lo > hi {
        return Vec::new();
    }
    let mut times: Vec<f64> =
        a.t.iter()
            .map(|t| t + a.offset)
            .chain(b.t.iter().map(|t| t + b.offset))
            .filter(|t| *t > lo && *t < hi)
            .collect();
    times.push(lo);
    times.push(hi);
    times.sort_by(f64::total_cmp);
    times.dedup();
    let mut found: Vec<Episode> = Vec::new();
    let add = |from: f64, to: f64, closest: Closest, found: &mut Vec<Episode>| {
        if let Some(last) = found.last_mut().filter(|last| from - last.to <= 1e-9) {
            last.to = to;
            if closest.horizontal < last.closest.horizontal {
                last.closest = closest;
            }
            return;
        }
        found.push(Episode { from, to, closest });
    };
    if times.len() == 1 {
        let (pa, pb) = (a.at(lo), b.at(lo));
        let (h, v) = (dist(pa.p, pb.p), (pa.z - pb.z).abs());
        if h < min_h && v < min_v {
            add(lo, lo, closest_at(lo, pa, pb), &mut found);
        }
        return found;
    }
    for pair in times.windows(2) {
        let (t0, t1) = (pair[0], pair[1]);
        let (a0, a1, b0, b1) = (a.at(t0), a.at(t1), b.at(t0), b.at(t1));
        let d0 = (a0.p.x - b0.p.x, a0.p.y - b0.p.y);
        let e = (a1.p.x - b1.p.x - d0.0, a1.p.y - b1.p.y - d0.1);
        let (dz0, dz1) = (a0.z - b0.z, a1.z - b1.z);
        let Some((u0, u1)) = horizontal_within(d0, e, min_h)
            .and_then(|h| intersect(h, vertical_within(dz0, dz1, min_v)?))
        else {
            continue;
        };
        let ee = e.0 * e.0 + e.1 * e.1;
        let u = if ee > 0.0 {
            (-(d0.0 * e.0 + d0.1 * e.1) / ee).clamp(u0, u1)
        } else {
            u0
        };
        let t = t0 + u * (t1 - t0);
        add(
            t0 + u0 * (t1 - t0),
            t0 + u1 * (t1 - t0),
            closest_at(t, a.at(t), b.at(t)),
            &mut found,
        );
        if first_only {
            break;
        }
    }
    found
}

fn closest_at(t: f64, a: Xyz, b: Xyz) -> Closest {
    Closest {
        t,
        horizontal: dist(a.p, b.p),
        vertical: (a.z - b.z).abs(),
        at: Utmk {
            x: (a.p.x + b.p.x) / 2.0,
            y: (a.p.y + b.p.y) / 2.0,
        },
    }
}

/// The part of 0..=1 where `|d0 + u e| < min`.
fn horizontal_within(d0: (f64, f64), e: (f64, f64), min: f64) -> Option<(f64, f64)> {
    let a = e.0 * e.0 + e.1 * e.1;
    let b = 2.0 * (d0.0 * e.0 + d0.1 * e.1);
    let c = d0.0 * d0.0 + d0.1 * d0.1 - min * min;
    if a == 0.0 {
        return (c < 0.0).then_some((0.0, 1.0));
    }
    let disc = b * b - 4.0 * a * c;
    if disc <= 0.0 {
        return None;
    }
    let root = disc.sqrt();
    clip((-b - root) / (2.0 * a), (-b + root) / (2.0 * a))
}

/// The part of 0..=1 where `|dz0 + u (dz1 - dz0)| < min`.
fn vertical_within(dz0: f64, dz1: f64, min: f64) -> Option<(f64, f64)> {
    let slope = dz1 - dz0;
    if slope == 0.0 {
        return (dz0.abs() < min).then_some((0.0, 1.0));
    }
    let (u_a, u_b) = ((-min - dz0) / slope, (min - dz0) / slope);
    clip(u_a.min(u_b), u_a.max(u_b))
}

fn clip(lo: f64, hi: f64) -> Option<(f64, f64)> {
    let (lo, hi) = (lo.max(0.0), hi.min(1.0));
    (lo < hi).then_some((lo, hi))
}

fn intersect(a: (f64, f64), b: (f64, f64)) -> Option<(f64, f64)> {
    clip(a.0.max(b.0), a.1.min(b.1))
}

/// Every conflict between every pair of `timelines`, pair by pair in index order, then in time.
pub fn conflicts_4d(timelines: &[Timeline], min_h_m: f64, min_v_m: f64) -> Vec<Conflict4d> {
    let tracks: Vec<Track> = timelines.iter().map(Track::of).collect();
    let mut conflicts = Vec::new();
    for (i, a) in tracks.iter().enumerate() {
        for (j, b) in tracks.iter().enumerate().skip(i + 1) {
            for episode in episodes(a, b, min_h_m, min_v_m, false) {
                conflicts.push(Conflict4d {
                    lanes: [i, j],
                    from_s: episode.from,
                    to_s: episode.to,
                    t_s: episode.closest.t,
                    distance_m: episode.closest.horizontal,
                    vertical_m: episode.closest.vertical,
                    at: plan_point(episode.closest.at),
                });
            }
        }
    }
    conflicts
}

/// For every lane that leaves later than a lane it conflicts with, a start delay; for every lane
/// above the other at a conflict's closest moment, an altitude layer. Delays first, each kind in
/// lane order. Empty when nothing conflicts.
pub fn suggest(timelines: &[Timeline], min_h_m: f64, min_v_m: f64) -> Vec<Suggestion> {
    let mut tracks: Vec<Track> = timelines.iter().map(Track::of).collect();
    let conflicts = conflicts_4d(timelines, min_h_m, min_v_m);
    let later = |[a, b]: [usize; 2], tracks: &[Track]| {
        if tracks[b].start() >= tracks[a].start() {
            (b, a)
        } else {
            (a, b)
        }
    };
    let mut delayed: Vec<usize> = conflicts
        .iter()
        .map(|conflict| later(conflict.lanes, &tracks).0)
        .collect();
    delayed.sort_unstable();
    delayed.dedup();
    let mut layers: Vec<(usize, f64)> = Vec::new();
    for conflict in &conflicts {
        let [a, b] = conflict.lanes;
        let (za, zb) = (tracks[a].at(conflict.t_s).z, tracks[b].at(conflict.t_s).z);
        let (upper, lower) = if za > zb {
            (a, b)
        } else if zb > za {
            (b, a)
        } else {
            later(conflict.lanes, &tracks)
        };
        let alt_m = (highest(&tracks[lower], conflict.from_s, conflict.to_s) + min_v_m).ceil();
        match layers.iter_mut().find(|(lane, _)| *lane == upper) {
            Some((_, layer)) => *layer = layer.max(alt_m),
            None => layers.push((upper, alt_m)),
        }
    }
    layers.sort_by_key(|(lane, _)| *lane);
    let mut suggestions: Vec<Suggestion> = delayed
        .into_iter()
        .map(|lane| Suggestion::StartDelay {
            lane,
            s: clearing_delay(&mut tracks, lane, min_h_m, min_v_m),
        })
        .collect();
    suggestions.extend(
        layers
            .into_iter()
            .map(|(lane, alt_m)| Suggestion::AltitudeLayer { lane, alt_m }),
    );
    suggestions
}

/// The highest `track` flies between `from` and `to`.
fn highest(track: &Track, from: f64, to: f64) -> f64 {
    track
        .t
        .iter()
        .map(|t| t + track.offset)
        .filter(|t| *t > from && *t < to)
        .chain([from, to])
        .map(|t| track.at(t).z)
        .fold(f64::NEG_INFINITY, f64::max)
}

/// The fewest whole seconds found that leave `lane` in conflict with no other track. Leaving after
/// every other track has landed always clears, so the search ends there.
fn clearing_delay(tracks: &mut [Track], lane: usize, min_h: f64, min_v: f64) -> u32 {
    let start = tracks[lane].start();
    let last_landing = tracks
        .iter()
        .enumerate()
        .filter(|(other, _)| *other != lane)
        .map(|(_, track)| track.end())
        .fold(start, f64::max);
    let bound = ((last_landing - start).ceil() as u32).saturating_add(1);
    let mut clears = |d: u32| {
        tracks[lane].offset = f64::from(d);
        let moved = &tracks[lane];
        tracks
            .iter()
            .enumerate()
            .filter(|(other, _)| *other != lane)
            .all(|(_, other)| episodes(moved, other, min_h, min_v, true).is_empty())
    };
    let mut low = 1;
    let mut coarse = DELAY_STEP_S;
    let found = loop {
        if coarse >= bound {
            break (low..bound).find(|d| clears(*d)).unwrap_or(bound);
        }
        if clears(coarse) {
            break (low..coarse).find(|d| clears(*d)).unwrap_or(coarse);
        }
        low = coarse + 1;
        coarse += DELAY_STEP_S;
    };
    tracks[lane].offset = 0.0;
    found
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Separation4dRequest {
    /// The plans the legs fly.
    pub plans: Vec<MissionPlan>,
    /// One per vehicle, at most 32. A lane may be flown by more than one.
    pub legs: Vec<LegTiming>,
    /// Left out, 30 m horizontal and 15 m vertical.
    pub minimum: Option<SeparationMinimum>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct Separation4dReport {
    pub minimum: SeparationMinimum,
    /// One per leg, in the request's order. Conflicts and suggestions name them by index.
    pub timelines: Vec<Timeline>,
    pub conflicts: Vec<Conflict4d>,
    pub suggestions: Vec<Suggestion>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Separation4dResult {
    Measured(Separation4dReport),
    /// `leg` is `null` when the request as a whole is refused.
    Rejected {
        leg: Option<usize>,
        issues: Vec<PlanIssue>,
    },
    NotTimed {
        leg: usize,
        reason: NotTimed,
    },
}

/// The whole check: timelines, conflicts and suggestions, or why there are none.
pub fn separation_4d(request: &Separation4dRequest) -> Separation4dResult {
    let minimum = request.minimum.unwrap_or_default();
    let minimum_issues: Vec<PlanIssue> = [
        ("horizontal_m", minimum.horizontal_m),
        ("vertical_m", minimum.vertical_m),
    ]
    .into_iter()
    .filter(|(_, value)| !(*value > 0.0 && value.is_finite()))
    .map(|(field, value)| {
        issue(
            PlanIssueCode::ValueOutOfRange,
            json!({ "field": field, "value": value, "min": 0.0 }),
        )
    })
    .collect();
    if !minimum_issues.is_empty() {
        return Separation4dResult::Rejected {
            leg: None,
            issues: minimum_issues,
        };
    }
    match timelines(&request.plans, &request.legs) {
        Ok(timelines) => Separation4dResult::Measured(Separation4dReport {
            conflicts: conflicts_4d(&timelines, minimum.horizontal_m, minimum.vertical_m),
            suggestions: suggest(&timelines, minimum.horizontal_m, minimum.vertical_m),
            minimum,
            timelines,
        }),
        Err(Refusal::Rejected { leg, issues }) => Separation4dResult::Rejected { leg, issues },
        Err(Refusal::NotTimed { leg, reason }) => Separation4dResult::NotTimed { leg, reason },
    }
}

/// When the legs of several vehicles come closer than the minimum at the same time, and the start
/// delays and altitude layers that clear them.
#[utoipa::path(
    post,
    path = "/missions/separation-4d",
    request_body = Separation4dRequest,
    responses((status = 200, body = Separation4dResult))
)]
pub(crate) async fn check_separation_4d(
    Json(body): Json<Separation4dRequest>,
) -> Json<Separation4dResult> {
    Json(blocking(move || separation_4d(&body)).await)
}
