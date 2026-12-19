//! Transit layers: how vehicles that take off side by side reach the survey and come back without
//! meeting (old `transit_altitude_layers.py`). Every vehicle surveys at one altitude, so each gets
//! its own transit layer, a vertical minimum apart from the others and from the survey altitude.
//! Takeoff goes highest layer first and landing lowest first: around the homes the plan cannot
//! separate vehicles, and that order does. A sloped entry or exit is quicker than a vertical one
//! but crosses altitudes, so it is used only when the separation check accepts it.

use super::dynamics::{FlightDynamics, Xyz};
use super::geom::{Xy, dist, xy};
use crate::separation::DEFAULT_VERTICAL_MINIMUM_M;

const LOWEST_LAYER_M: f64 = 40.0;
/// The vertical minimum plus 2 m of altitude hold error.
const LAYER_STEP_M: f64 = DEFAULT_VERTICAL_MINIMUM_M + 2.0;

pub(crate) fn transit_layers(survey_alt_m: f64, max_alt_m: f64) -> Vec<f64> {
    let mut below = Vec::new();
    let mut h = LOWEST_LAYER_M;
    while h <= survey_alt_m - LAYER_STEP_M + 1e-9 {
        below.push(super::geom::py_round(h, 1));
        h += LAYER_STEP_M;
    }
    let mut h = survey_alt_m + LAYER_STEP_M;
    while h <= max_alt_m + 1e-9 {
        below.push(super::geom::py_round(h, 1));
        h += LAYER_STEP_M;
    }
    below
}

fn toward(a: Xy, b: Xy, distance: f64) -> Xy {
    let length = dist(a, b);
    if length <= distance {
        return b;
    }
    let t = distance / length;
    xy(a.x + t * (b.x - a.x), a.y + t * (b.y - a.y))
}

/// How a vehicle leaves and rejoins its transit layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Slopes {
    pub(crate) slope_in: bool,
    pub(crate) slope_out: bool,
}

pub(crate) const SLOPE_OPTIONS: [Slopes; 4] = [
    Slopes {
        slope_in: false,
        slope_out: false,
    },
    Slopes {
        slope_in: false,
        slope_out: true,
    },
    Slopes {
        slope_in: true,
        slope_out: false,
    },
    Slopes {
        slope_in: true,
        slope_out: true,
    },
];

pub(crate) const VERTICAL: Slopes = SLOPE_OPTIONS[0];

/// Home, up to the layer, across to the survey, the survey, and back. `transit` routes the legs
/// on the layer; a detoured leg is never sloped, as a slope is defined on the straight line.
pub(crate) fn flight_profile(
    home: Xy,
    route: &[Xy],
    layer_m: f64,
    survey_alt_m: f64,
    dyn_: &FlightDynamics,
    slopes: Slopes,
    transit: &dyn Fn(Xy, Xy) -> Vec<Xy>,
) -> Vec<Xyz> {
    let (entry, exit) = (route[0], route[route.len() - 1]);
    let leg_in = transit(home, entry);
    let leg_out = transit(exit, home);
    let slope_in = slopes.slope_in && leg_in.len() == 2;
    let slope_out = slopes.slope_out && leg_out.len() == 2;
    let dh = survey_alt_m - layer_m;
    let (rate_in, rate_out) = if dh > 0.0 {
        (dyn_.climb_speed_ms, dyn_.descent_speed_ms)
    } else {
        (dyn_.descent_speed_ms, dyn_.climb_speed_ms)
    };
    let at = |p: Xy, z: f64| Xyz { p, z };
    let mut pts = vec![at(home, layer_m)];
    pts.extend(leg_in[1..leg_in.len() - 1].iter().map(|&q| at(q, layer_m)));
    if slope_in {
        let start = toward(entry, home, dyn_.cruise_speed_ms * dh.abs() / rate_in);
        if start != home {
            pts.push(at(start, layer_m));
        }
    } else {
        pts.push(at(entry, layer_m));
    }
    pts.extend(route.iter().map(|&p| at(p, survey_alt_m)));
    if slope_out {
        pts.push(at(
            toward(exit, home, dyn_.cruise_speed_ms * dh.abs() / rate_out),
            layer_m,
        ));
    } else {
        pts.push(at(exit, layer_m));
    }
    pts.extend(
        leg_out[1..leg_out.len() - 1]
            .iter()
            .map(|&q| at(q, layer_m)),
    );
    if pts[pts.len() - 1].p != home {
        pts.push(at(home, layer_m));
    }
    pts
}

/// The first and last profile points at the survey altitude.
pub(crate) fn survey_span(profile: &[Xyz], survey_alt_m: f64) -> (usize, usize) {
    let at: Vec<usize> = profile
        .iter()
        .enumerate()
        .filter(|(_, q)| (q.z - survey_alt_m).abs() < 1e-6)
        .map(|(i, _)| i)
        .collect();
    (at[0], at[at.len() - 1])
}

pub(crate) fn launch_order(layers: &[f64]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..layers.len()).collect();
    order.sort_by(|&a, &b| layers[b].total_cmp(&layers[a]).then(a.cmp(&b)));
    order
}

pub(crate) fn landing_order(layers: &[f64]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..layers.len()).collect();
    order.sort_by(|&a, &b| layers[a].total_cmp(&layers[b]).then(a.cmp(&b)));
    order
}
