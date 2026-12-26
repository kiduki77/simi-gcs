//! G6-21 helper binary rows P2, P10, P14 and P23 of `designs/G6-21.md`, against the built
//! `simi-predictor` with small fake model files whose sha256s the request pins.
//!
//! `predictor.yml` runs these on ubuntu, where the CUDA execution provider cannot register. Each
//! run also hides every CUDA device, so a machine with a GPU answers the same way.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use capture_quality::{
    ModelPins, PredictorLevel, PredictorOutcome, PredictorRequest, PredictorResult, RequestImage,
    RequestRegion,
};
use record_api::capture::CaptureRecord;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use world_api::reshoot::GeoPoint;

const PHOTO: &str = "3-0000000000000001/3-20261208T101500Z/g1/photos/0001.jpg";
const MODELS: [&str; 3] = ["backbone.onnx", "dino.onnx", "head.onnx"];

fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn record(sha256: &str) -> CaptureRecord {
    serde_json::from_value(json!({
        "image": { "name": "photos/0001.jpg", "sha256": sha256 },
        "sortie": {
            "device_id": "3-0000000000000001",
            "sortie_id": "3-20261208T101500Z",
            "generation": 1,
        },
        "seq": 1,
        "trigger": { "kind": "exif_only" },
        "time": null,
        "position": {
            "lat_deg": 37.5, "lon_deg": 127.0, "h_ellipsoid_m": 105.0, "alt_amsl_m": 80.0,
            "sigma_h_m": 0.02, "sigma_v_m": 0.04, "fix": "rtk_fixed",
        },
        "attitude": { "vehicle_q": [1.0, 0.0, 0.0, 0.0], "gimbal": null, "sigma_deg": 1.0 },
        "camera": null,
        "exposure": { "shutter_s": null, "iso": null, "aperture": null, "focus_m": null },
        "motion": {
            "speed_mps": null, "est_blur_px": null, "distance_m": null, "distance_basis": null,
        },
        "profile": null,
        "plan_point": null,
        "confidence": {
            "table": 1, "pose": 1.0, "time": 1.0, "image": 1.0, "overall": 1.0, "reasons": [],
        },
    }))
    .unwrap()
}

/// `<tmp>/archive` with one photo, `<tmp>/models` with three fake models, `<tmp>/work/predictor`
/// for the helper, and `<tmp>/cwd` it runs in.
struct Rig {
    tmp: TempDir,
}

impl Rig {
    fn new() -> Rig {
        let tmp = TempDir::new().unwrap();
        let photo = tmp.path().join("archive").join(PHOTO);
        std::fs::create_dir_all(photo.parent().unwrap()).unwrap();
        std::fs::write(&photo, b"\xff\xd8 a photo \xff\xd9").unwrap();
        let models = tmp.path().join("models");
        std::fs::create_dir_all(&models).unwrap();
        for name in MODELS {
            std::fs::write(models.join(name), format!("fake {name}")).unwrap();
        }
        std::fs::create_dir_all(tmp.path().join("work/predictor")).unwrap();
        std::fs::write(tmp.path().join("work/database.db"), b"COLMAP's").unwrap();
        std::fs::create_dir_all(tmp.path().join("cwd")).unwrap();
        Rig { tmp }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.tmp.path().join(rel)
    }

    fn dir(&self) -> PathBuf {
        self.path("work/predictor")
    }

    fn pins(&self) -> ModelPins {
        let pin = |name: &str| sha_hex(&std::fs::read(self.path("models").join(name)).unwrap());
        ModelPins {
            backbone: pin("backbone.onnx"),
            dino: pin("dino.onnx"),
            head: pin("head.onnx"),
        }
    }

