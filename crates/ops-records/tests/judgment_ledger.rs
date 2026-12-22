//! The capture judgment's closed words, threshold table, cell layers and verdict ledger against the
//! old Python engine's own outputs (spec REC-13, REC-14). The fixture comes from
//! `parity/fixtures/dump/judgment_ledger.py`.

use std::collections::HashMap;

use ops_records::judgment::cell_layers::{
    BandState, CellBand, CellGsd, Measured, ObservationCounts, WindowValue, flagged_layer,
    gsd_layer, line_layer, observation_layer, overlap_layer, painted_layer, photo_layer,
};
use ops_records::judgment::geometry::{PrincipalAxisGrid, Window};
use ops_records::judgment::ledger::{ClosedLedger, Layer, NotRun, VerdictLedger};
use ops_records::judgment::thresholds::{
    self, Line, MetricRule, RULES, ReshootLine, SCALE_GRADES, THRESHOLD_SET_DIGEST, rule_of,
    scale_grade,
};
use ops_records::judgment::vocabulary::*;
use serde_json::{Value, json};

const RELATIVE: f64 = 1e-6;

fn fixture() -> Value {
    let path = format!(
        "{}/../../parity/fixtures/records/judgment_ledger.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn cases(fixture: &Value, kind: &str) -> Vec<Value> {
    fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["kind"] == kind)
        .cloned()
        .collect()
}

/// The old engine's reason codes, by code.
fn reason_codes(fixture: &Value) -> Vec<CellReason> {
    cases(fixture, "vocabulary")[0]["REASONS"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| CellReason::from_word(w.as_str().unwrap()).unwrap())
        .collect()
}

fn word<T>(value: &Value, parse: fn(&str) -> Option<T>) -> T {
    let text = value.as_str().unwrap();
    parse(text).unwrap_or_else(|| panic!("unknown word {text}"))
}

/// Expands `[value, count]` runs.
fn runs<T: Clone>(value: &Value, item: impl Fn(&Value) -> T) -> Vec<T> {
    let mut out = Vec::new();
    for run in value.as_array().unwrap() {
        let item = item(&run[0]);
        out.extend(std::iter::repeat_n(item, run[1].as_u64().unwrap() as usize));
    }
    out
}

fn bools(value: &Value) -> Vec<bool> {
    runs(value, |v| v.as_bool().unwrap())
}

fn ints(value: &Value) -> Vec<u64> {
    runs(value, |v| v.as_u64().unwrap())
}

fn floats(value: &Value) -> Vec<f32> {
    runs(value, |v| v.as_f64().map_or(f32::NAN, |v| v as f32))
}

/// 255 is a rank that did not run, or a ledger cell outside the extent.
fn ranks(value: &Value) -> Vec<Option<Verdict>> {
    runs(value, |v| match v.as_u64().unwrap() {
        255 => None,
        rank => Some(Verdict::ALL[rank as usize]),
    })
}

fn grid(value: &Value) -> PrincipalAxisGrid {
    PrincipalAxisGrid {
        angle_rad: value["angle_rad"].as_f64().unwrap(),
        u0: value["u0"].as_f64().unwrap(),
        v0: value["v0"].as_f64().unwrap(),
        resolution_m: value["resolution_m"].as_f64().unwrap(),
        nx: value["nx"].as_u64().unwrap() as usize,
        ny: value["ny"].as_u64().unwrap() as usize,
    }
}

fn window(value: &Value) -> Window {
    let at = |i: usize| value[i].as_u64().unwrap() as usize;
    Window {
        rows: at(0)..at(1),
        cols: at(2)..at(3),
    }
}

fn line_json(line: Option<Line>) -> Value {
    line.map_or(
        Value::Null,
        |l| json!({"value": l.value, "basis": l.basis.word(), "source": l.source.word()}),
    )
}

fn reshoot_json(line: Option<ReshootLine>) -> Value {
    line.map_or(
        Value::Null,
        |l| json!({"value": l.value, "basis": l.basis.word(), "source": l.source.word()}),
    )
}

