//! The plan's G6-19 tests: the quality map and the reshoot request on a synthetic survey.

mod common;

use capture_quality::{
    AssessInput, CellPrediction, CellQuality, GroundModel, QualityMap, SfmEvidence, SkipReason,
    Weights, assess, plan_reshoot,
};
use common::*;
use record_api::capture::CaptureSet;
use simi_geo::{LonLat, to_utmk};
use world_api::reshoot::{AnalysisStage, GeoPoint, ReshootReason};

fn map_of(
    set: &CaptureSet,
    sfm: Option<SfmEvidence<'_>>,
    predicted: Option<&[CellPrediction]>,
    ground: &dyn GroundModel,
) -> QualityMap {
    let site = site();
    let targets = targets();
    assess(
        &AssessInput {
            captures: set,
            site: &site,
            targets: &targets,
            sfm,
            predicted,
            weights: Weights::v1(),
        },
        ground,
    )
}

/// The cell holding the point `(x, y)` metres from the site's south-west corner.
fn cell(map: &QualityMap, x: f64, y: f64) -> &CellQuality {
    let p = at(x, y);
    let g = map.grid;
    let col = ((p.x - g.origin_x) / g.cell_m).floor() as u32;
    let row = ((p.y - g.origin_y) / g.cell_m).floor() as u32;
    map.cells
        .iter()
        .find(|c| c.col == col && c.row == row)
        .expect("the point is inside the site")
}

fn gap_cells(map: &QualityMap) -> Vec<&CellQuality> {
    map.cells
        .iter()
        .filter(|c| {
            let p = to_utmk(LonLat {
                lon: c.at.lon,
                lat: c.at.lat,
            });
            let y = p.y - origin().y;
            y > GAP_Y.0 + 1.0 && y < GAP_Y.1 - 1.0
        })
        .collect()
}

#[test]
fn geometry_stage_finds_missing_trigger_strip() {
    let full = map_of(&survey(&[]), None, None, &Flat);
    let cut = map_of(&survey(&[GAP_LINE]), None, None, &Flat);
    assert_eq!(cut.stages, vec![AnalysisStage::Geometry]);

    let below = Weights::v1().plan.target_below;
    assert!(
        full.cells.iter().all(|c| c.score >= below),
        "a full survey needs no reshoot"
    );
    let band = gap_cells(&cut);
    assert!(!band.is_empty());
    for c in &band {
        assert_eq!(c.views, 0);
        assert_eq!(c.score, 0.0);
        assert_eq!(c.reasons.first(), Some(&ReshootReason::Gap));
    }
    let beside = cell(&cut, 100.0, 50.0);
    assert!(beside.views >= 3 && beside.score >= below, "{beside:?}");

    let request = plan_reshoot(&cut, &Flat, &budget(), &header(), Weights::v1())
        .expect("the gap needs a reshoot");
    let top = &request.targets[0];
    assert_eq!(top.reason, ReshootReason::Gap);
    assert!(in_gap(top), "the top target lies on the gap");
    for x in [10.0, 60.0, 100.0, 140.0, 190.0] {
        assert!(
            request.targets.iter().any(|t| region_holds(t, x, 81.0)),
            "a target covers the gap at x = {x}"
        );
    }
}

/// Whether the target's centre lies in the band the missing line leaves unseen.
fn in_gap(target: &world_api::reshoot::ReshootTarget) -> bool {
    let c = to_utmk(LonLat {
        lon: target.centroid.lon,
        lat: target.centroid.lat,
    });
    let (x, y) = (c.x - origin().x, c.y - origin().y);
    (0.0..=SITE_W).contains(&x) && y > GAP_Y.0 && y < GAP_Y.1
}

