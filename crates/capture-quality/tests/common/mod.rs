//! A synthetic nadir survey over flat ground, the sparse model COLMAP would make of it, and an
//! independent camera model to check what a reshoot request would see.
#![allow(dead_code)]

use capture_quality::colmap::{CameraModel, RegisteredImage, SparseCamera, SparsePoint};
use capture_quality::{GroundModel, RequestHeader, SparseModel};
use record_api::archive::ManifestSortie;
use record_api::capture::{
    CalibrationBasis, CalibrationFile, CameraModel as CalibrationModel, CameraRef,
    CaptureConfidence, CaptureProfileTag, CaptureRecord, CaptureSet, CaptureTime, Exposure,
    GimbalFrame, GimbalQ, ImageRef, MeasuredAttitude, MeasuredPosition, Motion, PositionFix,
    ShutterKind, TimeSource, TriggerSource,
};
use simi_geo::drone::{
    Distortion, Geodetic, GimbalFrame as GeoGimbalFrame, GimbalState, Intrinsics, LocalNed,
    Mounting, Platform, UnitQuat, VehicleState, camera_pose,
};
use simi_geo::{LonLat, Utmk, ValidPolygon, from_utmk, to_utmk};
use world_api::CaptureTargets;
use world_api::reshoot::{
    GeoPoint3, RequestSource, ReshootBasis, ReshootBudget, ReshootCamera, ReshootExposure,
    ReshootRequest, ReshootRequestId,
};

pub const GROUND_H: f64 = 50.0;
pub const AGL: f64 = 60.0;
pub const WIDTH_PX: u32 = 4000;
pub const HEIGHT_PX: u32 = 3000;
pub const FOCAL_PX: f64 = 8.8 / 13.2 * 4000.0;
/// Flight lines run east, 54 m apart (40 % side overlap at 60 m), over a 200 m by 120 m site.
pub const LINES_Y: [f64; 4] = [-27.0, 27.0, 81.0, 135.0];
pub const PHOTO_SPACING_M: f64 = 13.5;
pub const SITE_W: f64 = 200.0;
pub const SITE_H: f64 = 120.0;
/// Without line 2, nothing sees the ground 72 m to 90 m north of the site's south edge.
pub const GAP_LINE: usize = 2;
pub const GAP_Y: (f64, f64) = (72.0, 90.0);

pub fn origin() -> Utmk {
    to_utmk(LonLat {
        lon: 127.38,
        lat: 36.35,
    })
}

pub fn at(x: f64, y: f64) -> Utmk {
    let o = origin();
    Utmk {
        x: o.x + x,
        y: o.y + y,
    }
}

pub fn lonlat(x: f64, y: f64) -> LonLat {
    from_utmk(at(x, y))
}

pub fn site() -> ValidPolygon {
    ValidPolygon::from_ring(vec![
        lonlat(0.0, 0.0),
        lonlat(SITE_W, 0.0),
        lonlat(SITE_W, SITE_H),
        lonlat(0.0, SITE_H),
    ])
    .expect("site is a valid polygon")
}

pub fn targets() -> CaptureTargets {
    CaptureTargets {
        gsd_m_per_px: 0.025,
        front_overlap: 0.8,
        side_overlap: 0.4,
        min_views: 3,
        stereo_angle_deg: (8.0, 60.0),
    }
}

pub struct Flat;

impl GroundModel for Flat {
    fn height_ellipsoid_m(&self, _at: LonLat) -> Option<f64> {
        Some(GROUND_H)
    }
}

/// `[w, x, y, z]` of yaw `heading` then pitch: the earth-frame gimbal looking along `heading`,
/// `pitch` below the horizon when negative.
pub fn look_q(heading_deg: f64, pitch_deg: f64) -> [f64; 4] {
    let (sp, cp) = (heading_deg.to_radians() / 2.0).sin_cos();
    let (st, ct) = (pitch_deg.to_radians() / 2.0).sin_cos();
    [cp * ct, -sp * st, cp * st, sp * ct]
}

pub fn calibration() -> CalibrationFile {
    CalibrationFile {
        name: "cam-a@1".into(),
        part_id: "cam-a".into(),
        revision: 1,
        basis: CalibrationBasis::CatalogNominal,
        model: CalibrationModel::Pinhole,
        image_width_px: WIDTH_PX,
        image_height_px: HEIGHT_PX,
        fx_px: FOCAL_PX,
        fy_px: FOCAL_PX,
        cx_px: (f64::from(WIDTH_PX) - 1.0) / 2.0,
        cy_px: (f64::from(HEIGHT_PX) - 1.0) / 2.0,
        k: [0.0; 3],
        p: [0.0; 2],
        shutter: ShutterKind::Global,
    }
}