fn rule_json(rule: Option<MetricRule>) -> Value {
    rule.map_or(Value::Null, |r| {
        json!({
            "metric": r.metric.word(),
            "unit": r.unit.word(),
            "comparison": r.comparison.word(),
            "pass_line": line_json(r.pass_line),
            "reshoot_line": reshoot_json(r.reshoot_line),
            "exclude_line": line_json(r.exclude_line),
            "rugged_pass_value": r.rugged_pass_value,
        })
    })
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

    #[expect(
        clippy::needless_pass_by_value,
        reason = "callers build both sides inline"
    )]
    fn same<T: PartialEq + std::fmt::Debug>(&mut self, what: &str, actual: T, expected: T) {
        if actual != expected {
            self.failures.push(format!(
                "{} {what}: {actual:?} is not {expected:?}",
                self.case
            ));
        }
    }

    fn values(&mut self, what: &str, actual: &[f32], expected: &[f32]) {
        let differs = actual.len() != expected.len()
            || actual.iter().zip(expected).any(|(a, e)| {
                a.is_nan() != e.is_nan()
                    || (!a.is_nan()
                        && f64::from((a - e).abs()) > RELATIVE * f64::from(e.abs().max(1.0)))
            });
        if differs {
            self.failures.push(format!(
                "{} {what}: {actual:?} is not {expected:?}",
                self.case
            ));
        }
    }

    fn layer(&mut self, what: &str, actual: &Layer, expected: &Value, codes: &[CellReason]) {
        self.same(
            &format!("{what}.metric"),
            actual.metric.word(),
            expected["metric"].as_str().unwrap(),
        );
        self.same(
            &format!("{what}.rank"),
            actual.rank.clone(),
            ranks(&expected["rank"]),
        );
        let reasons: Vec<CellReason> = ints(&expected["reason"])
            .into_iter()
            .map(|code| codes[code as usize])
            .collect();
        self.same(&format!("{what}.reason"), actual.reason.clone(), reasons);
        self.values(
            &format!("{what}.value"),
            &actual.value,
            &floats(&expected["value"]),
        );
        self.same(
            &format!("{what}.rule"),
            rule_json(actual.rule),
            expected["rule"].clone(),
        );
        self.same(
            &format!("{what}.marks_ran"),
            actual.marks_ran,
            expected["marks_ran"].as_bool().unwrap(),
        );
    }

    fn finish(results: Vec<Check>) {
        let failures: Vec<String> = results.into_iter().flat_map(|c| c.failures).collect();
        assert!(
            failures.is_empty(),
            "{} mismatches:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }
}

fn words_of<T: Copy>(all: &[T], word: fn(T) -> &'static str) -> Vec<&'static str> {
    all.iter().map(|&w| word(w)).collect()
}

macro_rules! closed_words {
    ($($name:ident),+ $(,)?) => {
        vec![$((stringify!($name), words_of($name::ALL, $name::word))),+]
    };
}

#[test]
fn vocabulary_matches_python() {
    let fixture = fixture();
    let case = &cases(&fixture, "vocabulary")[0];
    let mut check = Check::new(case);
    let rust = closed_words!(
        Verdict,
        JudgedGrade,
        HeadVerdict,
        Basis,
        ReshootBasis,
        Metric,
        Unit,
        Comparison,
        MeasuredReason,
        WarnReason,
        UnjudgedReason,
        ReshootCause,
        Capability,
        CapabilityState,
        CapabilityReason,
        CapabilityUnit,
        Requirement,
        Action,
        SourceId,
        CheckName,
        CheckState,
        CheckReason,
        ExposureConfirmation,
        ExposureSource,
        GnssFixType,
        LaterItem,
        Relevance,
        LaterWhy,
        Profile,
        TargetGsdSource,
        Site,
        Georeferencing,
        SurfaceKind,
        TimeBasis,
        FlightTimeReason,
        BatteryReason,
        ReinspectionPlanReason,
        CameraSource,
        CameraPointing,
        PhotoIssueReason,
        VideoIssueKind,
        VideoTimeBasis,
    );
    let expected = case["words"].as_object().unwrap();
    check.same("aliases", rust.len(), expected.len());
    for (name, words) in &rust {
        check.same(name, json!(words), expected[*name].clone());
    }

    let tables = &case["tables"];
    check.same(
        "VERDICT_ORDER",
        json!(words_of(Verdict::ALL, Verdict::word)),
        tables["VERDICT_ORDER"].clone(),
    );
    check.same(
        "BASIS_STRENGTH",
        json!(words_of(Basis::ALL, Basis::word)),
        tables["BASIS_STRENGTH"].clone(),
    );
    check.same(
        "CAPABILITY_ORDER",
        json!(words_of(Capability::ALL, Capability::word)),
        tables["CAPABILITY_ORDER"].clone(),
    );
    check.same(
        "CHECK_ORDER",
        json!(words_of(CheckName::ALL, CheckName::word)),
        tables["CHECK_ORDER"].clone(),
    );
    check.same(
        "LATER_ORDER",
        json!(words_of(LaterItem::ALL, LaterItem::word)),
        tables["LATER_ORDER"].clone(),
    );
    let source_basis: serde_json::Map<String, Value> = SourceId::ALL
        .iter()
        .map(|s| (s.word().to_owned(), json!(s.basis().word())))
        .collect();
    check.same(
        "SOURCE_BASIS",
        Value::Object(source_basis),
        tables["SOURCE_BASIS"].clone(),
    );
    let metric_unit: serde_json::Map<String, Value> = Metric::ALL
        .iter()
        .filter_map(|m| Some((m.word().to_owned(), json!(m.unit()?.word()))))
        .collect();
    check.same(
        "METRIC_UNIT",
        Value::Object(metric_unit),
        tables["METRIC_UNIT"].clone(),
    );
    let measured: serde_json::Map<String, Value> = Verdict::ALL
        .iter()
        .filter_map(|v| Some((v.word().to_owned(), json!(v.measured_action()?.word()))))
        .collect();
    check.same(
        "ACTION_OF_MEASURED",
        Value::Object(measured),
        tables["ACTION_OF_MEASURED"].clone(),
    );
    let unjudged: serde_json::Map<String, Value> = UnjudgedReason::ALL
        .iter()
        .map(|r| (r.word().to_owned(), json!(r.action().word())))
        .collect();
    check.same(
        "ACTION_OF_UNJUDGED",
        Value::Object(unjudged),
        tables["ACTION_OF_UNJUDGED"].clone(),
    );

    let mut reasons: Vec<&str> = Vec::new();
    for reason in case["REASONS"].as_array().unwrap() {
        let reason = reason.as_str().unwrap();
        if !reasons.contains(&reason) {
            reasons.push(reason);
        }
    }
    check.same(
        "REASONS",
        words_of(CellReason::ALL, CellReason::word),
        reasons,
    );
    Check::finish(vec![check]);
}

#[test]
fn thresholds_match_python() {
    let fixture = fixture();
    let case = &cases(&fixture, "thresholds")[0];
    let mut check = Check::new(case);
    let rules: Vec<Value> = RULES.iter().map(|r| rule_json(Some(*r))).collect();
    check.same("rules", Value::Array(rules), case["rules"].clone());
    for rule in &RULES {
        if let Some(line) = rule.pass_line.or(rule.exclude_line) {
            check.same(
                "pass basis is the source's",
                line.basis,
                line.source.basis(),
            );
        }
    }
    let grades: Vec<Value> = SCALE_GRADES.iter().map(|(g, l)| json!([g, l])).collect();
    check.same(
        "scale_grades",
        Value::Array(grades),
        case["scale_grades"].clone(),
    );
    let required: serde_json::Map<String, Value> = Profile::ALL
        .iter()
        .map(|p| {
            (
                p.word().to_owned(),
                json!(words_of(p.required(), Metric::word)),
            )
        })
        .collect();
    check.same(
        "profile_required",
        Value::Object(required),
        case["profile_required"].clone(),
    );
    let constants = json!({
        "UNKNOWN_RELIEF_RATIO": thresholds::UNKNOWN_RELIEF_RATIO,
        "RUGGED_RELIEF_RATIO": thresholds::RUGGED_RELIEF_RATIO,
        "SMALL_PATCH_M2": thresholds::SMALL_PATCH_M2,
        "JOIN_M": thresholds::JOIN_M,
        "LARGE_PHOTO_SCALE": thresholds::LARGE_PHOTO_SCALE,
        "LARGE_SCALE_ALTITUDE_LIMIT_PCT": thresholds::LARGE_SCALE_ALTITUDE_LIMIT_PCT,
        "SYSTEMATIC_EXCLUDED_SHARE": thresholds::SYSTEMATIC_EXCLUDED_SHARE,
        "SYSTEMATIC_SAME_SIGN_SHARE": thresholds::SYSTEMATIC_SAME_SIGN_SHARE,
        "LINE_SYSTEMATIC_MIN_PHOTOS": thresholds::LINE_SYSTEMATIC_MIN_PHOTOS as f64,
        "RTK_UNFIXED_MAX_SHARE": thresholds::RTK_UNFIXED_MAX_SHARE,
        "SHARPNESS_NEIGHBOURS": thresholds::SHARPNESS_NEIGHBOURS as f64,
        "SHARPNESS_MIN_NEIGHBOURS": thresholds::SHARPNESS_MIN_NEIGHBOURS as f64,
        "RECONSTRUCTION_MIN_REGISTERED_SHARE": thresholds::RECONSTRUCTION_MIN_REGISTERED_SHARE,
        "RECONSTRUCTION_MAX_RMS_ALL_M": thresholds::RECONSTRUCTION_MAX_RMS_ALL_M,
        "RECONSTRUCTION_MIN_ANCHORED": thresholds::RECONSTRUCTION_MIN_ANCHORED as f64,
        "RECONSTRUCTION_MIN_ANCHORED_SHARE": thresholds::RECONSTRUCTION_MIN_ANCHORED_SHARE,
        "RECONSTRUCTION_MIN_SUBMITTED_SHARE": thresholds::RECONSTRUCTION_MIN_SUBMITTED_SHARE,
        "POINT_DENSITY_WINDOW_M": thresholds::POINT_DENSITY_WINDOW_M,
        "POINT_DENSITY_MIN_INSIDE_SHARE": thresholds::POINT_DENSITY_MIN_INSIDE_SHARE,
    });
    check.same("constants", constants, case["constants"].clone());
    check.same(
        "digest",
        THRESHOLD_SET_DIGEST,
        case["digest"].as_str().unwrap(),
    );
    for sample in case["scale_grade"].as_array().unwrap() {
        let target = sample["target_gsd_cm"].as_f64().unwrap();
        let grade = scale_grade(target).map(|(g, l)| json!([g, l]));
        check.same(
            &format!("scale_grade({target})"),
            grade.unwrap_or(Value::Null),
            sample["grade"].clone(),
        );
    }
    for sample in case["site_rule"].as_array().unwrap() {
        let metric = word(&sample["metric"], Metric::from_word);
        let rugged = sample["rugged"].as_bool().unwrap();
        let rule = rule_of(metric).map(|r| r.on_site(rugged));
        check.same(
            &format!("site_rule({metric:?}, {rugged})"),
            rule_json(rule),
            sample["rule"].clone(),
        );
    }
    Check::finish(vec![check]);
}

fn window_values<T>(pieces: &Value, value: impl Fn(&Value) -> T) -> Vec<WindowValue<T>> {
    pieces
        .as_array()
        .unwrap()
        .iter()
        .map(|p| WindowValue {
            window: window(&p["window"]),
            cells: bools(&p["cells"]),
            value: value(p),
        })
        .collect()
}

fn band_state(value: &Value) -> BandState {
    match value.as_u64().unwrap() {
        0 => BandState::Unmeasured,
        1 => BandState::Measured,
        2 => BandState::ExcludedOnly,
        3 => BandState::PoseUnknownOnly,
        4 => BandState::NotApplicable,
        5 => BandState::EventsMissingOnly,
        other => panic!("band state {other}"),
    }
}

#[test]
fn cell_layers_match_python() {
    let fixture = fixture();
    let codes = reason_codes(&fixture);
    let mut results = Vec::new();
    for case in cases(&fixture, "layer") {
        let mut check = Check::new(&case);
        let (nx, ny) = (
            case["nx"].as_u64().unwrap() as usize,
            case["ny"].as_u64().unwrap() as usize,
        );
        let grid = PrincipalAxisGrid {
            angle_rad: 0.0,
            u0: 0.0,
            v0: 0.0,
            resolution_m: 1.0,
            nx,
            ny,
        };
        let inside = bools(&case["inside"]);
        let input = &case["input"];
        let size = |p: &Value| p["size"].as_f64().unwrap();
        let layer = match case["judge"].as_str().unwrap() {
            "observation" => {
                let counts = |key: &str| -> Vec<u16> {
                    ints(&input[key]).into_iter().map(|c| c as u16).collect()
                };
                let (upper, nominal, lower, any_upper) = (
                    counts("upper"),
                    counts("nominal"),
                    counts("lower"),
                    counts("any_upper"),
                );
                Some(observation_layer(
                    ObservationCounts {
                        upper: &upper,
                        nominal: &nominal,
                        lower: &lower,
                        any_upper: &any_upper,
                    },
                    &inside,
                    &bools(&input["pose_unknown"]),
                ))
            }
            "overlap" => {
                let percents = |key: &str| -> Vec<u8> {
                    ints(&input[key]).into_iter().map(|c| c as u8).collect()
                };
                let band = CellBand {
                    state: runs(&input["state"], band_state),
                    nominal: percents("nominal"),
                    lower: percents("lower"),
                    upper: percents("upper"),
                };
                Some(overlap_layer(
                    word(&input["metric"], Metric::from_word),
                    &band,
                    input["rugged"].as_bool().unwrap(),
                    &inside,
                ))
            }
            "line" => {
                let strips = window_values(&input["strips"], |p| Measured {
                    value: p["value"].as_f64().unwrap(),
                    margin: p["margin"].as_f64().unwrap(),
                });
                Some(line_layer(
                    word(&input["metric"], Metric::from_word),
                    &strips,
                    &grid,
                    &inside,
                ))
            }
            "photo" => Some(photo_layer(
                word(&input["metric"], Metric::from_word),
                input["limit"].as_f64().unwrap(),
                &window_values(&input["photos"], size),
                &window_values(&input["lines"], size),
                &grid,
                &inside,
            )),
            "flagged" => Some(flagged_layer(
                word(&input["metric"], Metric::from_word),
                &window_values(&input["pieces"], size),
                &grid,
                &inside,
                input["add"].as_bool().unwrap(),
            )),
            "gsd" => {
                let gsd = (!input["gsd_cm"].is_null()).then(|| CellGsd {
                    best: floats(&input["gsd_cm"]["best"]),
                    nominal: floats(&input["gsd_cm"]["nominal"]),
                    worst: floats(&input["gsd_cm"]["worst"]),
                });
                let only = (!input["where"].is_null()).then(|| bools(&input["where"]));
                gsd_layer(
                    gsd.as_ref(),
                    &inside,
                    input["limit_cm"].as_f64().unwrap(),
                    only.as_deref(),
                )
            }
            "painted" => Some(painted_layer(
                &bools(&input["cells"]),
                word(&input["metric"], Metric::from_word),
                word(&input["reason"], CellReason::from_word),
            )),
            other => panic!("judge {other}"),
        };
        match (&layer, case["layer"].is_null()) {
            (Some(layer), false) => check.layer("layer", layer, &case["layer"], &codes),
            (None, true) => {}
            _ => check.same("layer present", layer.is_some(), !case["layer"].is_null()),
        }
        results.push(check);
    }
    assert!(results.len() >= 200, "{} layer cases", results.len());
    Check::finish(results);
}

fn layer_of(value: &Value, codes: &[CellReason]) -> Layer {
    let metric = word(&value["metric"], Metric::from_word);
    Layer {
        metric,
        rank: ranks(&value["rank"]),
        reason: ints(&value["reason"])
            .into_iter()
            .map(|code| codes[code as usize])
            .collect(),
        value: floats(&value["value"]),
        rule: (!value["rule"].is_null()).then(|| rule_of(metric).unwrap()),
        marks_ran: value["marks_ran"].as_bool().unwrap(),
    }
}

fn build(build: &Value, codes: &[CellReason]) -> ClosedLedger {
    let mut ledger = VerdictLedger::new(grid(&build["grid"]), bools(&build["inside"]));
    for op in build["ops"].as_array().unwrap() {
        match op["op"].as_str().unwrap() {
            "raise" => ledger.raise_layer(layer_of(&op["layer"], codes)),
            "mark_ran" => {
                ledger.mark_ran(word(&op["metric"], Metric::from_word), &bools(&op["cells"]));
            }
            other => panic!("op {other}"),
        }
    }
    let required: Vec<Metric> = build["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| word(m, Metric::from_word))
        .collect();
    let why: HashMap<Metric, NotRun> = build["why_not_run"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(metric, why)| {
            (
                Metric::from_word(metric).unwrap(),
                NotRun {
                    reason: word(&why["reason"], UnjudgedReason::from_word),
                    needs: (!why["needs"].is_null())
                        .then(|| word(&why["needs"], Capability::from_word)),
                },
            )
        })
        .collect();
    ledger.close(&required, &why)
}

#[test]
fn ledger_matches_python() {
    let fixture = fixture();
    let codes = reason_codes(&fixture);
    let mut results = Vec::new();
    let (mut kept_worse, mut regridded, mut small, mut areas) = (0, 0, 0, 0);
    for case in cases(&fixture, "ledger") {
        let mut check = Check::new(&case);
        let mut ledger = build(&case["build"], &codes);
        if !case["earlier"].is_null() {
            let earlier = build(&case["earlier"]["build"], &codes);
            kept_worse += 1;
            regridded += usize::from(earlier.grid() != ledger.grid());
            ledger.keep_worse(
                &earlier,
                word(&case["earlier"]["cause"], UnjudgedReason::from_word),
            );
        }

        let closed = &case["closed"];
        check.same("rank", ledger.rank().to_vec(), ranks(&closed["rank"]));
        check.same(
            "judged_rank",
            ledger.judged_rank().to_vec(),
            ranks(&closed["judged_rank"]),
        );
        let ran: Vec<u32> = ints(&closed["ran"]).into_iter().map(|r| r as u32).collect();
        check.same("ran", ledger.ran().to_vec(), ran);
        check.same(
            "layer_judged",
            ledger.layer_judged(),
            bools(&closed["layer_judged"]),
        );
        let expected_layers = closed["layers"].as_array().unwrap();
        check.same("layers", ledger.layers().len(), expected_layers.len());
        for (i, (layer, expected)) in ledger.layers().iter().zip(expected_layers).enumerate() {
            check.layer(&format!("layers[{i}]"), layer, expected, &codes);
        }
        let not_run: Vec<Value> = ledger
            .not_run()
            .iter()
            .map(|m| {
                json!({
                    "metric": m.metric.word(),
                    "cells": m.cells,
                    "reason": m.why.reason.word(),
                    "needs": m.why.needs.map(Capability::word),
                })
            })
            .collect();
        let expected_not_run: Vec<Value> = closed["not_run"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                json!({
                    "metric": m["metric"],
                    "cells": bools(&m["cells"]),
                    "reason": m["reason"],
                    "needs": m["needs"],
                })
            })
            .collect();
        check.same("not_run", not_run, expected_not_run);
        check.same(
            "ran_anywhere",
            json!(words_of(&ledger.ran_anywhere(Metric::ALL), Metric::word)),
            closed["ran_anywhere"].clone(),
        );

        let (zoned, found) = ledger.areas();
        let expected_areas = case["areas"].as_array().unwrap();
        check.same("areas", found.len(), expected_areas.len());
        for (i, (area, expected)) in found.iter().zip(expected_areas).enumerate() {
            check.same(
                &format!("areas[{i}].verdict"),
                area.verdict.word(),
                expected["verdict"].as_str().unwrap(),
            );
            check.same(
                &format!("areas[{i}].window"),
                area.window.clone(),
                window(&expected["window"]),
            );
            check.same(
                &format!("areas[{i}].cells"),
                area.cells.clone(),
                bools(&expected["cells"]),
            );
            check.same(
                &format!("areas[{i}].small_patch"),
                area.small_patch,
                expected["small_patch"].as_bool().unwrap(),
            );
            small += usize::from(area.small_patch);
        }
        areas += found.len();
        let after = &case["zoned"];
        check.same(
            "zoned.rank",
            zoned.ledger().rank().to_vec(),
            ranks(&after["rank"]),
        );
        check.same(
            "zoned.judged_rank",
            zoned.ledger().judged_rank().to_vec(),
            ranks(&after["judged_rank"]),
        );
        check.same(
            "small_patches",
            zoned.small_patches().to_vec(),
            bools(&after["small_patches"]),
        );
        check.same(
            "passed_or_warned",
            zoned.passed_or_warned(),
            bools(&after["passed_or_warned"]),
        );
        for verdict in Verdict::ALL {
            check.same(
                &format!("area_m2({})", verdict.word()),
                zoned.area_m2(*verdict),
                after["area_m2"][verdict.word()].as_u64().unwrap(),
            );
        }
        results.push(check);
    }
    assert!(results.len() >= 140, "{} ledger cases", results.len());
    assert!(
        kept_worse >= 40 && regridded >= 20,
        "keep_worse {kept_worse}, regridded {regridded}"
    );
    assert!(
        areas >= 300 && small >= 20,
        "areas {areas}, small patches {small}"
    );
    Check::finish(results);
}