#[test]
fn low_confidence_images_not_counted() {
    let mut set = survey(&[]);
    for r in &mut set.records {
        if r.image.name.starts_with(&format!("s1/L{GAP_LINE}_")) {
            r.confidence.overall = 0.2;
            r.confidence.image = 0.2;
        }
    }
    let map = map_of(&set, None, None, &Flat);
    assert_eq!(map.counted, 72);
    assert_eq!(map.skipped.len(), 24);
    assert!(
        map.skipped
            .iter()
            .all(|s| s.reason == SkipReason::LowConfidence)
    );

    for c in gap_cells(&map) {
        assert_eq!(c.views, 0);
        assert!(c.excluded_views > 0, "{c:?}");
        assert_eq!(c.reasons.first(), Some(&ReshootReason::Gap));
        assert!(
            c.reasons.contains(&ReshootReason::Blur),
            "image confidence was the low one"
        );
    }
}

#[test]
fn stereo_angle_window_applied() {
    // Pairs of photos of the site's centre from 60 m up, either side of straight down: a 20, a 70
    // and a 4 degree pair.
    let (cx, cy) = (100.0, 60.0);
    let off = |deg: f64| AGL * deg.to_radians().tan();
    let looking = |name: &str, seq: u32, dx: f64, deg: f64| {
        let heading = if dx < 0.0 { 90.0 } else { 270.0 };
        record(name, seq, cx + dx, cy, heading, -(90.0 - deg))
    };
    let set = |records| CaptureSet {
        records,
        calibrations: vec![calibration()],
    };
    let narrow = set(vec![
        looking("a.jpg", 1, -off(10.0), 10.0),
        looking("b.jpg", 2, off(10.0), 10.0),
    ]);
    let wide = set(vec![
        looking("c.jpg", 3, -off(35.0), 35.0),
        looking("d.jpg", 4, off(35.0), 35.0),
    ]);

    let n = map_of(&narrow, None, None, &Flat);
    let centre = cell(&n, cx, cy);
    assert_eq!(centre.views, 2);
    assert!((centre.angle_spread_deg - 20.0).abs() < 0.5, "{centre:?}");
    assert_eq!(centre.stereo_pairs_in_window, 1);

    let w = map_of(&wide, None, None, &Flat);
    let centre = cell(&w, cx, cy);
    assert_eq!(centre.views, 2);
    assert!((centre.angle_spread_deg - 70.0).abs() < 0.5, "{centre:?}");
    assert_eq!(
        centre.stereo_pairs_in_window, 0,
        "70 degrees is outside 8 to 60"
    );
    assert!(
        !centre.reasons.contains(&ReshootReason::NarrowBaseline),
        "too wide is not narrow"
    );

    let close = set(vec![
        looking("e.jpg", 5, -off(2.0), 2.0),
        looking("f.jpg", 6, off(2.0), 2.0),
    ]);
    let c = map_of(&close, None, None, &Flat);
    let centre = cell(&c, cx, cy);
    assert_eq!(
        centre.stereo_pairs_in_window, 0,
        "4 degrees is outside 8 to 60"
    );
    assert!(centre.reasons.contains(&ReshootReason::NarrowBaseline));
}

#[test]
fn sfm_stage_flags_unregistered_images() {
    let set = survey(&[]);
    let gap_photo = |name: &str| name.starts_with(&format!("s1/L{GAP_LINE}_"));
    let model = sparse(&set, |name| !gap_photo(name));

    let map = map_of(
        &set,
        Some(SfmEvidence {
            model: &model,
            attempted: None,
        }),
        None,
        &Flat,
    );
    assert_eq!(
        map.stages,
        vec![AnalysisStage::Geometry, AnalysisStage::PreviewSfm]
    );
    let sfm = map.sfm.as_ref().unwrap();
    assert_eq!(sfm.registered, 72);
    let mut expected: Vec<String> = (0..24).map(|n| line_name(GAP_LINE, n)).collect();
    expected.sort();
    assert_eq!(sfm.unregistered, expected);
    assert!(sfm.alignment_rms_m.unwrap() < 0.01, "{sfm:?}");
    for c in gap_cells(&map) {
        assert_eq!(c.views, 0, "unregistered photos do not count");
        assert_eq!(c.reasons.first(), Some(&ReshootReason::Gap));
    }
    let beside = cell(&map, 100.0, 40.0);
    assert!(beside.track_count.unwrap() > 0);
    assert!((beside.reproj_px.unwrap() - 0.4).abs() < 1e-9);
    assert!(beside.depth_uncertainty_m.is_some());

    // Photos registration was never given keep their recorded-pose views.
    let attempted: Vec<String> = set
        .records
        .iter()
        .map(|r| r.image.name.clone())
        .filter(|name| !gap_photo(name))
        .collect();
    let map = map_of(
        &set,
        Some(SfmEvidence {
            model: &model,
            attempted: Some(&attempted),
        }),
        None,
        &Flat,
    );
    assert!(map.sfm.as_ref().unwrap().unregistered.is_empty());
    for c in gap_cells(&map) {
        assert!(c.views >= 3, "{c:?}");
    }
}