pub fn record(
    name: &str,
    seq: u32,
    x: f64,
    y: f64,
    heading_deg: f64,
    pitch_deg: f64,
) -> CaptureRecord {
    let p = lonlat(x, y);
    let (sy, cy) = (heading_deg.to_radians() / 2.0).sin_cos();
    CaptureRecord {
        image: ImageRef {
            name: name.into(),
            sha256: "0".repeat(64),
        },
        sortie: ManifestSortie {
            device_id: "dev-1".into(),
            sortie_id: "s-1".into(),
            generation: 1,
        },
        seq,
        trigger: TriggerSource::CameraFeedback { fc_seq: seq },
        time: Some(CaptureTime {
            utc_ns: 1_766_000_000_000_000_000 + i64::from(seq) * 1_000_000_000,
            source: TimeSource::GnssPps,
            sigma_ms: 1.0,
        }),
        position: Some(MeasuredPosition {
            lat_deg: p.lat,
            lon_deg: p.lon,
            h_ellipsoid_m: GROUND_H + AGL,
            alt_amsl_m: GROUND_H + AGL - 25.0,
            sigma_h_m: 0.02,
            sigma_v_m: 0.03,
            fix: PositionFix::RtkFixed,
        }),
        attitude: Some(MeasuredAttitude {
            vehicle_q: [cy, 0.0, 0.0, sy],
            gimbal: Some(GimbalQ {
                q: look_q(heading_deg, pitch_deg),
                frame: GimbalFrame::Earth,
            }),
            sigma_deg: 0.5,
        }),
        camera: Some(CameraRef {
            part_id: "cam-a".into(),
            revision: 1,
            serial: None,
            calibration: "cam-a@1".into(),
        }),
        exposure: Exposure {
            shutter_s: Some(0.001),
            iso: Some(100),
            aperture: Some(5.6),
            focus_m: None,
        },
        motion: Motion {
            speed_mps: Some(5.0),
            est_blur_px: Some(0.2),
            distance_m: None,
            distance_basis: None,
        },
        profile: Some(CaptureProfileTag::Nadir),
        plan_point: None,
        confidence: CaptureConfidence {
            table: 1,
            pose: 0.95,
            time: 0.95,
            image: 0.95,
            overall: 0.95,
            reasons: Vec::new(),
        },
    }
}

pub fn line_name(line: usize, n: usize) -> String {
    format!("s1/L{line}_{n:02}.jpg")
}

/// The survey's photos, line by line, leaving out the lines `skip` names.
pub fn survey(skip: &[usize]) -> CaptureSet {
    let mut records = Vec::new();
    let mut seq = 0;
    for (line, &y) in LINES_Y.iter().enumerate() {
        for n in 0..24 {
            seq += 1;
            if skip.contains(&line) {
                continue;
            }
            let x = -60.0 + n as f64 * PHOTO_SPACING_M;
            records.push(record(&line_name(line, n), seq, x, y, 90.0, -90.0));
        }
    }
    CaptureSet {
        records,
        calibrations: vec![calibration()],
    }
}

pub fn header() -> RequestHeader {
    RequestHeader {
        id: ReshootRequestId::from_uuid(uuid::Uuid::from_u128(
            0x0123_4567_89ab_4def_8123_4567_89ab_cdef,
        )),
        world: None,
        capture: serde_json::from_value(serde_json::json!("site-a.capture-1")).unwrap(),
        round: 1,
        created_at: 1_766_000_000_000,
        source: RequestSource::GcsField {
            gcs: "gcs-1".into(),
            sorties: vec!["s-1".into()],
        },
        basis: ReshootBasis {
            camera: ReshootCamera {
                label: "cam-a".into(),
                sensor_width_mm: 13.2,
                sensor_height_mm: 9.9,
                focal_length_mm: 8.8,
                image_width_px: WIDTH_PX,
                image_height_px: HEIGHT_PX,
            },
            exposure: ReshootExposure {
                shutter_max_s: 0.001,
                iso_max: 800,
            },
            targets: targets(),
        },
    }
}

pub fn budget() -> ReshootBudget {
    ReshootBudget {
        max_images: 500,
        max_path_m: 5_000.0,
        max_time_s: 1_200.0,
        alt_agl_m: (20.0, 120.0),
    }
}

