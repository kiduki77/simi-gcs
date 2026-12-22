use serde_json::json;
use simi_geo::{LonLat, Utmk, from_utmk, to_utmk};

use super::*;
use crate::survey::capture_quality::{self, CaptureQuality, Photo, QualityGrid};
use crate::survey::profiles::ProfileTag;

fn nadir_intent() -> WorldCaptureIntent {
    serde_json::from_value(json!({
        "site": [
            { "lat_deg": 37.5010, "lon_deg": 127.4410 },
            { "lat_deg": 37.5010, "lon_deg": 127.4428 },
            { "lat_deg": 37.5025, "lon_deg": 127.4428 },
            { "lat_deg": 37.5025, "lon_deg": 127.4410 },
        ],
        "profiles": [{ "kind": "nadir", "angle_deg": 0.0 }],
        "altitude": { "kind": "fixed" },
        "camera": {
            "label": "Mavic 3E", "sensor_width_mm": 17.3, "sensor_height_mm": 13.0,
            "focal_length_mm": 12.29, "image_width_px": 5280, "image_height_px": 3956,
        },
        "trigger": { "kind": "distance", "m": 2.0 },
        "exposure": { "shutter_max_s": 0.002, "iso_max": 400 },
        "targets": {
            "gsd_m_per_px": 0.02, "front_overlap": 0.8, "side_overlap": 0.7,
            "min_views": 9, "stereo_angle_deg": [5.0, 45.0],
        },
        "ground_checks": [],
    }))
    .expect("an intent")
}

/// The checked site and the passes of the intent's one grid profile.
fn plan_passes(intent: &WorldCaptureIntent) -> Result<(ValidPolygon, Vec<PassPlan>), PlanIssue> {
    let polygon = check_intent(intent)?;
    let passes = grid_passes(intent, &polygon, &intent.profiles[0])?;
    Ok((polygon, passes))
}

/// The report over level ground at 0 m, home on it, of every photo the passes take except those
/// `keep` refuses.
fn report(intent: &WorldCaptureIntent, keep: impl Fn(Utmk) -> bool) -> CaptureQuality {
    let (polygon, passes) = plan_passes(intent).expect("planned");
    let mut photos = Vec::new();
    let mut overlaps = Vec::new();
    for pass in &passes {
        let taken = pass_photos(pass);
        overlaps.push(capture_quality::pass_overlap(pass, &taken));
        photos.extend(
            taken
                .iter()
                .filter(|photo| keep(photo.at))
                .map(|photo| Photo {
                    at: photo.at,
                    amsl_m: pass.alt_m,
                    heading_deg: photo.camera_heading_deg,
                    pitch_deg: photo.pitch_deg,
                    profile: ProfileTag::Nadir,
                }),
        );
    }
    let grid = QualityGrid::over(&polygon);
    let samples = grid.len();
    let grid = grid.with_ground(vec![0.0; samples]);
    capture_quality::assess(
        &grid,
        &photos,
        &intent.camera,
        &intent.targets,
        &overlaps,
        &[ProfileTag::Nadir],
    )
}

/// Whether `p` is inside the ring, by the crossings of a ray east.
fn inside(ring: &[PlanPoint], p: LonLat) -> bool {
    let mut crossings = 0;
    for (n, a) in ring.iter().enumerate() {
        let b = ring[(n + 1) % ring.len()];
        if (a.lat_deg > p.lat) != (b.lat_deg > p.lat) {
            let lon =
                a.lon_deg + (p.lat - a.lat_deg) / (b.lat_deg - a.lat_deg) * (b.lon_deg - a.lon_deg);
            if lon > p.lon {
                crossings += 1;
            }
        }
    }
    crossings % 2 == 1
}

#[test]
fn quality_report_finds_gap() {
    let intent = nadir_intent();
    let whole = report(&intent, |_| true);
    assert!(whole.gaps.is_empty(), "{:?}", whole.gaps);
    assert!(whole.meets_targets);

    let centre = to_utmk(LonLat {
        lon: 127.4419,
        lat: 37.50175,
    });
    let near = |p: Utmk| (p.x - centre.x).hypot(p.y - centre.y) < 60.0;
    let holed = report(&intent, |p| !near(p));

    assert!(!holed.meets_targets);
    assert!(holed.expected_photos < whole.expected_photos);
    assert!(
        holed
            .gaps
            .iter()
            .any(|ring| inside(ring, from_utmk(centre))),
        "the photos left out leave a gap over the centre: {:?}",
        holed.gaps
    );
    let corner = LonLat {
        lon: 127.44105,
        lat: 37.50105,
    };
    assert!(
        !holed.gaps.iter().any(|ring| inside(ring, corner)),
        "the corner far from the hole is still seen"
    );
    assert!(holed.surfaces[0].min_views < whole.surfaces[0].min_views);
}

#[test]
fn time_trigger_speed_spaces_photos_as_the_overlap_needs() {
    let mut intent = nadir_intent();
    intent.trigger = CaptureTrigger::Time { s: 2.0 };
    let (_, passes) = plan_passes(&intent).expect("planned");
    let (_, by_distance) = plan_passes(&nadir_intent()).expect("planned");
    let pass = &passes[0];
    let speed = pass.speed_mps.expect("a time trigger sets the speed");
    assert!((speed * 2.0 - by_distance[0].photo_distance_m).abs() < 1e-9);
    assert!((pass.photo_distance_m - by_distance[0].photo_distance_m).abs() < 1e-9);

    intent.trigger = CaptureTrigger::Time { s: 30.0 };
    let (_, slow) = plan_passes(&intent).expect("planned");
    assert!(slow[0].speed_mps.expect("a speed") < speed);
    intent.trigger = CaptureTrigger::Time { s: 0.01 };
    let (_, fast) = plan_passes(&intent).expect("planned");
    assert_eq!(fast[0].speed_mps, Some(MAX_SPEED_MPS));
}

#[test]
fn terrain_following_never_asks_less_clearance_than_a_survey() {
    let mut intent = nadir_intent();
    intent.altitude = AltitudeMode::TerrainFollow(FollowConfig {
        clearance_ratio: 0.1,
        max_spacing_m: 30.0,
    });
    let refused = plan_passes(&intent).expect_err("refused");
    assert_eq!(refused.code, PlanIssueCode::ValueOutOfRange);
    assert_eq!(refused.params["field"], "clearance_ratio");
}

#[test]
fn every_line_sees_the_site_from_end_to_end() {
    let (polygon, passes) = plan_passes(&nadir_intent()).expect("planned");
    let pass = &passes[0];
    let (south, north) = polygon
        .plane()
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), p| {
            (lo.min(p.y), hi.max(p.y))
        });
    for line in &pass.lines {
        let (lo, hi) = (line.from.y.min(line.to.y), line.from.y.max(line.to.y));
        assert!(lo + pass.band.far_m <= south && hi + pass.band.near_m >= north);
    }
}

#[test]
fn flight_without_capture_gets_no_upload_warning() {
    assert_eq!(upload_warnings(&[], None), Vec::new());
}
