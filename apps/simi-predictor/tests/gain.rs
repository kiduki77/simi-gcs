//! `predictor_gain_on_heldout_rounds`, the plan's G6-21 measurement on the sim PC, run with
//! `cargo test --release -p simi-predictor --test gain -- --include-ignored --nocapture`.
//!
//! Round A is three neighbouring `public_pistachio_oblique` strips. Round B holds the middle strip
//! out. The test runs the helper on both and prints how the predictor's errors move on the
//! regions the held-out photos saw, next to the view count a geometry-only map has there. No
//! reconstruction ground truth exists on this PC, so this measures whether the predictor answers
//! the lost strip where geometry still counts a region covered, not reconstruction gain. It
//! asserts only that both rounds score enough regions. Environment as in `gpu.rs`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use capture_quality::{PredictorOutcome, PredictorParams, PredictorRequest, PredictorResult};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const TEMPLATE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/export/reference/pistachio_request.json"
);
const STRIPS: [std::ops::RangeInclusive<u32>; 3] = [88..=95, 97..=104, 108..=115];
const HELD_OUT: usize = 1;
const CELL_M: f64 = 5.0;
const MARGIN_M: f64 = 40.0;
/// The `min_views` target of the field analysis tests' capture plan.
const MIN_VIEWS: usize = 3;
const MIN_COMPARED: usize = 100;

struct Photo {
    path: String,
    lat: f64,
    lon: f64,
    h: f64,
    above_ground: f64,
    yaw_deg: f64,
    pitch_deg: f64,
    /// `tan` of the half field of view across and along the image.
    half_tan: (f64, f64),
}

fn env_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("{name} is set")));
    assert!(dir.is_dir(), "{name}: {} is a directory", dir.display());
    dir
}

fn xmp(bytes: &[u8], key: &str) -> f64 {
    let tag = format!("drone-dji:{key}=\"");
    let start = bytes
        .windows(tag.len())
        .position(|w| w == tag.as_bytes())
        .unwrap_or_else(|| panic!("{key} in the XMP"))
        + tag.len();
    let end = start + bytes[start..].iter().position(|b| *b == b'"').unwrap();
    std::str::from_utf8(&bytes[start..end])
        .unwrap()
        .parse()
        .unwrap()
}

fn photo(archive: &Path, path: String) -> (Photo, String) {
    let bytes = std::fs::read(archive.join(&path)).unwrap();
    let exif = exif::Reader::new()
        .read_from_container(&mut std::io::Cursor::new(&bytes))
        .unwrap();
    let field = |tag| {
        exif.get_field(tag, exif::In::PRIMARY)
            .unwrap_or_else(|| panic!("{tag} in {path}"))
    };
    let degrees = |tag, reference, negative: &str| {
        let exif::Value::Rational(v) = &field(reference).value else {
            panic!("{reference} is rational")
        };
        let d = v[0].to_f64() + v[1].to_f64() / 60.0 + v[2].to_f64() / 3600.0;
        if field(tag).display_value().to_string() == negative {
            -d
        } else {
            d
        }
    };
    let lat = degrees(exif::Tag::GPSLatitudeRef, exif::Tag::GPSLatitude, "S");
    let lon = degrees(exif::Tag::GPSLongitudeRef, exif::Tag::GPSLongitude, "W");
    let exif::Value::Rational(h) = &field(exif::Tag::GPSAltitude).value else {
        panic!("altitude is rational")
    };
    let uint = |tag| field(tag).value.get_uint(0).unwrap();
    let (width, height) = (
        f64::from(uint(exif::Tag::PixelXDimension)),
        f64::from(uint(exif::Tag::PixelYDimension)),
    );
    let across = 18.0 / f64::from(uint(exif::Tag::FocalLengthIn35mmFilm));
    let digest = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    (
        Photo {
            path,
            lat,
            lon,
            h: h[0].to_f64(),
            above_ground: xmp(&bytes, "RelativeAltitude"),
            yaw_deg: xmp(&bytes, "GimbalYawDegree"),
            pitch_deg: xmp(&bytes, "GimbalPitchDegree"),
            half_tan: (across, across * height / width),
        },
        digest,
    )
}

/// East and north metres from `origin` on the local tangent plane.
fn local(origin: (f64, f64), lat: f64, lon: f64) -> (f64, f64) {
    (
        (lon - origin.1) * 111_320.0 * origin.0.to_radians().cos(),
        (lat - origin.0) * 111_132.0,
    )
}

