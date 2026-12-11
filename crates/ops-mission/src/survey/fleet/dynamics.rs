//! Multirotor flight time along a path, the allocation's objective (old
//! `multirotor_flight_time.py`). Each leg is a trapezoid of acceleration and cruise; each corner
//! slows to a speed set by the turn. A leg that climbs takes the longer of its horizontal and
//! vertical time; takeoff and landing are vertical. An estimate for comparing allocations, not a
//! promise of when a vehicle arrives.

use super::geom::{Xy, dist, numpy_sum};

/// Speeds and acceleration the estimate assumes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct FlightDynamics {
    pub(crate) cruise_speed_ms: f64,
    pub(crate) accel_ms2: f64,
    pub(crate) climb_speed_ms: f64,
    /// Slower than the climb (PX4 `MPC_Z_VEL_MAX_DN`, ArduPilot `WPNAV_SPEED_DN`).
    pub(crate) descent_speed_ms: f64,
}

impl FlightDynamics {
    pub(crate) fn cruising(cruise_speed_ms: f64) -> FlightDynamics {
        FlightDynamics {
            cruise_speed_ms,
            accel_ms2: 2.0,
            climb_speed_ms: 3.0,
            descent_speed_ms: 1.5,
        }
    }
}

/// One leg of `length`, entered at `v0`, leaving at most at `v_next` (less when the leg is too
/// short to reach it).
pub(crate) fn leg_time(dyn_: &FlightDynamics, length: f64, v0: f64, v_next: f64) -> f64 {
    let (v_max, acc) = (dyn_.cruise_speed_ms, dyn_.accel_ms2);
    let v1 = v_next.min((v0 * v0 + 2.0 * acc * length).sqrt());
    let d_acc = (v_max * v_max - v0 * v0) / (2.0 * acc);
    let d_dec = (v_max * v_max - v1 * v1) / (2.0 * acc);
    let t_cruise = (v_max - v0) / acc + (v_max - v1) / acc + (length - d_acc - d_dec) / v_max;
    let v_peak = ((2.0 * acc * length + v0 * v0 + v1 * v1) / 2.0).sqrt();
    let t_peak = (v_peak - v0) / acc + (v_peak - v1) / acc;
    if length <= 0.0 {
        0.0
    } else if d_acc + d_dec <= length {
        t_cruise
    } else {
        t_peak
    }
}

/// Full speed straight on, stopped at a turn of 90 degrees or more.
pub(crate) fn corner_speed(dyn_: &FlightDynamics, heading_in: f64, heading_out: f64) -> f64 {
    let turn = (((heading_out - heading_in).to_degrees() + 180.0).rem_euclid(360.0) - 180.0).abs();
    dyn_.cruise_speed_ms * 0.0f64.max(turn.min(90.0).to_radians().cos())
}

pub(crate) fn heading(a: Xy, b: Xy) -> f64 {
    (b.y - a.y).atan2(b.x - a.x)
}

pub(crate) fn leg_times(dyn_: &FlightDynamics, pts: &[Xy]) -> Vec<f64> {
    if pts.len() < 2 {
        return Vec::new();
    }
    let legs = pts.len() - 1;
    let lengths: Vec<f64> = pts
        .windows(2)
        .map(|w| (w[1].x - w[0].x).hypot(w[1].y - w[0].y))
        .collect();
    let headings: Vec<f64> = pts.windows(2).map(|w| heading(w[0], w[1])).collect();
    let mut v = vec![0.0; legs + 1];
    for i in 1..legs {
        v[i] = corner_speed(dyn_, headings[i - 1], headings[i]);
    }
    (0..legs)
        .map(|i| leg_time(dyn_, lengths[i], v[i], v[i + 1]))
        .collect()
}

pub(crate) fn straight_time(dyn_: &FlightDynamics, length: f64) -> f64 {
    if length <= 0.0 {
        return 0.0;
    }
    let (v_max, acc) = (dyn_.cruise_speed_ms, dyn_.accel_ms2);
    if v_max * v_max / acc <= length {
        2.0 * v_max / acc + (length - v_max * v_max / acc) / v_max
    } else {
        2.0 * (length / acc).sqrt()
    }
}

