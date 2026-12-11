//! What the survey planners and the separation check refuse, and what they hand to a plan.

use ops_mission::PlanIssueCode;
use ops_mission::plan::{
    AltitudeFrame, MissionIntent, MissionItem, MissionPlan, PlanAltitude, PlanLane, PlanPoint,
    PlanStep, SafetyProfile,
};
use ops_mission::separation::{SeparationMinimum, separation};
use ops_mission::survey::{
    AreaSurvey, CorridorFrame, CorridorSurvey, MAX_PHOTOS, Overlap, SplitShape, SurveyHeight,
    SurveyPattern, plan_area_survey, plan_corridor_survey, split_survey,
};
use ops_mission::{expand, plan::SurveyCamera};
use serde_json::json;
use simi_mavlink::Firmware;

const BASE: (f64, f64) = (127.3845, 36.3504);
const M_PER_DEG_LAT: f64 = 111_000.0;

fn at(east_m: f64, north_m: f64) -> PlanPoint {
    let m_per_deg_lon = M_PER_DEG_LAT * BASE.1.to_radians().cos();
    PlanPoint {
        lat_deg: BASE.1 + north_m / M_PER_DEG_LAT,
        lon_deg: BASE.0 + east_m / m_per_deg_lon,
    }
}

fn square(half_m: f64) -> Vec<PlanPoint> {
    vec![
        at(-half_m, -half_m),
        at(half_m, -half_m),
        at(half_m, half_m),
        at(-half_m, half_m),
    ]
}

fn spacing(line_spacing_m: f64, photo_distance_m: Option<f64>) -> SurveyPattern {
    SurveyPattern::Spacing {
        alt_m: 60.0,
        line_spacing_m,
        photo_distance_m,
    }
}

fn request(area: Vec<PlanPoint>, pattern: SurveyPattern) -> AreaSurvey {
    AreaSurvey {
        survey_id: "s1".into(),
        area,
        angle_deg: 0.0,
        pattern,
    }
}

fn refusal(request: &AreaSurvey) -> (PlanIssueCode, serde_json::Value) {
    let issue = plan_area_survey(request).expect_err("refused");
    (issue.code, serde_json::Value::Object(issue.params))
}

#[test]
fn degenerate_areas_are_refused_with_the_rule_they_break() {
    let bowtie = vec![
        at(0.0, 0.0),
        at(100.0, 100.0),
        at(100.0, 0.0),
        at(0.0, 100.0),
    ];
    let line = vec![at(0.0, 0.0), at(50.0, 0.0), at(100.0, 0.0)];
    let paris = vec![
        PlanPoint {
            lat_deg: 48.85,
            lon_deg: 2.35,
        },
        PlanPoint {
            lat_deg: 48.86,
            lon_deg: 2.35,
        },
        PlanPoint {
            lat_deg: 48.86,
            lon_deg: 2.36,
        },
    ];
    for (area, reason) in [
        (bowtie, "self_intersecting"),
        (line, "area_too_small"),
        (paris, "out_of_range"),
        (square(100.0)[..2].to_vec(), "too_few_vertices"),
    ] {
        let (code, params) = refusal(&request(area, spacing(20.0, None)));
        assert_eq!(code, PlanIssueCode::SurveyAreaInvalid);
        assert_eq!(params["reason"], reason);
    }
    let many: Vec<PlanPoint> = (0..1001)
        .map(|i| {
            let a = f64::from(i) / 1001.0 * std::f64::consts::TAU;
            at(500.0 * a.cos(), 500.0 * a.sin())
        })
        .collect();
    let (code, params) = refusal(&request(many, spacing(20.0, None)));
    assert_eq!(
        (code, params["reason"].clone()),
        (PlanIssueCode::SurveyAreaInvalid, json!("too_many_vertices"))
    );
}

