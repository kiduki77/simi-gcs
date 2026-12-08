//! Spec A-6 against an oracle that shares no geometry code with the clamp: winding numbers for
//! the side, point to segment distances for the depth, and dense sampling along the path that
//! would be flown. Random star-shaped fences, starts on both sides of each boundary and in its
//! band, and random targets. The seed is fixed so CI runs the same cases every time.

use std::collections::BTreeSet;

use ops_api::{FenceKind, FenceName, Position, Sysid};
use ops_vehicle::fence::{AppliesTo, ClampResult, Fence, FenceSet, Margin, clamp};
use proptest::prelude::*;
use proptest::test_runner::{Config, RngSeed};
use simi_geo::{LonLat, Utmk, ValidPolygon, from_utmk, to_utmk};

const SAMPLES: usize = 4_000;
/// Slack for sampled depths; the clamp itself is exact to a micrometre.
const SLACK_M: f64 = 1e-4;

fn origin() -> Utmk {
    to_utmk(LonLat {
        lon: 127.0,
        lat: 37.5,
    })
}

fn position(p: (f64, f64)) -> Position {
    let c = origin();
    let q = from_utmk(Utmk {
        x: c.x + p.0,
        y: c.y + p.1,
    });
    Position {
        lat_deg: q.lat,
        lon_deg: q.lon,
    }
}

fn local(p: Position) -> (f64, f64) {
    let c = origin();
    let q = to_utmk(LonLat {
        lon: p.lon_deg,
        lat: p.lat_deg,
    });
    (q.x - c.x, q.y - c.y)
}

/// The oracle's view of one fence: its ring in local metres, its kind, and its destination
/// margin (0 for a keep-in zone with no point 5 m deep, which is judged at its real boundary).
struct Oracle {
    ring: Vec<(f64, f64)>,
    keep_in: bool,
    margin: f64,
}

impl Oracle {
    fn of(fence: &Fence) -> Self {
        let c = origin();
        Self {
            ring: fence
                .polygon
                .plane()
                .iter()
                .map(|p| (p.x - c.x, p.y - c.y))
                .collect(),
            keep_in: fence.kind == FenceKind::KeepIn,
            margin: fence.margin(Margin::Destination),
        }
    }

    fn winding(&self, p: (f64, f64)) -> i32 {
        let n = self.ring.len();
        let mut w = 0;
        for i in 0..n {
            let (a, b) = (self.ring[i], self.ring[(i + 1) % n]);
            let side = (b.0 - a.0) * (p.1 - a.1) - (p.0 - a.0) * (b.1 - a.1);
            if a.1 <= p.1 && b.1 > p.1 && side > 0.0 {
                w += 1;
            } else if a.1 > p.1 && b.1 <= p.1 && side < 0.0 {
                w -= 1;
            }
        }
        w
    }

    fn boundary_distance(&self, p: (f64, f64)) -> f64 {
        let n = self.ring.len();
        (0..n)
            .map(|i| {
                let (a, b) = (self.ring[i], self.ring[(i + 1) % n]);
                let (ex, ey) = (b.0 - a.0, b.1 - a.1);
                let t =
                    (((p.0 - a.0) * ex + (p.1 - a.1) * ey) / (ex * ex + ey * ey)).clamp(0.0, 1.0);
                (p.0 - a.0 - t * ex).hypot(p.1 - a.1 - t * ey)
            })
            .fold(f64::INFINITY, f64::min)
    }

    /// Positive on the legal side.
    fn depth(&self, p: (f64, f64)) -> f64 {
        let d = self.boundary_distance(p);
        let inside = self.winding(p) != 0;
        if inside == self.keep_in { d } else { -d }
    }
}

fn lerp(a: (f64, f64), b: (f64, f64), t: f64) -> (f64, f64) {
    (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t)
}

