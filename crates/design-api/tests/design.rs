use design_api::{
    Airframe, BodyPosition, BomLine, CodeVersion, ContentHash, DesignError, DesignFile, DesignId,
    DesignProblem, DesignSummary, Environment, MAX_DESIGN_BYTES, MultirotorLayout, OperatingPoint,
    ParamBaseline, ParamName, PartEntry, PartRef, Rotor, Spin, Station, StationId, VehicleDesign,
    read_design, verify,
};
use serde_json::{Map, Value, json};

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/quad_x.simidesign"
);

fn entry(value: Value) -> PartEntry {
    serde_json::from_value(value).unwrap()
}

fn line(id: &str, kind: &str, quantity: u32, items: &Value) -> BomLine {
    BomLine {
        part: part(id),
        entry: entry(json!({
            "id": id,
            "kind": kind,
            "vendor": "Simi Test",
            "model_name": format!("Test {kind}"),
            "source_urls": [format!("https://example.com/{id}")],
            "note": null,
            "items": items,
            "photo_sha256": null,
        })),
        quantity,
    }
}

fn part(id: &str) -> PartRef {
    PartRef {
        id: design_api::PartId::parse(id).unwrap(),
        revision: 1,
    }
}

fn camera_items() -> Value {
    let item = |value: Value| json!({ "value": value, "basis": "datasheet" });
    json!({
        "sensor_width_m": item(json!(0.0132)),
        "sensor_height_m": item(json!(0.0088)),
        "focal_length_m": item(json!(0.0088)),
        "image_width_px": item(json!(5472)),
        "image_height_px": item(json!(3648)),
        "shutter": item(json!("global")),
        "min_capture_interval_s": item(json!(0.5)),
        "optical_zoom_max_ratio": item(json!(1)),
        "digital_zoom_max_ratio": item(json!(2)),
        "video_width_px": item(json!(3840)),
        "video_height_px": item(json!(2160)),
        "video_frame_rate_hz": item(json!(30)),
        "f_number": item(json!(2.8)),
        "mass_kg": item(json!(0.15)),
    })
}

fn params(pairs: &[(&str, f64)]) -> std::collections::BTreeMap<ParamName, f64> {
    pairs
        .iter()
        .map(|(name, value)| (ParamName::parse(name).unwrap(), *value))
        .collect()
}

/// The design `quad_x.simidesign` holds: an X500-sized quad with a nadir camera.
fn quad_x() -> VehicleDesign {
    let arm = 0.25 * std::f64::consts::FRAC_1_SQRT_2;
    // PX4 4001 motor order.
    let corners = [
        (arm, arm, Spin::CounterClockwise),
        (-arm, -arm, Spin::CounterClockwise),
        (arm, -arm, Spin::Clockwise),
        (-arm, arm, Spin::Clockwise),
    ];
    let rotors = corners
        .into_iter()
        .map(|(forward_m, right_m, spin)| Rotor {
            position: BodyPosition {
                forward_m,
                right_m,
                down_m: -0.05,
            },
            spin,
            motor: Some(part("simi-test__motor-1")),
            propeller: Some(part("simi-test__prop-1")),
            thrust_constant_n_s2_per_rad2: Some(8.54858e-06),
            moment_constant_m: Some(0.016),
            max_rotor_speed_rad_s: Some(1000.0),
            time_constant_up_s: Some(0.0125),
            time_constant_down_s: Some(0.025),
            hover: Some(OperatingPoint {
                thrust_n: 5.15,
                current_a: 4.2,
            }),
        })
        .collect();
    VehicleDesign {
        id: DesignId::parse("x500-survey").unwrap(),
        revision: 3,
        name: "X500 측량형".to_owned(),
        airframe: Airframe::Multicopter {
            layout: MultirotorLayout::QuadX,
        },
        summary: DesignSummary {
            takeoff_mass_kg: 2.1,
            center_of_mass: Some(BodyPosition {
                forward_m: 0.0,
                right_m: 0.0,
                down_m: 0.01,
            }),
            inertia_kg_m2: Some(design_api::Inertia {
                xx: 0.0217,
                yy: 0.0217,
                zz: 0.04,
                xy: 0.0,
                xz: 0.0,
                yz: 0.0,
            }),
            hover_current_a: Some(16.8),
            hover_flight_time_s: Some(1714.0),
        },
        parts: vec![
            line("simi-test__frame-1", "frame", 1, &json!({})),
            line("simi-test__motor-1", "motor", 4, &json!({})),
            line("simi-test__prop-1", "propeller", 4, &json!({})),
            line(
                "simi-test__battery-1",
                "battery",
                1,
                &json!({
                    "capacity_ah": { "value": 10, "basis": "datasheet" },
                    "cells_s": { "value": 6, "basis": "datasheet" },
                }),
            ),
            line("simi-test__cam-1", "camera", 1, &camera_items()),
        ],
        rotors,
        battery: Some(part("simi-test__battery-1")),
        stations: vec![Station {
            id: StationId::parse("primary").unwrap(),
            label: "기체 아래 짐벌 자리".to_owned(),
            position: BodyPosition {
                forward_m: 0.05,
                right_m: 0.0,
                down_m: 0.08,
            },
            part: Some(part("simi-test__cam-1")),
        }],
        params: ParamBaseline {
            px4: params(&[
                ("CA_ROTOR_COUNT", 4.0),
                ("BAT1_N_CELLS", 6.0),
                ("MPC_THR_HOVER", 0.42),
            ]),
            ardupilot: params(&[
                ("FRAME_CLASS", 1.0),
                ("FRAME_TYPE", 1.0),
                ("BATT_CAPACITY", 10000.0),
            ]),
        },
        values: serde_json::from_value(json!({
            "arm_length_m": { "value": 0.25, "basis": "datasheet" },
            "mass_kg": { "value": 2.1, "basis": "estimated" },
        }))
        .unwrap(),
        environment_baseline: Environment {
            air_density_kg_m3: 1.225,
            temperature_k: 288.15,
        },
        code: CodeVersion {
            crate_version: "0.1.0".to_owned(),
            git_sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        },
        catalog: Some("ab".repeat(32)),
    }
}

