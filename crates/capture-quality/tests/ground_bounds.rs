//! The ground the quality map and the reshoot plan read lies inside `ground_bounds` (G6-20: the
//! field analysis reads the ground over that box before it assesses and plans). Each case plans
//! the survey's missing line, which runs to the site's east and west edges.

mod common;

use std::sync::Mutex;

use capture_quality::{
    AssessInput, GroundModel, RequestHeader, Weights, assess, ground_bounds, plan_reshoot,
};
use common::*;
use simi_geo::{LonLat, ValidPolygon};

/// Flat ground that keeps every point it is asked about.
#[derive(Default)]
struct Recorded(Mutex<Vec<LonLat>>);

impl GroundModel for Recorded {
    fn height_ellipsoid_m(&self, at: LonLat) -> Option<f64> {
        self.0.lock().unwrap().push(at);
        Some(GROUND_H)
    }
}

type Corners = (LonLat, LonLat);

fn inside(p: &LonLat, (sw, ne): Corners) -> bool {
    (sw.lon..=ne.lon).contains(&p.lon) && (sw.lat..=ne.lat).contains(&p.lat)
}

fn box_of(site: &ValidPolygon) -> Corners {
    let ring = site.ring();
    let fold = |pick: fn(&LonLat) -> f64, start: f64, f: fn(f64, f64) -> f64| {
        ring.iter().map(pick).fold(start, f)
    };
    (
        LonLat {
            lon: fold(|p| p.lon, f64::INFINITY, f64::min),
            lat: fold(|p| p.lat, f64::INFINITY, f64::min),
        },
        LonLat {
            lon: fold(|p| p.lon, f64::NEG_INFINITY, f64::max),
            lat: fold(|p| p.lat, f64::NEG_INFINITY, f64::max),
        },
    )
}

/// Assesses the survey without its gap line over `site`, plans with `header`, and checks every
/// ground read lies inside the ground bounds while some lie past the site's own box.
fn reads_stay_inside(site: &ValidPolygon, header: &RequestHeader) {
    let targets = targets();
    let ground = Recorded::default();
    let map = assess(
        &AssessInput {
            captures: &survey(&[GAP_LINE]),
            site,
            targets: &targets,
            sfm: None,
            predicted: None,
            weights: Weights::v1(),
        },
        &ground,
    );
    let request = plan_reshoot(&map, &ground, &budget(), header, Weights::v1());
    assert!(request.is_some(), "the missing line is planned");

    let bounds = ground_bounds(site, &header.basis, &budget(), Weights::v1())
        .expect("the camera is one the planner uses");
    let read = ground.0.lock().unwrap();
    assert!(
        read.iter().any(|p| !inside(p, box_of(site))),
        "the plan reads ground past the site's own box"
    );
    let outside: Vec<&LonLat> = read.iter().filter(|p| !inside(p, bounds)).collect();
    assert!(
        outside.is_empty(),
        "{} of {} reads outside {bounds:?}: {:?}",
        outside.len(),
        read.len(),
        &outside[..outside.len().min(5)]
    );
}

#[test]
fn a_gap_across_the_site_reads_inside_the_ground_bounds() {
    reads_stay_inside(&site(), &header());
}

/// The site ends at the gap's south side, so the oblique looking north at the gap stands off
/// past the site's south edge.
#[test]
fn obliques_beside_the_site_read_inside_the_ground_bounds() {
    let south = GAP_Y.0;
    let site = ValidPolygon::from_ring(vec![
        lonlat(0.0, south),
        lonlat(SITE_W, south),
        lonlat(SITE_W, SITE_H),
        lonlat(0.0, SITE_H),
    ])
    .expect("site is a valid polygon");
    reads_stay_inside(&site, &header());
}

/// A wide lens plans low, with a footprint taller than the oblique stand-off, so a strip runs
/// farther past the site's east and west edges than an oblique stands off.
#[test]
fn strip_run_outs_read_inside_the_ground_bounds() {
    let mut header = header();
    header.basis.camera.focal_length_mm = 4.0;
    reads_stay_inside(&site(), &header);
}
