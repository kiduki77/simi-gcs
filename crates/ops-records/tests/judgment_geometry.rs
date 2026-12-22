//! The capture judgment geometry against the old Python engine's own outputs (spec REC-13,
//! REC-14). The fixture comes from `parity/fixtures/dump/judgment_geometry.py`.

use ops_records::judgment::geometry::{
    CameraMount, CameraPose, CaptureCamera, CapturePlan, GimbalAttitude, GimbalFrame, GroupRefusal,
    GroupUnit, LocalMetricFrame, PlanIntent, PlanLines, PlanStep, PlanUnavailable, Polygon,
    PrincipalAxisGrid, Region, RegistrySource, ReinspectionLayout, SortieAttempt, camera_axes,
    camera_pointing, euler_zyx, footprint_bound, footprint_offsets, grid_along, ground_offset,
    group_refusal, judgment_extent, merge_plan_lines, nadir_footprint_size_m, photo_reach_m,
    pixel_ray, plan_lines, planned_shutters, principal_angle, span_strip,
};
use ops_records::judgment::vocabulary::{CameraPointing, Georeferencing};
use serde_json::Value;

const M: f64 = 1e-6;
const RELATIVE: f64 = 1e-6;
const RAD: f64 = 1e-12;

fn fixture() -> Value {
    let path = format!(
        "{}/../../parity/fixtures/records/judgment_geometry.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn cases(kind: &str) -> Vec<Value> {
    fixture()["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["kind"] == kind)
        .cloned()
        .collect()
}

/// Mismatches of one case, reported together at the end of a test.
struct Check {
    case: String,
    failures: Vec<String>,
}

impl Check {
    fn new(case: &Value) -> Self {
        Check {
            case: case["name"].as_str().unwrap().to_owned(),
            failures: Vec::new(),
        }
    }

    fn close(&mut self, what: &str, actual: f64, expected: f64, tolerance: f64) {
        if (actual - expected).abs() > tolerance * expected.abs().max(1.0) {
            self.failures
                .push(format!("{} {what}: {actual} is not {expected}", self.case));
        }
    }

    fn close_opt(&mut self, what: &str, actual: Option<f64>, expected: &Value, tolerance: f64) {
        match (actual, expected.as_f64()) {
            (Some(a), Some(e)) => self.close(what, a, e, tolerance),
            (None, None) => {}
            (a, _) => self
                .failures
                .push(format!("{} {what}: {a:?} is not {expected}", self.case)),
        }
    }

    fn xy(&mut self, what: &str, actual: [f64; 2], expected: &Value, tolerance: f64) {
        self.close(
            &format!("{what}.x"),
            actual[0],
            expected[0].as_f64().unwrap(),
            tolerance,
        );
        self.close(
            &format!("{what}.y"),
            actual[1],
            expected[1].as_f64().unwrap(),
            tolerance,
        );
    }

    fn vector(&mut self, what: &str, actual: &[f64], expected: &Value, tolerance: f64) {
        let expected = expected.as_array().unwrap();
        if actual.len() != expected.len() {
            self.failures.push(format!(
                "{} {what}: {} values, not {}",
                self.case,
                actual.len(),
                expected.len()
            ));
            return;
        }
        for (k, (a, e)) in actual.iter().zip(expected).enumerate() {
            self.close(&format!("{what}[{k}]"), *a, e.as_f64().unwrap(), tolerance);
        }
    }

    fn equal<T: PartialEq + std::fmt::Debug>(&mut self, what: &str, actual: T, expected: T) {
        let [actual, expected] = [actual, expected];
        if actual != expected {
            self.failures.push(format!(
                "{} {what}: {actual:?} is not {expected:?}",
                self.case
            ));
        }
    }
}

fn report(checks: Vec<Check>) {
    let failures: Vec<String> = checks.into_iter().flat_map(|c| c.failures).collect();
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures[..failures.len().min(40)].join("\n")
    );
}

fn f(value: &Value) -> f64 {
    value.as_f64().unwrap()
}

fn xy(value: &Value) -> [f64; 2] {
    [f(&value[0]), f(&value[1])]
}

fn frame(value: &Value) -> LocalMetricFrame {
    LocalMetricFrame {
        lat: f(&value["lat"]),
        lon: f(&value["lon"]),
    }
}

fn camera(value: &Value) -> Option<CaptureCamera> {
    (!value.is_null()).then(|| CaptureCamera {
        hfov_deg: f(&value["hfov_deg"]),
        vfov_deg: f(&value["vfov_deg"]),
        image_width_px: None,
        focal_length_mm: None,
        mount: if value["mount"] == "fixed" {
            CameraMount::Fixed
        } else {
            CameraMount::Gimbal
        },
        source: RegistrySource::Registry,
        vfov_assumed: false,
    })
}

fn quaternion(value: &Value) -> [f64; 4] {
    std::array::from_fn(|i| f(&value[i]))
}

fn ring(value: &Value) -> Vec<[f64; 2]> {
    let mut ring: Vec<[f64; 2]> = value.as_array().unwrap().iter().map(xy).collect();
    if ring.len() > 1 && ring.first() == ring.last() {
        ring.pop();
    }
    ring
}

fn region(value: &Value) -> Region {
    Region {
        parts: value
            .as_array()
            .unwrap()
            .iter()
            .map(|p| Polygon {
                exterior: ring(&p["exterior"]),
                holes: p["holes"].as_array().unwrap().iter().map(ring).collect(),
            })
            .collect(),
    }
}

fn grid(value: &Value) -> PrincipalAxisGrid {
    PrincipalAxisGrid {
        angle_rad: f(&value["angle_rad"]),
        u0: f(&value["u0"]),
        v0: f(&value["v0"]),
        resolution_m: f(&value["resolution_m"]),
        nx: value["nx"].as_u64().unwrap() as usize,
        ny: value["ny"].as_u64().unwrap() as usize,
    }
}

/// Row runs `[row, start, stop]`, with the value appended when `valued`.
fn runs<T: Copy + Into<u64>>(cells: &[T], nx: usize, valued: bool) -> Vec<Vec<u64>> {
    let mut out = Vec::new();
    for (row, values) in cells.chunks(nx).enumerate() {
        let mut col = 0;
        while col < values.len() {
            let value: u64 = values[col].into();
            if value == 0 {
                col += 1;
                continue;
            }
            let mut stop = col;
            while stop < values.len() && values[stop].into() == value {
                stop += 1;
            }
            let mut run = vec![row as u64, col as u64, stop as u64];
            if valued {
                run.push(value);
            }
            out.push(run);
            col = stop;
        }
    }
    out
}

fn expected_runs(value: &Value) -> Vec<Vec<u64>> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            r.as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_u64().unwrap())
                .collect()
        })
        .collect()
}