fn site_frame() -> LocalNed {
    let o = lonlat(0.0, 0.0);
    LocalNed::new(Geodetic::new(o.lat, o.lon, GROUND_H).unwrap())
}

/// What COLMAP would register of `set`: every photo `registered` accepts, its centre in a model
/// frame 0.1 times the size, turned 30 degrees and shifted, and ground points every 5 m seen by
/// the registered photos whose footprint holds them.
pub fn sparse(set: &CaptureSet, registered: impl Fn(&str) -> bool) -> SparseModel {
    let frame = site_frame();
    let (s, theta, shift) = (0.1, 30f64.to_radians(), [5.0, -3.0, 2.0]);
    let model = |ned: [f64; 3]| {
        let (sin, cos) = theta.sin_cos();
        [
            s * (cos * ned[0] - sin * ned[1]) + shift[0],
            s * (sin * ned[0] + cos * ned[1]) + shift[1],
            s * ned[2] + shift[2],
        ]
    };
    let mut images = Vec::new();
    let mut footprints = Vec::new();
    for (n, r) in set.records.iter().enumerate() {
        if !registered(&r.image.name) {
            continue;
        }
        let p = r.position.unwrap();
        let ned = frame.to_ned(Geodetic::new(p.lat_deg, p.lon_deg, p.h_ellipsoid_m).unwrap());
        let c = model(ned);
        let id = n as u32 + 1;
        images.push(RegisteredImage {
            id,
            name: r.image.name.clone(),
            camera_id: 1,
            q: [1.0, 0.0, 0.0, 0.0],
            t: [-c[0], -c[1], -c[2]],
            observations: 0,
        });
        let xy = to_utmk(LonLat {
            lon: p.lon_deg,
            lat: p.lat_deg,
        });
        footprints.push((id, xy));
    }
    let mut points = Vec::new();
    let mut y = -20.0;
    while y <= SITE_H + 20.0 {
        let mut x = -20.0;
        while x <= SITE_W + 20.0 {
            let g = at(x, y);
            let track: Vec<u32> = footprints
                .iter()
                .filter(|(_, c)| (g.x - c.x).abs() <= 30.0 && (g.y - c.y).abs() <= 42.0)
                .map(|(id, _)| *id)
                .collect();
            if track.len() >= 2 {
                let ll = from_utmk(g);
                let ned = frame.to_ned(Geodetic::new(ll.lat, ll.lon, GROUND_H).unwrap());
                points.push(SparsePoint {
                    id: points.len() as u64 + 1,
                    xyz: model(ned),
                    error_px: 0.4,
                    track,
                });
            }
            x += 5.0;
        }
        y += 5.0;
    }
    SparseModel {
        cameras: vec![SparseCamera {
            id: 1,
            model: CameraModel::Pinhole,
            width: u64::from(WIDTH_PX),
            height: u64::from(HEIGHT_PX),
            params: vec![FOCAL_PX, FOCAL_PX, 1999.5, 1499.5],
        }],
        images,
        points,
    }
}

/// One photo the request would take: where and looking where.
#[derive(Debug, Clone, Copy)]
pub struct Shot {
    pub position: GeoPoint3,
    pub heading_deg: f64,
    pub pitch_deg: f64,
}

/// A view is photographed at its point; a strip every `spacing_m` from its start.
pub fn shots(target: &world_api::reshoot::ReshootTarget) -> Vec<Shot> {
    let mut shots: Vec<Shot> = target
        .views
        .iter()
        .map(|v| Shot {
            position: v.position,
            heading_deg: v.look.heading_deg,
            pitch_deg: v.look.pitch_deg,
        })
        .collect();
    for strip in &target.strips {
        let a = to_utmk(LonLat {
            lon: strip.start.lon,
            lat: strip.start.lat,
        });
        let b = to_utmk(LonLat {
            lon: strip.end.lon,
            lat: strip.end.lat,
        });
        let len = (b.x - a.x).hypot(b.y - a.y);
        let heading = (b.x - a.x).atan2(b.y - a.y).to_degrees().rem_euclid(360.0);
        let count = (len / strip.spacing_m).floor() as usize + 1;
        for n in 0..count {
            let f = n as f64 * strip.spacing_m / len;
            let p = from_utmk(Utmk {
                x: a.x + f * (b.x - a.x),
                y: a.y + f * (b.y - a.y),
            });
            shots.push(Shot {
                position: GeoPoint3 {
                    lat: p.lat,
                    lon: p.lon,
                    h_ellipsoid_m: strip.start.h_ellipsoid_m.max(strip.end.h_ellipsoid_m),
                },
                heading_deg: heading,
                pitch_deg: strip.gimbal_pitch_deg,
            });
        }
    }
    shots
}

