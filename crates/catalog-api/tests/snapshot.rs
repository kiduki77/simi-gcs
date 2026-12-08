use catalog_api::{
    CatalogSnapshot, ContentHash, MAX_PHOTO_BYTES, MAX_SNAPSHOT_BYTES, MAX_SNAPSHOT_VALUES,
    PartEntry, PartProblem, PhotoProblem, PhotoSha256, SnapshotError, SnapshotPartProblem,
};
use serde_json::{Map, Value, json};

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/minimal.simicatalog"
);

/// A 1x1 PNG.
const PIXEL: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0x63, 0xd0, 0xca, 0xbf, 0x00,
    0x00, 0x02, 0x30, 0x01, 0x6a, 0xac, 0x98, 0xaf, 0xda, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e,
    0x44, 0xae, 0x42, 0x60, 0x82,
];

fn camera(photo: Option<PhotoSha256>) -> PartEntry {
    let item = |value: Value| json!({ "value": value, "basis": "datasheet" });
    serde_json::from_value(json!({
        "id": "simi-test__cam-1",
        "kind": "camera",
        "vendor": "Simi Test",
        "model_name": "Test Camera 1",
        "source_urls": ["https://example.com/cam-1"],
        "note": "고정 초점 시험 카메라",
        "items": {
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
        },
        "photo_sha256": photo,
    }))
    .unwrap()
}

fn battery() -> PartEntry {
    serde_json::from_value(json!({
        "id": "simi-test__battery-1",
        "kind": "battery",
        "vendor": "Simi Test",
        "model_name": "Test Battery 6S 10Ah",
        "source_urls": ["https://example.com/battery-1"],
        "items": {
            "capacity_ah": { "value": 10, "basis": "datasheet" },
            "cells_s": { "value": 6, "basis": "datasheet" },
        },
    }))
    .unwrap()
}

/// The parts `minimal.simicatalog` holds: a camera with a photo and a
/// battery without one.
fn minimal() -> CatalogSnapshot {
    let photo = PhotoSha256::of(PIXEL);
    CatalogSnapshot::new(vec![camera(Some(photo)), battery()], vec![PIXEL.to_vec()]).unwrap()
}

/// `minimal.simicatalog` as a JSON object, to tamper with.
fn minimal_object() -> Map<String, Value> {
    match serde_json::from_slice(&minimal().to_bytes()).unwrap() {
        Value::Object(object) => object,
        _ => unreachable!(),
    }
}

/// The object with its digest computed again, as a hostile writer that
/// knows the format would.
fn resealed(mut object: Map<String, Value>) -> Vec<u8> {
    object.remove("digest");
    let digest = ContentHash::of(&object).unwrap();
    object.insert("digest".to_owned(), digest.to_string().into());
    serde_json::to_vec(&object).unwrap()
}

fn tampered(edit: impl FnOnce(&mut Map<String, Value>)) -> Vec<u8> {
    let mut object = minimal_object();
    edit(&mut object);
    resealed(object)
}

fn photo_entry(object: &mut Map<String, Value>) -> &mut Map<String, Value> {
    object["photos"][0].as_object_mut().unwrap()
}

/// Run with `SIMI_WRITE_FIXTURES=1` to write the fixture again.
#[test]
fn minimal_fixture_is_current() {
    let bytes = minimal().to_bytes();
    if std::env::var_os("SIMI_WRITE_FIXTURES").is_some() {
        std::fs::write(FIXTURE, &bytes).unwrap();
    }
    let committed = std::fs::read(FIXTURE).unwrap();
    assert_eq!(
        String::from_utf8(committed).unwrap(),
        String::from_utf8(bytes).unwrap(),
        "minimal.simicatalog is stale; rerun with SIMI_WRITE_FIXTURES=1"
    );
}

#[test]
fn the_fixture_reads_back_whole() {
    let read = CatalogSnapshot::read(&std::fs::read(FIXTURE).unwrap()).unwrap();
    assert_eq!(read, minimal());
    let ids: Vec<&str> = read.parts().iter().map(|part| part.id.as_str()).collect();
    assert_eq!(ids, ["simi-test__battery-1", "simi-test__cam-1"]);
    let photo = read.photo(&PhotoSha256::of(PIXEL)).unwrap();
    assert_eq!(
        (photo.content_type, photo.bytes.as_slice()),
        ("image/png", PIXEL)
    );
}