#[test]
fn predictor_scores_blend_into_cells() {
    let set = survey(&[]);
    let plain = map_of(&set, None, None, &Flat);
    let low = cell(&plain, 100.0, 40.0).clone();
    let other = cell(&plain, 150.0, 40.0).clone();
    let predicted = [CellPrediction {
        at: low.at,
        score: 0.0,
    }];
    let blended = map_of(&set, None, Some(&predicted), &Flat);
    assert_eq!(
        blended.stages,
        vec![AnalysisStage::Geometry, AnalysisStage::Predictor]
    );

    let w = Weights::v1().score.predictor;
    let now = cell(&blended, 100.0, 40.0);
    assert_eq!(now.predicted, Some(0.0));
    assert!((now.score - (1.0 - w) * low.score).abs() < 1e-12, "{now:?}");
    assert!(now.reasons.contains(&ReshootReason::PredictedLowQuality));
    let untouched = cell(&blended, 150.0, 40.0);
    assert_eq!(untouched.predicted, None);
    assert_eq!(untouched.score, other.score);

    let ignored = [CellPrediction {
        at: GeoPoint {
            lat: low.at.lat,
            lon: low.at.lon,
        },
        score: f64::NAN,
    }];
    let map = map_of(&set, None, Some(&ignored), &Flat);
    assert_eq!(
        cell(&map, 100.0, 40.0).score,
        low.score,
        "a NaN score is no prediction"
    );
}

#[test]
fn selection_respects_every_budget() {
    let map = map_of(&survey(&[1, GAP_LINE]), None, None, &Flat);
    let full = plan_reshoot(&map, &Flat, &budget(), &header(), Weights::v1()).unwrap();
    let (images, path, time) = spend(&full);

    let mut tight = budget();
    tight.max_images = (images / 2) as u32;
    let mut far = budget();
    far.max_path_m = path / 2.0;
    let mut slow = budget();
    slow.max_time_s = time / 2.0;
    let mut low = budget();
    low.alt_agl_m = (25.0, 40.0);
    for (name, b) in [
        ("images", tight),
        ("path", far),
        ("time", slow),
        ("altitude", low),
    ] {
        let request = plan_reshoot(&map, &Flat, &b, &header(), Weights::v1())
            .unwrap_or_else(|| panic!("{name}: something still fits"));
        let (images, path, time) = spend(&request);
        assert!(images <= u64::from(b.max_images), "{name}: {images} photos");
        assert!(path <= b.max_path_m + 1e-6, "{name}: {path} m");
        assert!(time <= b.max_time_s + 1e-6, "{name}: {time} s");
        for t in &request.targets {
            let heights = t.views.iter().map(|v| v.position.h_ellipsoid_m).chain(
                t.strips
                    .iter()
                    .flat_map(|s| [s.start.h_ellipsoid_m, s.end.h_ellipsoid_m]),
            );
            for h in heights {
                let agl = h - GROUND_H;
                assert!(
                    agl >= b.alt_agl_m.0 - 0.01 && agl <= b.alt_agl_m.1 + 0.01,
                    "{name}: {agl} m above the ground"
                );
            }
        }
        assert_eq!(request.budget, b);
        world_api::reshoot::check(&request).unwrap();
    }

    let mut none = budget();
    none.max_images = 1;
    assert_eq!(
        plan_reshoot(&map, &Flat, &none, &header(), Weights::v1()),
        None
    );
}

