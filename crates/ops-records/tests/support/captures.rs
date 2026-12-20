//! Held sorties with a shutter log, channels and photos, built for the capture join (G6-18).
//!
//! Times are FC boot nanoseconds. The vehicle armed at FC boot [`ARMED_FC`], which is
//! [`ARMED_AT`] in UTC under the boot epoch [`EPOCH_NS`]. Photos are JPEGs whose EXIF this module
//! writes, so every EXIF field a test reads is one it set.

use std::collections::BTreeMap;
use std::path::Path;

use catalog_api::{CameraSpec, PartDetail, PartId, PartRef, PartSpec, PartSummary, Shutter};
use ops_records::capture_join::{self, Anchor, JoinError, JoinInput};
use ops_records::index::{
    ArchiveState, EndReason, Holding, IndexedSortie, SortieFile, SortieIndexRow,
};
use record_api::archive::ArchivedCamera;
use record_api::capture::CaptureSet;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::{ARMED_AT, DISARMED_AT, generation, key, sha_hex};

pub const MS: u64 = 1_000_000;
pub const S: u64 = 1_000_000_000;
/// FC boot time at arming.
pub const ARMED_FC: u64 = 1_000 * S;
/// UTC of FC boot 0.
pub const EPOCH_NS: i64 = ARMED_AT * 1_000_000 - ARMED_FC as i64;
pub const SEOUL: (f64, f64) = (37.5, 127.0);

pub fn utc_of(fc: u64) -> i64 {
    EPOCH_NS + fc as i64
}

/// A shutter stamp on the FC boot clock.
pub fn fc_stamp(fc: u64, sigma_ns: Option<u64>) -> Value {
    json!({"t_ns": fc, "domain": "fc_boot", "method": "ap_camera_feedback", "sigma_ns": sigma_ns})
}

/// A shutter stamp in GPS UTC.
pub fn gps_stamp(utc: i64, sigma_ns: Option<u64>) -> Value {
    json!({"t_ns": utc, "domain": "gps_utc", "method": "ap_camera_feedback", "sigma_ns": sigma_ns})
}

/// A shutter stamp on the companion's realtime clock.
pub fn realtime_stamp(utc: i64, sigma_ns: Option<u64>) -> Value {
    json!({"t_ns": utc, "domain": "companion_realtime", "method": "companion_cmd", "sigma_ns": sigma_ns})
}

/// `[w, x, y, z]` of a rotation about the down axis.
pub fn yaw_q(deg: f64) -> [f64; 4] {
    let half = deg.to_radians() / 2.0;
    [half.cos(), 0.0, 0.0, half.sin()]
}

/// `[w, x, y, z]` of a rotation about the right axis; negative points down.
pub fn pitch_q(deg: f64) -> [f64; 4] {
    let half = deg.to_radians() / 2.0;
    [half.cos(), 0.0, half.sin(), 0.0]
}

