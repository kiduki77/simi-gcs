//! The drone's shared geometry vectors (`vectors/vectors-geo.json`), compared as the drone's
//! `tests/test_geo_vectors.py` compares them.

use std::path::Path;

use serde::Deserialize;
use serde_json::Value;
use simi_geo::drone::{
    CameraModel, Distortion, ErrorBudget, GeoError, Geodetic, GimbalFrame, GimbalState, ImagePoint,
    Intrinsics, LevelGround, LocalNed, Localization, Mounting, Outcome, Platform, RandomSource,
    SystematicSource, UnitQuat, VehicleState, ZoomEntry, camera_pose, distort, locate, mat_vec,
    normalized_to_pixel, optical_to_ned, point_at, quat_to_mat, range_bearing, undistort,
};

#[derive(Debug, Deserialize)]
struct Tolerances {
    position_m: f64,
    unit_vector: f64,
    angle_deg: f64,
    normalized_image: f64,
    pixel: f64,
    focal_px: f64,
    sigma_m: f64,
    sigma_relative: f64,
    azimuth_deg_mod_180: f64,
}

struct Vectors {
    root: Value,
    tol: Tolerances,
}

impl Vectors {
    fn load() -> Self {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("vectors/vectors-geo.json");
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let root: Value = serde_json::from_str(&text).expect("vectors-geo.json parses");
        assert_eq!(root["schema_version"], 1);
        let tol = Tolerances::deserialize(&root["tolerances"]).expect("tolerances block");
        Self { root, tol }
    }

    fn section(&self, name: &str, expected_cases: usize) -> &[Value] {
        let cases = self.root[name]
            .as_array()
            .unwrap_or_else(|| panic!("{name} is a list"));
        assert_eq!(cases.len(), expected_cases, "{name} case count");
        cases
    }

    fn close_geo(&self, actual: Geodetic, expected: Geodetic, case: &str) {
        let ned = LocalNed::new(expected).to_ned(actual);
        let distance = ned.iter().map(|c| c * c).sum::<f64>().sqrt();
        assert!(
            distance < self.tol.position_m,
            "{case}: {actual:?} vs {expected:?}, {distance} m apart"
        );
    }

    fn sigma_close(&self, actual: f64, expected: f64, what: &str) {
        let allowed = self.tol.sigma_m + self.tol.sigma_relative * expected.abs();
        assert!(
            (actual - expected).abs() <= allowed,
            "{what}: {actual} vs {expected}"
        );
    }
}

fn close_vec(actual: &[f64], expected: &[f64], tol: f64, what: &str) {
    assert_eq!(actual.len(), expected.len(), "{what}");
    for (a, e) in actual.iter().zip(expected) {
        assert!((a - e).abs() < tol, "{what}: {actual:?} vs {expected:?}");
    }
}

fn num(value: &Value) -> f64 {
    match value {
        Value::String(text) if text == "inf" => f64::INFINITY,
        _ => value
            .as_f64()
            .unwrap_or_else(|| panic!("{value} is a number")),
    }
}

fn nums(value: &Value) -> Vec<f64> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("{value} is a list"))
        .iter()
        .map(num)
        .collect()
}

fn vec3(value: &Value) -> [f64; 3] {
    nums(value).try_into().expect("three numbers")
}

fn quat(value: &Value) -> [f64; 4] {
    nums(value).try_into().expect("four numbers")
}

fn unit_quat(value: &Value) -> UnitQuat {
    UnitQuat::new(quat(value)).expect("unit quaternion")
}

fn size(value: &Value) -> u32 {
    value
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or_else(|| panic!("{value} is an image size"))
}

fn text(value: &Value) -> &str {
    value
        .as_str()
        .unwrap_or_else(|| panic!("{value} is a string"))
}

fn name(case: &Value) -> &str {
    case["name"].as_str().unwrap_or("unnamed")
}

fn geo(value: &Value) -> Geodetic {
    Geodetic::new(
        num(&value["lat_deg"]),
        num(&value["lon_deg"]),
        num(&value["h_m"]),
    )
    .expect("valid geodetic")
}

fn frame(value: &Value) -> GimbalFrame {
    text(value).parse().expect("known gimbal frame")
}

