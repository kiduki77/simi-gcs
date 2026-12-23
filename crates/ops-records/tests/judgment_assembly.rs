//! The whole capture judgment against the old Python engine (spec REC-13, REC-14): every old golden
//! scenario that reads none of the inputs Simi does not build yet, and a few group judgments. The
//! planner port answers what the old engine's planner answered, and the requests it gets must be
//! the ones the old engine sent. The fixture comes from `parity/fixtures/dump/judgment_assembly.py`.

use std::cell::RefCell;
use std::collections::BTreeSet;

use ops_records::judgment::assembly::judge;
use ops_records::judgment::geometry::{
    CameraMount, CaptureCamera, CapturePlan, GimbalAttitude, GimbalFrame, M_PER_DEG, PlanIntent,
    PlanStep, Polygon, Region, RegistrySource,
};
use ops_records::judgment::ground_surface::{GroundRaster, GroundSurface};
use ops_records::judgment::inputs::{
    FleetAnswer, FleetFlight, FleetPiece, FleetRequest, FlownPlan, JudgmentInputs, PlanUnit,
    Reflight, Reflights, ReinspectionFlight, ReinspectionPlanner, ReshootFlight, SortieFlight,
    SortieRef,
};
use ops_records::judgment::material::{
    BatterySample, GnssFix, PairingBasis, PathSample, PhotoPairing, ReachedItem, Shutter,
    ShutterPose, ShuttersUnavailable, SortieMaterial,
};
use ops_records::judgment::photo_pairing::{PhotoRef, ShutterRef, pair_photos};
use ops_records::judgment::vocabulary::{Georeferencing, GnssFixType, ReinspectionPlanReason};
use serde_json::Value;