fn mask_runs(grid: &PrincipalAxisGrid, region: &Region) -> Vec<Vec<u64>> {
    let mask: Vec<u8> = grid.mask(region).into_iter().map(u8::from).collect();
    runs(&mask, grid.nx, false)
}

fn step(value: &Value) -> PlanStep {
    let number = |key: &str| value[key].as_f64();
    match value["kind"].as_str().unwrap() {
        "waypoint" => {
            let p = &value["position"];
            match (p["lat"].as_f64(), p["lon"].as_f64(), p["alt_m"].as_f64()) {
                (Some(lat), Some(lon), Some(alt_m)) => PlanStep::Waypoint {
                    lat,
                    lon,
                    alt_m,
                    home_relative: p["altitude_reference"] == "relative_home",
                },
                _ => PlanStep::Other,
            }
        }
        "camera_trigger_distance" => PlanStep::TriggerDistance {
            distance_m: number("distance_m").unwrap_or(0.0),
        },
        "gimbal_pitch_yaw" => PlanStep::GimbalPitch {
            pitch_deg: number("pitch_deg"),
        },
        "change_speed" => PlanStep::ChangeSpeed {
            speed_m_s: number("speed_m_s"),
        },
        "do_jump" => PlanStep::DoJump,
        _ => PlanStep::Other,
    }
}