#[test]
fn line_item_and_photo_counts_are_bounded() {
    let (code, params) = refusal(&request(square(500.0), spacing(0.5, None)));
    assert_eq!(code, PlanIssueCode::SurveyTooLarge);
    assert!(params["count"].as_u64().unwrap() > params["max"].as_u64().unwrap());

    let (code, _) = refusal(&request(square(10.0), spacing(100.0, None)));
    assert_eq!(code, PlanIssueCode::SurveyZeroCoverage);

    let (code, params) = refusal(&request(square(2000.0), spacing(30.0, Some(0.5))));
    assert_eq!(code, PlanIssueCode::SurveyTooManyPhotos);
    assert_eq!(params["max"], MAX_PHOTOS);

    let (code, params) = refusal(&request(square(100.0), spacing(-1.0, None)));
    assert_eq!(
        (code, params["field"].clone()),
        (PlanIssueCode::ValueOutOfRange, json!("line_spacing_m"))
    );
}

#[test]
fn a_planned_survey_is_a_plan_step_flown_above_home() {
    let planned = plan_area_survey(&request(square(150.0), spacing(25.0, Some(10.0)))).unwrap();
    assert_eq!(planned.lines.alt.frame, AltitudeFrame::Relative);
    // 300 m on the map is a little over 300 grid metres, so the even spread needs a 13th line.
    assert_eq!(planned.lines.line_total, 13);
    assert!(planned.lines.photos.len() > 100);
    assert!(planned.intent.current_path().is_some());
    let step = PlanStep {
        id: "survey".into(),
        item: MissionItem::Intent {
            intent: MissionIntent::Survey(Box::new(planned.intent)),
        },
    };
    let plan = plan_with(vec![step]);
    let issues = ops_mission::validate(&plan, &ops_mission::Checks::default());
    assert!(issues.is_empty(), "{issues:?}");
}

/// Spec appendix C-1 checks the vehicle's camera against the basis upload receives. A corridor
/// planned for a target GSD carries its basis there like an area survey; a lane that flies two
/// surveys carries none.
#[test]
fn a_corridor_planned_for_a_gsd_carries_its_basis_to_upload() {
    let camera: SurveyCamera = serde_json::from_value(json!({
        "label": "a6100 16mm", "sensor_width_mm": 23.5, "sensor_height_mm": 15.6,
        "image_width_px": 6000, "image_height_px": 4000, "focal_length_mm": 16.0,
    }))
    .unwrap();
    let planned = plan_corridor_survey(&CorridorSurvey {
        survey_id: "corridor-a".into(),
        centerline: vec![at(-200.0, 0.0), at(0.0, 50.0), at(200.0, 0.0)],
        width_m: 80.0,
        alt_frame: CorridorFrame::Relative,
        pattern: SurveyPattern::Camera {
            camera: camera.clone(),
            overlap: Overlap {
                front: 0.7,
                side: 0.75,
            },
            height: SurveyHeight::Gsd {
                m_per_px: 0.01,
                min_alt_m: 20.0,
                max_alt_m: 120.0,
            },
        },
    })
    .unwrap();
    let nadir = PlanStep {
        id: "nadir".into(),
        item: MissionItem::Gimbal {
            pitch_deg: -90.0,
            yaw_deg: 0.0,
        },
    };
    let corridor = PlanStep {
        id: "corridor".into(),
        item: MissionItem::Intent {
            intent: MissionIntent::Corridor(Box::new(planned.intent.clone())),
        },
    };
    let launch = at(-250.0, 0.0);
    let plan = plan_with(vec![nadir.clone(), corridor.clone()]);
    let mission = expand(&plan, Firmware::Px4, Some("l"), launch).unwrap();
    let basis = mission
        .survey
        .expect("the corridor's basis travels with the mission");
    assert_eq!(basis.survey_id, "corridor-a");
    assert_eq!(basis.camera, Some(camera));
    assert_eq!(basis.target_gsd_m_per_px, 0.01);
    assert_eq!(
        Some(basis.trigger_distance_m),
        planned.lines.photo_distance_m
    );
    assert_eq!(
        (basis.line_first, basis.line_last, basis.line_total),
        (1, planned.lines.line_total, planned.lines.line_total)
    );

    let area = plan_area_survey(&request(square(100.0), spacing(25.0, Some(10.0)))).unwrap();
    let both = plan_with(vec![
        nadir,
        corridor,
        PlanStep {
            id: "area".into(),
            item: MissionItem::Intent {
                intent: MissionIntent::Survey(Box::new(area.intent)),
            },
        },
    ]);
    let mission = expand(&both, Firmware::Px4, Some("l"), launch).unwrap();
    assert_eq!(mission.survey, None, "two surveys in one lane");
}