/// What A-6 demands of the path actually flown, from `from` to `end`, for one fence.
fn check_flown(oracle: &Oracle, from: (f64, f64), end: (f64, f64)) -> Result<(), String> {
    let margin = oracle.margin;
    let depths: Vec<f64> = (0..=SAMPLES)
        .map(|k| oracle.depth(lerp(from, end, k as f64 / SAMPLES as f64)))
        .collect();
    let start = depths[0];
    let clear_from = depths.iter().position(|&d| d >= margin - SLACK_M);
    let retreat = &depths[..clear_from.unwrap_or(depths.len())];
    if let Some(k) = retreat.windows(2).position(|w| w[1] < w[0] - SLACK_M) {
        return Err(format!(
            "depth falls during the retreat at sample {k}: {}",
            retreat[k]
        ));
    }
    match clear_from {
        None if *depths.last().unwrap() <= start => {
            Err(format!("ends no deeper than it started ({start})"))
        }
        None => Ok(()),
        Some(k) => match depths[k..].iter().position(|&d| d < margin - SLACK_M) {
            Some(j) => Err(format!(
                "back into the band after the clear interior: {} at sample {}",
                depths[k + j],
                k + j
            )),
            None => Ok(()),
        },
    }
}

fn star(centre: (f64, f64), radii: &[f64], turns: &[f64]) -> Vec<(f64, f64)> {
    let mut angles: Vec<f64> = turns.iter().map(|t| t * std::f64::consts::TAU).collect();
    angles.sort_by(f64::total_cmp);
    angles
        .iter()
        .zip(radii)
        .map(|(a, r)| (centre.0 + r * a.cos(), centre.1 + r * a.sin()))
        .collect()
}

fn fence(name: &str, keep_in: bool, ring: &[(f64, f64)]) -> Option<Fence> {
    let lonlat = ring
        .iter()
        .map(|&p| {
            let q = position(p);
            LonLat {
                lon: q.lon_deg,
                lat: q.lat_deg,
            }
        })
        .collect();
    let polygon = ValidPolygon::from_ring(lonlat).ok()?;
    let kind = if keep_in {
        FenceKind::KeepIn
    } else {
        FenceKind::KeepOut
    };
    Some(Fence::new(
        FenceName::new(name).unwrap(),
        kind,
        polygon,
        AppliesTo::All,
        1,
        "property".to_owned(),
        0,
    ))
}

/// A point near the boundary: on edge `edge` at `along`, moved `off` metres along the edge's
/// left normal.
fn near_boundary(ring: &[(f64, f64)], edge: usize, along: f64, off: f64) -> (f64, f64) {
    let (a, b) = (ring[edge % ring.len()], ring[(edge + 1) % ring.len()]);
    let (ex, ey) = (b.0 - a.0, b.1 - a.1);
    let len = ex.hypot(ey);
    let p = lerp(a, b, along);
    (p.0 - ey / len * off, p.1 + ex / len * off)
}

/// Radii, turns, centre and whether it is a keep-in zone.
type StarRing = (Vec<f64>, Vec<f64>, (f64, f64), bool);

#[derive(Debug, Clone)]
struct Case {
    rings: Vec<StarRing>,
    start: Start,
    target: (f64, f64),
}

#[derive(Debug, Clone)]
enum Start {
    Anywhere((f64, f64)),
    NearBoundary {
        fence: usize,
        edge: usize,
        along: f64,
        off: f64,
    },
}

fn ring_strategy() -> impl Strategy<Value = StarRing> {
    (3usize..10).prop_flat_map(|n| {
        (
            prop::collection::vec(30.0f64..300.0, n),
            prop::collection::vec(0.0f64..1.0, n),
            (-150.0f64..150.0, -150.0f64..150.0),
            any::<bool>(),
        )
    })
}