pub(crate) fn path_time(dyn_: &FlightDynamics, pts: &[Xy]) -> f64 {
    if pts.len() == 2 {
        return straight_time(dyn_, dist(pts[0], pts[1]));
    }
    numpy_sum(&leg_times(dyn_, pts))
}

/// A point of a flight profile: plane position and altitude above home.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Xyz {
    pub(crate) p: Xy,
    pub(crate) z: f64,
}

fn climb_time(dyn_: &FlightDynamics, a: Xyz, b: Xyz) -> f64 {
    let dz = b.z - a.z;
    let horizontal = path_time(dyn_, &[a.p, b.p]);
    let rate = if dz > 0.0 {
        dyn_.climb_speed_ms
    } else {
        dyn_.descent_speed_ms
    };
    horizontal.max(dz.abs() / rate)
}

/// When the vehicle reaches each point, from the start of the takeoff.
pub(crate) fn profile_timestamps(dyn_: &FlightDynamics, pts: &[Xyz]) -> Vec<f64> {
    if pts.is_empty() {
        return Vec::new();
    }
    let mut times = vec![pts[0].z / dyn_.climb_speed_ms];
    let mut run_start = 0;
    for i in 1..pts.len() {
        let (a, b) = (pts[i - 1], pts[i]);
        if (b.z - a.z).abs() < 1e-6 {
            continue;
        }
        let start = *times.last().unwrap_or(&0.0);
        times.extend(run_times(dyn_, &pts[run_start..i], start));
        let last = *times.last().unwrap_or(&0.0);
        times.push(last + climb_time(dyn_, a, b));
        run_start = i;
    }
    let start = *times.last().unwrap_or(&0.0);
    times.extend(run_times(dyn_, &pts[run_start..], start));
    times
}

fn run_times(dyn_: &FlightDynamics, run: &[Xyz], start: f64) -> Vec<f64> {
    if run.len() == 2 {
        return vec![start + straight_time(dyn_, dist(run[0].p, run[1].p))];
    }
    let flat: Vec<Xy> = run.iter().map(|q| q.p).collect();
    let mut acc = 0.0;
    leg_times(dyn_, &flat)
        .into_iter()
        .map(|t| {
            acc += t;
            start + acc
        })
        .collect()
}

/// Takeoff to landing.
pub(crate) fn profile_time(dyn_: &FlightDynamics, pts: &[Xyz]) -> f64 {
    match pts.last() {
        None => 0.0,
        Some(last) => {
            profile_timestamps(dyn_, pts).last().copied().unwrap_or(0.0)
                + last.z / dyn_.descent_speed_ms
        }
    }
}

pub(crate) fn vertical_seconds(dyn_: &FlightDynamics, survey_alt_m: f64) -> f64 {
    survey_alt_m / dyn_.climb_speed_ms + survey_alt_m / dyn_.descent_speed_ms
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::survey::fleet::geom::xy;

    #[test]
    fn straight_leg_matches_the_trapezoid() {
        let d = FlightDynamics::cruising(10.0);
        // 25 m and 5 s to reach 10 m/s at 2 m/s2, as long to stop: 100 m takes 15 s.
        assert!((straight_time(&d, 100.0) - 15.0).abs() < 1e-12);
        assert!((straight_time(&d, 200.0) - 25.0).abs() < 1e-12);
        // Straight on through a corner keeps full speed.
        assert!(
            (path_time(&d, &[xy(0.0, 0.0), xy(100.0, 0.0), xy(200.0, 0.0)]) - 25.0).abs() < 1e-9
        );
        // A U-turn stops at the corner.
        assert!((path_time(&d, &[xy(0.0, 0.0), xy(100.0, 0.0), xy(0.0, 0.0)]) - 30.0).abs() < 1e-9);
    }
}