fn fixture() -> Value {
    let path = format!(
        "{}/../../parity/fixtures/records/judgment_assembly.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn f(value: &Value) -> f64 {
    value
        .as_f64()
        .unwrap_or_else(|| panic!("{value} is not a number"))
}

fn lonlat(value: &Value) -> (f64, f64) {
    (f(&value[0]), f(&value[1]))
}

fn ring(value: &Value) -> Vec<(f64, f64)> {
    value.as_array().unwrap().iter().map(lonlat).collect()
}

fn sortie(value: &Value) -> SortieRef {
    SortieRef {
        device_id: value[0].as_str().unwrap().to_owned(),
        sortie_id: value[1].as_str().unwrap().to_owned(),
    }
}

fn raster(value: &Value) -> Option<GroundRaster> {
    if value.is_null() {
        return None;
    }
    let mut heights = Vec::new();
    for run in value["heights"].as_array().unwrap() {
        let h = run[0].as_f64().map_or(f32::NAN, |h| h as f32);
        heights.extend(std::iter::repeat_n(h, run[1].as_u64().unwrap() as usize));
    }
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

fn ground(value: &Value) -> Option<GroundSurface> {
    if value.is_null() {
        return None;
    }
    GroundSurface::new(raster(&value["dem"]), raster(&value["dsm"]))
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

fn gnss(value: &Value) -> Option<GnssFix> {
    (!value.is_null()).then(|| GnssFix {
        fix_type: value["fix_type"]
            .as_str()
            .map(|w| GnssFixType::from_word(w).unwrap()),
        h_acc_m: value["h_acc_m"].as_f64(),
        v_acc_m: value["v_acc_m"].as_f64(),
        satellites: value["satellites"].as_u64().map(|n| n as u32),
        hdop: value["hdop"].as_f64(),
    })
}

fn shutters(value: &Value) -> Result<Vec<Shutter>, ShuttersUnavailable> {
    match value.as_str() {
        Some("no_events_file") => Err(ShuttersUnavailable::NoEventsFile),
        Some("no_shutter_events") => Err(ShuttersUnavailable::NoShutterEvents),
        Some("no_clock") => Err(ShuttersUnavailable::NoClock),
        Some(_) => Err(ShuttersUnavailable::NoChannels),
        None => Ok(value
            .as_array()
            .unwrap()
            .iter()
            .map(|s| Shutter {
                number: s["number"].as_u64().unwrap() as u32,
                at_us: s["at_us"].as_i64().unwrap(),
                time_method: s["time_method"].as_str().map(str::to_owned),
                seq: s["seq"].as_i64(),
                pose: pose(&s["pose"]),
                gnss: gnss(&s["gnss"]),
            })
            .collect()),
    }
}

fn pairing(value: &Value) -> Option<PhotoPairing> {
    (!value.is_null()).then(|| PhotoPairing {
        paired: value["paired"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    p[0].as_u64().unwrap() as u32,
                    p[1].as_str().unwrap().to_owned(),
                )
            })
            .collect(),
        unpaired_photos: value["unpaired_photos"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p.as_str().unwrap().to_owned())
            .collect(),
        shutters_without_photo: value["shutters_without_photo"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n.as_u64().unwrap() as u32)
            .collect(),
        basis: match value["basis"].as_str().unwrap() {
            "onboard_link" => PairingBasis::OnboardLink,
            "time" => PairingBasis::Time,
            "order" => PairingBasis::Order,
            _ => PairingBasis::None,
        },
    })
}

fn material(value: &Value) -> SortieMaterial {
    let array = |key: &str| value[key].as_array().unwrap().iter();
    SortieMaterial {
        bundle_digest: value["bundle_digest"].as_str().unwrap().to_owned(),
        sysid: value["sysid"].as_u64().map(|n| n as u32),
        armed_at_us: value["armed_at_us"].as_i64().unwrap(),
        utc_fit: value["utc_fit"].as_bool().unwrap(),
        shutters: shutters(&value["shutters"]),
        path: array("path")
            .map(|p| PathSample {
                at_us: p["at_us"].as_i64().unwrap(),
                lat: f(&p["lat"]),
                lon: f(&p["lon"]),
                speed_m_s: p["speed_m_s"].as_f64(),
            })
            .collect(),
        gimbal_measured: value["gimbal_measured"].as_bool().unwrap(),
        gimbal_observed_rate_hz: value["gimbal_observed_rate_hz"].as_f64(),
        shutter_time_methods: array("shutter_time_methods")
            .map(|m| m.as_str().unwrap().to_owned())
            .collect::<BTreeSet<_>>(),
        shutter_seq_reported: value["shutter_seq_reported"].as_bool().unwrap(),
        photo_pairing: pairing(&value["photo_pairing"]),
        gnss_rtk_fixed_share: value["gnss_rtk_fixed_share"].as_f64(),
        battery: array("battery")
            .map(|b| BatterySample {
                at_us: b["at_us"].as_i64().unwrap(),
                remaining_pct: f(&b["remaining_pct"]),
            })
            .collect(),
        capture_file_total: value["capture_file_total"].as_u64().map(|n| n as u32),
        reached: array("reached")
            .map(|r| ReachedItem {
                at_us: r["at_us"].as_i64().unwrap(),
                seq: r["seq"].as_i64().unwrap(),
            })
            .collect(),
        arm_alt_amsl_m: value["arm_alt_amsl_m"].as_f64(),
    }
}

fn camera(value: &Value) -> Option<CaptureCamera> {
    (!value.is_null()).then(|| CaptureCamera {
        hfov_deg: f(&value["hfov_deg"]),
        vfov_deg: f(&value["vfov_deg"]),
        image_width_px: value["image_width_px"].as_u64().map(|w| w as u32),
        focal_length_mm: value["focal_length_mm"].as_f64(),
        mount: if value["mount"] == "fixed" {
            CameraMount::Fixed
        } else {
            CameraMount::Gimbal
        },
        source: if value["source"] == "registry_after_flight" {
            RegistrySource::RegistryAfterFlight
        } else {
            RegistrySource::Registry
        },
        vfov_assumed: value["vfov_assumed"].as_bool().unwrap(),
    })
}

fn step(value: &Value) -> PlanStep {
    let number = |key: &str| value[key].as_f64();
    match value["kind"].as_str().unwrap() {
        "waypoint" => {
            let p = &value["position"];
            match (p["lat"].as_f64(), p["lon"].as_f64(), p["alt_m"].as_f64()) {
                (Some(lat), Some(lon), Some(alt_m)) => PlanStep::Waypoint {
                    lat,
                    lon,
                    alt_m,
                    home_relative: p["altitude_reference"] == "relative_home",
                },
                _ => PlanStep::Other,
            }
        }
        "camera_trigger_distance" => PlanStep::TriggerDistance {
            distance_m: number("distance_m").unwrap_or(0.0),
        },
        "gimbal_pitch_yaw" => PlanStep::GimbalPitch {
            pitch_deg: number("pitch_deg"),
        },
        "change_speed" => PlanStep::ChangeSpeed {
            speed_m_s: number("speed_m_s"),
        },
        "do_jump" => PlanStep::DoJump,
        _ => PlanStep::Other,
    }
}

fn plan(value: &Value) -> Option<FlownPlan> {
    if value.is_null() {
        return None;
    }
    let survey = &value["survey"];
    let intent = (!survey.is_null()).then(|| PlanIntent {
        survey_id: survey["survey_id"].as_str().unwrap().to_owned(),
        target_gsd_m_per_px: f(&survey["target_gsd_m_per_px"]),
        front_overlap: f(&survey["front_overlap"]),
        side_overlap: f(&survey["side_overlap"]),
        gimbal_pitch_deg: f(&survey["gimbal_pitch_deg"]),
        line_first: survey["line_first"].as_i64().unwrap(),
        line_last: survey["line_last"].as_i64().unwrap(),
        line_total: survey["line_total"].as_i64().unwrap(),
        georeferencing: if survey["georeferencing"] == "rtk_no_gcp" {
            Georeferencing::RtkNoGcp
        } else {
            Georeferencing::Gcp
        },
    });
    let steps = value["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(step)
        .collect();
    Some(FlownPlan::new(
        CapturePlan {
            steps,
            intent,
            reinspection: false,
        },
        value["firmware"] == "ardupilot",
        value["payload_sha256"].as_str().unwrap().to_owned(),
        (!value["reinspects"].is_null()).then(|| sortie(&value["reinspects"])),
    ))
}

fn inputs(value: &Value) -> JudgmentInputs {
    let units = value["units"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| PlanUnit {
            sorties: u["sorties"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| SortieFlight {
                    sortie: sortie(&s["sortie"]),
                    material: material(&s["material"]),
                })
                .collect(),
            plan: plan(&u["plan"]),
            camera: camera(&u["camera"]),
        })
        .collect();
    let reflights = &value["reflights"];
    JudgmentInputs {
        sortie: sortie(&value["sortie"]),
        units,
        grouped: value["grouped"].as_bool().unwrap(),
        ground: ground(&value["ground"]),
        reinspection_layout: None,
        georeferencing: match value["georeferencing"].as_str() {
            Some("rtk_no_gcp") => Some(Georeferencing::RtkNoGcp),
            Some(_) => Some(Georeferencing::Gcp),
            None => None,
        },
        rtk_registered: value["rtk_registered"].as_bool().unwrap(),
        world_capture: false,
        reflights: (!reflights.is_null()).then(|| Reflights {
            total: reflights["total"].as_u64().unwrap() as usize,
            flights: reflights["flights"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| match r.get("unreadable_started_at_us") {
                    Some(at) => Reflight::Unreadable {
                        sortie: sortie(&r["sortie"]),
                        started_at_us: at.as_i64().unwrap(),
                    },
                    None => Reflight::Read(Box::new(ReinspectionFlight {
                        sortie: sortie(&r["sortie"]),
                        material: material(&r["material"]),
                        plan: plan(&r["plan"]),
                        camera: camera(&r["camera"]),
                        ground: ground(&r["ground"]),
                    })),
                })
                .collect(),
        }),
    }
}

/// Answers each port call with the old engine's answer, in call order, and keeps the requests
/// that differ from the old engine's.
struct Replay {
    route: Vec<Value>,
    fleet: Vec<Value>,
    calls: RefCell<(usize, usize)>,
    wrong: RefCell<Vec<String>>,
}

impl Replay {
    fn new(ports: &Value) -> Self {
        Self {
            route: ports["route"].as_array().unwrap().clone(),
            fleet: ports["fleet"].as_array().unwrap().clone(),
            calls: RefCell::new((0, 0)),
            wrong: RefCell::new(Vec::new()),
        }
    }

    fn compare(&self, what: &str, actual: &Value, expected: &Value) {
        let mut wrong = self.wrong.borrow_mut();
        diff(what, actual, expected, &mut wrong);
    }
}

fn pair(p: (f64, f64)) -> Value {
    serde_json::json!([p.0, p.1])
}

fn ring_json(ring: &[(f64, f64)]) -> Value {
    Value::Array(ring.iter().copied().map(pair).collect())
}

impl ReinspectionPlanner for Replay {
    fn route_minutes(&self, ring: &[(f64, f64)], flight: &ReshootFlight) -> Option<f64> {
        let index = self.calls.borrow().0;
        self.calls.borrow_mut().0 += 1;
        let Some(recorded) = self.route.get(index) else {
            self.wrong
                .borrow_mut()
                .push(format!("route call {index} was not made by the old engine"));
            return None;
        };
        let asked = serde_json::json!({
            "ring": ring_json(ring),
            "flight": {
                "altitude_m": flight.altitude_m,
                "line_spacing_m": flight.line_spacing_m,
                "angle_deg": flight.angle_deg,
                "photo_distance_m": flight.photo_distance_m,
                "speed_m_s": flight.speed_m_s,
                "home": pair(flight.home),
            },
        });
        let expected = serde_json::json!({"ring": recorded["ring"], "flight": recorded["flight"]});
        self.compare(&format!("route[{index}]"), &asked, &expected);
        recorded["minutes"].as_f64()
    }

    fn plan_fleet(&self, request: &FleetRequest<'_>) -> FleetAnswer {
        let index = self.calls.borrow().1;
        self.calls.borrow_mut().1 += 1;
        let Some(recorded) = self.fleet.get(index) else {
            self.wrong
                .borrow_mut()
                .push(format!("fleet call {index} was not made by the old engine"));
            return FleetAnswer::Rejected(ReinspectionPlanReason::PlannerRejected);
        };
        let asked = serde_json::json!({
            "zones": request.zones.iter().map(|z| serde_json::json!({
                "number": z.number,
                "ring": ring_json(&z.ring),
                "altitude_m": z.altitude_m,
                "line_spacing_m": z.line_spacing_m,
                "angle_deg": z.angle_deg,
                "photo_distance_m": z.photo_distance_m,
                "home_elevation_m": z.home_elevation_m,
            })).collect::<Vec<_>>(),
            "homes": request.homes.iter().copied().map(pair).collect::<Vec<_>>(),
            "speed_m_s": request.speed_m_s,
            "home_elevations_m": request.home_elevations_m,
            "terrain": request.ground.is_some(),
        });
        self.compare(&format!("fleet[{index}]"), &asked, &recorded["request"]);
        let answer = &recorded["answer"];
        if let Some(minutes) = answer.get("too_large_minutes") {
            return FleetAnswer::TooLarge {
                minutes: f(minutes),
            };
        }
        if let Some(reason) = answer.get("rejected") {
            return FleetAnswer::Rejected(
                ReinspectionPlanReason::from_word(reason.as_str().unwrap()).unwrap(),
            );
        }
        FleetAnswer::Planned(
            answer["flights"]
                .as_array()
                .unwrap()
                .iter()
                .map(|fl| FleetFlight {
                    vehicle: fl["vehicle"].as_u64().unwrap() as usize,
                    layer_m: fl["layer_m"].as_f64(),
                    pieces: fl["pieces"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|p| FleetPiece {
                            number: p["number"].as_u64().unwrap() as usize,
                            ring: ring(&p["ring"]),
                            entry: lonlat(&p["entry"]),
                            exit: lonlat(&p["exit"]),
                            approach: p["approach"].as_bool().unwrap(),
                            depart: p["depart"].as_bool().unwrap(),
                            altitude_m: f(&p["altitude_m"]),
                        })
                        .collect(),
                    minutes: f(&fl["minutes"]),
                    return_to: (!fl["return_to"].is_null()).then(|| lonlat(&fl["return_to"])),
                    speed_m_s: f(&fl["speed_m_s"]),
                    launch_rank: fl["launch_rank"].as_u64().unwrap() as u32,
                    landing_rank: fl["landing_rank"].as_u64().unwrap() as u32,
                })
                .collect(),
        )
    }
}

const RELATIVE: f64 = 1e-6;
const LONLAT_DEG: f64 = 1.5e-7;

fn is_point(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|a| a.len() == 2 && a.iter().all(Value::is_f64))
}

/// A ring as a set of corners: no closing point, no vertex on a straight run, counter-clockwise
/// from the south-western-most corner. The old engine's rings start where GEOS leaves them.
fn normal_ring(points: &[Value]) -> Vec<Value> {
    let mut pts: Vec<(f64, f64)> = points.iter().map(lonlat).collect();
    if pts.len() > 1 && pts.first() == pts.last() {
        pts.pop();
    }
    let n = pts.len();
    let kept: Vec<(f64, f64)> = (0..n)
        .filter(|&i| {
            let (a, b, c) = (pts[(i + n - 1) % n], pts[i], pts[(i + 1) % n]);
            let cross = (b.0 - a.0) * (c.1 - b.1) - (b.1 - a.1) * (c.0 - b.0);
            let span = ((c.0 - a.0).powi(2) + (c.1 - a.1).powi(2)).sqrt();
            cross.abs() > LONLAT_DEG * span.max(LONLAT_DEG)
        })
        .map(|i| pts[i])
        .collect();
    let mut pts = if kept.len() >= 3 { kept } else { pts };
    let area: f64 = (0..pts.len())
        .map(|i| {
            let (a, b) = (pts[i], pts[(i + 1) % pts.len()]);
            a.0 * b.1 - b.0 * a.1
        })
        .sum();
    if area < 0.0 {
        pts.reverse();
    }
    let start = (0..pts.len())
        .min_by(|&i, &j| {
            let key = |k: usize| {
                (
                    (pts[k].1 / LONLAT_DEG).round(),
                    (pts[k].0 / LONLAT_DEG).round(),
                )
            };
            key(i).partial_cmp(&key(j)).unwrap()
        })
        .unwrap_or(0);
    pts.rotate_left(start);
    pts.into_iter().map(pair).collect()
}

fn is_ring(key: &str, value: &Value) -> bool {
    key != "footprint"
        && value
            .as_array()
            .is_some_and(|a| a.len() >= 3 && a.iter().all(is_point))
}

/// Polygons (`polygon`) and lists of polygons (`judged_area`, `polygons`) as regions in metres
/// around `origin`. GEOS and `i_overlay` cut the same region into different rings and parts.
fn region(value: &Value, origin: (f64, f64), many: bool) -> (Region, f64) {
    let to_xy = |p: &Value| {
        let (lon, lat) = lonlat(p);
        [
            (lon - origin.0) * origin.1.to_radians().cos() * M_PER_DEG,
            (lat - origin.1) * M_PER_DEG,
        ]
    };
    let polygons: Vec<&Value> = if many {
        value.as_array().unwrap().iter().collect()
    } else {
        vec![value]
    };
    let mut perimeter = 0.0;
    let mut parts = Vec::new();
    for polygon in polygons {
        let rings: Vec<Vec<[f64; 2]>> = polygon
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.as_array().unwrap().iter().map(to_xy).collect())
            .collect();
        for ring in &rings {
            perimeter += (0..ring.len())
                .map(|i| {
                    let (a, b) = (ring[i], ring[(i + 1) % ring.len()]);
                    (b[0] - a[0]).hypot(b[1] - a[1])
                })
                .sum::<f64>();
        }
        let mut rings = rings.into_iter();
        parts.push(Polygon {
            exterior: rings.next().unwrap(),
            holes: rings.collect(),
        });
    }
    (Region { parts }, perimeter)
}