fn case_strategy() -> impl Strategy<Value = Case> {
    let start = prop_oneof![
        (-500.0f64..500.0, -500.0f64..500.0).prop_map(Start::Anywhere),
        (0usize..2, 0usize..10, 0.0f64..1.0, -12.0f64..12.0).prop_map(
            |(fence, edge, along, off)| Start::NearBoundary {
                fence,
                edge,
                along,
                off
            }
        ),
    ];
    (
        prop::collection::vec(ring_strategy(), 1..=2),
        start,
        (-500.0f64..500.0, -500.0f64..500.0),
    )
        .prop_map(|(rings, start, target)| Case {
            rings,
            start,
            target,
        })
}

fn config() -> Config {
    Config {
        cases: 1_500,
        rng_seed: RngSeed::Fixed(0x5_1316),
        failure_persistence: None,
        max_global_rejects: 50_000,
        ..Config::default()
    }
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn nothing_unsafe_is_sent(case in case_strategy()) {
        let fences: Vec<Fence> = case
            .rings
            .iter()
            .enumerate()
            .filter_map(|(i, (radii, turns, centre, keep_in))| {
                fence(&format!("f{i}"), *keep_in, &star(*centre, radii, turns))
            })
            .collect();
        prop_assume!(!fences.is_empty());
        let from = match case.start {
            Start::Anywhere(p) => p,
            Start::NearBoundary { fence, edge, along, off } => {
                let oracle = Oracle::of(&fences[fence % fences.len()]);
                near_boundary(&oracle.ring, edge, along, off)
            }
        };
        let set = FenceSet::new(fences.clone());
        let sysid = Sysid::new(1).unwrap();
        let (end, clamped_by) =
            match clamp(sysid, Some(position(from)), position(case.target), &set) {
                ClampResult::Unchanged => (case.target, None),
                ClampResult::Clamped { applied, fence } => (local(applied), Some(fence)),
                ClampResult::Blocked(_) => return Ok(()),
                ClampResult::NoFreshPosition => unreachable!("every case has a position"),
            };
        for fence in &fences {
            let oracle = Oracle::of(fence);
            if let Err(why) = check_flown(&oracle, from, end) {
                prop_assert!(false, "{}: {why}; from {from:?} to {end:?}", fence.name.as_str());
            }
            if clamped_by.as_ref() == Some(&fence.name) {
                let depth = oracle.depth(end);
                prop_assert!(
                    (depth - oracle.margin).abs() < 1e-3,
                    "{}: pulled back to depth {depth}",
                    fence.name.as_str()
                );
            }
        }
    }

    #[test]
    fn a_path_clear_of_every_band_goes_unchanged(case in case_strategy()) {
        let fences: Vec<Fence> = case
            .rings
            .iter()
            .enumerate()
            .filter_map(|(i, (radii, turns, centre, keep_in))| {
                fence(&format!("f{i}"), *keep_in, &star(*centre, radii, turns))
            })
            .collect();
        prop_assume!(!fences.is_empty());
        let Start::Anywhere(from) = case.start else {
            return Ok(());
        };
        let clear = fences.iter().all(|fence| {
            let oracle = Oracle::of(fence);
            (0..=SAMPLES).all(|k| {
                oracle.depth(lerp(from, case.target, k as f64 / SAMPLES as f64))
                    > oracle.margin + 0.01
            })
        });
        prop_assume!(clear);
        let set = FenceSet::new(fences);
        prop_assert_eq!(
            clamp(Sysid::new(1).unwrap(), Some(position(from)), position(case.target), &set),
            ClampResult::Unchanged
        );
    }
}

#[test]
fn the_oracle_agrees_with_itself_on_a_square() {
    let oracle = Oracle {
        ring: vec![(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)],
        keep_in: true,
        margin: 5.0,
    };
    assert_eq!(oracle.depth((5.0, 5.0)), 5.0);
    assert_eq!(oracle.depth((12.0, 5.0)), -2.0);
    let set = BTreeSet::from([oracle.winding((5.0, 5.0)), oracle.winding((-1.0, 5.0))]);
    assert_eq!(set, BTreeSet::from([0, 1]));
}