/// What every channel reports at one instant.
#[derive(Debug, Clone)]
pub struct Pose {
    pub lat: f64,
    pub lon: f64,
    pub alt_amsl_m: f64,
    pub alt_rel_m: f64,
    /// `None`: no `vehicle.attitude` line.
    pub q: Option<[f64; 4]>,
    /// `None`: no `gimbal.0.attitude` line.
    pub gimbal: Option<([f64; 4], &'static str)>,
    /// `None`: no `vehicle.velocity` line.
    pub velocity: Option<[f64; 3]>,
    /// `(fix_type, h_acc_m, v_acc_m)`. `None`: no `gnss.0.quality` line.
    pub gnss: Option<(&'static str, Option<f64>, Option<f64>)>,
}

impl Pose {
    /// Over Seoul, level, nadir gimbal, 5 m/s north, RTK fixed.
    pub fn good() -> Pose {
        Pose {
            lat: SEOUL.0,
            lon: SEOUL.1,
            alt_amsl_m: 80.0,
            alt_rel_m: 50.0,
            q: Some([1.0, 0.0, 0.0, 0.0]),
            gimbal: Some((pitch_q(-90.0), "earth")),
            velocity: Some([5.0, 0.0, 0.0]),
            gnss: Some(("rtk_fixed", Some(0.02), Some(0.03))),
        }
    }
}

/// The EXIF fields of a photo this module writes.
#[derive(Debug, Clone, Default)]
pub struct Exif {
    /// `DateTimeOriginal`, `YYYY:MM:DD HH:MM:SS`.
    pub taken: Option<String>,
    /// `OffsetTimeOriginal`, `+09:00`.
    pub offset: Option<String>,
    /// `ExposureTime` as a rational.
    pub exposure: Option<(u32, u32)>,
    /// `FNumber` as a rational.
    pub f_number: Option<(u32, u32)>,
    pub iso: Option<u16>,
}

impl Exif {
    /// 1/1000 s, f/5.6, ISO 100, no time.
    pub fn exposure_only() -> Exif {
        Exif {
            exposure: Some((1, 1000)),
            f_number: Some((56, 10)),
            iso: Some(100),
            ..Exif::default()
        }
    }

    /// [`Exif::exposure_only`] taken at `utc_ns` on a clock at `offset_hours`, written with the
    /// offset when `with_offset`.
    pub fn taken_at(utc_ns: i64, offset_hours: i64, with_offset: bool) -> Exif {
        let local = utc_ns.div_euclid(1_000_000_000) + offset_hours * 3600;
        let (y, mo, d, h, mi, s) = civil(local);
        Exif {
            taken: Some(format!("{y:04}:{mo:02}:{d:02} {h:02}:{mi:02}:{s:02}")),
            offset: with_offset.then(|| {
                let sign = if offset_hours < 0 { '-' } else { '+' };
                format!("{sign}{:02}:00", offset_hours.abs())
            }),
            ..Exif::exposure_only()
        }
    }
}

/// Calendar date and time of Unix seconds.
fn civil(seconds: i64) -> (i64, i64, i64, i64, i64, i64) {
    let days = seconds.div_euclid(86_400);
    let rest = seconds.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d, rest / 3600, rest % 3600 / 60, rest % 60)
}

/// A JPEG holding only an APP1 Exif segment with `exif`, then EOI.
pub fn jpeg(exif: &Exif) -> Vec<u8> {
    let ascii = |text: &str| {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        bytes
    };
    let rational = |(num, den): (u32, u32)| [num.to_le_bytes(), den.to_le_bytes()].concat();
    // (tag, type, count, value)
    let mut tags: Vec<(u16, u16, u32, Vec<u8>)> = Vec::new();
    if let Some(exposure) = exif.exposure {
        tags.push((0x829a, 5, 1, rational(exposure)));
    }
    if let Some(f_number) = exif.f_number {
        tags.push((0x829d, 5, 1, rational(f_number)));
    }
    if let Some(iso) = exif.iso {
        tags.push((0x8827, 3, 1, iso.to_le_bytes().to_vec()));
    }
    if let Some(taken) = &exif.taken {
        let value = ascii(taken);
        tags.push((0x9003, 2, value.len() as u32, value));
    }
    if let Some(offset) = &exif.offset {
        let value = ascii(offset);
        tags.push((0x9011, 2, value.len() as u32, value));
    }

    let mut tiff = b"II*\0".to_vec();
    tiff.extend(8u32.to_le_bytes());
    let exif_ifd = 8 + 2 + 12 + 4;
    tiff.extend(1u16.to_le_bytes());
    tiff.extend(0x8769u16.to_le_bytes());
    tiff.extend(4u16.to_le_bytes());
    tiff.extend(1u32.to_le_bytes());
    tiff.extend((exif_ifd as u32).to_le_bytes());
    tiff.extend(0u32.to_le_bytes());
    let mut data_at = exif_ifd + 2 + 12 * tags.len() + 4;
    let mut data = Vec::new();
    tiff.extend((tags.len() as u16).to_le_bytes());
    for (tag, kind, count, value) in &tags {
        tiff.extend(tag.to_le_bytes());
        tiff.extend(kind.to_le_bytes());
        tiff.extend(count.to_le_bytes());
        if value.len() <= 4 {
            let mut inline = value.clone();
            inline.resize(4, 0);
            tiff.extend(inline);
        } else {
            tiff.extend((data_at as u32).to_le_bytes());
            let mut stored = value.clone();
            if stored.len() % 2 == 1 {
                stored.push(0);
            }
            data_at += stored.len();
            data.extend(stored);
        }
    }
    tiff.extend(0u32.to_le_bytes());
    tiff.extend(data);

    let mut bytes = vec![0xff, 0xd8, 0xff, 0xe1];
    bytes.extend(((2 + 6 + tiff.len()) as u16).to_be_bytes());
    bytes.extend(b"Exif\0\0");
    bytes.extend(tiff);
    bytes.extend([0xff, 0xd9]);
    bytes
}

/// A camera mounted on the vehicle, its spec the catalog revision JSON as the GCS archives it.
pub fn camera(
    part_id: &str,
    sensor_m: (f64, f64),
    focal_length_m: f64,
    image_px: (u32, u32),
    shutter: Shutter,
) -> ArchivedCamera {
    let detail = PartDetail {
        summary: PartSummary {
            part: PartRef {
                id: PartId::parse(part_id).unwrap(),
                revision: 1,
            },
            vendor: "Test".to_owned(),
            model_name: part_id.to_owned(),
            spec: PartSpec::Camera {
                camera: CameraSpec {
                    sensor_width_m: sensor_m.0,
                    sensor_height_m: sensor_m.1,
                    focal_length_m,
                    hfov_rad: None,
                    image_width_px: image_px.0,
                    image_height_px: image_px.1,
                    shutter,
                    min_capture_interval_s: 1.0,
                    optical_zoom_max_ratio: 1.0,
                    digital_zoom_max_ratio: 1.0,
                    video_width_px: 1920,
                    video_height_px: 1080,
                    video_frame_rate_hz: 30.0,
                    f_number: 2.8,
                },
            },
            has_photo: false,
            shipped_update_available: false,
        },
        source_urls: Vec::new(),
        note: None,
        items: serde_json::Map::new(),
    };
    ArchivedCamera {
        station: "gimbal-1".to_owned(),
        component: 100,
        part_id: part_id.to_owned(),
        revision: 1,
        spec: serde_json::to_value(&detail).unwrap(),
    }
}

/// A 1-inch 20 MP mapping camera: 13.2 × 8.8 mm sensor, 8.8 mm lens, 5472 × 3648 px.
pub fn mapping_camera() -> ArchivedCamera {
    camera(
        "test__mapper",
        (0.0132, 0.0088),
        0.0088,
        (5472, 3648),
        Shutter::Mechanical,
    )
}

/// The files of one held sortie generation, built line by line. Lines of a JSONL file are kept
/// in the order of their keys, so a test may add them in any order.
#[derive(Debug, Clone, Default)]
pub struct SortieDir {
    epoch: Option<i64>,
    lines: BTreeMap<String, (String, Vec<(i128, String)>)>,
    files: BTreeMap<String, (String, Vec<u8>)>,
}

impl SortieDir {
    /// `channels/index.json` with the window `start_fc..end_fc` and the boot epoch, if known.
    /// Channel samples carry a GPS UTC stamp only when the epoch is known.
    pub fn new(epoch: Option<i64>, start_fc: u64, end_fc: u64) -> SortieDir {
        let mut dir = SortieDir {
            epoch,
            ..SortieDir::default()
        };
        let index = json!({
            "schema_version": 1,
            "window": {
                "fc_boot_epoch_ns": epoch,
                "start_fc_boot_ns": start_fc,
                "end_fc_boot_ns": end_fc,
                "start_utc_ns": epoch.map(|e| e + start_fc as i64),
                "end_utc_ns": epoch.map(|e| e + end_fc as i64),
            },
            "channels": [],
        });
        dir.put(
            "channels/index.json",
            "channel_index",
            serde_json::to_vec(&index).unwrap(),
        );
        dir
    }