fn first_point(value: &Value) -> Option<(f64, f64)> {
    if is_point(value) {
        return Some(lonlat(value));
    }
    value.as_array()?.iter().find_map(first_point)
}

fn diff(path: &str, actual: &Value, expected: &Value, wrong: &mut Vec<String>) {
    let key = path.rsplit(['.', '[']).next().unwrap_or("");
    let shapes = matches!(key, "judged_area" | "polygons" | "polygon");
    if shapes && actual.is_array() && expected.is_array() {
        let Some(origin) = first_point(expected) else {
            if actual != expected {
                wrong.push(format!("{path}: {actual} is not {expected}"));
            }
            return;
        };
        let many = key != "polygon";
        let ((a, _), (e, perimeter)) =
            (region(actual, origin, many), region(expected, origin, many));
        let apart = a.difference(&e).area() + e.difference(&a).area();
        let allowed = LONLAT_DEG * M_PER_DEG * perimeter.max(1.0);
        if apart > allowed {
            wrong.push(format!(
                "{path}: regions differ by {apart:.3} m2 (allowed {allowed:.3})"
            ));
        }
        return;
    }
    match (actual, expected) {
        (Value::Object(a), Value::Object(e)) => {
            let (ak, ek): (BTreeSet<_>, BTreeSet<_>) = (a.keys().collect(), e.keys().collect());
            for k in ak.symmetric_difference(&ek) {
                let side = if a.contains_key(*k) {
                    "extra"
                } else {
                    "missing"
                };
                wrong.push(format!("{path}.{k}: {side}"));
            }
            for k in ak.intersection(&ek) {
                diff(&format!("{path}.{k}"), &a[*k], &e[*k], wrong);
            }
        }
        (Value::Array(a), Value::Array(e)) if is_ring(key, actual) && is_ring(key, expected) => {
            let (a, e) = (normal_ring(a), normal_ring(e));
            if a.len() != e.len() {
                wrong.push(format!("{path}: ring of {} is not {}", a.len(), e.len()));
                return;
            }
            for (i, (a, e)) in a.iter().zip(&e).enumerate() {
                diff(&format!("{path}[{i}]"), a, e, wrong);
            }
        }
        (Value::Array(a), Value::Array(e)) => {
            if a.len() != e.len() {
                wrong.push(format!("{path}: {} items, not {}", a.len(), e.len()));
            }
            let point = is_point(actual) && is_point(expected);
            for (i, (a, e)) in a.iter().zip(e).enumerate() {
                if point {
                    let (a, e) = (f(a), f(e));
                    if (a - e).abs() > LONLAT_DEG.max(RELATIVE * e.abs().min(1.0)) {
                        wrong.push(format!("{path}[{i}]: {a} is not {e}"));
                    }
                } else {
                    diff(&format!("{path}[{i}]"), a, e, wrong);
                }
            }
        }
        (Value::Number(a), Value::Number(e)) => {
            if e.is_f64() || a.is_f64() {
                let (a, e) = (a.as_f64().unwrap(), e.as_f64().unwrap());
                if (a - e).abs() > RELATIVE * e.abs().max(1.0) {
                    wrong.push(format!("{path}: {a} is not {e}"));
                }
            } else if a != e {
                wrong.push(format!("{path}: {a} is not {e}"));
            }
        }
        _ => {
            if actual != expected {
                wrong.push(format!("{path}: {actual} is not {expected}"));
            }
        }
    }
}

