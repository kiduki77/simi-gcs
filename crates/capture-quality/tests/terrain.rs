//! Requests over sloping ground stay inside their own height range where G4-34 measures it: at
//! both ends of every view's 4 m pass and of every strip.

mod common;

use capture_quality::{AssessInput, GroundModel, Weights, assess, plan_reshoot};
use common::*;
use simi_geo::{LonLat, Utmk, from_utmk, to_utmk};
use world_api::reshoot::{GeoPoint3, ReshootRequest};

/// G4-34's view pass length and height tolerance (`ops-mission/src/reshoot/judge.rs`).
const VIEW_LINE_M: f64 = 4.0;
const RANGE_TOLERANCE_M: f64 = 0.05;

/// Ground rising `rise` metres per metre east of the site's west edge.
struct Slope {
    rise: f64,
}

impl GroundModel for Slope {
    fn height_ellipsoid_m(&self, at: LonLat) -> Option<f64> {
        Some(GROUND_H + self.rise * (to_utmk(at).x - origin().x))
    }
}

fn plane(p: &GeoPoint3) -> Utmk {
    to_utmk(LonLat {
        lon: p.lon,
        lat: p.lat,
    })
}

/// Every pass end G4-34 flies, with its height above the ellipsoid and a name for the message.
fn pass_ends(request: &ReshootRequest) -> Vec<(String, Utmk, f64)> {
    let mut ends = Vec::new();
    for t in &request.targets {
        for v in &t.views {
            let p = plane(&v.position);
            let (s, c) = v.look.heading_deg.to_radians().sin_cos();
            for d in [-VIEW_LINE_M / 2.0, VIEW_LINE_M / 2.0] {
                ends.push((
                    format!(
                        "{} view heading {} end {d}",
                        t.id.as_str(),
                        v.look.heading_deg
                    ),
                    Utmk {
                        x: p.x + d * s,
                        y: p.y + d * c,
                    },
                    v.position.h_ellipsoid_m,
                ));
            }
        }
        for (n, s) in t.strips.iter().enumerate() {
            let h = s.start.h_ellipsoid_m.max(s.end.h_ellipsoid_m);
            for (end, p) in [("start", &s.start), ("end", &s.end)] {
                ends.push((format!("{} strip {n} {end}", t.id.as_str()), plane(p), h));
            }
        }
    }
    ends
}

#[test]
fn sloping_ground_keeps_every_pass_end_in_range() {
    let ground = Slope { rise: 0.1 };
    let site = site();
    let targets = targets();
    let map = assess(
        &AssessInput {
            captures: &survey(&[GAP_LINE]),
            site: &site,
            targets: &targets,
            sfm: None,
            predicted: None,
            weights: Weights::v1(),
        },
        &ground,
    );
    // The planned height sits on the floor of the first range and on the ceiling of the second.
    for (range, must_plan) in [((70.0, 75.0), true), ((60.0, 66.0), false)] {
        let mut budget = budget();
        budget.alt_agl_m = range;
        let request = plan_reshoot(&map, &ground, &budget, &header(), Weights::v1());
        let Some(request) = request else {
            assert!(!must_plan, "{range:?}: a local grid fits the range");
            continue;
        };
        world_api::reshoot::check(&request).unwrap();
        let ends = pass_ends(&request);
        assert!(!ends.is_empty());
        for (name, at, h) in ends {
            let agl = h - ground.height_ellipsoid_m(from_utmk(at)).unwrap();
            assert!(
                agl >= range.0 - RANGE_TOLERANCE_M && agl <= range.1 + RANGE_TOLERANCE_M,
                "{range:?}: {name} is {agl:.3} m above the ground"
            );
        }
    }
}