#[test]
fn spacing_and_key_order_do_not_change_the_digest() {
    let object = minimal_object();
    let pretty = serde_json::to_vec_pretty(&object).unwrap();
    let read = CatalogSnapshot::read(&pretty).unwrap();
    assert_eq!(read.digest(), minimal().digest());
}

#[test]
fn a_changed_byte_anywhere_fails_the_digest() {
    let mut object = minimal_object();
    object["parts"][1]["vendor"] = "Simi Tset".into();
    let bytes = serde_json::to_vec(&object).unwrap();
    assert_eq!(
        CatalogSnapshot::read(&bytes),
        Err(SnapshotError::DigestMismatch)
    );

    let mut object = minimal_object();
    object["digest"] = "0".repeat(64).into();
    let bytes = serde_json::to_vec(&object).unwrap();
    assert_eq!(
        CatalogSnapshot::read(&bytes),
        Err(SnapshotError::DigestMismatch)
    );
}

#[test]
fn photos_must_match_their_sha256_and_be_images() {
    let sha256 = PhotoSha256::of(PIXEL);
    let photo_error = |problem| SnapshotError::Photo { sha256, problem };

    let mut flipped = PIXEL.to_vec();
    *flipped.last_mut().unwrap() ^= 1;
    let bytes = tampered(|object| {
        photo_entry(object)["base64"] = base64_of(&flipped).into();
    });
    assert_eq!(
        CatalogSnapshot::read(&bytes),
        Err(photo_error(PhotoProblem::Sha256Mismatch))
    );

    let text = b"<svg xmlns='http://www.w3.org/2000/svg'/>";
    let text_sha = PhotoSha256::of(text);
    let bytes = tampered(|object| {
        photo_entry(object)["base64"] = base64_of(text).into();
        photo_entry(object)["sha256"] = text_sha.to_string().into();
        object["parts"][1]["photo_sha256"] = text_sha.to_string().into();
    });
    assert_eq!(
        CatalogSnapshot::read(&bytes),
        Err(SnapshotError::Photo {
            sha256: text_sha,
            problem: PhotoProblem::NotAnImage
        })
    );

    let text = base64_of(PIXEL);
    let short = base64_of(&PIXEL[..68]);
    assert!(short.ends_with('='));
    // Same bytes, but the bits after the last byte are not zero.
    let alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let (head, tail) = short.split_at(short.len() - 2);
    let last = alphabet.find(&tail[..1]).unwrap();
    let trailing_bits = format!("{head}{}=", &alphabet[(last ^ 1)..=(last ^ 1)]);
    for loose in [
        trailing_bits,
        format!("{text}="),
        format!("{text}\n"),
        format!("{} {}", &text[..40], &text[40..]),
        format!("{}-", &text[..text.len() - 1]),
        short.trim_end_matches('=').to_owned(),
        "!!!!".to_owned(),
    ] {
        let bytes = tampered(|object| photo_entry(object)["base64"] = loose.clone().into());
        assert_eq!(
            CatalogSnapshot::read(&bytes),
            Err(photo_error(PhotoProblem::NotBase64)),
            "{loose:?}"
        );
    }

    let mut huge = PIXEL.to_vec();
    huge.resize(MAX_PHOTO_BYTES + 1, 0);
    let bytes = tampered(|object| photo_entry(object)["base64"] = base64_of(&huge).into());
    assert_eq!(
        CatalogSnapshot::read(&bytes),
        Err(photo_error(PhotoProblem::TooLarge))
    );
}