#[test]
fn judgment_matches_python() {
    let fixture = fixture();
    let cases: Vec<&Value> = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c.get("inputs").is_some())
        .collect();
    assert!(cases.len() >= 26, "the golden scenarios are all here");
    let mut failures = Vec::new();
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let replay = Replay::new(&case["ports"]);
        let judged = judge(&inputs(&case["inputs"]), &replay);
        let actual = serde_json::to_value(&judged).unwrap();
        let mut wrong = replay.wrong.take();
        let (routes, fleets) = *replay.calls.borrow();
        if routes != replay.route.len() || fleets != replay.fleet.len() {
            wrong.push(format!(
                "port calls: {routes} routes and {fleets} fleets, not {} and {}",
                replay.route.len(),
                replay.fleet.len()
            ));
        }
        diff("", &actual, &case["expected"], &mut wrong);
        failures.extend(wrong.into_iter().map(|w| format!("{name} {w}")));
    }
    assert!(
        failures.is_empty(),
        "{} differences:\n{}",
        failures.len(),
        failures
            .iter()
            .take(60)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn photo_pairing_matches_python() {
    let fixture = fixture();
    let cases: Vec<&Value> = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c.get("pairing"))
        .collect();
    assert!(cases.len() >= 60, "the pairing cases are all here");
    for (index, case) in cases.iter().enumerate() {
        let shutters: Vec<ShutterRef> = case["shutters"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| ShutterRef {
                number: s["number"].as_u64().unwrap() as u32,
                at_us: s["at_us"].as_i64(),
                seq: s["seq"].as_i64(),
            })
            .collect();
        let photos: Vec<PhotoRef> = case["photos"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| PhotoRef {
                path: p["path"].as_str().unwrap().to_owned(),
                taken_at_us: p["taken_at_us"].as_i64(),
                linked_seq: p["linked_seq"].as_i64(),
            })
            .collect();
        let found = pair_photos(&shutters, &photos);
        let expected = pairing(&case["expected"]).unwrap();
        assert_eq!(found, expected, "pairing case {index}");
    }
}