fn intrinsics(value: &Value) -> Intrinsics {
    let or_zero = |key: &str| value.get(key).map_or(0.0, num);
    Intrinsics::new(
        size(&value["width"]),
        size(&value["height"]),
        num(&value["fx"]),
        num(&value["fy"]),
        num(&value["cx"]),
        num(&value["cy"]),
        Distortion {
            k1: or_zero("k1"),
            k2: or_zero("k2"),
            p1: or_zero("p1"),
            p2: or_zero("p2"),
        },
    )
    .expect("valid intrinsics")
}

fn measured_camera(optics: &Value) -> CameraModel {
    let table = optics
        .get("zoom_table")
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |entries| {
            entries
                .iter()
                .map(|e| ZoomEntry {
                    zoom: num(&e["zoom"]),
                    fx: num(&e["fx"]),
                    fy: num(&e["fy"]),
                })
                .collect()
        });
    CameraModel::measured(intrinsics(optics), table)
}

fn camera(value: &Value, frame_size: (u32, u32)) -> CameraModel {
    match text(&value["quality"]) {
        "fov_only" => CameraModel::fov_only(num(&value["hfov_deg"]), frame_size.0, frame_size.1)
            .expect("valid field of view"),
        "measured" => measured_camera(&value["optics"]),
        other => panic!("camera quality {other} has no vector"),
    }
}

fn ground(value: &Value) -> LevelGround {
    assert_eq!(text(&value["model"]), "flat_home");
    LevelGround::new(
        num(&value["height_m"]),
        value.get("sigma_m").map_or(10.0, num),
    )
    .expect("valid ground")
}

fn vehicle(value: &Value) -> VehicleState {
    VehicleState {
        position: geo(&value["position"]),
        q_body_to_ned: unit_quat(&value["q_body_to_ned"]),
    }
}

fn gimbal(value: &Value) -> GimbalState {
    GimbalState {
        q: unit_quat(&value["q"]),
        frame: frame(&value["frame"]),
    }
}

fn frame_size(case: &Value) -> (u32, u32) {
    let [w, h] = case["frame_size"]
        .as_array()
        .map(|s| [size(&s[0]), size(&s[1])])
        .expect("frame_size");
    (w, h)
}

fn image_point(case: &Value) -> ImagePoint {
    let (width, height) = frame_size(case);
    let [nx, ny]: [f64; 2] = nums(&case["normalized"]).try_into().expect("two numbers");
    ImagePoint {
        nx,
        ny,
        width,
        height,
    }
}

fn budget(value: &Value) -> ErrorBudget {
    let mut budget = ErrorBudget::default();
    let fields = value.as_object().expect("budget is an object");
    for (key, value) in fields {
        match key.as_str() {
            "vehicle_attitude_sigma_rad" => budget.vehicle_attitude_sigma_rad = vec3(value),
            "gimbal_attitude_sigma_rad" => budget.gimbal_attitude_sigma_rad = vec3(value),
            "horizontal_sigma_m" => budget.horizontal_sigma_m = num(value),
            "vertical_sigma_m" => budget.vertical_sigma_m = num(value),
            "time_sigma_s" => budget.time_sigma_s = num(value),
            "velocity_ned_mps" => budget.velocity_ned_mps = vec3(value),
            "angular_rate_ned_rps" => budget.angular_rate_ned_rps = vec3(value),
            "mount_sigma_rad" => budget.mount_sigma_rad = vec3(value),
            "lever_arm_sigma_m" => budget.lever_arm_sigma_m = vec3(value),
            "pixel_sigma_px" => budget.pixel_sigma_px = num(value),
            "mount_bound_rad" => budget.mount_bound_rad = num(value),
            "lever_arm_bound_m" => budget.lever_arm_bound_m = num(value),
            "principal_point_bound_px" => budget.principal_point_bound_px = Some(num(value)),
            "radial_distortion_bound" => budget.radial_distortion_bound = Some(num(value)),
            "min_depression_deg" => budget.min_depression_deg = num(value),
            other => panic!("unknown budget field {other}"),
        }
    }
    budget
}