/// The photo sees a ground point when it projects inside the frame of a pinhole camera at the
/// gimbal's yaw and pitch, with no roll.
fn sees(photo: &Photo, origin: (f64, f64), at: (f64, f64)) -> bool {
    let (ce, cn) = local(origin, photo.lat, photo.lon);
    let d = [at.0 - ce, at.1 - cn, -photo.above_ground];
    let (yaw, pitch) = (photo.yaw_deg.to_radians(), photo.pitch_deg.to_radians());
    let forward = [
        pitch.cos() * yaw.sin(),
        pitch.cos() * yaw.cos(),
        pitch.sin(),
    ];
    let right = [yaw.cos(), -yaw.sin(), 0.0];
    let up = [
        right[1] * forward[2] - right[2] * forward[1],
        right[2] * forward[0] - right[0] * forward[2],
        right[0] * forward[1] - right[1] * forward[0],
    ];
    let dot = |a: [f64; 3]| a[0] * d[0] + a[1] * d[1] + a[2] * d[2];
    let z = dot(forward);
    z > 0.0 && (dot(right) / z).abs() <= photo.half_tan.0 && (dot(up) / z).abs() <= photo.half_tan.1
}

fn run(request: &Value, archive: &Path, models: &Path) -> HashMap<u32, f64> {
    let work = tempfile::TempDir::new().unwrap();
    std::fs::write(
        work.path().join("request.json"),
        serde_json::to_vec(request).unwrap(),
    )
    .unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_simi-predictor"))
        .arg("--dir")
        .arg(work.path())
        .arg("--archive-root")
        .arg(archive)
        .arg("--models")
        .arg(models)
        .status()
        .unwrap();
    let outcome: PredictorOutcome =
        serde_json::from_slice(&std::fs::read(work.path().join("outcome.json")).unwrap()).unwrap();
    assert!(status.success(), "exit {status}: {:?}", outcome.result);
    let PredictorResult::Ok { regions, .. } = outcome.result else {
        panic!("{:?}", outcome.result);
    };
    regions
        .into_iter()
        .filter_map(|r| Some((r.id, r.error?)))
        .collect()
}

/// The chance that a random `positive` value exceeds a random `negative` one, ties half.
fn auc(positive: &[f64], negative: &[f64]) -> f64 {
    let wins: f64 = positive
        .iter()
        .flat_map(|p| {
            negative.iter().map(move |n| match p.total_cmp(n) {
                std::cmp::Ordering::Greater => 1.0,
                std::cmp::Ordering::Equal => 0.5,
                std::cmp::Ordering::Less => 0.0,
            })
        })
        .sum();
    wins / (positive.len() * negative.len()) as f64
}

fn mean(values: &[f64]) -> f64 {
    values.iter().sum::<f64>() / values.len() as f64
}