#[test]
fn photos_and_parts_name_each_other_exactly_once() {
    let sha256 = PhotoSha256::of(PIXEL);
    let bytes = tampered(|object| {
        let photo = object["photos"][0].clone();
        object["photos"].as_array_mut().unwrap().push(photo);
    });
    assert_eq!(
        CatalogSnapshot::read(&bytes),
        Err(SnapshotError::Photo {
            sha256,
            problem: PhotoProblem::Duplicate
        })
    );

    let bytes = tampered(|object| object["parts"][1]["photo_sha256"] = Value::Null);
    assert_eq!(
        CatalogSnapshot::read(&bytes),
        Err(SnapshotError::Photo {
            sha256,
            problem: PhotoProblem::Unused
        })
    );

    let bytes = tampered(|object| object["photos"] = json!([]));
    let camera_id = camera(None).id;
    assert_eq!(
        CatalogSnapshot::read(&bytes),
        Err(SnapshotError::Part {
            id: camera_id.clone(),
            problem: SnapshotPartProblem::PhotoMissing
        })
    );

    let bytes = tampered(|object| {
        let part = object["parts"][1].clone();
        object["parts"].as_array_mut().unwrap().push(part);
    });
    assert_eq!(
        CatalogSnapshot::read(&bytes),
        Err(SnapshotError::Part {
            id: camera_id,
            problem: SnapshotPartProblem::Duplicate
        })
    );
}

#[test]
fn every_part_is_checked() {
    let bytes = tampered(|object| {
        object["parts"][1]["items"]
            .as_object_mut()
            .unwrap()
            .remove("shutter");
    });
    let Err(SnapshotError::Part { id, problem }) = CatalogSnapshot::read(&bytes) else {
        panic!("a camera without a shutter is refused");
    };
    assert_eq!(id.as_str(), "simi-test__cam-1");
    assert!(matches!(
        problem,
        SnapshotPartProblem::Invalid(PartProblem::Specs(_))
    ));

    let bytes =
        tampered(|object| object["parts"][0]["source_urls"] = json!(["file:///etc/passwd"]));
    assert!(matches!(
        CatalogSnapshot::read(&bytes),
        Err(SnapshotError::Part {
            problem: SnapshotPartProblem::Invalid(PartProblem::SourceUrls),
            ..
        })
    ));

    for id in ["../../gcs.db", "Simi", ""] {
        let bytes = tampered(|object| object["parts"][0]["id"] = id.into());
        assert!(
            matches!(
                CatalogSnapshot::read(&bytes),
                Err(SnapshotError::Unreadable(_))
            ),
            "{id:?}"
        );
    }

    let bytes = tampered(|object| object["parts"][0]["kind"] = "flight_controller".into());
    assert!(matches!(
        CatalogSnapshot::read(&bytes),
        Err(SnapshotError::Unreadable(_))
    ));
}

/// Fields this version does not define are refused, at every level. A
/// writer that adds one raises `version`.
#[test]
fn unknown_fields_are_refused() {
    let edits: [fn(&mut Map<String, Value>); 3] = [
        |object| {
            object.insert("exported_by".to_owned(), "studio".into());
        },
        |object| {
            object["parts"][0]
                .as_object_mut()
                .unwrap()
                .insert("archived".to_owned(), true.into());
        },
        |object| {
            photo_entry(object).insert("content_type".to_owned(), "image/png".into());
        },
    ];
    for edit in edits {
        let bytes = tampered(edit);
        assert!(matches!(
            CatalogSnapshot::read(&bytes),
            Err(SnapshotError::Unreadable(_))
        ));
    }
}

#[test]
fn format_and_version_come_first() {
    let bytes = tampered(|object| object["format"] = "simi-world-package".into());
    assert_eq!(
        CatalogSnapshot::read(&bytes),
        Err(SnapshotError::NotASnapshot)
    );
    let bytes = tampered(|object| object["version"] = 2.into());
    assert_eq!(
        CatalogSnapshot::read(&bytes),
        Err(SnapshotError::UnsupportedVersion(2))
    );
    let bytes = tampered(|object| object["version"] = json!(1.0));
    assert!(matches!(
        CatalogSnapshot::read(&bytes),
        Err(SnapshotError::Unreadable(_))
    ));
    for text in [&b"[]"[..], b"PK\x03\x04", b"", b"null"] {
        assert!(CatalogSnapshot::read(text).is_err(), "{text:?}");
    }
}