fn file() -> DesignFile {
    DesignFile::new(quad_x()).unwrap()
}

fn object() -> Map<String, Value> {
    match serde_json::from_slice(&file().to_bytes()).unwrap() {
        Value::Object(object) => object,
        _ => unreachable!(),
    }
}

/// The object with its digest computed again, as a hostile writer that knows the format would.
fn resealed(mut object: Map<String, Value>) -> Vec<u8> {
    object.remove("digest");
    let digest = ContentHash::of(&object).unwrap();
    object.insert("digest".to_owned(), digest.to_string().into());
    serde_json::to_vec(&object).unwrap()
}

fn tampered(edit: impl FnOnce(&mut Map<String, Value>)) -> Vec<u8> {
    let mut object = object();
    edit(&mut object);
    resealed(object)
}

fn design_of(object: &mut Map<String, Value>) -> &mut Map<String, Value> {
    object["design"].as_object_mut().unwrap()
}

/// Run with `SIMI_WRITE_FIXTURES=1` to write the fixture again.
#[test]
fn quad_x_fixture_is_current() {
    let bytes = file().to_bytes();
    if std::env::var_os("SIMI_WRITE_FIXTURES").is_some() {
        std::fs::write(FIXTURE, &bytes).unwrap();
    }
    let committed = std::fs::read(FIXTURE).unwrap();
    assert_eq!(
        String::from_utf8(committed).unwrap(),
        String::from_utf8(bytes).unwrap(),
        "quad_x.simidesign is stale; rerun with SIMI_WRITE_FIXTURES=1"
    );
}

#[test]
fn the_fixture_reads_back_whole() {
    let read = read_design(&std::fs::read(FIXTURE).unwrap()).unwrap();
    assert_eq!(read, file());
    let reference = read.reference();
    assert_eq!(
        (reference.id.as_str(), reference.revision),
        ("x500-survey", 3)
    );
    assert_eq!(read.design().stations[0].id.as_str(), "primary");
    assert_eq!(read.design().rotors.len(), 4);
}

#[test]
fn spacing_and_key_order_do_not_change_the_digest() {
    let pretty = serde_json::to_vec_pretty(&object()).unwrap();
    assert_eq!(read_design(&pretty).unwrap(), file());
}

#[test]
fn a_changed_value_without_a_new_digest_is_refused() {
    let mut object = object();
    design_of(&mut object)["summary"]["takeoff_mass_kg"] = json!(1.5);
    let bytes = serde_json::to_vec(&object).unwrap();
    assert_eq!(read_design(&bytes), Err(DesignError::DigestMismatch));
}