#[test]
fn geo_vectors_wgs84_ned() {
    let vectors = Vectors::load();
    for case in vectors.section("wgs84_ned", 6) {
        let local = LocalNed::new(geo(&case["origin"]));
        let ned = vec3(&case["ned_m"]);
        let expected = geo(&case["geodetic"]);
        let back = local.to_geodetic(ned).expect("finite point");
        vectors.close_geo(back, expected, name(case));
        close_vec(
            &local.to_ned(expected),
            &ned,
            vectors.tol.position_m,
            name(case),
        );
    }
}

#[test]
fn geo_vectors_range_bearing() {
    let vectors = Vectors::load();
    let tol = &vectors.tol;
    for case in vectors.section("range_bearing", 3) {
        let rb = range_bearing(geo(&case["from"]), geo(&case["to"]));
        let exp = &case["expect"];
        let case = name(case);
        assert!(
            (rb.horizontal_m - num(&exp["horizontal_m"])).abs() < tol.position_m,
            "{case}"
        );
        assert!(
            (rb.slant_m - num(&exp["slant_m"])).abs() < tol.position_m,
            "{case}"
        );
        assert!(
            (rb.bearing_deg - num(&exp["bearing_deg"])).abs() < tol.angle_deg,
            "{case}"
        );
        assert!(
            (rb.elevation_deg - num(&exp["elevation_deg"])).abs() < tol.angle_deg,
            "{case}"
        );
    }
}

#[test]
fn geo_vectors_rotation_chains() {
    let vectors = Vectors::load();
    for case in vectors.section("rotation_chains", 8) {
        let r = optical_to_ned(
            quat_to_mat(quat(&case["q_vehicle"])),
            quat_to_mat(quat(&case["q_gimbal"])),
            frame(&case["frame"]),
            quat_to_mat(quat(&case["q_mount"])),
            quat_to_mat(quat(&case["q_base"])),
        );
        let exp = &case["expect"];
        let tol = vectors.tol.unit_vector;
        let axes = [
            ([0.0, 0.0, 1.0], "optical_axis_ned"),
            ([1.0, 0.0, 0.0], "image_right_ned"),
            ([0.0, 1.0, 0.0], "image_down_ned"),
        ];
        for (optical, key) in axes {
            let what = format!("{} {key}", name(case));
            close_vec(&mat_vec(r, optical), &nums(&exp[key]), tol, &what);
        }
    }
}

#[test]
fn geo_vectors_frames_rejected() {
    let vectors = Vectors::load();
    for value in vectors.section("frames_rejected", 8) {
        // A null or a number cannot reach the parser: a gimbal frame only comes from a string.
        let Some(text) = value.as_str() else {
            assert!(value.is_null() || value.is_number(), "{value}");
            continue;
        };
        assert_eq!(
            text.parse::<GimbalFrame>(),
            Err(GeoError::UnknownFrame(text.to_owned())),
            "{value}"
        );
    }
}

#[test]
fn geo_vectors_intrinsics_from_hfov() {
    let vectors = Vectors::load();
    for case in vectors.section("intrinsics_from_hfov", 3) {
        let intr = Intrinsics::from_hfov(
            num(&case["hfov_deg"]),
            size(&case["width"]),
            size(&case["height"]),
        )
        .expect("valid field of view");
        let exp = &case["expect"];
        let actual = [
            ("fx", intr.fx()),
            ("fy", intr.fy()),
            ("cx", intr.cx()),
            ("cy", intr.cy()),
        ];
        for (key, value) in actual {
            assert!(
                (value - num(&exp[key])).abs() < vectors.tol.focal_px,
                "{case} {key}: {value}"
            );
        }
    }
}

#[test]
fn geo_vectors_zoom() {
    let vectors = Vectors::load();
    for case in vectors.section("zoom", 4) {
        let camera = measured_camera(&case["optics"]);
        let zoom = case["zoom"].as_f64();
        let exp = &case["expect"];
        if exp == "zoom_unknown" {
            assert_eq!(camera.at_zoom(zoom), Err(GeoError::ZoomUnknown), "{case}");
            continue;
        }
        let intr = camera.at_zoom(zoom).expect("zoom inside the table");
        assert!(
            (intr.fx() - num(&exp["fx"])).abs() < vectors.tol.focal_px,
            "{case}"
        );
        assert!(
            (intr.fy() - num(&exp["fy"])).abs() < vectors.tol.focal_px,
            "{case}"
        );
    }
}