/// What strict_text refuses: keys given twice (parsers disagree on which
/// wins), integers past 64 bits, a BOM, and trailing text.
#[test]
fn the_text_is_strict_json() {
    let text = String::from_utf8(minimal().to_bytes()).unwrap();
    let doubled = text.replacen("{", "{\"version\":1,", 1);
    let big = text.replacen(
        "\"cells_s\":{\"basis\":\"datasheet\",\"value\":6}",
        "\"cells_s\":{\"basis\":\"datasheet\",\"value\":18446744073709551616}",
        1,
    );
    assert_ne!(big, text);
    for hostile in [
        doubled,
        big,
        format!("\u{feff}{text}"),
        format!("{text} {{}}"),
    ] {
        assert!(
            matches!(
                CatalogSnapshot::read(hostile.as_bytes()),
                Err(SnapshotError::Unreadable(_))
            ),
            "{}",
            &hostile[..40]
        );
    }
}

#[test]
fn a_file_over_the_cap_is_refused_unread() {
    let mut bytes = minimal().to_bytes();
    bytes.resize(MAX_SNAPSHOT_BYTES + 1, b' ');
    assert_eq!(CatalogSnapshot::read(&bytes), Err(SnapshotError::TooLarge));
}

#[test]
fn deep_nesting_is_refused() {
    let deep = format!("{}{}", "[".repeat(100_000), "]".repeat(100_000));
    let bytes = tampered(|object| {
        object["parts"][0]["items"]["deep"] = json!({ "value": 777, "basis": "estimated" });
    });
    assert!(CatalogSnapshot::read(&bytes).is_ok());
    let nested = String::from_utf8(bytes).unwrap().replacen(
        "\"value\":777",
        &format!("\"value\":{deep}"),
        1,
    );
    assert!(matches!(
        CatalogSnapshot::read(nested.as_bytes()),
        Err(SnapshotError::Unreadable(_))
    ));
}

/// Text that keeps going past the value cap and then breaks off. Read to
/// its end it would be a syntax error, so `TooManyValues` shows the reader
/// stopped at the cap.
#[test]
fn the_value_cap_refuses_a_large_array_early() {
    let mut text = br#"{"format":"simi-catalog-snapshot","version":1,"parts":["#.to_vec();
    text.extend("0,".repeat(MAX_SNAPSHOT_VALUES).bytes());
    text.extend(b"0, broken");
    assert!(text.len() < MAX_SNAPSHOT_BYTES);
    assert_eq!(
        CatalogSnapshot::read(&text),
        Err(SnapshotError::TooManyValues)
    );
}

/// The canonical text and hash of one entry, fixed so Studio can test its
/// writer against the same bytes. Python's `json.dumps` gives them too.
/// Integers stay integers and floats stay floats, so `6` and `1.0` keep
/// their form and `1` and `1.0` hash differently.
#[test]
fn an_entry_has_fixed_canonical_bytes() {
    let mut entry: PartEntry = serde_json::from_str(
        r#"{
            "id": "simi-test__battery-2",
            "kind": "battery",
            "vendor": "Simi Test",
            "model_name": "시험 배터리 6S",
            "source_urls": ["https://example.com/battery-2"],
            "note": null,
            "items": {
                "cells_s": { "value": 6, "basis": "datasheet" },
                "mass_kg": { "value": 1.0, "basis": "measured" },
                "internal_resistance_ohm": {
                    "value": 0.00001, "basis": "estimated", "evidence": "1e-5 Ω"
                }
            },
            "photo_sha256": null
        }"#,
    )
    .unwrap();
    let (text, hash) = entry.canonical();
    assert_eq!(
        text,
        concat!(
            r#"{"id":"simi-test__battery-2","items":{"cells_s":{"basis":"datasheet","value":6},"#,
            r#""internal_resistance_ohm":{"basis":"estimated","evidence":"1e-5 Ω","value":1e-05},"#,
            r#""mass_kg":{"basis":"measured","value":1.0}},"kind":"battery","#,
            r#""model_name":"시험 배터리 6S","note":null,"photo_sha256":null,"#,
            r#""source_urls":["https://example.com/battery-2"],"vendor":"Simi Test"}"#,
        )
    );
    assert_eq!(
        hash.to_string(),
        "479ba07fd5d5a2149267b99ede650d64ebb9d43427d2f1d9830d95abc02a5bc5"
    );

    entry.items["mass_kg"]["value"] = json!(1);
    assert_eq!(
        entry.canonical().1.to_string(),
        "a881964a71178cec2b88fb8d36ca6cc950b6527512979d20917147cee91b84ae"
    );
}

fn base64_of(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}