#[test]
fn a_split_is_all_or_nothing() {
    let survey = request(square(300.0), spacing(25.0, None));
    let shares = split_survey(&survey, 4, SplitShape::Grid).unwrap();
    assert_eq!(shares.len(), 4);
    let total: f64 = shares.iter().map(|s| s.area_m2).sum();
    for share in &shares {
        assert!((share.area_m2 - total / 4.0).abs() < 0.01 * total);
    }
    assert_eq!(
        split_survey(&survey, 7, SplitShape::Grid).unwrap_err().code,
        PlanIssueCode::ShareGridInvalid
    );
    assert_eq!(
        split_survey(&survey, 17, SplitShape::Columns)
            .unwrap_err()
            .code,
        PlanIssueCode::ValueOutOfRange
    );
    let u = vec![
        at(-300.0, -300.0),
        at(300.0, -300.0),
        at(300.0, 300.0),
        at(150.0, 300.0),
        at(150.0, -150.0),
        at(-150.0, -150.0),
        at(-150.0, 300.0),
        at(-300.0, 300.0),
    ];
    assert_eq!(
        split_survey(&request(u, spacing(25.0, None)), 2, SplitShape::Rows)
            .unwrap_err()
            .code,
        PlanIssueCode::ShareDisjoint
    );
}

fn waypoint(id: &str, p: PlanPoint, alt_m: f64, frame: AltitudeFrame) -> PlanStep {
    PlanStep {
        id: id.into(),
        item: MissionItem::Waypoint {
            at: Some(p),
            alt: PlanAltitude { m: alt_m, frame },
            hold_s: 0.0,
            accept_radius_m: 0.0,
        },
    }
}

fn plan_with(steps: Vec<PlanStep>) -> MissionPlan {
    let takeoff = PlanStep {
        id: "takeoff".into(),
        item: MissionItem::Takeoff {
            alt: PlanAltitude {
                m: 30.0,
                frame: AltitudeFrame::Relative,
            },
        },
    };
    MissionPlan {
        version: serde_json::from_value(json!(1)).unwrap(),
        name: "p".into(),
        head: vec![takeoff],
        lanes: vec![PlanLane {
            id: "l".into(),
            name: "L".into(),
            steps,
        }],
        tail: vec![PlanStep {
            id: "rtl".into(),
            item: MissionItem::Rtl,
        }],
        fences: Vec::new(),
        safety: SafetyProfile::default(),
    }
}

#[test]
fn two_plans_are_measured_leg_against_leg() {
    let a = plan_with(vec![
        waypoint("a1", at(0.0, 0.0), 40.0, AltitudeFrame::Relative),
        waypoint("a2", at(0.0, 200.0), 40.0, AltitudeFrame::Relative),
    ]);
    let b = plan_with(vec![
        waypoint("b1", at(-100.0, 100.0), 45.0, AltitudeFrame::Relative),
        waypoint("b2", at(100.0, 100.0), 45.0, AltitudeFrame::Relative),
    ]);
    let report = separation(&[a.clone(), b.clone()], SeparationMinimum::default()).unwrap();
    let [approach] = report.approaches.as_slice() else {
        panic!("{report:?}")
    };
    assert_eq!((approach.a.plan, approach.b.plan), (0, 1));
    assert!(approach.horizontal_m < 1e-6);
    assert_eq!(approach.vertical_m, 5.0);
    assert!(approach.conflict);

    let high = plan_with(vec![
        waypoint("b1", at(-100.0, 100.0), 80.0, AltitudeFrame::Relative),
        waypoint("b2", at(100.0, 100.0), 80.0, AltitudeFrame::Relative),
    ]);
    let report = separation(&[a.clone(), high], SeparationMinimum::default()).unwrap();
    assert!(!report.approaches[0].conflict, "40 m apart vertically");

    let amsl = plan_with(vec![waypoint(
        "c1",
        at(0.0, 0.0),
        200.0,
        AltitudeFrame::Amsl,
    )]);
    let report = separation(&[a, amsl], SeparationMinimum::default()).unwrap();
    assert!(
        report.approaches[0].conflict,
        "an altitude not above home is never vertical separation"
    );
    assert_eq!(report.approaches[0].vertical_m, 0.0);
}