    /// A 10 min sortie armed at [`ARMED_FC`] under [`EPOCH_NS`].
    pub fn flight() -> SortieDir {
        SortieDir::new(Some(EPOCH_NS), ARMED_FC, ARMED_FC + 600 * S)
    }

    pub fn put(&mut self, path: &str, role: &str, bytes: Vec<u8>) {
        self.files.insert(path.to_owned(), (role.to_owned(), bytes));
    }

    /// Appends `text` as a line of `path` at `key`.
    pub fn line(&mut self, path: &str, role: &str, key: i128, text: String) {
        self.lines
            .entry(path.to_owned())
            .or_insert_with(|| (role.to_owned(), Vec::new()))
            .1
            .push((key, text));
    }

    /// One sample of `channel` at FC boot `fc`: an FC boot stamp, plus GPS UTC under the epoch.
    pub fn sample(&mut self, channel: &str, fc: u64, v: Value) {
        let t = match self.epoch {
            Some(epoch) => {
                json!({"t_ns": epoch + fc as i64, "domain": "gps_utc", "method": "fc_telemetry", "sigma_ns": 1_000_000})
            }
            None => {
                json!({"t_ns": fc, "domain": "fc_boot", "method": "fc_telemetry", "sigma_ns": null})
            }
        };
        self.raw_sample(channel, fc, t, v);
    }

