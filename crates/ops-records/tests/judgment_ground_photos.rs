//! The photos on the ground of the capture judgment against the old Python engine's own outputs
//! (spec REC-13, REC-14): the ground surface, where photos land on the terrain and which cells they
//! saw, which photos are usable, and the overlaps. The fixture comes from
//! `parity/fixtures/dump/judgment_ground_photos.py`.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use ops_records::judgment::capture_overlap::{
    CaptureOverlap, LineMeasure, PairKind, line_measures, measure_overlap,
};
use ops_records::judgment::cell_layers::{BandState, CellBand, Measured};
use ops_records::judgment::geometry::{
    AttemptedSpan, CameraMount, CaptureCamera, GimbalAttitude, GimbalFrame, LocalMetricFrame,
    PlanLine, PlanLines, PlanUnitValues, Polygon, Region, RegistrySource, Window, Xy,
};
use ops_records::judgment::ground_photos::{
    GroundCells, footprint_grounds, judge_on_ground, place_on_ground, site_relief_ratio,
};
use ops_records::judgment::ground_surface::{
    ArmReference, ArmSource, GroundRaster, GroundSurface, TerrainReading, arm_reference,
    ground_heights, read_terrain, terrain_bbox,
};
use ops_records::judgment::material::{
    GnssFix, PathSample, Shutter, ShutterPose, ShuttersUnavailable, SortieMaterial,
};
use ops_records::judgment::photo_usability::{
    JudgedPhoto, PhotoMetric, PhotoReading, PhotoRulings, SortieReading, exclude_rtk_unfixed,
    flag_photos, judge_photos, photo_limits, read_photos, rtk_block, rule_photos, shutter_chains,
    widened_nadir_footprint,
};
use ops_records::judgment::vocabulary::{
    CameraPointing, CapabilityReason, CapabilityState, Georeferencing, GnssFixType,
    PhotoIssueReason, SurfaceKind,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

const RELATIVE: f64 = 1e-6;
const POSE_SIGMA_LOOSE_DEG: f64 = 4.5;

fn fixture() -> Value {
    let path = format!(
        "{}/../../parity/fixtures/records/judgment_ground_photos.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

struct Check {
    case: String,
    failures: Vec<String>,
}

impl Check {
    fn fail(&mut self, what: impl std::fmt::Display) {
        self.failures.push(format!("{} {what}", self.case));
    }

    fn close(&mut self, what: &str, actual: f64, expected: f64) {
        let same = (actual.is_nan() && expected.is_nan())
            || (actual - expected).abs() <= RELATIVE * expected.abs().max(1.0);
        if !same {
            self.fail(format_args!("{what}: {actual} is not {expected}"));
        }
    }

    /// A JSON number or null (NaN or None).
    fn close_opt(&mut self, what: &str, actual: Option<f64>, expected: &Value) {
        match (actual.filter(|a| !a.is_nan()), expected.as_f64()) {
            (Some(a), Some(e)) => self.close(what, a, e),
            (None, None) => {}
            (a, _) => self.fail(format_args!("{what}: {a:?} is not {expected}")),
        }
    }

    fn xy(&mut self, what: &str, actual: Xy, expected: &Value) {
        self.close(&format!("{what}.x"), actual[0], f(&expected[0]));
        self.close(&format!("{what}.y"), actual[1], f(&expected[1]));
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "call sites build both sides inline"
    )]
    fn same<T: PartialEq + std::fmt::Debug>(&mut self, what: &str, actual: T, expected: T) {
        if actual != expected {
            self.fail(format_args!("{what}: {actual:?} is not {expected:?}"));
        }
    }
}

fn f(value: &Value) -> f64 {
    value
        .as_f64()
        .unwrap_or_else(|| panic!("{value} is not a number"))
}

fn opt_f(value: &Value) -> Option<f64> {
    value.as_f64()
}

fn bools_rle(value: &Value) -> Vec<bool> {
    let mut out = Vec::new();
    for run in value.as_array().unwrap() {
        let v = run[0].as_bool().unwrap();
        out.extend(std::iter::repeat_n(v, run[1].as_u64().unwrap() as usize));
    }
    out
}

fn floats_rle(value: &Value) -> Vec<f32> {
    let mut out = Vec::new();
    for run in value.as_array().unwrap() {
        let v = run[0].as_f64().map_or(f32::NAN, |v| v as f32);
        out.extend(std::iter::repeat_n(v, run[1].as_u64().unwrap() as usize));
    }
    out
}

/// SHA-256 of a cell array as the dump writes it: little-endian values, row-major.
fn digest<T: Copy>(values: &[T], bytes: impl Fn(T) -> Vec<u8>) -> String {
    let mut hasher = Sha256::new();
    for &v in values {
        hasher.update(bytes(v));
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Compares an integer cell array's sum and sampled cells with the fixture, to point at a
/// difference the hash finds.
fn check_digest(check: &mut Check, what: &str, actual: &[u64], expected: &Value) {
    let sum: u64 = actual.iter().sum();
    if sum != expected["sum"].as_u64().unwrap() {
        check.fail(format_args!("{what} sum: {sum} is not {}", expected["sum"]));
    }
    for cell in expected["cells"].as_array().unwrap() {
        let (k, v) = (cell[0].as_u64().unwrap() as usize, &cell[1]);
        let expected = v
            .as_u64()
            .unwrap_or_else(|| u64::from(v.as_bool().unwrap()));
        if actual.get(k).copied() != Some(expected) {
            check.fail(format_args!(
                "{what}[{k}]: {:?} is not {expected}",
                actual.get(k)
            ));
            break;
        }
    }
}

fn check_hash(check: &mut Check, what: &str, hash: &str, expected: &Value) {
    if hash != expected["sha256"].as_str().unwrap() {
        check.fail(format_args!("{what} cells differ"));
    }
}

fn check_u16(check: &mut Check, what: &str, actual: &[u16], expected: &Value) {
    check_hash(
        check,
        what,
        &digest(actual, |v| v.to_le_bytes().to_vec()),
        expected,
    );
    let wide: Vec<u64> = actual.iter().map(|&v| u64::from(v)).collect();
    check_digest(check, what, &wide, expected);
}

fn check_u8(check: &mut Check, what: &str, actual: &[u8], expected: &Value) {
    check_hash(check, what, &digest(actual, |v| vec![v]), expected);
    let wide: Vec<u64> = actual.iter().map(|&v| u64::from(v)).collect();
    check_digest(check, what, &wide, expected);
}

fn check_bools(check: &mut Check, what: &str, actual: &[bool], expected: &Value) {
    check_u8(
        check,
        what,
        &actual.iter().map(|&b| u8::from(b)).collect::<Vec<_>>(),
        expected,
    );
}

fn check_sampled(check: &mut Check, what: &str, actual: &[f32], expected: &Value) {
    for cell in expected["cells"].as_array().unwrap() {
        let k = cell[0].as_u64().unwrap() as usize;
        check.close_opt(
            &format!("{what}[{k}]"),
            Some(f64::from(actual[k])),
            &cell[1],
        );
    }
    let nan = actual.iter().filter(|v| v.is_nan()).count() as u64;
    check.same(
        &format!("{what} nan"),
        nan,
        expected["nan"].as_u64().unwrap(),
    );
    let sum: f64 = actual
        .iter()
        .filter(|v| !v.is_nan())
        .map(|&v| f64::from(v))
        .sum();
    check.close(&format!("{what} sum"), sum, f(&expected["sum"]));
}

// ---- inputs ----

fn raster(value: &Value) -> Option<GroundRaster> {
    if value.is_null() {
        return None;
    }
    let heights = value["heights"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h.as_f64().map_or(f32::NAN, |h| h as f32))
        .collect();
    Some(
        GroundRaster::new(
            value["dataset_id"].as_str().unwrap().to_owned(),
            value["dataset_version"].as_str().unwrap().to_owned(),
            f(&value["resolution_m"]),
            f(&value["sigma_m"]),
            [
                f(&value["south"]),
                f(&value["west"]),
                f(&value["north"]),
                f(&value["east"]),
            ],
            value["rows"].as_u64().unwrap() as usize,
            value["cols"].as_u64().unwrap() as usize,
            heights,
        )
        .unwrap(),
    )
}

fn surface(case: &Value) -> Option<GroundSurface> {
    GroundSurface::new(raster(&case["dem"]), raster(&case["dsm"]))
}

fn gnss(value: &Value) -> Option<GnssFix> {
    (!value.is_null()).then(|| GnssFix {
        fix_type: value["fix_type"]
            .as_str()
            .map(|w| GnssFixType::from_word(w).unwrap()),
        h_acc_m: opt_f(&value["h_acc_m"]),
        v_acc_m: opt_f(&value["v_acc_m"]),
        satellites: None,
        hdop: None,
    })
}

fn quaternion(value: &Value) -> [f64; 4] {
    std::array::from_fn(|i| f(&value[i]))
}

fn pose(value: &Value) -> Option<ShutterPose> {
    if value.is_null() {
        return None;
    }
    let gimbal = &value["gimbal"];
    Some(ShutterPose {
        lat: f(&value["lat"]),
        lon: f(&value["lon"]),
        alt_rel_m: f(&value["alt_rel_m"]),
        vehicle_q: quaternion(&value["vehicle_q"]),
        gimbal: (!gimbal.is_null()).then(|| GimbalAttitude {
            q: quaternion(&gimbal["q"]),
            frame: match gimbal["frame"].as_str().unwrap() {
                "earth" => GimbalFrame::Earth,
                "mixed" => GimbalFrame::Mixed,
                _ => GimbalFrame::Unknown,
            },
            rate_rad_s: gimbal["rate_rad_s"]
                .as_array()
                .map(|r| std::array::from_fn(|i| f(&r[i]))),
        }),
    })
}

fn material(value: &Value) -> SortieMaterial {
    SortieMaterial {
        bundle_digest: String::new(),
        sysid: None,
        armed_at_us: 0,
        utc_fit: false,
        shutters: value["shutters"]
            .as_array()
            .ok_or(ShuttersUnavailable::NoShutterEvents)
            .map(|shutters| {
                shutters
                    .iter()
                    .map(|s| Shutter {
                        number: s["number"].as_u64().unwrap() as u32,
                        at_us: s["at_us"].as_i64().unwrap(),
                        time_method: s["time_method"].as_str().map(str::to_owned),
                        seq: s["seq"].as_i64(),
                        pose: pose(&s["pose"]),
                        gnss: gnss(&s["gnss"]),
                    })
                    .collect()
            }),
        path: value["path"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| PathSample {
                at_us: p["at_us"].as_i64().unwrap(),
                lat: f(&p["lat"]),
                lon: f(&p["lon"]),
                speed_m_s: None,
            })
            .collect(),
        gimbal_measured: false,
        gimbal_observed_rate_hz: None,
        shutter_time_methods: BTreeSet::new(),
        shutter_seq_reported: false,
        photo_pairing: None,
        gnss_rtk_fixed_share: None,
        battery: Vec::new(),
        capture_file_total: None,
        reached: Vec::new(),
        arm_alt_amsl_m: opt_f(&value["arm_alt_amsl_m"]),
    }
}

fn materials(case: &Value) -> Vec<SortieMaterial> {
    case["materials"]
        .as_array()
        .unwrap()
        .iter()
        .map(material)
        .collect()
}

fn camera(value: &Value) -> CaptureCamera {
    CaptureCamera {
        hfov_deg: f(&value["hfov_deg"]),
        vfov_deg: f(&value["vfov_deg"]),
        image_width_px: value["image_width_px"].as_u64().map(|w| w as u32),
        focal_length_mm: opt_f(&value["focal_length_mm"]),
        mount: if value["mount"] == "fixed" {
            CameraMount::Fixed
        } else {
            CameraMount::Gimbal
        },
        source: RegistrySource::Registry,
        vfov_assumed: false,
    }
}

fn xy(value: &Value) -> Xy {
    [f(&value[0]), f(&value[1])]
}

fn plan(value: &Value) -> PlanLines {
    let lines = value["lines"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .map(|(index, l)| {
            assert_eq!(l["number"].as_u64().unwrap() as usize, index);
            PlanLine {
                number: l["number"].as_i64().unwrap(),
                unit: l["unit"].as_u64().unwrap() as usize,
                plan_number: l["plan_number"].as_i64().unwrap(),
                start: xy(&l["start"]),
                end: xy(&l["end"]),
                start_step: l["start_step"].as_u64().unwrap() as usize,
                end_step: l["end_step"].as_u64().unwrap() as usize,
                start_alt_m: f(&l["start_alt_m"]),
                end_alt_m: f(&l["end_alt_m"]),
                trigger_m: f(&l["trigger_m"]),
            }
        })
        .collect();
    let units = value["units"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| PlanUnitValues {
            camera: camera(&u["camera"]),
            spacing_m: opt_f(&u["spacing_m"]),
            photo_width_m: f(&u["photo_width_m"]),
            photo_length_m: f(&u["photo_length_m"]),
            altitude_m: f(&u["altitude_m"]),
            off_nadir_deg: f(&u["off_nadir_deg"]),
            intent: None,
            cruise_speed_m_s: None,
            end_reach_m: f(&u["end_reach_m"]),
        })
        .collect();
    PlanLines::new(lines, units)
}

fn region(value: &Value) -> Region {
    let ring = |r: &Value| r.as_array().unwrap().iter().map(xy).collect::<Vec<_>>();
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

fn pointing(value: &Value) -> CameraPointing {
    match value.as_str().unwrap() {
        "measured_gimbal" => CameraPointing::MeasuredGimbal,
        "body_fixed" => CameraPointing::BodyFixed,
        _ => CameraPointing::AssumedNadir,
    }
}

// ---- comparisons ----

fn check_arm(check: &mut Check, what: &str, actual: Option<&ArmReference>, expected: &Value) {
    match actual {
        None => check.same(what, true, expected.is_null()),
        Some(_) if expected.is_null() => check.fail(format_args!("{what}: {actual:?} is not null")),
        Some(arm) => {
            check.close(
                &format!("{what}.elevation"),
                arm.elevation_m,
                f(&expected["elevation_m"]),
            );
            check.close(
                &format!("{what}.sigma"),
                arm.sigma_m,
                f(&expected["sigma_m"]),
            );
            let source = match arm.source {
                ArmSource::Dem => "dem",
                ArmSource::DsmMin => "dsm_min",
                ArmSource::Gnss => "gnss",
            };
            check.same(
                &format!("{what}.source"),
                source,
                expected["source"].as_str().unwrap(),
            );
            check.same(
                &format!("{what}.inconsistent"),
                arm.inconsistent,
                expected["inconsistent"].as_bool().unwrap(),
            );
        }
    }
}

fn check_terrain(check: &mut Check, actual: &TerrainReading, expected: &Value) {
    let state = match actual.state {
        CapabilityState::Available => "available",
        CapabilityState::Degraded => "degraded",
        CapabilityState::Unavailable => "unavailable",
        CapabilityState::Unknown => "unknown",
    };
    check.same("terrain.state", state, expected["state"].as_str().unwrap());
    check.same(
        "terrain.reason",
        actual.reason.map(CapabilityReason::word),
        expected["reason"].as_str(),
    );
    check.same(
        "terrain.surface",
        actual.surface_kind.map(SurfaceKind::word),
        expected["surface_kind"].as_str(),
    );
    check.close_opt(
        "terrain.resolution",
        actual.resolution_m,
        &expected["resolution_m"],
    );
    let datasets: Vec<(String, String)> = expected["datasets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| {
            (
                d[0].as_str().unwrap().to_owned(),
                d[1].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    check.same("terrain.datasets", &actual.datasets, &datasets);
}

fn check_surface(case: &Value, check: &mut Check) {
    let expected = &case["expected"];
    let ground = surface(case).unwrap();
    let heights = ground_heights(ground.projection().1, f(&case["fill_radius_m"]));
    let want_h = floats_rle(&expected["heights"]);
    let want_s = floats_rle(&expected["sigma"]);
    for k in 0..want_h.len() {
        check.close(
            &format!("heights[{k}]"),
            f64::from(heights.heights[k]),
            f64::from(want_h[k]),
        );
        check.close(
            &format!("sigma[{k}]"),
            f64::from(heights.sigma[k]),
            f64::from(want_s[k]),
        );
    }
    check.same(
        "filled",
        heights.filled.clone(),
        bools_rle(&expected["filled"]),
    );
    for (k, (point, want)) in case["points"]
        .as_array()
        .unwrap()
        .iter()
        .zip(expected["sample"].as_array().unwrap())
        .enumerate()
    {
        let sample = heights.sample(f(&point[0]), f(&point[1]));
        check.close_opt(
            &format!("sample[{k}].height"),
            Some(sample.height),
            &want[0],
        );
        check.close_opt(
            &format!("sample[{k}].sigma"),
            Some(f64::from(sample.sigma)),
            &want[1],
        );
        check.same(
            &format!("sample[{k}].filled"),
            sample.filled,
            want[2].as_bool().unwrap(),
        );
    }
    let materials = materials(case);
    let arms: Vec<Option<ArmReference>> = materials
        .iter()
        .map(|m| arm_reference(m, &ground))
        .collect();
    for (k, (arm, want)) in arms
        .iter()
        .zip(expected["arms"].as_array().unwrap())
        .enumerate()
    {
        check_arm(check, &format!("arm[{k}]"), arm.as_ref(), want);
    }
    let known: Vec<bool> = case["known"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_bool().unwrap())
        .collect();
    let filled: Vec<bool> = case["filled"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_bool().unwrap())
        .collect();
    let absent = case["absent"].as_bool().unwrap();
    let reading = read_terrain((!absent).then_some(&ground), &arms, &known, &filled);
    check_terrain(check, &reading, &expected["terrain"]);
    let bbox = terrain_bbox(&materials, f(&case["hfov_deg"]));
    match (bbox, expected["terrain_bbox"].as_array()) {
        (Some(b), Some(want)) => {
            for i in 0..4 {
                check.close(&format!("terrain_bbox[{i}]"), b[i], f(&want[i]));
            }
        }
        (None, None) => {}
        (b, _) => check.fail(format_args!(
            "terrain_bbox: {b:?} is not {}",
            expected["terrain_bbox"]
        )),
    }
}

fn issue_word(photo: &JudgedPhoto) -> Option<&'static str> {
    photo.issue.map(PhotoIssueReason::word)
}

fn check_photos(check: &mut Check, actual: &[Vec<JudgedPhoto>], expected: &Value) {
    let expected = expected.as_array().unwrap();
    check.same("sortie count", actual.len(), expected.len());
    for (s, (photos, want)) in actual.iter().zip(expected).enumerate() {
        let want = want.as_array().unwrap();
        check.same(&format!("photos[{s}] count"), photos.len(), want.len());
        for (p, w) in photos.iter().zip(want) {
            let what = format!("photo {s}/{}", p.number);
            check.same(
                &format!("{what}.number"),
                u64::from(p.number),
                w["number"].as_u64().unwrap(),
            );
            check.same(&format!("{what}.issue"), issue_word(p), w["issue"].as_str());
            check.close_opt(&format!("{what}.value"), p.value, &w["value"]);
            check.same(
                &format!("{what}.excluded"),
                p.excluded,
                w["excluded"].as_bool().unwrap(),
            );
            check.same(
                &format!("{what}.held"),
                p.held,
                w["held"].as_bool().unwrap(),
            );
            check.same(
                &format!("{what}.usable"),
                p.usable(),
                w["usable"].as_bool().unwrap(),
            );
            check.close_opt(&format!("{what}.alt"), p.alt_rel_m, &w["alt_rel_m"]);
            check.close_opt(
                &format!("{what}.pitch"),
                p.gimbal_pitch_deg,
                &w["gimbal_pitch_deg"],
            );
            match (p.nadir, w["nadir"].is_null()) {
                (Some(n), false) => check.xy(&format!("{what}.nadir"), n, &w["nadir"]),
                (None, true) => {}
                (n, _) => check.fail(format_args!("{what}.nadir: {n:?} is not {}", w["nadir"])),
            }
            match (p.footprint, w["footprint"].as_array()) {
                (Some(q), Some(corners)) => {
                    for (i, (corner, w)) in q.iter().zip(corners).enumerate() {
                        check.xy(&format!("{what}.footprint[{i}]"), *corner, w);
                    }
                }
                (None, None) => {}
                (q, _) => check.fail(format_args!(
                    "{what}.footprint: {q:?} is not {}",
                    w["footprint"]
                )),
            }
        }
    }
}

fn metric_word(metric: PhotoMetric) -> &'static str {
    metric.metric().word()
}

fn check_readings(check: &mut Check, actual: &[PhotoReading], expected: &Value) {
    let expected = expected.as_array().unwrap();
    check.same("reading count", actual.len(), expected.len());
    for (r, w) in actual.iter().zip(expected) {
        let what = format!("reading {}/{}", r.sortie, r.number);
        check.same(
            &format!("{what}.key"),
            (r.sortie as u64, u64::from(r.number)),
            (w["sortie"].as_u64().unwrap(), w["number"].as_u64().unwrap()),
        );
        check.same(
            &format!("{what}.line"),
            r.line as u64,
            w["line"].as_u64().unwrap(),
        );
        check.close(&format!("{what}.height"), r.height_m, f(&w["height_m"]));
        check.close(&format!("{what}.sigma_h"), r.sigma_h_m, f(&w["sigma_h_m"]));
        check.close(&format!("{what}.h_acc"), r.h_acc_m, f(&w["h_acc_m"]));
        check.same(
            &format!("{what}.certain"),
            r.certain,
            w["certain"].as_bool().unwrap(),
        );
        let want = w["deviations"].as_object().unwrap();
        for metric in PhotoMetric::ALL {
            let word = metric_word(metric);
            match (r.deviations.get(metric), want.get(word)) {
                (Some(d), Some(e)) => {
                    check.close(&format!("{what}.{word}.signed"), d.signed, f(&e[0]));
                    check.close(&format!("{what}.{word}.margin"), d.margin, f(&e[1]));
                }
                (None, None) => {}
                (d, e) => check.fail(format_args!("{what}.{word}: {d:?} is not {e:?}")),
            }
        }
    }
}

fn check_rulings(check: &mut Check, actual: &PhotoRulings, expected: &Value) {
    let flags = expected["flags"].as_array().unwrap();
    check.same("flag count", actual.flags.len(), flags.len());
    for (a, w) in actual.flags.iter().zip(flags) {
        let what = format!("flag {}/{} {}", a.sortie, a.number, metric_word(a.metric));
        check.same(
            &format!("{what}.key"),
            (
                a.sortie as u64,
                u64::from(a.number),
                a.line as u64,
                metric_word(a.metric),
            ),
            (
                w["sortie"].as_u64().unwrap(),
                w["number"].as_u64().unwrap(),
                w["line"].as_u64().unwrap(),
                w["metric"].as_str().unwrap(),
            ),
        );
        check.close(&format!("{what}.value"), a.value, f(&w["value"]));
        check.close(&format!("{what}.limit"), a.limit, f(&w["limit"]));
        check.same(
            &format!("{what}.marks"),
            [a.excluded, a.violates, a.painted, a.held],
            ["excluded", "violates", "painted", "held"].map(|k| w[k].as_bool().unwrap()),
        );
    }
    let systematic = expected["systematic"].as_array().unwrap();
    check.same(
        "systematic count",
        actual.systematic.len(),
        systematic.len(),
    );
    for (a, w) in actual.systematic.iter().zip(systematic) {
        check.same(
            "systematic.metric",
            metric_word(a.metric),
            w["metric"].as_str().unwrap(),
        );
        check.same(
            "systematic.blocks",
            a.blocks,
            w["blocks"].as_bool().unwrap(),
        );
        check.close("systematic.value", a.value, f(&w["value"]));
        check.close("systematic.limit", a.limit, f(&w["limit"]));
    }
    let skewed = expected["skewed"].as_array().unwrap();
    check.same("skew count", actual.skewed.len(), skewed.len());
    for (a, w) in actual.skewed.iter().zip(skewed) {
        check.same(
            "skew.key",
            (a.line as u64, metric_word(a.metric)),
            (w["line"].as_u64().unwrap(), w["metric"].as_str().unwrap()),
        );
        check.close("skew.value", a.value, f(&w["value"]));
        check.close("skew.limit", a.limit, f(&w["limit"]));
    }
}

fn window_json(window: &Window) -> [u64; 4] {
    [
        window.rows.start,
        window.rows.end,
        window.cols.start,
        window.cols.end,
    ]
    .map(|v| v as u64)
}

fn check_cells(check: &mut Check, cells: &GroundCells, expected: &Value) {
    let g = &expected["grid"];
    check.close("grid.angle", cells.grid.angle_rad, f(&g["angle_rad"]));
    check.close("grid.u0", cells.grid.u0, f(&g["u0"]));
    check.close("grid.v0", cells.grid.v0, f(&g["v0"]));
    check.close(
        "grid.resolution",
        cells.grid.resolution_m,
        f(&g["resolution_m"]),
    );
    let shape = (cells.grid.nx as u64, cells.grid.ny as u64);
    check.same(
        "grid.shape",
        shape,
        (g["nx"].as_u64().unwrap(), g["ny"].as_u64().unwrap()),
    );
    if !check.failures.is_empty() {
        return;
    }
    check.same(
        "cell visits",
        cells.cell_visits as u64,
        expected["cell_visits"].as_u64().unwrap(),
    );
    check.same(
        "inside",
        cells.inside.clone(),
        bools_rle(&expected["inside"]),
    );
    check.same(
        "terrain_known",
        cells.terrain_known.clone(),
        bools_rle(&expected["terrain_known"]),
    );
    check.same(
        "terrain_filled",
        cells.terrain_filled.clone(),
        bools_rle(&expected["terrain_filled"]),
    );
    check_sampled(check, "ground_m", &cells.ground_m, &expected["ground_m"]);
    check_sampled(check, "sigma_m", &cells.sigma_m, &expected["sigma_m"]);
    let counts = &expected["counts"];
    check_u16(check, "counts.upper", &cells.counts.upper, &counts["upper"]);
    check_u16(
        check,
        "counts.nominal",
        &cells.counts.nominal,
        &counts["nominal"],
    );
    check_u16(check, "counts.lower", &cells.counts.lower, &counts["lower"]);
    check_u16(
        check,
        "counts.any_upper",
        &cells.counts.any_upper,
        &counts["any_upper"],
    );
    match (&cells.gsd_cm, expected["gsd_cm"].is_null()) {
        (Some(gsd), false) => {
            check_sampled(check, "gsd.best", &gsd.best, &expected["gsd_cm"]["best"]);
            check_sampled(
                check,
                "gsd.nominal",
                &gsd.nominal,
                &expected["gsd_cm"]["nominal"],
            );
            check_sampled(check, "gsd.worst", &gsd.worst, &expected["gsd_cm"]["worst"]);
            let seen: Vec<bool> = gsd.nominal.iter().map(|v| !v.is_nan()).collect();
            check_bools(check, "gsd seen", &seen, &expected["gsd_seen"]);
        }
        (None, true) => {}
        (gsd, _) => check.fail(format_args!(
            "gsd: {} is not {}",
            gsd.is_some(),
            !expected["gsd_cm"].is_null()
        )),
    }
    let sights = expected["sights"].as_array().unwrap();
    check.same("sight count", cells.sights.len(), sights.len());
    for (a, w) in cells.sights.iter().zip(sights) {
        let what = format!("sight {}/{}", a.sortie, a.number);
        check.same(
            &format!("{what}.key"),
            (a.sortie as u64, u64::from(a.number), a.usable),
            (
                w["sortie"].as_u64().unwrap(),
                w["number"].as_u64().unwrap(),
                w["usable"].as_bool().unwrap(),
            ),
        );
        let want: Vec<u64> = w["window"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_u64().unwrap())
            .collect();
        check.same(
            &format!("{what}.window"),
            window_json(&a.window).to_vec(),
            want,
        );
        check_bools(check, &format!("{what}.seen"), &a.seen, &w["seen"]);
    }
}

fn band_codes(band: &CellBand) -> Vec<u8> {
    band.state
        .iter()
        .map(|s| match s {
            BandState::Unmeasured => 0,
            BandState::Measured => 1,
            BandState::ExcludedOnly => 2,
            BandState::PoseUnknownOnly => 3,
            BandState::NotApplicable => 4,
            BandState::EventsMissingOnly => 5,
        })
        .collect()
}

fn check_band(check: &mut Check, what: &str, band: &CellBand, expected: &Value) {
    check_u8(
        check,
        &format!("{what}.state"),
        &band_codes(band),
        &expected["state"],
    );
    check_u8(
        check,
        &format!("{what}.nominal"),
        &band.nominal,
        &expected["nominal"],
    );
    check_u8(
        check,
        &format!("{what}.lower"),
        &band.lower,
        &expected["lower"],
    );
    check_u8(
        check,
        &format!("{what}.upper"),
        &band.upper,
        &expected["upper"],
    );
}

fn check_measured(check: &mut Check, what: &str, actual: Option<Measured>, expected: &Value) {
    match (actual, expected.as_array()) {
        (Some(m), Some(e)) => {
            check.close(&format!("{what}.value"), m.value, f(&e[0]));
            check.close(&format!("{what}.margin"), m.margin, f(&e[1]));
        }
        (None, None) => {}
        (m, _) => check.fail(format_args!("{what}: {m:?} is not {expected}")),
    }
}

fn check_overlap(check: &mut Check, actual: &CaptureOverlap, expected: &Value) {
    check_band(check, "forward", &actual.forward, &expected["forward"]);
    match (&actual.side, expected["side"].is_null()) {
        (Some(side), false) => check_band(check, "side", side, &expected["side"]),
        (None, true) => {}
        (side, _) => check.fail(format_args!(
            "side: {} is not {}",
            side.is_some(),
            !expected["side"].is_null()
        )),
    }
    let pairs = expected["pairs"].as_array().unwrap();
    check.same("pair count", actual.pairs.len(), pairs.len());
    for (a, w) in actual.pairs.iter().zip(pairs) {
        let kind = match a.kind {
            PairKind::Usable => "usable",
            PairKind::Excluded => "excluded",
            PairKind::PoseUnknown => "pose_unknown",
            PairKind::EventsMissing => "events_missing",
        };
        let what = format!("pair {}/{}-{}", a.sortie, a.first, a.second);
        check.same(
            &format!("{what}.key"),
            (
                a.sortie as u64,
                a.line as u64,
                u64::from(a.first),
                u64::from(a.second),
                kind,
            ),
            (
                w["sortie"].as_u64().unwrap(),
                w["line"].as_u64().unwrap(),
                w["first"].as_u64().unwrap(),
                w["second"].as_u64().unwrap(),
                w["kind"].as_str().unwrap(),
            ),
        );
        check_measured(
            check,
            &format!("{what}.pct"),
            a.overlap_pct,
            &w["overlap_pct"],
        );
    }
}

fn check_line_measures(check: &mut Check, actual: &BTreeMap<usize, LineMeasure>, expected: &Value) {
    let expected = expected.as_array().unwrap();
    check.same("line measure count", actual.len(), expected.len());
    for (a, w) in actual.values().zip(expected) {
        check.same(
            "line measure.line",
            a.line as u64,
            w["line"].as_u64().unwrap(),
        );
        check_measured(
            check,
            &format!("line {} forward", a.line),
            a.forward_pct,
            &w["forward_pct"],
        );
        check_measured(
            check,
            &format!("line {} gsd", a.line),
            a.gsd_cm,
            &w["gsd_cm"],
        );
    }
}

/// The old analysis's order: judge, place on the ground, read and rule the line photos, flag, RTK,
/// project the usable photos, measure the overlaps.
fn check_scene(case: &Value, check: &mut Check) {
    let expected = &case["expected"];
    let frame = LocalMetricFrame {
        lat: f(&case["origin"]["lat"]),
        lon: f(&case["origin"]["lon"]),
    };
    let lines = plan(&case["plan"]);
    let ground = surface(case);
    let materials = materials(case);
    let pointings: Vec<CameraPointing> = case["pointings"]
        .as_array()
        .unwrap()
        .iter()
        .map(pointing)
        .collect();
    let unit_of_sortie: Vec<usize> = case["unit_of_sortie"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u.as_u64().unwrap() as usize)
        .collect();
    let sigmas: Vec<f64> = case["sigmas_deg"]
        .as_array()
        .unwrap()
        .iter()
        .map(f)
        .collect();
    let pose_measured: Vec<bool> = case["pose_measured"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_bool().unwrap())
        .collect();
    let cameras: Vec<CaptureCamera> = unit_of_sortie
        .iter()
        .map(|&u| lines.units[u].camera)
        .collect();
    let attempted: Vec<AttemptedSpan> = case["attempted"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| AttemptedSpan {
            line: a[0].as_u64().unwrap() as usize,
            until_m: f(&a[1]),
        })
        .collect();
    let area = region(&case["area"]);
    let yaw_unknown = case["yaw_unknown"].as_bool().unwrap();
    let exclude_held = case["exclude_held"].as_bool().unwrap();
    let georeferencing =
        Georeferencing::from_word(case["georeferencing"].as_str().unwrap()).unwrap();
    let event_seqs: HashMap<(usize, u32), i64> = case["event_seqs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                (
                    e[0].as_u64().unwrap() as usize,
                    e[1].as_u64().unwrap() as u32,
                ),
                e[2].as_i64().unwrap(),
            )
        })
        .collect();

    let mut group: Vec<Vec<JudgedPhoto>> = materials
        .iter()
        .enumerate()
        .map(|(i, m)| {
            judge_photos(
                m.shutters(),
                Some(&cameras[i]),
                pointings[i],
                &frame,
                &m.path,
            )
        })
        .collect();
    let placed = ground
        .as_ref()
        .and_then(|g| place_on_ground(&materials, &cameras, &pointings, &frame, g, &sigmas));
    check.same("placed", placed.is_some(), !expected["placed"].is_null());
    if let Some(placed) = &placed {
        for (k, (arm, want)) in placed
            .arms
            .iter()
            .zip(expected["arms"].as_array().unwrap())
            .enumerate()
        {
            check_arm(check, &format!("arm[{k}]"), Some(arm), want);
        }
        let want = expected["placed"].as_array().unwrap();
        check.same("placed count", placed.photos.len(), want.len());
        for (p, w) in placed.photos.iter().zip(want) {
            let what = format!("placed {}/{}", p.sortie, p.number);
            check.same(
                &format!("{what}.key"),
                (p.sortie as u64, u64::from(p.number)),
                (w["sortie"].as_u64().unwrap(), w["number"].as_u64().unwrap()),
            );
            check.xy(
                &format!("{what}.xy"),
                [p.x, p.y],
                &Value::from(vec![w["x"].clone(), w["y"].clone()]),
            );
            check.close(
                &format!("{what}.camera_amsl"),
                p.camera_amsl_m,
                f(&w["camera_amsl_m"]),
            );
            check.close(&format!("{what}.h_acc"), p.h_acc_m, f(&w["h_acc_m"]));
        }
    }
    let grounds = placed
        .as_ref()
        .map(|p| footprint_grounds(p, &cameras, &frame));
    if let (Some(grounds), Some(want)) = (&grounds, expected["grounds"].as_array()) {
        check.same("ground count", grounds.len(), want.len());
        for ((key, g), w) in grounds.iter().zip(want) {
            let what = format!("ground {}/{}", key.0, key.1);
            check.same(
                &format!("{what}.key"),
                (key.0 as u64, u64::from(key.1)),
                (w["sortie"].as_u64().unwrap(), w["number"].as_u64().unwrap()),
            );
            check.close(&format!("{what}.mean"), g.mean_m, f(&w["mean_m"]));
            check.close(&format!("{what}.sigma_h"), g.sigma_h_m, f(&w["sigma_h_m"]));
            check.same(
                &format!("{what}.known"),
                g.known,
                w["known"].as_bool().unwrap(),
            );
        }
    }
    let oblique = lines.oblique().unwrap();
    check.same("oblique", oblique, expected["oblique"].as_bool().unwrap());
    let mut readings = Vec::new();
    let mut rulings = PhotoRulings::default();
    if !oblique {
        let sorties: Vec<SortieReading> = materials
            .iter()
            .enumerate()
            .map(|(i, m)| SortieReading {
                material: m,
                photos: &group[i],
                pointing: pointings[i],
                unit: unit_of_sortie[i],
                sigma_deg: sigmas[i],
                pose_measured: pose_measured[i],
            })
            .collect();
        readings = read_photos(&sorties, &lines, &frame, grounds.as_ref(), yaw_unknown);
        let limits: Vec<_> = unit_of_sortie
            .iter()
            .map(|&u| photo_limits(&lines.units[u].camera, lines.units[u].altitude_m))
            .collect();
        for (k, (limit, want)) in limits
            .iter()
            .zip(expected["limits"].as_array().unwrap())
            .enumerate()
        {
            for metric in PhotoMetric::ALL {
                check.close(
                    &format!("limit[{k}].{}", metric_word(metric)),
                    *limit.get(metric),
                    f(&want[metric_word(metric)]),
                );
            }
        }
        rulings = rule_photos(&readings, &limits, exclude_held);
        group = flag_photos(&group, &rulings);
    }
    check_readings(check, &readings, &expected["readings"]);
    check_rulings(check, &rulings, &expected["rulings"]);
    let blocked = rtk_block(georeferencing, &group, Some(&area));
    let block_word = blocked.map(|b| match b {
        ops_records::judgment::photo_usability::RtkBlock::NoRtkFix => "no_rtk_fix",
        ops_records::judgment::photo_usability::RtkBlock::RtkPartialFix => "rtk_partial_fix",
    });
    check.same("rtk_block", block_word, expected["rtk_block"].as_str());
    if georeferencing == Georeferencing::RtkNoGcp && blocked.is_none() {
        group = exclude_rtk_unfixed(&group);
    }
    check_photos(check, &group, &expected["photos"]);
    let chains = shutter_chains(&materials, &group);
    let want_chains: Vec<Vec<u64>> = expected["chains"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            c.as_array()
                .unwrap()
                .iter()
                .map(|n| n.as_u64().unwrap())
                .collect()
        })
        .collect();
    let got_chains: Vec<Vec<u64>> = chains
        .iter()
        .map(|c| c.iter().map(|p| u64::from(p.number)).collect())
        .collect();
    check.same("chains", got_chains, want_chains);

    let on_ground = placed
        .as_ref()
        .zip(ground.as_ref())
        .map(|(placed, ground)| {
            let usable: Vec<Vec<u32>> = group
                .iter()
                .map(|photos| {
                    photos
                        .iter()
                        .filter(|p| p.usable())
                        .map(|p| p.number)
                        .collect()
                })
                .collect();
            judge_on_ground(
                placed,
                &usable,
                &cameras,
                &frame,
                &area,
                ground,
                yaw_unknown,
            )
        });
    check.same(
        "on ground",
        on_ground.is_some(),
        !expected["cells"].is_null(),
    );
    let Some(on_ground) = on_ground else {
        return;
    };
    check_cells(check, &on_ground.cells, &expected["cells"]);
    check_terrain(check, &on_ground.terrain, &expected["terrain"]);
    if !oblique {
        let overlap = (!yaw_unknown).then(|| {
            measure_overlap(
                &on_ground.cells,
                &readings,
                &chains,
                &lines,
                &attempted,
                &event_seqs,
            )
        });
        check.same("overlap", overlap.is_some(), !expected["overlap"].is_null());
        if let Some(overlap) = &overlap {
            check_overlap(check, overlap, &expected["overlap"]);
        }
        let excluded: BTreeSet<(usize, u32)> = group
            .iter()
            .enumerate()
            .flat_map(|(s, photos)| {
                photos
                    .iter()
                    .filter(|p| p.excluded)
                    .map(move |p| (s, p.number))
            })
            .collect();
        let pairs = overlap.map(|o| o.pairs).unwrap_or_default();
        let measures = line_measures(&readings, &pairs, &excluded, &lines);
        check_line_measures(check, &measures, &expected["line_measures"]);
    }
    let altitudes: Vec<f64> = lines.units.iter().map(|u| u.altitude_m).collect();
    let mut sorted = altitudes.clone();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    let plan_agl = if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    };
    check.close_opt(
        "relief",
        site_relief_ratio(&on_ground.cells, plan_agl),
        &expected["relief"],
    );
    let widened: Vec<[Xy; 4]> = group
        .iter()
        .enumerate()
        .flat_map(|(s, photos)| {
            let unit = &lines.units[unit_of_sortie[s]];
            photos
                .iter()
                .filter(|p| p.issue.is_some_and(|i| i.word() == "pose_unknown"))
                .filter_map(|p| p.nadir)
                .map(|n| {
                    widened_nadir_footprint(n, &unit.camera, unit.altitude_m, POSE_SIGMA_LOOSE_DEG)
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let want = expected["widened"].as_array().unwrap();
    check.same("widened count", widened.len(), want.len());
    for (k, (quad, w)) in widened.iter().zip(want).enumerate() {
        for (i, corner) in quad.iter().enumerate() {
            check.xy(&format!("widened[{k}][{i}]"), *corner, &w[i]);
        }
    }
}

/// Runs one case; `None` for a case of another kind.
fn run(case: &Value) -> Option<(&str, Vec<String>)> {
    let kind = case["kind"].as_str().unwrap();
    let mut check = Check {
        case: case["name"].as_str().unwrap().to_owned(),
        failures: Vec::new(),
    };
    match kind {
        "surface" => check_surface(case, &mut check),
        "scene" => check_scene(case, &mut check),
        _ => return None,
    }
    Some((kind, check.failures.into_iter().take(5).collect()))
}

#[test]
fn ground_photos_match_python() {
    let fixture = fixture();
    let cases = fixture["cases"].as_array().unwrap();
    // Projecting every photo on its grid is the bulk of the work; four threads share the cases.
    let results: Vec<(&str, Vec<String>)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..4)
            .map(|w| {
                scope.spawn(move || {
                    cases
                        .iter()
                        .skip(w)
                        .step_by(4)
                        .filter_map(run)
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect()
    });
    let mut seen = BTreeMap::<&str, usize>::new();
    let mut failures = Vec::new();
    for (kind, found) in results {
        *seen.entry(kind).or_default() += 1;
        failures.extend(found);
    }
    assert!(
        seen.get("surface").copied().unwrap_or(0) >= 40,
        "too few surface cases: {seen:?}"
    );
    assert!(
        seen.get("scene").copied().unwrap_or(0) >= 60,
        "too few scene cases: {seen:?}"
    );
    assert!(
        failures.is_empty(),
        "{} differences:\n{}",
        failures.len(),
        failures
            .iter()
            .take(80)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