#[test]
fn geo_vectors_distortion() {
    let vectors = Vectors::load();
    let tol = vectors.tol.normalized_image;
    for case in vectors.section("distortion", 5) {
        let intr = intrinsics(&case["intrinsics"]);
        let [x, y] = nums(&case["undistorted"]).try_into().expect("two numbers");
        let (xd, yd) = distort(&intr, x, y);
        close_vec(&[xd, yd], &nums(&case["distorted"]), tol, "distort");
        let [u, v]: [f64; 2] = nums(&case["pixel"]).try_into().expect("two numbers");
        let (bx, by) = undistort(
            &intr,
            (u - intr.cx()) / intr.fx(),
            (v - intr.cy()) / intr.fy(),
        )
        .expect("distortion inverts");
        close_vec(&[bx, by], &[x, y], tol, "undistort");
    }
}

#[test]
fn geo_vectors_pixel_to_geo() {
    let vectors = Vectors::load();
    for case in vectors.section("pixel_to_geo", 5) {
        let mounting = &case["mounting"];
        let platform = Platform {
            vehicle: vehicle(&case["vehicle"]),
            gimbal: gimbal(&case["gimbal"]),
            mounting: Mounting {
                lever_arm_body_m: vec3(&mounting["lever_arm_body_m"]),
                mount_q: unit_quat(&mounting["mount_q"]),
                ..Mounting::default()
            },
        };
        let point = image_point(case);
        let camera = camera(&case["camera"], frame_size(case));
        let ground = ground(&case["ground"]);
        let exp = &case["expect"];
        let case = name(case);

        let loc = locate(
            &platform,
            &camera,
            None,
            point,
            &ground,
            &ErrorBudget::default(),
        )
        .expect("locates");
        let Outcome::Position(fix) = &loc.outcome else {
            panic!("{case}: expected a position, got {:?}", loc.outcome);
        };
        vectors.close_geo(loc.ray.origin, geo(&exp["ray_origin"]), case);
        close_vec(
            &loc.ray.direction_ned,
            &nums(&exp["ray_direction_ned"]),
            vectors.tol.unit_vector,
            case,
        );
        vectors.close_geo(fix.point, geo(&exp["point"]), case);
        assert!(
            (fix.slant_range_m - num(&exp["slant_range_m"])).abs() < vectors.tol.position_m,
            "{case}"
        );

        let pose = camera_pose(&platform).expect("camera pose");
        let intr = camera.at_zoom(None).expect("fixed lens");
        let (pu, pv) = pose
            .project(&intr, geo(&exp["point"]))
            .expect("point in front of the camera");
        let (eu, ev) = normalized_to_pixel(point.nx, point.ny, point.width, point.height);
        close_vec(&[pu, pv], &[eu, ev], vectors.tol.pixel, case);
    }
}

#[test]
fn geo_vectors_pointing() {
    let vectors = Vectors::load();
    let tol = vectors.tol.angle_deg;
    for case in vectors.section("pointing", 9) {
        let solution = point_at(
            &vehicle(&case["vehicle"]),
            geo(&case["target"]),
            frame(&case["frame"]),
            &Mounting {
                mount_q: unit_quat(&case["mount_q"]),
                ..Mounting::default()
            },
        )
        .expect("target away from the camera");
        let exp = &case["expect"];
        let case = name(case);
        let yaw_error =
            ((solution.yaw_deg - num(&exp["yaw_deg"])) + 180.0).rem_euclid(360.0) - 180.0;
        assert!(yaw_error.abs() < tol, "{case}: yaw {}", solution.yaw_deg);
        assert!(
            (solution.pitch_deg - num(&exp["pitch_deg"])).abs() < tol,
            "{case}: pitch {}",
            solution.pitch_deg
        );
        assert!(!solution.out_of_range, "{case}");
    }
}

fn status(loc: &Localization) -> &'static str {
    match loc.outcome {
        Outcome::Position(_) => "position",
        Outcome::BearingOnly(_) => "bearing_only",
    }
}

