//! Flight time and avoid zone exposure of every candidate route over a block, measured seam by
//! seam (old `block_route_times.py`). A path's time is the sum of its legs and each corner speed
//! depends on the legs either side, so variants and the links between them are timed once and
//! only the legs at a seam are timed again at the seam's speeds. The sum equals timing the joined
//! path, but for the order of additions.

use std::collections::HashMap;

use super::cells::{AreaPaths, BlockRoutes};
use super::dynamics::{FlightDynamics, corner_speed, heading, leg_time};
use super::geom::{Xy, numpy_sum};
use super::zones::SoftZones;

/// A point sequence's end legs, the time of the legs between them, and its zone exposure.
#[derive(Debug, Clone, Copy)]
struct Legs {
    count: usize,
    first_len: f64,
    first_heading: f64,
    last_len: f64,
    last_heading: f64,
    speed_after_first: f64,
    speed_before_last: f64,
    middle_s: f64,
    exposure: f64,
}

fn legs(dyn_: &FlightDynamics, pts: &[Xy], zones: Option<&SoftZones>) -> Legs {
    let length: Vec<f64> = pts
        .windows(2)
        .map(|w| (w[1].x - w[0].x).hypot(w[1].y - w[0].y))
        .collect();
    let headings: Vec<f64> = pts.windows(2).map(|w| heading(w[0], w[1])).collect();
    let count = length.len();
    let corner: Vec<f64> = (1..count)
        .map(|i| corner_speed(dyn_, headings[i - 1], headings[i]))
        .collect();
    let middle = if count > 2 {
        let times: Vec<f64> = (1..count - 1)
            .map(|i| leg_time(dyn_, length[i], corner[i - 1], corner[i]))
            .collect();
        numpy_sum(&times)
    } else {
        0.0
    };
    // Legs outside every zone add 0 and are skipped, as the old sum skipped them.
    let exposure = zones.map_or(0.0, |z| {
        pts.windows(2)
            .map(|w| z.segment_exposure(w[0], w[1]))
            .filter(|v| *v != 0.0)
            .sum()
    });
    Legs {
        count,
        first_len: length[0],
        first_heading: headings[0],
        last_len: length[count - 1],
        last_heading: headings[count - 1],
        speed_after_first: if count > 1 { corner[0] } else { 0.0 },
        speed_before_last: if count > 1 { corner[count - 2] } else { 0.0 },
        middle_s: middle,
        exposure,
    }
}

type Key = (u64, u64, u64, u64);

pub(crate) struct BlockRouteTimer<'a> {
    dyn_: FlightDynamics,
    paths: &'a AreaPaths,
    zones: Option<&'a SoftZones>,
    links: HashMap<Key, Legs>,
}

impl<'a> BlockRouteTimer<'a> {
    pub(crate) fn new(
        dyn_: FlightDynamics,
        paths: &'a AreaPaths,
        zones: &'a SoftZones,
    ) -> BlockRouteTimer<'a> {
        BlockRouteTimer {
            dyn_,
            paths,
            zones: (!zones.empty()).then_some(zones),
            links: HashMap::new(),
        }
    }

    fn link(&mut self, from: Xy, to: Xy) -> Legs {
        let k = (
            from.x.to_bits(),
            from.y.to_bits(),
            to.x.to_bits(),
            to.y.to_bits(),
        );
        if let Some(found) = self.links.get(&k) {
            return *found;
        }
        let path = self.paths.path(from, to);
        let found = legs(&self.dyn_, &path, self.zones);
        self.links.insert(k, found);
        found
    }

    /// Per route: survey flight time (s) and zone exposure (m, 0 without zones).
    pub(crate) fn times(&mut self, plan: &BlockRoutes) -> (Vec<f64>, Vec<f64>) {
        let d = self.dyn_;
        let vlegs: Vec<Legs> = plan
            .variants
            .iter()
            .map(|v| legs(&d, &v.points, self.zones))
            .collect();
        let mut total = vec![0.0; plan.len()];
        let mut exposure = vec![0.0; plan.len()];
        let mut seams: HashMap<(usize, usize), (f64, f64, f64, f64)> = HashMap::new();
        for (r, row) in plan.picks.iter().enumerate() {
            let cells = row.len();
            for pair in row.windows(2) {
                let (x, y) = (pair[0], pair[1]);
                if seams.contains_key(&(x, y)) {
                    continue;
                }
                let from = *plan.variants[x]
                    .points
                    .last()
                    .expect("variants have points");
                let to = plan.variants[y].points[0];
                let link = self.link(from, to);
                let out_x = corner_speed(&d, vlegs[x].last_heading, link.first_heading);
                let out_y = corner_speed(&d, link.last_heading, vlegs[y].first_heading);
                let single = leg_time(&d, link.first_len, out_x, out_y);
                let multi = link.middle_s
                    + leg_time(&d, link.first_len, out_x, link.speed_after_first)
                    + leg_time(&d, link.last_len, link.speed_before_last, out_y);
                let link_s = if link.count > 1 { multi } else { single };
                seams.insert((x, y), (out_x, out_y, link_s, link.exposure));
            }
            let mut t = 0.0;
            let mut m = 0.0;
            for i in 0..cells {
                let x = row[i];
                let v = vlegs[x];
                let speed_in = if i > 0 {
                    seams[&(row[i - 1], x)].1
                } else {
                    0.0
                };
                let speed_out = if i < cells - 1 {
                    seams[&(x, row[i + 1])].0
                } else {
                    0.0
                };
                let single = leg_time(&d, v.first_len, speed_in, speed_out);
                let multi = v.middle_s
                    + leg_time(&d, v.first_len, speed_in, v.speed_after_first)
                    + leg_time(&d, v.last_len, v.speed_before_last, speed_out);
                t += if v.count > 1 { multi } else { single };
                m += v.exposure;
                if i < cells - 1 {
                    let seam = seams[&(x, row[i + 1])];
                    t += seam.2;
                    m += seam.3;
                }
            }
            total[r] = t;
            exposure[r] = m;
        }
        (total, exposure)
    }
}