    fn request(&self) -> PredictorRequest {
        let photo = std::fs::read(self.path("archive").join(PHOTO)).unwrap();
        PredictorRequest {
            version: 1,
            attempt: 4,
            models: self.pins(),
            level: PredictorLevel {
                long_edge_px: 518,
                views_per_chunk: 16,
                vram_bytes: 6 << 30,
                s_per_photo: 1.0,
            },
            images: vec![RequestImage {
                path: PHOTO.to_owned(),
                record: record(&sha_hex(&photo)),
            }],
            regions: vec![RequestRegion {
                id: 1,
                at: GeoPoint {
                    lat: 37.5,
                    lon: 127.0,
                },
                ground_h_ellipsoid_m: 55.0,
                size_m: 10.0,
            }],
        }
    }

    /// Writes `request` as `request.json` and runs the helper on it.
    fn run(&self, request: &Value) -> (ExitStatus, Option<PredictorOutcome>) {
        let _ = std::fs::remove_file(self.dir().join("outcome.json"));
        std::fs::write(
            self.dir().join("request.json"),
            serde_json::to_vec(request).unwrap(),
        )
        .unwrap();
        let status = Command::new(env!("CARGO_BIN_EXE_simi-predictor"))
            .arg("--dir")
            .arg(self.dir())
            .arg("--archive-root")
            .arg(self.path("archive"))
            .arg("--models")
            .arg(self.path("models"))
            .current_dir(self.path("cwd"))
            .env("CUDA_VISIBLE_DEVICES", "-1")
            .status()
            .unwrap();
        let outcome = std::fs::read(self.dir().join("outcome.json"))
            .ok()
            .map(|bytes| serde_json::from_slice(&bytes).unwrap());
        (status, outcome)
    }

    fn run_request(&self, request: &PredictorRequest) -> (ExitStatus, Option<PredictorOutcome>) {
        self.run(&serde_json::to_value(request).unwrap())
    }
}