#[test]
fn geo_vectors_uncertainty() {
    let vectors = Vectors::load();
    let tol = &vectors.tol;
    for case in vectors.section("uncertainty", 7) {
        let platform = Platform {
            vehicle: vehicle(&case["vehicle"]),
            gimbal: gimbal(&case["gimbal"]),
            mounting: Mounting::default(),
        };
        let loc = locate(
            &platform,
            &camera(&case["camera"], frame_size(case)),
            None,
            image_point(case),
            &ground(&case["ground"]),
            &budget(&case["budget"]),
        )
        .expect("locates");
        let exp = &case["expect"];
        let case = name(case);
        let has = |key: &str| exp.get(key).is_some();

        assert_eq!(status(&loc), text(&exp["status"]), "{case}");
        if has("reason") {
            let Outcome::BearingOnly(reason) = loc.outcome else {
                panic!("{case}: a reason needs a bearing-only outcome");
            };
            assert_eq!(reason.name(), text(&exp["reason"]), "{case}");
        }
        if has("bearing_deg") {
            assert!(
                (loc.bearing_deg - num(&exp["bearing_deg"])).abs() < tol.angle_deg,
                "{case}: bearing {}",
                loc.bearing_deg
            );
        }
        if has("depression_deg") {
            assert!(
                (loc.depression_deg - num(&exp["depression_deg"])).abs() < tol.angle_deg,
                "{case}: depression {}",
                loc.depression_deg
            );
        }
        if has("geo_status") {
            assert!(
                exp["geo_status"].is_null(),
                "{case}: only null geo_status has a vector"
            );
            assert_eq!(loc.geo_status_accuracy(), None, "{case}");
        }
        let Outcome::Position(fix) = &loc.outcome else {
            continue;
        };
        let sigma = |actual: f64, key: &str| {
            vectors.sigma_close(actual, num(&exp[key]), &format!("{case} {key}"));
        };
        if has("sigma_north_m") {
            sigma(fix.cov_ne[0].sqrt(), "sigma_north_m");
        }
        if has("sigma_east_m") {
            sigma(fix.cov_ne[2].sqrt(), "sigma_east_m");
        }
        if has("sigma_down_m") {
            sigma(fix.sigma_d_m, "sigma_down_m");
        }
        if has("slant_range_m") {
            assert!(
                (fix.slant_range_m - num(&exp["slant_range_m"])).abs() < tol.position_m,
                "{case}: slant {}",
                fix.slant_range_m
            );
        }
        if has("ellipse95_semi_major_m") {
            sigma(fix.ellipse95.semi_major_m, "ellipse95_semi_major_m");
            sigma(fix.ellipse95.semi_minor_m, "ellipse95_semi_minor_m");
        }
        if has("ellipse95_major_azimuth_deg") {
            let azimuth = fix.ellipse95.major_azimuth_deg;
            let diff = (azimuth - num(&exp["ellipse95_major_azimuth_deg"])).rem_euclid(180.0);
            assert!(
                diff.min(180.0 - diff) < tol.azimuth_deg_mod_180,
                "{case}: azimuth {azimuth}"
            );
        }
        if has("systematic_horizontal_m") {
            let expected = num(&exp["systematic_horizontal_m"]);
            let actual = fix.systematic_horizontal_m();
            if expected.is_infinite() {
                assert!(actual.is_infinite(), "{case}: systematic {actual}");
            } else {
                sigma(actual, "systematic_horizontal_m");
            }
        }
        if has("systematic_terms") {
            let names: Vec<&str> = fix
                .systematic_terms
                .iter()
                .map(|t| t.source.name())
                .collect();
            let expected: Vec<&str> = exp["systematic_terms"]
                .as_array()
                .expect("systematic_terms is a list")
                .iter()
                .map(text)
                .collect();
            assert_eq!(names, expected, "{case}");
            assert!(
                fix.systematic_terms.iter().all(|t| t.horizontal_m > 0.0),
                "{case}: {:?}",
                fix.systematic_terms
            );
        }
        if has("dominant_random") {
            assert_eq!(
                fix.dominant_random().map(RandomSource::name),
                exp["dominant_random"].as_str(),
                "{case}"
            );
            assert_eq!(
                fix.dominant_systematic().map(SystematicSource::name),
                exp["dominant_systematic"].as_str(),
                "{case}"
            );
        }
        if let Some(terms) = exp.get("terms_1sigma_north_east_m") {
            for (source, expected) in terms.as_object().expect("terms is an object") {
                let [sn, se]: [f64; 2] = nums(expected).try_into().expect("two numbers");
                let term = fix
                    .random_terms
                    .iter()
                    .find(|t| t.source.name() == source)
                    .unwrap_or_else(|| panic!("{case}: no {source} term"));
                let what = format!("{case} {source}");
                vectors.sigma_close(term.cov_ne[0].sqrt(), sn, &what);
                vectors.sigma_close(term.cov_ne[2].sqrt(), se, &what);
            }
        }
        if has("h_acc_m") {
            let (h_acc, v_acc) = loc
                .geo_status_accuracy()
                .unwrap_or_else(|| panic!("{case}: accuracy is reportable"));
            sigma(h_acc, "h_acc_m");
            sigma(v_acc, "v_acc_m");
        }
    }
}