    /// One sample whose `t` is `t` and whose `fc_boot_ns` is `fc`.
    pub fn raw_sample(&mut self, channel: &str, fc: u64, t: Value, v: Value) {
        let line = Value::Object(serde_json::Map::from_iter([
            ("t".to_owned(), t),
            ("fc_boot_ns".to_owned(), json!(fc)),
            ("v".to_owned(), v),
        ]));
        self.line(
            &format!("channels/{channel}.jsonl"),
            "channel",
            i128::from(fc),
            line.to_string(),
        );
    }

    /// Every channel `pose` names, at FC boot `fc`.
    pub fn pose(&mut self, fc: u64, pose: &Pose) {
        self.sample(
            "vehicle.position",
            fc,
            json!({"lat": pose.lat, "lon": pose.lon, "alt_amsl_m": pose.alt_amsl_m, "alt_rel_m": pose.alt_rel_m}),
        );
        if let Some(q) = pose.q {
            self.sample("vehicle.attitude", fc, json!({"q": q}));
        }
        if let Some((q, frame)) = pose.gimbal {
            self.sample("gimbal.0.attitude", fc, json!({"q": q, "frame": frame}));
        }
        if let Some([vn, ve, vd]) = pose.velocity {
            self.sample(
                "vehicle.velocity",
                fc,
                json!({"vn": vn, "ve": ve, "vd": vd}),
            );
        }
        if let Some((fix, h_acc, v_acc)) = pose.gnss {
            self.sample(
                "gnss.0.quality",
                fc,
                json!({"fix_type": fix, "h_acc_m": h_acc, "v_acc_m": v_acc, "satellites": 20, "hdop": 0.6}),
            );
        }
    }

    /// `pose` 40 ms before and 60 ms after `fc`, the two samples 100 ms apart.
    pub fn bracket(&mut self, fc: u64, pose: &Pose) {
        self.pose(fc - 40 * MS, pose);
        self.pose(fc + 60 * MS, pose);
    }

    /// An `events.jsonl` line, kept in `key` order.
    pub fn event(&mut self, key: i128, name: &str, at: Value, detail: Value) {
        let line = Value::Object(serde_json::Map::from_iter([
            ("schema_version".to_owned(), json!(1)),
            ("name".to_owned(), json!(name)),
            ("at".to_owned(), at),
            ("detail".to_owned(), detail),
        ]));
        self.line("events.jsonl", "events", key, line.to_string());
    }

    /// `capture.recorded` with shutter number `seq`.
    pub fn shutter(&mut self, key: i128, seq: u32, at: Value) {
        self.event(
            key,
            "capture.recorded",
            at,
            json!({"seq": seq, "pose_final": false}),
        );
    }

    /// The photo at `path` and its `capture.photo_adopted`, linked to shutter `seq` if any.
    pub fn photo(&mut self, key: i128, path: &str, seq: Option<u32>, bytes: Vec<u8>) {
        self.event(
            key,
            "capture.photo_adopted",
            json!({"t_ns": 0, "domain": "companion_monotonic", "method": "unknown", "sigma_ns": null}),
            json!({"file": path, "image_index": 1, "photo_time_utc_us": null, "seq": seq, "lag_ms": seq.map(|_| 120)}),
        );
        self.put(path, "capture", bytes);
    }

    /// A photo shot at FC boot `fc` with a shutter stamp `at`, shutter number `seq`.
    pub fn shot(&mut self, fc: u64, seq: u32, at: Value, path: &str, exif: &Exif) {
        self.shutter(i128::from(fc), seq, at);
        self.photo(i128::from(fc) + 1, path, Some(seq), jpeg(exif));
    }

    /// Every file: the whole ones and the JSONL ones joined.
    pub fn contents(&self) -> BTreeMap<String, (String, Vec<u8>)> {
        let mut files = self.files.clone();
        for (path, (role, lines)) in &self.lines {
            let mut lines = lines.clone();
            lines.sort_by_key(|(key, _)| *key);
            let mut bytes = Vec::new();
            for (_, text) in lines {
                bytes.extend(text.into_bytes());
                bytes.push(b'\n');
            }
            files.insert(path.clone(), (role.clone(), bytes));
        }
        files
    }