/// Every file under `root` with its sha256, by path relative to `root`.
fn tree(root: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if path.is_dir() {
                out.insert(format!("{rel}/"), String::new());
                walk(root, &path, out);
            } else {
                out.insert(rel, sha_hex(&std::fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// The helper's answer. `attempt` is the request's when the request parses.
fn answered(run: (ExitStatus, Option<PredictorOutcome>), attempt: Option<u32>) -> PredictorResult {
    let (status, outcome) = run;
    let outcome = outcome.unwrap_or_else(|| panic!("no outcome.json; exit {status}"));
    assert_eq!(outcome.version, 1);
    if let Some(attempt) = attempt {
        assert_eq!(outcome.attempt, attempt, "the outcome echoes the attempt");
    }
    if !matches!(outcome.result, PredictorResult::Ok { .. }) {
        assert!(
            !status.success(),
            "exit 0 only for ok: {:?}",
            outcome.result
        );
    }
    outcome.result
}

// ---------------------------------------------------------------------------------------------
// P2.

#[test]
fn binary_refuses_cpu_execution() {
    let rig = Rig::new();
    let request = rig.request();
    let result = answered(rig.run_request(&request), Some(request.attempt));
    assert_eq!(
        result,
        PredictorResult::NoCuda,
        "no CUDA means no run, never a CPU session"
    );
}

// ---------------------------------------------------------------------------------------------
// P10.

#[test]
fn unpinned_model_never_runs() {
    for name in MODELS {
        let rig = Rig::new();
        let request = rig.request();
        std::fs::write(rig.path("models").join(name), b"another model").unwrap();
        let result = answered(rig.run_request(&request), Some(request.attempt));
        assert_eq!(
            result,
            PredictorResult::ModelMismatch {
                file: name.to_owned()
            },
            "{name}: the pin check runs before any CUDA call"
        );
    }

    let rig = Rig::new();
    let mut request = rig.request();
    request.models.head = "0".repeat(64);
    let result = answered(rig.run_request(&request), Some(request.attempt));
    assert_eq!(
        result,
        PredictorResult::ModelMismatch {
            file: "head.onnx".to_owned()
        },
        "a request pinning another model"
    );
}

// ---------------------------------------------------------------------------------------------
// P14.

#[test]
fn request_round_trip_and_writes_only_work_dir() {
    let rig = Rig::new();
    let request = rig.request();
    let text = serde_json::to_string(&request).unwrap();
    assert_eq!(
        serde_json::from_str::<PredictorRequest>(&text).unwrap(),
        request
    );
    let value = serde_json::to_value(&request).unwrap();
    assert_eq!(value["version"], 1);
    for (what, change) in [
        ("top", "extra"),
        ("level", "level.extra"),
        ("region", "regions.0.extra"),
        ("image", "images.0.extra"),
    ] {
        let mut unknown = value.clone();
        let mut at = &mut unknown;
        let mut keys = change.split('.').peekable();
        while let Some(key) = keys.next() {
            if keys.peek().is_none() {
                at[key] = json!(1);
            } else if let Ok(index) = key.parse::<usize>() {
                at = &mut at[index];
            } else {
                at = &mut at[key];
            }
        }
        assert!(
            serde_json::from_value::<PredictorRequest>(unknown.clone()).is_err(),
            "{what}: deny_unknown_fields"
        );
        let result = answered(rig.run(&unknown), None);
        assert!(
            matches!(result, PredictorResult::BadRequest { .. }),
            "{what}: {result:?}"
        );
    }
    let mut newer = value.clone();
    newer["version"] = json!(2);
    let result = answered(rig.run(&newer), None);
    assert!(
        matches!(result, PredictorResult::BadRequest { .. }),
        "an unknown version: {result:?}"
    );

    let before = tree(rig.tmp.path());
    let result = answered(rig.run_request(&request), Some(request.attempt));
    assert_eq!(result, PredictorResult::NoCuda);
    let after = tree(rig.tmp.path());
    let outside = |tree: &BTreeMap<String, String>| -> BTreeMap<String, String> {
        tree.iter()
            .filter(|(path, _)| !path.starts_with("work/predictor/"))
            .map(|(path, sha)| (path.clone(), sha.clone()))
            .collect()
    };
    assert_eq!(
        outside(&after),
        outside(&before),
        "nothing outside work/predictor/ changed"
    );
    let inside: Vec<&String> = after
        .keys()
        .filter(|path| path.starts_with("work/predictor/") && !path.ends_with('/'))
        .collect();
    assert_eq!(
        inside,
        ["work/predictor/outcome.json", "work/predictor/request.json"],
        "the helper leaves only its outcome"
    );
    assert_eq!(
        after["work/predictor/request.json"],
        sha_hex(&serde_json::to_vec(&serde_json::to_value(&request).unwrap()).unwrap()),
        "the request is not rewritten"
    );
}

// ---------------------------------------------------------------------------------------------
// P23.

#[test]
fn request_paths_outside_archive_are_refused() {
    let rig = Rig::new();
    let outside = rig.path("models/head.onnx");
    let outside = outside.to_string_lossy().into_owned();
    let paths = [
        outside.clone(),
        outside.replace('\\', "/"),
        "/etc/passwd".to_owned(),
        "C:/Windows/win.ini".to_owned(),
        "C:Windows/win.ini".to_owned(),
        "c:\\Windows\\win.ini".to_owned(),
        "\\\\server\\share\\0001.jpg".to_owned(),
        "//server/share/0001.jpg".to_owned(),
        "\\\\?\\C:\\Windows\\win.ini".to_owned(),
        "../models/head.onnx".to_owned(),
        "3-0000000000000001/../../models/head.onnx".to_owned(),
        "3-0000000000000001\\..\\..\\models\\head.onnx".to_owned(),
        "3-0000000000000001/3-20261208T101500Z/g1/photos/..".to_owned(),
    ];
    for path in paths {
        let mut request = rig.request();
        request.images[0].path = path.clone();
        // A mismatched pin too: the paths are checked before any model is hashed.
        request.models.backbone = "0".repeat(64);
        let result = answered(rig.run_request(&request), Some(request.attempt));
        assert!(
            matches!(result, PredictorResult::BadRequest { .. }),
            "{path}: {result:?}"
        );
    }
}