fn plan(value: &Value) -> Option<CapturePlan> {
    if value.is_null() || value.get("mission").is_some_and(Value::is_null) {
        return None;
    }
    let survey = &value["survey"];
    let intent = (!survey.is_null()).then(|| PlanIntent {
        survey_id: survey["survey_id"].as_str().unwrap().to_owned(),
        target_gsd_m_per_px: f(&survey["target_gsd_m_per_px"]),
        front_overlap: f(&survey["front_overlap"]),
        side_overlap: f(&survey["side_overlap"]),
        gimbal_pitch_deg: f(&survey["gimbal_pitch_deg"]),
        line_first: survey["line_first"].as_i64().unwrap(),
        line_last: survey["line_last"].as_i64().unwrap(),
        line_total: survey["line_total"].as_i64().unwrap(),
        georeferencing: if survey["georeferencing"] == "rtk_no_gcp" {
            Georeferencing::RtkNoGcp
        } else {
            Georeferencing::Gcp
        },
    });
    let reinspection = value["mission_key"].as_str().is_some_and(|key| {
        let parts: Vec<&str> = key.split('~').collect();
        parts.len() == 4 && parts[0] == "reinspect" && !parts[3].is_empty()
    });
    Some(CapturePlan {
        steps: value["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(step)
            .collect(),
        intent,
        reinspection,
    })
}

fn layout(value: &Value) -> Option<ReinspectionLayout> {
    (!value.is_null()).then(|| ReinspectionLayout {
        spacing_m: value["spacing_m"].as_f64(),
    })
}

fn unavailable_code(reason: PlanUnavailable) -> String {
    serde_json::to_value(reason)
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned()
}

fn check_frame(case: &Value, check: &mut Check) {
    let frame = frame(&case["origin"]);
    for (k, p) in case["points"].as_array().unwrap().iter().enumerate() {
        let got = frame.xy(f(&p["lat"]), f(&p["lon"]));
        check.xy(&format!("xy[{k}]"), got, &case["expected"]["xy"][k], 1e-9);
    }
    for (k, o) in case["offsets"].as_array().unwrap().iter().enumerate() {
        let (lon, lat) = frame.lonlat(f(&o[0]), f(&o[1]));
        check.xy(
            &format!("lonlat[{k}]"),
            [lon, lat],
            &case["expected"]["lonlat"][k],
            1e-12,
        );
    }
}

fn check_camera(case: &Value, check: &mut Check) {
    let expected = &case["expected"];
    let camera = camera(&case["camera"]);
    let gimbal = &case["gimbal"];
    let pose = CameraPose {
        vehicle_q: quaternion(&case["vehicle_q"]),
        gimbal: (!gimbal.is_null()).then(|| GimbalAttitude {
            q: quaternion(&gimbal["q"]),
            frame: match gimbal["frame"].as_str().unwrap() {
                "earth" => GimbalFrame::Earth,
                "mixed" => GimbalFrame::Mixed,
                _ => GimbalFrame::Unknown,
            },
            rate_rad_s: None,
        }),
    };
    let pointing = camera_pointing(camera.as_ref(), case["gimbal_measured"].as_bool().unwrap());
    let name = match pointing {
        CameraPointing::MeasuredGimbal => "measured_gimbal",
        CameraPointing::BodyFixed => "body_fixed",
        CameraPointing::AssumedNadir => "assumed_nadir",
    };
    check.equal("pointing", name, expected["pointing"].as_str().unwrap());
    let (roll, pitch, yaw) = euler_zyx(pose.vehicle_q);
    check.vector("euler", &[roll, pitch, yaw], &expected["euler"], RAD);
    let height = f(&case["height_m"]);
    if let Some(camera) = &camera {
        let (w, l) = nadir_footprint_size_m(camera, height);
        check.xy("nadir_size", [w, l], &expected["nadir_size"], M);
    }
    let axes = camera_axes(&pose, pointing);
    check.equal("axes present", axes.is_some(), !expected["axes"].is_null());
    let Some(axes) = axes else {
        return;
    };
    check.vector(
        "boresight",
        &axes.boresight,
        &expected["axes"]["boresight"],
        RAD,
    );
    check.vector("right", &axes.right, &expected["axes"]["right"], RAD);
    check.vector("up", &axes.up, &expected["axes"]["up"], RAD);
    check.close(
        "off_nadir_deg",
        axes.off_nadir_deg(),
        f(&expected["axes"]["off_nadir_deg"]),
        1e-9,
    );
    let Some(camera) = &camera else {
        return;
    };
    let footprint = footprint_offsets(&axes, camera, height);
    check.equal(
        "footprint present",
        footprint.is_some(),
        !expected["footprint"].is_null(),
    );
    if let Some(footprint) = footprint {
        for (k, corner) in footprint.iter().enumerate() {
            check.xy(
                &format!("footprint[{k}]"),
                *corner,
                &expected["footprint"][k],
                M,
            );
        }
    }
    for (k, p) in case["pixels"].as_array().unwrap().iter().enumerate() {
        let ray = pixel_ray(&axes, camera, f(&p[0]), f(&p[1]), f(&p[2]));
        check.vector(
            &format!("pixel_ray[{k}]"),
            &ray,
            &expected["pixel_rays"][k],
            RAD,
        );
        let ground = ground_offset(ray, height);
        let want = &expected["pixel_ground"][k];
        check.equal(
            &format!("pixel_ground[{k}] present"),
            ground.is_some(),
            !want.is_null(),
        );
        if let Some(ground) = ground {
            check.xy(&format!("pixel_ground[{k}]"), ground, want, M);
        }
    }
}

fn check_grid(case: &Value, check: &mut Check) {
    let expected = &case["expected"];
    let area = region(&case["area"]);
    check.close(
        "principal_angle",
        principal_angle(&area),
        f(&expected["principal_angle"]),
        RAD,
    );
    let mine = grid_along(&area, f(&case["visit_m2"]), f(&case["margin_m"]));
    let theirs = grid(&expected["grid"]);
    check.close("grid.angle", mine.angle_rad, theirs.angle_rad, RAD);
    check.close("grid.u0", mine.u0, theirs.u0, 1e-9);
    check.close("grid.v0", mine.v0, theirs.v0, 1e-9);
    check.close(
        "grid.resolution",
        mine.resolution_m,
        theirs.resolution_m,
        1e-12,
    );
    check.equal("grid.size", (mine.nx, mine.ny), (theirs.nx, theirs.ny));
    // Cells are compared on the old grid, so a grid difference shows above and not as noise here.
    check.equal(
        "mask",
        mask_runs(&theirs, &area),
        expected_runs(&expected["mask"]),
    );
    let footprints: Vec<Polygon> = case["footprints"]
        .as_array()
        .unwrap()
        .iter()
        .map(|fp| Polygon::new(ring(&fp["corners"])))
        .collect();
    let nominal = theirs.count(&footprints);
    check.equal(
        "nominal_counts",
        runs(&nominal.cells, theirs.nx, true),
        expected_runs(&expected["nominal_counts"]),
    );
    let mut bounds = Vec::new();
    for (k, b) in case["bounds"].as_array().unwrap().iter().enumerate() {
        let corners = ring(&b["footprint"]);
        let bound = footprint_bound(
            &[corners[0], corners[1], corners[2], corners[3]],
            xy(&b["nadir"]),
            f(&b["height_m"]),
            b["h_acc_m"].as_f64().unwrap_or(0.0),
            f(&b["sigma_deg"]),
            b["yaw_unknown"].as_bool().unwrap(),
            b["upper"].as_bool().unwrap(),
        );
        check.close(
            &format!("bound[{k}].area"),
            bound.area(),
            f(&b["area_m2"]),
            RELATIVE,
        );
        bounds.extend(bound.parts);
    }
    let bounded = theirs.count(&bounds);
    check.equal(
        "bound_counts",
        runs(&bounded.cells, theirs.nx, true),
        expected_runs(&expected["bound_counts"]),
    );
    check.equal(
        "cell_visits",
        (nominal.visits + bounded.visits) as u64,
        expected["cell_visits"].as_u64().unwrap(),
    );
    for (k, p) in case["probes"].as_array().unwrap().iter().enumerate() {
        let cell = theirs
            .cell_of(f(&p[0]), f(&p[1]))
            .map(|(r, c)| vec![r as u64, c as u64]);
        let want = expected["cells_of"][k]
            .as_array()
            .map(|v| v.iter().map(|x| x.as_u64().unwrap()).collect());
        check.equal(&format!("cell_of[{k}]"), cell, want);
    }
    let centres = [
        (0, 0),
        (theirs.ny - 1, theirs.nx - 1),
        (theirs.ny / 2, theirs.nx / 3),
    ];
    for (k, (r, c)) in centres.into_iter().enumerate() {
        check.xy(
            &format!("centre[{k}]"),
            theirs.centre(r as f64, c as f64),
            &expected["centres"][k],
            1e-9,
        );
    }
    for (k, w) in case["windows"].as_array().unwrap().iter().enumerate() {
        let points = w["xs"]
            .as_array()
            .unwrap()
            .iter()
            .zip(w["ys"].as_array().unwrap())
            .map(|(x, y)| [f(x), f(y)]);
        let got = theirs
            .window_of(points)
            .map(|w| vec![w.rows.start, w.rows.end, w.cols.start, w.cols.end]);
        let want = w["window"]
            .as_array()
            .map(|v| v.iter().map(|x| x.as_u64().unwrap() as usize).collect());
        check.equal(&format!("window[{k}]"), got, want);
    }
}

fn check_plan_lines(lines: &PlanLines, expected: &Value, check: &mut Check) {
    let want = expected["lines"].as_array().unwrap();
    check.equal("line count", lines.lines.len(), want.len());
    for (line, e) in lines.lines.iter().zip(want) {
        let at = format!("line {}", line.number);
        check.equal(
            &format!("{at} numbers"),
            (line.number, line.unit as i64, line.plan_number),
            (
                e["number"].as_i64().unwrap(),
                e["unit"].as_i64().unwrap(),
                e["plan_number"].as_i64().unwrap(),
            ),
        );
        check.equal(
            &format!("{at} steps"),
            (line.start_step as u64, line.end_step as u64),
            (
                e["start_step"].as_u64().unwrap(),
                e["end_step"].as_u64().unwrap(),
            ),
        );
        check.xy(&format!("{at} start"), line.start, &e["start"], M);
        check.xy(&format!("{at} end"), line.end, &e["end"], M);
        check.close(
            &format!("{at} start_alt"),
            line.start_alt_m,
            f(&e["start_alt_m"]),
            M,
        );
        check.close(
            &format!("{at} end_alt"),
            line.end_alt_m,
            f(&e["end_alt_m"]),
            M,
        );
        check.close(
            &format!("{at} trigger"),
            line.trigger_m,
            f(&e["trigger_m"]),
            M,
        );
    }
    let want = expected["units"].as_array().unwrap();
    check.equal("unit count", lines.units.len(), want.len());
    for (k, (unit, e)) in lines.units.iter().zip(want).enumerate() {
        check.close_opt(
            &format!("unit {k} spacing"),
            unit.spacing_m,
            &e["spacing_m"],
            RELATIVE,
        );
        check.close(
            &format!("unit {k} width"),
            unit.photo_width_m,
            f(&e["photo_width_m"]),
            RELATIVE,
        );
        check.close(
            &format!("unit {k} length"),
            unit.photo_length_m,
            f(&e["photo_length_m"]),
            RELATIVE,
        );
        check.close(
            &format!("unit {k} altitude"),
            unit.altitude_m,
            f(&e["altitude_m"]),
            RELATIVE,
        );
        check.close(
            &format!("unit {k} off_nadir"),
            unit.off_nadir_deg,
            f(&e["off_nadir_deg"]),
            RELATIVE,
        );
        check.close_opt(
            &format!("unit {k} cruise"),
            unit.cruise_speed_m_s,
            &e["cruise_speed_m_s"],
            RELATIVE,
        );
        check.close(
            &format!("unit {k} end_reach"),
            unit.end_reach_m,
            f(&e["end_reach_m"]),
            RELATIVE,
        );
        check.close(
            &format!("unit {k} band"),
            unit.band_m(),
            f(&e["band_m"]),
            RELATIVE,
        );
        let intent = unit
            .intent
            .as_ref()
            .map(|i| (i.survey_id.clone(), i.line_first, i.line_last, i.line_total));
        let want = e["intent"].as_object().map(|i| {
            (
                i["survey_id"].as_str().unwrap().to_owned(),
                i["line_first"].as_i64().unwrap(),
                i["line_last"].as_i64().unwrap(),
                i["line_total"].as_i64().unwrap(),
            )
        });
        check.equal(&format!("unit {k} intent"), intent, want);
    }
    check.close_opt(
        "spacing",
        lines.spacing_m(),
        &expected["spacing_m"],
        RELATIVE,
    );
    let oblique = match &expected["oblique"] {
        Value::Bool(b) => Some(*b),
        _ => None,
    };
    check.equal("oblique", lines.oblique(), oblique);
    check.equal(
        "surveys_closed",
        lines.surveys_closed(),
        expected["surveys_closed"].as_bool().unwrap(),
    );
    for (unit, angle) in expected["angles_deg"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
    {
        check.close(
            &format!("angle_deg_of({unit})"),
            lines.angle_deg_of(unit),
            f(angle),
            1e-9,
        );
    }
    for (index, e) in expected["sides"].as_array().unwrap().iter().enumerate() {
        let sides = &lines.sides()[index];
        let numbers = |list: &[usize]| {
            list.iter()
                .map(|&j| lines.lines[j].number)
                .collect::<Vec<_>>()
        };
        let want = |key: &str| {
            e[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_i64().unwrap())
                .collect::<Vec<_>>()
        };
        check.equal(
            &format!("sides[{index}].left"),
            numbers(&sides.left),
            want("left"),
        );
        check.equal(
            &format!("sides[{index}].right"),
            numbers(&sides.right),
            want("right"),
        );
        check.close_opt(
            &format!("sides[{index}].left_m"),
            sides.left_m,
            &e["left_m"],
            RELATIVE,
        );
        check.close_opt(
            &format!("sides[{index}].right_m"),
            sides.right_m,
            &e["right_m"],
            RELATIVE,
        );
    }
}

fn check_plan(case: &Value, check: &mut Check) {
    let camera = camera(&case["camera"]).unwrap();
    let plan = plan(&case["plan"]);
    let got = plan_lines(
        plan.as_ref(),
        &camera,
        frame(&case["frame"]),
        layout(&case["layout"]),
    );
    match (got, &case["expected"]) {
        (Err(reason), Value::String(want)) => {
            check.equal("unavailable", unavailable_code(reason), want.clone());
        }
        (Ok(lines), want @ Value::Object(_)) => check_plan_lines(&lines, want, check),
        (got, want) => check.failures.push(format!(
            "{}: {:?} is not {want}",
            check.case,
            got.map(|l| l.lines.len())
        )),
    }
}

fn check_extent(case: &Value, check: &mut Check) {
    let expected = &case["expected"];
    let frame = frame(&case["frame"]);
    let parts: Vec<PlanLines> = case["units"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| {
            plan_lines(
                plan(&u["plan"]).as_ref(),
                &camera(&u["camera"]).unwrap(),
                frame,
                layout(&u["layout"]),
            )
            .unwrap()
        })
        .collect();
    let lines = merge_plan_lines(parts);
    let attempts: Vec<Vec<SortieAttempt>> = case["attempts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|unit| {
            unit.as_array()
                .unwrap()
                .iter()
                .map(|a| SortieAttempt {
                    reached_steps: a["reached_steps"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|s| s.as_u64().unwrap() as usize)
                        .collect(),
                    shutter_points: a["shutter_points"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(xy)
                        .collect(),
                })
                .collect()
        })
        .collect();
    let extent = judgment_extent(&lines, &attempts);
    let attempted: Vec<i64> = extent
        .attempted
        .iter()
        .map(|s| lines.lines[s.line].number)
        .collect();
    let want: Vec<i64> = expected["attempted"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a[0].as_i64().unwrap())
        .collect();
    check.equal("attempted lines", &attempted, &want);
    if attempted == want {
        for (k, span) in extent.attempted.iter().enumerate() {
            check.close(
                &format!("attempted[{k}].until"),
                span.until_m,
                f(&expected["attempted"][k][1]),
                M,
            );
            check.close(
                &format!("span_strip[{k}]"),
                span_strip(&lines, span).area(),
                f(&expected["span_strips_m2"][k]),
                RELATIVE,
            );
            let (before, after) = photo_reach_m(&lines, span);
            check.xy(
                &format!("photo_reach[{k}]"),
                [before, after],
                &expected["photo_reach"][k],
                M,
            );
            let shutters = planned_shutters(&lines, span);
            let want = expected["planned_shutters"][k].as_array().unwrap();
            check.equal(
                &format!("planned_shutters[{k}] count"),
                shutters.len(),
                want.len(),
            );
            for (i, (p, w)) in shutters.iter().zip(want).enumerate() {
                check.xy(&format!("planned_shutters[{k}][{i}]"), *p, w, M);
            }
        }
    }
    check.close(
        "area",
        extent.area.area(),
        f(&expected["area_m2"]),
        RELATIVE,
    );
    check.close_opt(
        "seam",
        extent.seam.as_ref().map(Region::area),
        &expected["seam_m2"],
        RELATIVE,
    );
    check.equal(
        "single_line",
        extent.single_line,
        expected["single_line"].as_bool().unwrap(),
    );
    let unit_areas: Vec<f64> = extent.unit_areas.iter().map(Region::area).collect();
    check.vector(
        "unit_areas",
        &unit_areas,
        &expected["unit_areas_m2"],
        RELATIVE,
    );
    let not_flown: Vec<(i64, i64, usize)> = extent
        .not_flown
        .iter()
        .map(|n| (n.line_first, n.line_last, n.unit))
        .collect();
    let want: Vec<(i64, i64, usize)> = expected["not_flown"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| {
            (
                n[0].as_i64().unwrap(),
                n[1].as_i64().unwrap(),
                n[2].as_u64().unwrap() as usize,
            )
        })
        .collect();
    check.equal("not_flown runs", &not_flown, &want);
    if not_flown == want {
        for (k, n) in extent.not_flown.iter().enumerate() {
            check.close(
                &format!("not_flown[{k}].area"),
                n.area.area(),
                f(&expected["not_flown"][k][3]),
                RELATIVE,
            );
        }
    }
    if expected["grid"].is_null() {
        check.equal("area empty", extent.area.is_empty(), true);
        return;
    }
    let theirs = grid(&expected["grid"]);
    check.equal(
        "mask",
        mask_runs(&theirs, &extent.area),
        expected_runs(&expected["mask"]),
    );
    match (&extent.seam, &expected["seam_mask"]) {
        (Some(seam), want) if !want.is_null() => {
            check.equal("seam mask", mask_runs(&theirs, seam), expected_runs(want));
        }
        (None, Value::Null) => {}
        (seam, want) => check
            .failures
            .push(format!("{} seam mask: {seam:?} is not {want}", check.case)),
    }
    if not_flown == want {
        for (k, n) in extent.not_flown.iter().enumerate() {
            check.equal(
                &format!("not_flown[{k}] mask"),
                mask_runs(&theirs, &n.area),
                expected_runs(&expected["not_flown_masks"][k]),
            );
        }
    }
}

#[test]
fn geometry_matches_python() {
    let fixture = fixture();
    let all = fixture["cases"].as_array().unwrap();
    let mut checks = Vec::new();
    let mut seen = std::collections::BTreeMap::<&str, usize>::new();
    for case in all {
        let kind = case["kind"].as_str().unwrap();
        let mut check = Check::new(case);
        match kind {
            "frame" => check_frame(case, &mut check),
            "camera" => check_camera(case, &mut check),
            "grid" => check_grid(case, &mut check),
            "plan_lines" => check_plan(case, &mut check),
            "extent" => check_extent(case, &mut check),
            _ => continue,
        }
        *seen.entry(kind).or_default() += 1;
        checks.push(check);
    }
    for kind in ["frame", "camera", "grid", "plan_lines", "extent"] {
        assert!(
            seen.get(kind).copied().unwrap_or(0) >= 40,
            "too few {kind} cases: {seen:?}"
        );
    }
    report(checks);
}

#[test]
fn group_refusal_kinds() {
    let cases = cases("group");
    assert!(cases.len() >= 40);
    let mut kinds = std::collections::BTreeSet::new();
    let mut checks = Vec::new();
    for case in &cases {
        let mut check = Check::new(case);
        let units: Vec<GroupUnit> = case["units"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| GroupUnit {
                plan: plan(&u["plan"]),
                camera: camera(&u["camera"]),
            })
            .collect();
        let got = group_refusal(&units, frame(&case["frame"]));
        let got = got.map(|(kind, index)| {
            (
                serde_json::to_value(kind)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_owned(),
                index as u64,
            )
        });
        let want = case["expected"]
            .as_array()
            .map(|e| (e[0].as_str().unwrap().to_owned(), e[1].as_u64().unwrap()));
        if let Some((kind, _)) = &got {
            kinds.insert(kind.clone());
        }
        check.equal("refusal", got, want);
        checks.push(check);
    }
    report(checks);
    let every: Vec<String> = [
        GroupRefusal::GroupMemberWithoutPlan,
        GroupRefusal::GroupMemberWithoutCamera,
        GroupRefusal::GroupObliqueMixedWithNadir,
    ]
    .into_iter()
    .map(|k| {
        serde_json::to_value(k)
            .unwrap()
            .as_str()
            .unwrap()
            .to_owned()
    })
    .collect();
    for kind in every {
        assert!(kinds.contains(&kind), "no case refuses with {kind}");
    }
}