#[test]
fn geodetic_height_is_bounded() {
    assert!(Geodetic::new(37.5, 127.0, 1e6).is_ok());
    assert!(Geodetic::new(37.5, 127.0, -1e6).is_ok());
    for h in [1e6 + 1.0, -1e6 - 1.0, 1e154, -1e308] {
        assert_eq!(
            Geodetic::new(37.5, 127.0, h),
            Err(GeoError::HeightOutOfRange(h))
        );
    }
}

fn looking_down(pitch_deg: f64) -> Platform {
    let half = pitch_deg.to_radians() / 2.0;
    Platform {
        vehicle: VehicleState {
            position: Geodetic::new(37.5, 127.0, 100.0).expect("valid"),
            q_body_to_ned: UnitQuat::IDENTITY,
        },
        gimbal: GimbalState {
            q: UnitQuat::new([half.cos(), 0.0, half.sin(), 0.0]).expect("unit"),
            frame: GimbalFrame::Body,
        },
        mounting: Mounting::default(),
    }
}

#[test]
fn subnormal_sigma_adds_nothing() {
    let camera = CameraModel::fov_only(70.0, 1920, 1080).expect("camera");
    let ground = LevelGround::new(0.0, 2.0).expect("ground");
    let pixel = ImagePoint {
        nx: 0.3,
        ny: 0.7,
        width: 1920,
        height: 1080,
    };
    let budget = |tiny: f64| ErrorBudget {
        vehicle_attitude_sigma_rad: [0.01, 0.01, tiny],
        gimbal_attitude_sigma_rad: [tiny; 3],
        horizontal_sigma_m: 1.5,
        vertical_sigma_m: tiny,
        time_sigma_s: tiny,
        velocity_ned_mps: [10.0, 0.0, 0.0],
        angular_rate_ned_rps: [0.1; 3],
        mount_sigma_rad: [tiny; 3],
        lever_arm_sigma_m: [tiny; 3],
        pixel_sigma_px: tiny,
        ..ErrorBudget::default()
    };
    let platform = looking_down(-60.0);
    let zero = locate(&platform, &camera, None, pixel, &ground, &budget(0.0)).expect("locates");
    for tiny in [5e-324, 1e-310, f64::MIN_POSITIVE / 2.0] {
        let located =
            locate(&platform, &camera, None, pixel, &ground, &budget(tiny)).expect("locates");
        assert_eq!(located, zero, "sigma {tiny:e}");
        let (h_acc, v_acc) = located.geo_status_accuracy().expect("reportable");
        assert!(h_acc.is_finite() && v_acc.is_finite(), "sigma {tiny:e}");
    }
}

#[test]
fn near_nadir_yaw_follows_a_millimetre() {
    let vehicle = VehicleState {
        position: Geodetic::new(37.5, 127.0, 100.0).expect("valid"),
        q_body_to_ned: UnitQuat::IDENTITY,
    };
    let frame = LocalNed::new(vehicle.position);
    for (north, east, yaw) in [(1e-3, 0.0, 0.0), (0.0, 1e-3, 90.0), (0.0, -1e-3, -90.0)] {
        let target = frame
            .to_geodetic([north, east, 100.0])
            .expect("below the vehicle");
        let solution =
            point_at(&vehicle, target, GimbalFrame::Earth, &Mounting::default()).expect("solves");
        assert!((solution.yaw_deg - yaw).abs() < 1e-3, "{solution:?}");
        assert!((solution.pitch_deg + 90.0).abs() < 1e-3, "{solution:?}");
        assert!(!solution.out_of_range, "{solution:?}");
    }
}
