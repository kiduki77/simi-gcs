//! Acceptance tests for the capture join (design G6-18, rows J1-J12). Each test builds a held
//! sortie directory, runs `capture_join::join` on it, and reads the records as `captures.jsonl`
//! carries them.

mod support;

use ops_records::capture_join::{Anchor, geoid_undulation_m};
use serde_json::{Value, json};
use support::captures::*;
use support::sha_hex;

const T: u64 = ARMED_FC + 100 * S;

fn names(set: &Value) -> Vec<String> {
    set["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|record| record["image"]["name"].as_str().unwrap().to_owned())
        .collect()
}

fn anchor(fc: u64, utc_ns: i64, sigma_ms: u64) -> Anchor {
    Anchor {
        fc_boot_ns: fc,
        utc_ns,
        sigma_ns: sigma_ms * MS,
    }
}

#[test]
fn capture_join_interpolates_pose() {
    let mut sortie = SortieDir::flight();
    let before = Pose {
        lat: 37.5,
        lon: 127.0,
        alt_amsl_m: 50.0,
        alt_rel_m: 30.0,
        q: Some([1.0, 0.0, 0.0, 0.0]),
        gimbal: Some((pitch_q(-80.0), "earth")),
        velocity: Some([5.0, 0.0, 0.0]),
        gnss: Some(("rtk_fixed", Some(0.02), Some(0.03))),
    };
    let after = Pose {
        lat: 37.5001,
        lon: 127.0002,
        alt_amsl_m: 51.0,
        alt_rel_m: 31.0,
        q: Some(yaw_q(10.0)),
        gimbal: Some((pitch_q(-90.0), "earth")),
        ..before.clone()
    };
    sortie.pose(T - 40 * MS, &before);
    sortie.pose(T + 60 * MS, &after);
    sortie.shot(
        T,
        7,
        fc_stamp(T, Some(MS)),
        "photos/0001.jpg",
        &Exif::exposure_only(),
    );
    let photo = jpeg(&Exif::exposure_only());

    let set = joined(&sortie, vec![mapping_camera()], Vec::new());
    assert_eq!(names(&set), ["photos/0001.jpg"], "one record per photo");
    let record = record(&set, "photos/0001.jpg");
    assert_eq!(record["image"]["sha256"], sha_hex(&photo));
    assert_eq!(
        record["sortie"],
        json!({"device_id": support::DEVICE, "sortie_id": support::S1, "generation": 2})
    );
    assert!(
        matches!(
            record["trigger"]["kind"].as_str(),
            Some("camera_feedback" | "companion_log")
        ) && record["trigger"]["fc_seq"] == 7,
        "the shutter it came from: {}",
        record["trigger"]
    );

    let position = &record["position"];
    close(&position["lat_deg"], 37.500_04, 1e-9, "lat 40% of the way");
    close(&position["lon_deg"], 127.000_08, 1e-9, "lon 40% of the way");
    close(&position["alt_amsl_m"], 50.4, 1e-9, "AMSL 40% of the way");
    assert_eq!(position["fix"], "rtk_fixed");
    let n = geoid_undulation_m(37.500_04, 127.000_08).expect("Seoul is inside the Korea grid");
    assert!(
        (20.0..35.0).contains(&n),
        "EGM2008 N over Seoul is about 26 m, got {n}"
    );
    close(
        &position["h_ellipsoid_m"],
        50.4 + n,
        1e-6,
        "ellipsoidal height is AMSL + N",
    );
    assert!(
        number(&position["sigma_v_m"]) >= 0.3,
        "sigma_v carries the geoid's 0.3 m: {position}"
    );

    let attitude = &record["attitude"];
    same_rotation(&attitude["vehicle_q"], yaw_q(4.0), "vehicle slerped 40%");
    same_rotation(
        &attitude["gimbal"]["q"],
        pitch_q(-84.0),
        "gimbal slerped 40%",
    );
    assert_eq!(attitude["gimbal"]["frame"], "earth");
    assert_eq!(record["time"]["utc_ns"], utc_of(T));
}

#[test]
fn pose_gap_is_not_bridged() {
    let mut sortie = SortieDir::flight();
    let pose = Pose::good();
    let t = |i: u64| T + i * 10 * S;
    let exif = Exif::exposure_only();

    // Neighbours 600 ms apart.
    sortie.pose(t(0) - 300 * MS, &pose);
    sortie.pose(t(0) + 300 * MS, &pose);
    sortie.shot(t(0), 1, fc_stamp(t(0), Some(MS)), "photos/gap.jpg", &exif);
    // The last samples are before the shutter.
    sortie.pose(t(1) - 200 * MS, &pose);
    sortie.pose(t(1) - 100 * MS, &pose);
    sortie.shot(t(1), 2, fc_stamp(t(1), Some(MS)), "photos/after.jpg", &exif);
    // Bracketing on the FC boot clock, but an hour off the boot epoch: another boot's samples.
    for fc in [t(2) - 40 * MS, t(2) + 60 * MS] {
        let t_other = json!({"t_ns": EPOCH_NS + 3_600 * S as i64 + fc as i64, "domain": "gps_utc", "method": "fc_telemetry", "sigma_ns": 1_000_000});
        let v = json!({"lat": pose.lat, "lon": pose.lon, "alt_amsl_m": pose.alt_amsl_m, "alt_rel_m": pose.alt_rel_m});
        sortie.raw_sample("vehicle.position", fc, t_other.clone(), v);
        sortie.raw_sample(
            "vehicle.attitude",
            fc,
            t_other.clone(),
            json!({"q": [1.0, 0.0, 0.0, 0.0]}),
        );
        sortie.raw_sample(
            "gnss.0.quality",
            fc,
            t_other,
            json!({"fix_type": "rtk_fixed", "h_acc_m": 0.02, "v_acc_m": 0.03}),
        );
    }
    sortie.shot(
        t(2),
        3,
        fc_stamp(t(2), Some(MS)),
        "photos/other_boot.jpg",
        &exif,
    );
    // A photo with proper neighbours.
    sortie.bracket(t(3), &pose);
    sortie.shot(t(3), 4, fc_stamp(t(3), Some(MS)), "photos/good.jpg", &exif);

    let set = joined(&sortie, vec![mapping_camera()], Vec::new());
    for path in [
        "photos/gap.jpg",
        "photos/after.jpg",
        "photos/other_boot.jpg",
    ] {
        let record = record(&set, path);
        assert_eq!(record["position"], Value::Null, "{path}: no position");
        assert_eq!(record["attitude"], Value::Null, "{path}: no attitude");
        assert!(has_reason(record, "pose_gap"), "{path}: {record}");
    }
    let good = record(&set, "photos/good.jpg");
    assert!(!good["position"].is_null(), "{good}");
    assert!(!good["attitude"].is_null(), "{good}");
    assert!(!has_reason(good, "pose_gap"), "{good}");
}

#[test]
fn time_source_priority() {
    let exif = |true_utc: i64| Exif::taken_at(true_utc + 3 * S as i64, 9, true);
    let truth = utc_of(T);
    let near = anchor(T - 5 * S, utc_of(T - 5 * S) + 700 * MS as i64, 10);
    let source = |set: &Value| record(set, "photos/0001.jpg")["time"].clone();

    // (a) GPS UTC shutter.
    let mut a = SortieDir::flight();
    a.shot(
        T,
        1,
        gps_stamp(truth, Some(MS)),
        "photos/0001.jpg",
        &exif(truth),
    );
    let time = source(&joined(&a, vec![mapping_camera()], vec![near]));
    assert_eq!(time["source"], "gnss_pps", "(a) {time}");
    assert_eq!(time["utc_ns"], truth, "(a) {time}");

    // (b) FC boot shutter under the drone's boot epoch.
    let mut b = SortieDir::flight();
    b.shot(
        T,
        1,
        fc_stamp(T, Some(2 * MS)),
        "photos/0001.jpg",
        &exif(truth),
    );
    let time = source(&joined(&b, vec![mapping_camera()], vec![near]));
    assert_eq!(time["source"], "gnss_pps", "(b) {time}");
    assert_eq!(time["utc_ns"], truth, "(b) {time}");
    close(
        &time["sigma_ms"],
        2.0 + 20.0 + 100e-6 * (T / MS) as f64,
        0.01,
        "(b) stamp sigma + 20 ms + 100 ppm of the FC boot time",
    );

    // (c) Companion realtime shutter, no boot epoch.
    let mut c = SortieDir::new(None, ARMED_FC, ARMED_FC + 600 * S);
    c.shot(
        T,
        1,
        realtime_stamp(truth, Some(3 * MS)),
        "photos/0001.jpg",
        &exif(truth),
    );
    let time = source(&joined(&c, vec![mapping_camera()], vec![near]));
    assert_eq!(time["source"], "companion_ntp", "(c) {time}");
    assert_eq!(time["utc_ns"], truth, "(c) {time}");

    // (d) FC boot shutter, no boot epoch: the GCS's anchor places it.
    let mut d = SortieDir::new(None, ARMED_FC, ARMED_FC + 600 * S);
    d.shot(T, 1, fc_stamp(T, Some(MS)), "photos/0001.jpg", &exif(truth));
    let set = joined(&d, vec![mapping_camera()], vec![near]);
    let time = source(&set);
    assert_eq!(time["source"], "system_time_anchor", "(d) {time}");
    assert_eq!(
        time["utc_ns"],
        near.utc_ns + 5 * S as i64,
        "(d) anchor UTC + the FC time since it"
    );
    assert!(has_reason(
        record(&set, "photos/0001.jpg"),
        "time_from_anchor"
    ));

    // (e) No shutter linked: the camera clock with its offset.
    let mut e = SortieDir::new(None, ARMED_FC, ARMED_FC + 600 * S);
    e.photo(1, "photos/0001.jpg", None, jpeg(&exif(truth)));
    let set = joined(&e, vec![mapping_camera()], vec![near]);
    let time = source(&set);
    assert_eq!(time["source"], "exif_clock", "(e) {time}");
    assert_eq!(
        time["utc_ns"],
        (truth + 3 * S as i64).div_euclid(S as i64) * S as i64,
        "(e) EXIF local time minus its offset"
    );
    let record = record(&set, "photos/0001.jpg");
    assert!(has_reason(record, "time_from_exif"), "{record}");
    assert_eq!(record["trigger"]["kind"], "exif_only");
}

#[test]
fn anchor_places_fc_boot_shutter() {
    let mut sortie = SortieDir::new(None, ARMED_FC, ARMED_FC + 600 * S);
    sortie.shot(
        T,
        1,
        fc_stamp(T, None),
        "photos/0001.jpg",
        &Exif::exposure_only(),
    );
    // A: 40 ms, 10 s away, total 40 + 1 + 50 = 91 ms. B: 15 ms, 400 s away, 15 + 40 + 50 = 105 ms.
    // B's UTC disagrees with A's by 2 s, so the pick shows in utc_ns.
    let a = anchor(T - 10 * S, utc_of(T - 10 * S), 40);
    let b = anchor(T - 400 * S, utc_of(T - 400 * S) + 2 * S as i64, 15);

    let set = joined(&sortie, vec![mapping_camera()], vec![b, a]);
    let record = record(&set, "photos/0001.jpg");
    let time = &record["time"];
    assert_eq!(time["source"], "system_time_anchor", "{time}");
    assert_eq!(time["utc_ns"], a.utc_ns + 10 * S as i64, "A places it");
    close(
        &time["sigma_ms"],
        91.0,
        0.01,
        "A's sigma + 100 ppm × 10 s + the table's 50 ms for a stamp without sigma",
    );
    assert!(has_reason(record, "sigma_from_table"), "{record}");
    assert!(has_reason(record, "time_from_anchor"), "{record}");
}

#[test]
fn rtk_float_lowers_pose_confidence() {
    let mut sortie = SortieDir::flight();
    let fixed = Pose::good();
    let float = Pose {
        gnss: Some(("rtk_float", Some(0.4), Some(0.6))),
        ..Pose::good()
    };
    let exif = Exif::exposure_only();
    sortie.bracket(T, &fixed);
    sortie.shot(T, 1, fc_stamp(T, Some(MS)), "photos/fixed.jpg", &exif);
    sortie.bracket(T + 10 * S, &float);
    sortie.shot(
        T + 10 * S,
        2,
        fc_stamp(T + 10 * S, Some(MS)),
        "photos/float.jpg",
        &exif,
    );

    let set = joined(&sortie, vec![mapping_camera()], Vec::new());
    let fixed = record(&set, "photos/fixed.jpg");
    let float = record(&set, "photos/float.jpg");
    assert_eq!(fixed["position"]["fix"], "rtk_fixed");
    assert_eq!(float["position"]["fix"], "rtk_float");
    let pose = |record: &Value| number(&record["confidence"]["pose"]);
    assert!(
        pose(float) < pose(fixed),
        "float {} below fixed {}",
        pose(float),
        pose(fixed)
    );
    assert!(
        pose(float) <= 0.4,
        "under the RTK float cap: {}",
        pose(float)
    );
    assert!(has_reason(float, "rtk_float"), "{float}");
    assert!(!has_reason(fixed, "rtk_float"), "{fixed}");
}

#[test]
fn unknown_is_never_confident() {
    let mut sortie = SortieDir::flight();
    let naive = Exif::taken_at(utc_of(T), 9, false);
    // Two photos no shutter links, their EXIF time without an offset.
    sortie.photo(1, "photos/a.jpg", None, jpeg(&naive));
    sortie.photo(2, "photos/Z.jpg", None, jpeg(&naive));
    // GNSS quality last heard 3 s before the shutter.
    let stale = Pose {
        gnss: None,
        ..Pose::good()
    };
    sortie.pose(T - 3 * S, &Pose::good());
    sortie.bracket(T, &stale);
    sortie.shot(
        T,
        1,
        fc_stamp(T, Some(MS)),
        "photos/t1.jpg",
        &Exif::exposure_only(),
    );
    // A 3D fix with no horizontal accuracy.
    let t2 = T + 10 * S;
    sortie.bracket(
        t2,
        &Pose {
            gnss: Some(("3d", None, Some(1.5))),
            ..Pose::good()
        },
    );
    sortie.shot(
        t2,
        2,
        fc_stamp(t2, Some(MS)),
        "photos/t2.jpg",
        &Exif::exposure_only(),
    );

    let set = joined(&sortie, vec![mapping_camera()], Vec::new());
    assert_eq!(
        names(&set),
        [
            "photos/t1.jpg",
            "photos/t2.jpg",
            "photos/Z.jpg",
            "photos/a.jpg"
        ],
        "timed photos by time, then untimed ones by name bytewise"
    );
    for path in ["photos/a.jpg", "photos/Z.jpg"] {
        let record = record(&set, path);
        assert_eq!(
            record["time"],
            Value::Null,
            "{path}: naive EXIF time is no source"
        );
        assert!(has_reason(record, "time_unknown"), "{record}");
        assert_eq!(record["confidence"]["time"], 0.0, "{record}");
        assert_eq!(record["confidence"]["overall"], 0.0, "{record}");
    }
    let t1 = record(&set, "photos/t1.jpg");
    assert_eq!(t1["position"]["fix"], "unknown", "stale GNSS quality: {t1}");
    assert_eq!(t1["confidence"]["pose"], 0.0, "{t1}");
    assert_eq!(t1["confidence"]["overall"], 0.0, "{t1}");
    let t2 = record(&set, "photos/t2.jpg");
    assert_eq!(t2["position"]["fix"], "gnss3d");
    assert!(
        number(&t2["position"]["sigma_h_m"]) > 0.0,
        "a table sigma stands in: {t2}"
    );
    assert!(has_reason(t2, "sigma_from_table"), "{t2}");

    // The same photo with and without attitude.
    let attitude = |q: Option<[f64; 4]>| {
        let mut sortie = SortieDir::flight();
        sortie.bracket(T, &Pose { q, ..Pose::good() });
        sortie.shot(
            T,
            1,
            fc_stamp(T, Some(MS)),
            "photos/0001.jpg",
            &Exif::exposure_only(),
        );
        joined(&sortie, vec![mapping_camera()], Vec::new())
    };
    let with = attitude(Some([1.0, 0.0, 0.0, 0.0]));
    let without = attitude(None);
    let with = record(&with, "photos/0001.jpg");
    let without = record(&without, "photos/0001.jpg");
    assert_eq!(without["attitude"], Value::Null, "{without}");
    assert!(has_reason(without, "attitude_missing"), "{without}");
    assert!(
        number(&without["confidence"]["pose"]) < number(&with["confidence"]["pose"]),
        "missing attitude caps the pose score: {} vs {}",
        without["confidence"]["pose"],
        with["confidence"]["pose"]
    );
}

#[test]
fn blur_estimate_from_shutter_and_speed() {
    let mut sortie = SortieDir::flight();
    let nadir = Pose {
        alt_rel_m: 50.0,
        velocity: Some([10.0, 0.0, 0.0]),
        gimbal: Some((pitch_q(-90.0), "earth")),
        ..Pose::good()
    };
    let level = Pose {
        gimbal: Some(([1.0, 0.0, 0.0, 0.0], "earth")),
        ..nadir.clone()
    };
    let t = |i: u64| T + i * 10 * S;
    sortie.bracket(t(0), &nadir);
    sortie.shot(
        t(0),
        1,
        fc_stamp(t(0), Some(MS)),
        "photos/nadir.jpg",
        &Exif::exposure_only(),
    );
    sortie.bracket(t(1), &level);
    sortie.shot(
        t(1),
        2,
        fc_stamp(t(1), Some(MS)),
        "photos/level.jpg",
        &Exif::exposure_only(),
    );
    sortie.bracket(t(2), &nadir);
    let no_shutter_time = Exif {
        exposure: None,
        ..Exif::exposure_only()
    };
    sortie.shot(
        t(2),
        3,
        fc_stamp(t(2), Some(MS)),
        "photos/no_exposure.jpg",
        &no_shutter_time,
    );

    let set = joined(&sortie, vec![mapping_camera()], Vec::new());
    let nadir = record(&set, "photos/nadir.jpg");
    close(
        &nadir["exposure"]["shutter_s"],
        0.001,
        1e-12,
        "ExposureTime",
    );
    assert_eq!(nadir["exposure"]["focus_m"], Value::Null);
    close(&nadir["motion"]["speed_mps"], 10.0, 1e-9, "speed");
    close(
        &nadir["motion"]["distance_m"],
        50.0,
        1e-6,
        "alt_rel / sin 90°",
    );
    assert_eq!(nadir["motion"]["distance_basis"], "above_home");
    // GSD = 50 m × 13.2 mm / (8.8 mm × 5472 px); blur = 10 m/s × 1 ms / GSD.
    close(&nadir["motion"]["est_blur_px"], 0.7296, 1e-4, "blur px");

    let level = record(&set, "photos/level.jpg");
    close(
        &level["motion"]["distance_m"],
        50.0 / 10f64.to_radians().sin(),
        1e-3,
        "the pitch floor of 10° below the horizon",
    );
    assert_eq!(level["motion"]["distance_basis"], "above_home");

    let none = record(&set, "photos/no_exposure.jpg");
    assert_eq!(none["exposure"]["shutter_s"], Value::Null);
    assert_eq!(none["motion"]["est_blur_px"], Value::Null);
    assert!(has_reason(none, "blur_unknown"), "{none}");
}

#[test]
fn camera_from_mounted_spec() {
    let mut sortie = SortieDir::flight();
    sortie.bracket(T, &Pose::good());
    sortie.shot(
        T,
        1,
        fc_stamp(T, Some(MS)),
        "photos/0001.jpg",
        &Exif::exposure_only(),
    );

    let one = joined(&sortie, vec![mapping_camera()], Vec::new());
    let record_one = record(&one, "photos/0001.jpg");
    let camera = &record_one["camera"];
    assert_eq!(camera["part_id"], "test__mapper");
    assert_eq!(camera["revision"], 1);
    assert!(
        camera.get("serial").is_some(),
        "the key is present: {camera}"
    );
    assert_eq!(camera["calibration"], "test__mapper@1");
    let calibrations = one["calibrations"].as_array().unwrap();
    assert_eq!(calibrations.len(), 1, "{one}");
    let calibration = &calibrations[0];
    assert_eq!(calibration["name"], "test__mapper@1");
    assert_eq!(calibration["part_id"], "test__mapper");
    assert_eq!(calibration["revision"], 1);
    assert_eq!(calibration["basis"], "catalog_nominal");
    assert_eq!(calibration["model"], "pinhole");
    assert_eq!(calibration["image_width_px"], 5472);
    assert_eq!(calibration["image_height_px"], 3648);
    close(
        &calibration["fx_px"],
        3648.0,
        1e-6,
        "8.8 mm / 13.2 mm × 5472 px",
    );
    close(
        &calibration["fy_px"],
        3648.0,
        1e-6,
        "8.8 mm / 8.8 mm × 3648 px",
    );
    close(&calibration["cx_px"], 2736.0, 0.5, "the image centre");
    close(&calibration["cy_px"], 1824.0, 0.5, "the image centre");
    assert_eq!(calibration["k"], json!([0.0, 0.0, 0.0]));
    assert_eq!(calibration["p"], json!([0.0, 0.0]));
    assert_eq!(calibration["shutter"], "mechanical");

    let second = camera_named("test__second");
    let two = joined(&sortie, vec![mapping_camera(), second], Vec::new());
    let record_two = record(&two, "photos/0001.jpg");
    assert_eq!(record_two["camera"], Value::Null);
    assert!(has_reason(record_two, "camera_ambiguous"), "{record_two}");
    assert_eq!(two["calibrations"], json!([]));

    let none = joined(&sortie, Vec::new(), Vec::new());
    let record_none = record(&none, "photos/0001.jpg");
    assert_eq!(record_none["camera"], Value::Null);
    assert!(has_reason(record_none, "camera_unknown"), "{record_none}");
    assert_eq!(none["calibrations"], json!([]));
}

fn camera_named(part_id: &str) -> record_api::archive::ArchivedCamera {
    camera(
        part_id,
        (0.0132, 0.0088),
        0.0088,
        (5472, 3648),
        catalog_api::Shutter::Rolling,
    )
}

#[test]
fn geoid_outside_coverage() {
    assert!(
        geoid_undulation_m(10.0, 127.0).is_none(),
        "10° N is off the grid"
    );
    assert!(geoid_undulation_m(SEOUL.0, SEOUL.1).is_some());

    let mut sortie = SortieDir::flight();
    sortie.bracket(
        T,
        &Pose {
            lat: 10.0,
            ..Pose::good()
        },
    );
    sortie.shot(
        T,
        1,
        fc_stamp(T, Some(MS)),
        "photos/0001.jpg",
        &Exif::exposure_only(),
    );
    let set = joined(&sortie, vec![mapping_camera()], Vec::new());
    let record = record(&set, "photos/0001.jpg");
    assert_eq!(
        record["position"],
        Value::Null,
        "AMSL is never written as ellipsoidal: {record}"
    );
    assert!(has_reason(record, "geoid_out_of_coverage"), "{record}");
}

#[test]
fn time_score_uses_speed() {
    let mut sortie = SortieDir::flight();
    let t = |i: u64| T + i * 10 * S;
    let at = |speed: Option<f64>| Pose {
        velocity: speed.map(|vn| [vn, 0.0, 0.0]),
        ..Pose::good()
    };
    let exif = Exif::exposure_only();
    for (i, (speed, path)) in [
        (Some(2.0), "photos/slow.jpg"),
        (Some(12.0), "photos/fast.jpg"),
        (None, "photos/unknown.jpg"),
    ]
    .into_iter()
    .enumerate()
    {
        let i = i as u64;
        sortie.bracket(t(i), &at(speed));
        sortie.shot(
            t(i),
            i as u32 + 1,
            gps_stamp(utc_of(t(i)), Some(40 * MS)),
            path,
            &exif,
        );
    }

    let set = joined(&sortie, vec![mapping_camera()], Vec::new());
    let slow = record(&set, "photos/slow.jpg");
    let fast = record(&set, "photos/fast.jpg");
    let unknown = record(&set, "photos/unknown.jpg");
    assert_eq!(slow["time"]["sigma_ms"], fast["time"]["sigma_ms"]);
    assert_eq!(slow["time"]["sigma_ms"], unknown["time"]["sigma_ms"]);
    let time = |record: &Value| number(&record["confidence"]["time"]);
    assert!(
        time(fast) < time(slow),
        "the same 40 ms is 0.48 m at 12 m/s and 0.08 m at 2 m/s: {} vs {}",
        time(fast),
        time(slow)
    );
    assert_eq!(unknown["motion"]["speed_mps"], Value::Null);
    assert!(has_reason(unknown, "speed_unknown"), "{unknown}");
    assert!(
        time(unknown) <= time(fast),
        "an unknown speed counts as 15 m/s: {} vs {}",
        time(unknown),
        time(fast)
    );
}

#[test]
fn anchor_window_margin() {
    // A 45 s sortie, no boot epoch, its only anchor 3 min before arming.
    let short = || {
        let mut sortie = SortieDir::new(None, ARMED_FC, ARMED_FC + 45 * S);
        let shutter = ARMED_FC + 20 * S;
        sortie.shot(
            shutter,
            1,
            fc_stamp(shutter, Some(MS)),
            "photos/0001.jpg",
            &Exif::taken_at(utc_of(shutter) + 3 * S as i64, 9, true),
        );
        sortie
    };
    let before = anchor(ARMED_FC - 180 * S, utc_of(ARMED_FC - 180 * S), 5);
    let set = joined(&short(), vec![mapping_camera()], vec![before]);
    let time = &record(&set, "photos/0001.jpg")["time"];
    assert_eq!(time["source"], "system_time_anchor", "{time}");
    assert_eq!(time["utc_ns"], before.utc_ns + 200 * S as i64);

    // Anchors more than 10 min outside the channel window are another boot's or stale.
    let early = anchor(ARMED_FC - 610 * S, utc_of(ARMED_FC - 610 * S), 1);
    let late = anchor(ARMED_FC + 45 * S + 610 * S, utc_of(ARMED_FC + 655 * S), 1);
    let set = joined(&short(), vec![mapping_camera()], vec![early, late]);
    let time = &record(&set, "photos/0001.jpg")["time"];
    assert_eq!(
        time["source"], "exif_clock",
        "the next source takes over: {time}"
    );
}

#[test]
fn corrupt_lines_are_skipped() {
    let mut sortie = SortieDir::flight();
    let exif = Exif::exposure_only();
    sortie.bracket(T, &Pose::good());
    sortie.shot(T, 1, fc_stamp(T, Some(MS)), "photos/good.jpg", &exif);
    let t2 = T + 10 * S;
    sortie.bracket(t2, &Pose::good());
    sortie.shutter(i128::from(t2), 2, fc_stamp(t2, Some(MS)));
    let whole = jpeg(&exif);
    sortie.photo(
        i128::from(t2) + 1,
        "photos/truncated.jpg",
        Some(2),
        whole[..20].to_vec(),
    );
    sortie.line(
        "channels/vehicle.position.jsonl",
        "channel",
        i128::from(T),
        "{\"t\": {\"t_ns\": 5, \"domain\"".to_owned(),
    );
    sortie.line(
        "events.jsonl",
        "events",
        i128::from(T) - 1,
        "not json at all".to_owned(),
    );

    let set = joined(&sortie, vec![mapping_camera()], Vec::new());
    assert_eq!(
        names(&set),
        ["photos/good.jpg", "photos/truncated.jpg"],
        "{set}"
    );
    let good = record(&set, "photos/good.jpg");
    assert!(!good["position"].is_null(), "{good}");
    assert_eq!(good["time"]["utc_ns"], utc_of(T));
    assert!(!has_reason(good, "exif_unreadable"), "{good}");
    close(&good["exposure"]["shutter_s"], 0.001, 1e-12, "ExposureTime");

    let truncated = record(&set, "photos/truncated.jpg");
    assert!(has_reason(truncated, "exif_unreadable"), "{truncated}");
    assert_eq!(truncated["exposure"]["shutter_s"], Value::Null);
    assert!(
        !truncated["position"].is_null(),
        "the shutter still places it: {truncated}"
    );
    assert_eq!(truncated["time"]["utc_ns"], utc_of(t2));
}