#[test]
fn an_integer_where_a_float_belongs_is_not_canonical() {
    let bytes = tampered(|object| {
        design_of(object)["environment_baseline"]["temperature_k"] = json!(288);
    });
    assert_eq!(read_design(&bytes), Err(DesignError::NotCanonical));
    let bytes = tampered(|object| {
        design_of(object).remove("catalog");
    });
    assert_eq!(read_design(&bytes), Err(DesignError::NotCanonical));
}

#[test]
fn negative_zero_is_not_canonical() {
    let bytes = tampered(|object| {
        design_of(object)["summary"]["inertia_kg_m2"]["xy"] = json!(-0.0);
    });
    assert_eq!(read_design(&bytes), Err(DesignError::NotCanonical));
    let bytes = tampered(|object| {
        design_of(object)["values"]["arm_length_m"]["value"] = json!(-0.0);
    });
    assert_eq!(read_design(&bytes), Err(DesignError::NotCanonical));
    let bytes = tampered(|object| {
        design_of(object)["parts"][4]["entry"]["items"]["sensor_width_m"]["value"] = json!(-0.0);
    });
    assert_eq!(read_design(&bytes), Err(DesignError::NotCanonical));
}

#[test]
fn new_normalizes_negative_zero() {
    let with_zero = |zero: f64| {
        let mut design = quad_x();
        design.summary.inertia_kg_m2.as_mut().unwrap().xy = zero;
        design.values = serde_json::from_value(json!({
            "arm_length_m": { "value": 0.25, "basis": "datasheet" },
            "offset_m": { "value": zero, "basis": "estimated" },
        }))
        .unwrap();
        DesignFile::new(design).unwrap()
    };
    let negative = with_zero(-0.0);
    let positive = with_zero(0.0);
    assert_eq!(negative.reference(), positive.reference());
    assert_eq!(negative.to_bytes(), positive.to_bytes());
    let read = read_design(&negative.to_bytes()).unwrap();
    let xy = read.design().summary.inertia_kg_m2.as_ref().unwrap().xy;
    assert!(xy.is_sign_positive());
}

#[test]
fn unknown_fields_are_refused() {
    let bytes = tampered(|object| {
        design_of(object).insert("archived".to_owned(), json!(true));
    });
    assert!(matches!(
        read_design(&bytes),
        Err(DesignError::Unreadable(_))
    ));
}

#[test]
fn the_container_is_checked_before_the_design() {
    assert_eq!(
        read_design(&vec![b' '; MAX_DESIGN_BYTES + 1]),
        Err(DesignError::TooLarge)
    );
    let bytes = tampered(|object| object["format"] = json!("simi-catalog-snapshot"));
    assert_eq!(read_design(&bytes), Err(DesignError::NotADesign));
    let bytes = tampered(|object| object["version"] = json!(2));
    assert_eq!(read_design(&bytes), Err(DesignError::UnsupportedVersion(2)));
}

#[test]
fn rotors_must_match_the_airframe() {
    let bytes = tampered(|object| {
        design_of(object)["rotors"].as_array_mut().unwrap().pop();
    });
    assert_eq!(
        read_design(&bytes),
        Err(DesignError::Invalid(DesignProblem::RotorCount {
            expected: 4,
            found: 3
        }))
    );
}

#[test]
fn references_name_a_part_line_of_the_right_kind() {
    let bytes = tampered(|object| {
        design_of(object)["stations"][0]["part"] =
            json!({ "id": "simi-test__lens-9", "revision": 1 });
    });
    assert_eq!(
        read_design(&bytes),
        Err(DesignError::Invalid(DesignProblem::PartMissing(part(
            "simi-test__lens-9"
        ))))
    );
    let bytes = tampered(|object| {
        design_of(object)["battery"] = json!({ "id": "simi-test__motor-1", "revision": 1 });
    });
    assert_eq!(
        read_design(&bytes),
        Err(DesignError::Invalid(DesignProblem::PartKind(part(
            "simi-test__motor-1"
        ))))
    );
}

#[test]
fn stations_are_unique() {
    let mut design = quad_x();
    design.stations.push(design.stations[0].clone());
    assert_eq!(
        DesignFile::new(design),
        Err(DesignError::Invalid(DesignProblem::StationDuplicate(
            StationId::parse("primary").unwrap()
        )))
    );
}

#[test]
fn verify_wants_the_referenced_design() {
    let bytes = file().to_bytes();
    let reference = file().reference().clone();
    assert_eq!(verify(&bytes, &reference).unwrap(), file());
    let mut later = reference;
    later.revision = 4;
    assert_eq!(verify(&bytes, &later), Err(DesignError::ReferenceMismatch));
}