#[test]
fn targets_get_three_views_in_angle_window() {
    let map = map_of(&survey(&[GAP_LINE]), None, None, &Flat);
    let header = header();
    let request = plan_reshoot(&map, &Flat, &budget(), &header, Weights::v1()).unwrap();
    assert!(!request.targets.is_empty());
    for t in &request.targets {
        assert_eq!(t.min_new_views, 3);
        assert_eq!(t.stereo_angle_deg, (8.0, 60.0));
        let seen = sightings(&shots(t), t.centroid, &header.basis.camera);
        assert!(
            seen.len() >= 3,
            "{}: {} new views",
            t.id.as_str(),
            seen.len()
        );
        let stereo = seen.iter().enumerate().any(|(i, a)| {
            seen[i + 1..].iter().any(|b| {
                let angle = angle_deg(*a, *b);
                (8.0..=60.0).contains(&angle)
            })
        });
        assert!(stereo, "{}: no pair in the stereo window", t.id.as_str());
    }
}

#[test]
fn same_input_same_request() {
    let set = survey(&[GAP_LINE]);
    let model = sparse(&set, |_| true);
    let request = |set: &CaptureSet| {
        let map = map_of(
            set,
            Some(SfmEvidence {
                model: &model,
                attempted: None,
            }),
            None,
            &Flat,
        );
        let request = plan_reshoot(&map, &Flat, &budget(), &header(), Weights::v1()).unwrap();
        serde_json::to_vec(&request).unwrap()
    };
    let gcs = request(&set);
    let mut shuffled = set.clone();
    shuffled.records.reverse();
    shuffled.records.rotate_left(17);
    let studio = request(&shuffled);
    assert_eq!(gcs, studio, "record order does not change the request");

    let parsed = world_api::reshoot::parse(&gcs).expect("G4-34 reads the request");
    assert_eq!(serde_json::to_vec(&parsed).unwrap(), gcs);

    // The request a Windows build made; every other platform must make the same bytes.
    let golden = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/missing_strip.request.json");
    let pretty = serde_json::to_string_pretty(&parsed).unwrap() + "\n";
    if std::env::var_os("CAPTURE_QUALITY_BLESS").is_some() {
        std::fs::write(&golden, &pretty).unwrap();
    }
    assert_eq!(pretty, std::fs::read_to_string(&golden).unwrap());
}

#[test]
fn missing_strip_tops_geometry_and_sfm_requests() {
    let set = survey(&[GAP_LINE]);
    let model = sparse(&set, |_| true);
    let geometry = map_of(&set, None, None, &Flat);
    let sfm = map_of(
        &set,
        Some(SfmEvidence {
            model: &model,
            attempted: None,
        }),
        None,
        &Flat,
    );
    for map in [&geometry, &sfm] {
        let request = plan_reshoot(map, &Flat, &budget(), &header(), Weights::v1()).unwrap();
        assert_eq!(request.analysis, map.stages);
        assert!(in_gap(&request.targets[0]), "{:?}", map.stages);
        let (images, path, time) = spend(&request);
        let b = budget();
        assert!(images <= u64::from(b.max_images) && path <= b.max_path_m && time <= b.max_time_s);
        world_api::reshoot::check(&request).unwrap();
    }
}

struct Holey;

impl GroundModel for Holey {
    fn height_ellipsoid_m(&self, at: LonLat) -> Option<f64> {
        let y = to_utmk(at).y - origin().y;
        (!(70.0..=92.0).contains(&y)).then_some(GROUND_H)
    }
}

#[test]
fn unknown_ground_never_passes_and_is_never_planned() {
    let map = map_of(&survey(&[]), None, None, &Holey);
    let hole = cell(&map, 100.0, 81.0);
    assert_eq!(hole.ground_h_m, None);
    assert_eq!(hole.score, 0.0);
    assert_eq!(hole.views, 0);
    if let Some(request) = plan_reshoot(&map, &Holey, &budget(), &header(), Weights::v1()) {
        for t in &request.targets {
            assert!(
                !region_holds(t, 100.0, 81.0),
                "{} covers unknown ground",
                t.id.as_str()
            );
        }
    }
}