    pub fn files(&self) -> Vec<SortieFile> {
        self.contents()
            .into_iter()
            .map(|(path, (role, bytes))| SortieFile {
                path,
                role,
                sha256: sha_hex(&bytes),
                bytes: bytes.len() as u64,
            })
            .collect()
    }

    pub fn write_to(&self, dir: &Path) {
        for (path, (_, bytes)) in self.contents() {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
    }

    /// The index row and files of `sortie` generation `at` of sysid 3, armed over the support
    /// window.
    pub fn indexed(&self, sortie: &str, at: u64) -> IndexedSortie {
        IndexedSortie {
            row: SortieIndexRow {
                key: key(sortie),
                generation: generation(at),
                origin: ops_records::RecordOrigin::Real,
                sysid: ops_api::Sysid::new(3),
                armed_at_ms: Some(ARMED_AT),
                disarmed_at_ms: Some(DISARMED_AT),
                end: EndReason::Disarm,
                holding: Holding::All,
                archive: ArchiveState::Ok,
            },
            files: self.files(),
        }
    }
}

/// Joins `sortie` written to a fresh directory.
pub fn try_join(
    sortie: &SortieDir,
    cameras: Vec<ArchivedCamera>,
    anchors: Vec<Anchor>,
) -> Result<CaptureSet, JoinError> {
    let dir = TempDir::new().unwrap();
    sortie.write_to(dir.path());
    capture_join::join(&JoinInput {
        sortie: sortie.indexed(super::S1, 2),
        dir: dir.path().to_owned(),
        cameras,
        anchors,
        flown_upload_id: None,
    })
}

/// [`try_join`] that must succeed, as the JSON `captures.jsonl` and the calibration files carry.
pub fn joined(sortie: &SortieDir, cameras: Vec<ArchivedCamera>, anchors: Vec<Anchor>) -> Value {
    let set = try_join(sortie, cameras, anchors).unwrap_or_else(|error| panic!("join: {error:?}"));
    let value = serde_json::to_value(&set).unwrap();
    let records = value["records"].as_array().unwrap();
    let seqs: Vec<u64> = records
        .iter()
        .map(|record| record["seq"].as_u64().unwrap())
        .collect();
    assert!(
        seqs.windows(2).all(|pair| pair[0] < pair[1]),
        "records in strictly increasing seq order: {seqs:?}"
    );
    for record in records {
        let score = |name: &str| record["confidence"][name].as_f64().unwrap();
        let low = score("pose").min(score("time")).min(score("image"));
        assert!(
            (score("overall") - low).abs() < 1e-6,
            "overall is the lowest sub-score: {record}"
        );
        for name in ["pose", "time", "image", "overall"] {
            assert!(
                (0.0..=1.0).contains(&score(name)),
                "{name} in 0..=1: {record}"
            );
        }
    }
    value
}

/// The record of the photo at `path`.
pub fn record<'a>(set: &'a Value, path: &str) -> &'a Value {
    set["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|record| record["image"]["name"] == path)
        .unwrap_or_else(|| panic!("a record of {path} in {set}"))
}

pub fn reasons(record: &Value) -> Vec<String> {
    record["confidence"]["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .map(|reason| reason.as_str().unwrap().to_owned())
        .collect()
}

pub fn has_reason(record: &Value, reason: &str) -> bool {
    reasons(record).iter().any(|r| r == reason)
}

pub fn number(value: &Value) -> f64 {
    value
        .as_f64()
        .unwrap_or_else(|| panic!("a number, not {value}"))
}

pub fn close(value: &Value, expected: f64, tolerance: f64, what: &str) {
    let got = number(value);
    assert!(
        (got - expected).abs() <= tolerance,
        "{what}: {got} is not {expected} ± {tolerance}"
    );
}

/// Quaternions equal up to sign.
pub fn same_rotation(value: &Value, expected: [f64; 4], what: &str) {
    let got: Vec<f64> = value.as_array().unwrap().iter().map(number).collect();
    let near = |sign: f64| {
        got.iter()
            .zip(expected)
            .all(|(g, e)| (g - sign * e).abs() < 1e-6)
    };
    assert!(
        near(1.0) || near(-1.0),
        "{what}: {got:?} is not {expected:?}"
    );
}