#[test]
#[ignore = "needs the sim PC GPU, SIMI_PREDICTOR_MODELS and SIMI_PISTACHIO_ROOT"]
fn predictor_gain_on_heldout_rounds() {
    let models = env_dir("SIMI_PREDICTOR_MODELS");
    let archive = env_dir("SIMI_PISTACHIO_ROOT");
    let mut template: Value = serde_json::from_slice(&std::fs::read(TEMPLATE).unwrap()).unwrap();
    let table = PredictorParams::v1();
    template["models"] = serde_json::to_value(&table.models).unwrap();
    template["level"] = serde_json::to_value(table.levels[0]).unwrap();
    let record = template["images"][0]["record"].clone();

    let mut photos = Vec::new();
    let mut images = Vec::new();
    for (strip, numbers) in STRIPS.iter().enumerate() {
        for n in numbers.clone() {
            let (photo, digest) = photo(&archive, format!("oblique/DJI_{n:04}.JPG"));
            let mut record = record.clone();
            record["image"] = json!({"name": photo.path, "sha256": digest});
            record["seq"] = json!(images.len() + 1);
            record["position"]["lat_deg"] = json!(photo.lat);
            record["position"]["lon_deg"] = json!(photo.lon);
            record["position"]["h_ellipsoid_m"] = json!(photo.h);
            record["position"]["alt_amsl_m"] = json!(photo.h);
            images.push((strip, json!({"path": photo.path, "record": record})));
            photos.push((strip, photo));
        }
    }
    let n = photos.len() as f64;
    let origin = (
        photos.iter().map(|(_, p)| p.lat).sum::<f64>() / n,
        photos.iter().map(|(_, p)| p.lon).sum::<f64>() / n,
    );
    let ground = photos
        .iter()
        .map(|(_, p)| p.h - p.above_ground)
        .sum::<f64>()
        / n;
    let dlat = CELL_M / 111_132.0;
    let dlon = CELL_M / (111_320.0 * origin.0.to_radians().cos());
    let lats = photos.iter().map(|(_, p)| p.lat);
    let lons = photos.iter().map(|(_, p)| p.lon);
    let (lat0, lat1) = (
        lats.clone().fold(f64::MAX, f64::min),
        lats.fold(f64::MIN, f64::max),
    );
    let (lon0, lon1) = (
        lons.clone().fold(f64::MAX, f64::min),
        lons.fold(f64::MIN, f64::max),
    );
    let margin = MARGIN_M / CELL_M;
    let mut regions = Vec::new();
    let mut lat = lat0 - margin * dlat;
    while lat < lat1 + margin * dlat {
        let mut lon = lon0 - margin * dlon;
        while lon < lon1 + margin * dlon {
            regions.push((regions.len() as u32, lat, lon));
            lon += dlon;
        }
        lat += dlat;
    }
    let region_json: Vec<Value> = regions
        .iter()
        .map(|(id, lat, lon)| {
            json!({"id": id, "at": {"lat": lat, "lon": lon},
                   "ground_h_ellipsoid_m": ground, "size_m": CELL_M})
        })
        .collect();
    let request = |keep: &dyn Fn(usize) -> bool| {
        let mut request = template.clone();
        request["images"] = images
            .iter()
            .filter(|(strip, _)| keep(*strip))
            .map(|(_, image)| image.clone())
            .collect();
        request["regions"] = json!(region_json);
        serde_json::from_value::<PredictorRequest>(request.clone()).expect("a valid request");
        request
    };
    let full = request(&|_| true);
    let held_out = request(&|strip| strip != HELD_OUT);

    let a = run(&full, &archive, &models);
    let b = run(&held_out, &archive, &models);

    let (mut held, mut other) = (Vec::new(), Vec::new());
    for (id, lat, lon) in &regions {
        let (Some(ea), Some(eb)) = (a.get(id), b.get(id)) else {
            continue;
        };
        let at = local(origin, *lat, *lon);
        let seen = |keep: &dyn Fn(usize) -> bool| {
            photos
                .iter()
                .filter(|(strip, photo)| keep(*strip) && sees(photo, origin, at))
                .count()
        };
        let views_b = seen(&|strip| strip != HELD_OUT);
        if views_b < MIN_VIEWS {
            continue;
        }
        let row = (*ea, *eb, views_b as f64);
        if seen(&|strip| strip == HELD_OUT) > 0 {
            held.push(row);
        } else {
            other.push(row);
        }
    }
    assert!(
        held.len() + other.len() >= MIN_COMPARED && !held.is_empty() && !other.is_empty(),
        "regions compared: {} held out, {} other",
        held.len(),
        other.len()
    );
    let column = |rows: &[(f64, f64, f64)], f: fn(&(f64, f64, f64)) -> f64| {
        rows.iter().map(f).collect::<Vec<_>>()
    };
    let rise = |r: &(f64, f64, f64)| r.1 - r.0;
    println!(
        "photos A {}, B {}; regions scored in both with at least {MIN_VIEWS} geometry views in B: \
         {} the held-out strip saw, {} it did not",
        photos.len(),
        photos.iter().filter(|(s, _)| *s != HELD_OUT).count(),
        held.len(),
        other.len()
    );
    println!(
        "mean error A {:.4} / {:.4}, B {:.4} / {:.4} (held out / other)",
        mean(&column(&held, |r| r.0)),
        mean(&column(&other, |r| r.0)),
        mean(&column(&held, |r| r.1)),
        mean(&column(&other, |r| r.1)),
    );
    println!(
        "mean error rise A to B {:.4} held out, {:.4} other; AUC of the rise {:.3}",
        mean(&column(&held, rise)),
        mean(&column(&other, rise)),
        auc(&column(&held, rise), &column(&other, rise)),
    );
    println!(
        "AUC of the error A {:.3}, B {:.3}; AUC of fewer geometry views in B {:.3}",
        auc(&column(&held, |r| r.0), &column(&other, |r| r.0)),
        auc(&column(&held, |r| r.1), &column(&other, |r| r.1)),
        auc(&column(&held, |r| -r.2), &column(&other, |r| -r.2)),
    );
}