/// The unit vectors from `point` to each shot that sees it, in the shot camera's own model.
pub fn sightings(shots: &[Shot], point: GeoPoint3, camera: &ReshootCamera) -> Vec<[f64; 3]> {
    let fx = camera.focal_length_mm / camera.sensor_width_mm * f64::from(camera.image_width_px);
    let fy = camera.focal_length_mm / camera.sensor_height_mm * f64::from(camera.image_height_px);
    let (w, h) = (camera.image_width_px, camera.image_height_px);
    let intr = Intrinsics::new(
        w,
        h,
        fx,
        fy,
        (f64::from(w) - 1.0) / 2.0,
        (f64::from(h) - 1.0) / 2.0,
        Distortion::default(),
    )
    .unwrap();
    let target = Geodetic::new(point.lat, point.lon, point.h_ellipsoid_m).unwrap();
    let frame = LocalNed::new(target);
    shots
        .iter()
        .filter_map(|shot| {
            let position = Geodetic::new(
                shot.position.lat,
                shot.position.lon,
                shot.position.h_ellipsoid_m,
            )
            .unwrap();
            let pose = camera_pose(&Platform {
                vehicle: VehicleState {
                    position,
                    q_body_to_ned: UnitQuat::IDENTITY,
                },
                gimbal: GimbalState {
                    q: UnitQuat::new(look_q(shot.heading_deg, shot.pitch_deg)).unwrap(),
                    frame: GeoGimbalFrame::Earth,
                },
                mounting: Mounting::default(),
            })
            .unwrap();
            let (u, v) = pose.project(&intr, target)?;
            let inside = (0.0..f64::from(w)).contains(&u) && (0.0..f64::from(h)).contains(&v);
            inside.then(|| {
                let d = frame.to_ned(position);
                let n = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
                [d[0] / n, d[1] / n, d[2] / n]
            })
        })
        .collect()
}

pub fn angle_deg(a: [f64; 3], b: [f64; 3]) -> f64 {
    (a[0] * b[0] + a[1] * b[1] + a[2] * b[2])
        .clamp(-1.0, 1.0)
        .acos()
        .to_degrees()
}

/// Photos, path and time as G4-34 counts them: a view is a 4 m pass along its heading with a
/// photo every 2 m; a strip one photo every `spacing_m` (at least 2 m); the path runs through
/// every pass end in request order at 5 m/s.
pub fn spend(request: &ReshootRequest) -> (u64, f64, f64) {
    let mut images = 0u64;
    let mut route: Vec<Utmk> = Vec::new();
    for target in &request.targets {
        for v in &target.views {
            let c = to_utmk(LonLat {
                lon: v.position.lon,
                lat: v.position.lat,
            });
            let (s, co) = v.look.heading_deg.to_radians().sin_cos();
            route.push(Utmk {
                x: c.x - 2.0 * s,
                y: c.y - 2.0 * co,
            });
            route.push(Utmk {
                x: c.x + 2.0 * s,
                y: c.y + 2.0 * co,
            });
            images += 3;
        }
        for strip in &target.strips {
            let a = to_utmk(LonLat {
                lon: strip.start.lon,
                lat: strip.start.lat,
            });
            let b = to_utmk(LonLat {
                lon: strip.end.lon,
                lat: strip.end.lat,
            });
            images += ((b.x - a.x).hypot(b.y - a.y) / strip.spacing_m.max(2.0)).floor() as u64 + 1;
            route.push(a);
            route.push(b);
        }
    }
    let path: f64 = route
        .windows(2)
        .map(|p| (p[1].x - p[0].x).hypot(p[1].y - p[0].y))
        .sum();
    (images, path, path / 5.0)
}

/// Whether the target's region holds the point `(x, y)` metres from the site's south-west corner.
pub fn region_holds(target: &world_api::reshoot::ReshootTarget, x: f64, y: f64) -> bool {
    let ring: Vec<LonLat> = target
        .region
        .iter()
        .map(|p| LonLat {
            lon: p.lon,
            lat: p.lat,
        })
        .collect();
    ValidPolygon::from_ring(ring).unwrap().covers(at(x, y))
}
