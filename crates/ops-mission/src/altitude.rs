//! The mission altitude limit (spec appendix C-9, plan decision 27): every point, leg sample and
//! straight return of a flown mission judged by its height above the ground, and the upload
//! policy that passes a mission above the limit only with an approval number.
//!
//! The path's samples and the straight returns are G4-22's ([`crate::safety::rtl`]), so both
//! checks see the same geometry. The clearance check flies each return at the lowest altitude the
//! vehicle may fly it; this one at the highest. Heights come from the surface flown over, sampled
//! no farther apart than a terrain cell is wide. Ground nobody knows refuses, never reads as 0 m,
//! and no approval number waives it.

use std::collections::BTreeMap;
use std::f64::consts::TAU;

use axum::http::StatusCode;
use futures_util::{StreamExt, stream};
use ops_api::{AglLimit, Permit};
use serde_json::{Map, Value, json};
use simi_geo::LonLat;
use simi_http::{Actor, DomainError, EventKind, Params, record_audit};
use simi_mavlink::mavlink::dialects::ardupilotmega::MavCmd;
use simi_store::rusqlite::{self, Transaction};

use crate::flight::{Flight, Step};
use crate::plan::{AltitudeFrame, PlanPoint, StepRef};
use crate::safety::rtl::{
    self, CALLS_AT_ONCE, Goal, MAX_RETURN_CELLS, MAX_RETURN_LINES, Returns, ground_m, plan_point,
    refusal_reason, spacing_m,
};
use crate::safety::{EffectiveSafety, ReturnModel, px4_return_amsl};
use crate::terrain::{Elevation, MAX_PATH_SAMPLES, Terrain};
use crate::terrain_follow::{Followed, HomeSource, item_lonlat};
use crate::validate::{PlanIssue, PlanIssueCode};

pub const ALTITUDE_OVERRIDE: EventKind = EventKind::setting("ops.mission.altitude_override");

/// The most samples of the flown path one check reads: every one also starts a straight return,
/// so the return check's line cap bounds it.
pub const MAX_PATH_CHECK_SAMPLES: usize = MAX_RETURN_LINES;
/// The fewest samples around a loiter circle.
const MIN_CIRCLE_SAMPLES: usize = 8;
const EARTH_RADIUS_M: f64 = 6_371_008.8;

/// The limit one upload is judged by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AltitudePolicy {
    pub limit: AglLimit,
}

/// What the check found.
#[derive(Debug, Clone, PartialEq)]
pub struct AltitudeVerdict {
    pub limit: AglLimit,
    /// The highest height above the ground anywhere judged.
    pub max_agl_m: f64,
    /// One `AboveAltitudeLimit` per step and return target, the highest.
    pub issues: Vec<PlanIssue>,
    /// Where the highest height above the limit is, and how high.
    highest: Option<(PlanPoint, f64)>,
}

/// What upload keeps of the altitude judgement for one vehicle.
#[derive(Debug, Clone, PartialEq)]
pub struct AltitudeRecord {
    pub sysid: u8,
    pub actor: Actor,
    pub max_agl_m: f64,
    pub limit_m: AglLimit,
    /// Given and needed: the mission is above the limit.
    pub permit: Option<Permit>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AltitudeRefusal {
    /// The highest point above the limit, and no permit was given.
    AboveLimit {
        point: PlanPoint,
        agl_m: f64,
        limit_m: AglLimit,
    },
    /// The ground under a judged point is unknown: the first such point in path order.
    TerrainUnknown {
        reason: String,
        point: PlanPoint,
        /// The return target, when the point starts a straight return.
        target: Option<String>,
        extra: Map<String, Value>,
    },
}

/// One place judged: where, how high above sea level the vehicle may be there, and whose it is.
struct Probe {
    at: LonLat,
    /// `Err` with the reason when the altitude itself depends on unknown ground.
    amsl_m: Result<f64, String>,
    step: Option<StepRef>,
    /// The goal a straight return goes to, by index. `None` on the flown path.
    target: Option<usize>,
}

impl AltitudePolicy {
    /// Judges `followed` and every straight return `effective` allows. `default_loiter_radius_m`
    /// is the radius a loiter of radius 0 circles at, `None` when not read.
    pub async fn judge(
        &self,
        followed: &Followed,
        effective: &EffectiveSafety,
        default_loiter_radius_m: Option<f64>,
        terrain: &Terrain,
    ) -> Result<AltitudeVerdict, AltitudeRefusal> {
        let home = &followed.home;
        if matches!(home.source, HomeSource::PlannedTakeoff) {
            return Err(unknown("planned_takeoff", home.position, None));
        }
        let home_amsl = home.amsl_m();
        let resolution_m = terrain.resolution_m();
        let Returns {
            starts,
            goals,
            lines,
        } = rtl::returns(followed, effective, resolution_m);

        let mut probes: Vec<Probe> = starts
            .iter()
            .filter(|start| start.step.is_some())
            .map(|start| Probe {
                at: start.at,
                amsl_m: Ok(start.amsl_m),
                step: start.step.clone(),
                target: None,
            })
            .collect();
        probes.extend(circles(followed, default_loiter_radius_m, resolution_m)?);
        unknown_steps(followed)?;
        if probes.len() > MAX_PATH_CHECK_SAMPLES {
            return Err(too_large(
                home.position,
                "samples",
                probes.len(),
                MAX_PATH_CHECK_SAMPLES,
            ));
        }
        if lines.len() > MAX_RETURN_LINES {
            return Err(too_large(
                home.position,
                "lines",
                lines.len(),
                MAX_RETURN_LINES,
            ));
        }

        let landings = landing_amsl(&goals, home_amsl, terrain).await;
        let path_count = probes.len();
        for line in &lines {
            let start = &starts[line.start];
            let goal = &goals[line.goal];
            let (from, to) = (start.at, goal.at);
            let amsl_m = landings[line.goal].clone().map(|landing_m| {
                return_amsl(
                    &effective.returns,
                    home_amsl,
                    goal.return_alt_m,
                    landing_m,
                    start.amsl_m,
                    ground_m(from, to),
                )
            });
            let Ok(amsl_m) = amsl_m else {
                probes.push(Probe {
                    at: from,
                    amsl_m,
                    step: start.step.clone(),
                    target: Some(line.named),
                });
                continue;
            };
            let count =
                ((ground_m(from, to) / spacing_m(from, to, resolution_m)).ceil() as usize).max(1);
            if probes.len() - path_count + count + 1 > MAX_RETURN_CELLS {
                return Err(too_large(
                    home.position,
                    "samples",
                    probes.len() - path_count + count + 1,
                    MAX_RETURN_CELLS,
                ));
            }
            probes.extend((0..=count).map(|k| {
                let t = k as f64 / count as f64;
                Probe {
                    at: LonLat {
                        lon: from.lon + (to.lon - from.lon) * t,
                        lat: from.lat + (to.lat - from.lat) * t,
                    },
                    amsl_m: Ok(amsl_m),
                    step: start.step.clone(),
                    target: Some(line.named),
                }
            }));
        }

        let heights = heights(terrain, &probes).await;
        let limit_m = f64::from(self.limit.get());
        let mut max_agl_m: f64 = 0.0;
        let mut highest: Option<(PlanPoint, f64)> = None;
        // One issue per step and target: the highest.
        let mut found: BTreeMap<(Option<StepRef>, Option<usize>), (f64, PlanIssue)> =
            BTreeMap::new();
        for (probe, height) in probes.iter().zip(heights) {
            let target = probe.target.map(|goal| goals[goal].name.clone());
            let point = plan_point(probe.at);
            let agl_m = height.map_err(|reason| unknown(&reason, point, target.clone()))?;
            max_agl_m = max_agl_m.max(agl_m);
            if agl_m <= limit_m {
                continue;
            }
            if highest.is_none_or(|(_, worst)| agl_m > worst) {
                highest = Some((point, agl_m));
            }
            let key = (probe.step.clone(), probe.target);
            if found.get(&key).is_none_or(|(worst, _)| agl_m > *worst) {
                let mut params = json!({
                    "point": point,
                    "agl_m": agl_m,
                    "limit_m": self.limit.get(),
                });
                if let Some(target) = target {
                    params["target"] = json!(target);
                }
                let (slot, index) = match &probe.step {
                    Some(step) => (Some(step.slot.clone()), Some(step.index)),
                    None => (None, None),
                };
                let issue = PlanIssue::new(PlanIssueCode::AboveAltitudeLimit, slot, index, params);
                found.insert(key, (agl_m, issue));
            }
        }
        Ok(AltitudeVerdict {
            limit: self.limit,
            max_agl_m,
            issues: found.into_values().map(|(_, issue)| issue).collect(),
            highest,
        })
    }

    /// Lets the upload go on, or refuses it. A mission above the limit needs `permit`.
    pub fn decide(
        &self,
        verdict: &AltitudeVerdict,
        permit: Option<&Permit>,
        actor: &Actor,
        sysid: u8,
    ) -> Result<AltitudeRecord, AltitudeRefusal> {
        let permit = match (verdict.highest, permit) {
            (None, _) => None,
            (Some(_), Some(permit)) => Some(permit.clone()),
            (Some((point, agl_m)), None) => {
                return Err(AltitudeRefusal::AboveLimit {
                    point,
                    agl_m,
                    limit_m: verdict.limit,
                });
            }
        };
        Ok(AltitudeRecord {
            sysid,
            actor: actor.clone(),
            max_agl_m: verdict.max_agl_m,
            limit_m: verdict.limit,
            permit,
        })
    }
}

impl AltitudeRecord {
    /// The record as the upload record and the audit row keep it.
    pub fn to_json(&self) -> Value {
        json!({
            "sysid": self.sysid,
            "max_agl_m": self.max_agl_m,
            "limit_m": self.limit_m.get(),
            "permit": self.permit.as_ref().map(|permit| json!({
                "number": permit.number(),
                "note": permit.note(),
            })),
        })
    }

    /// Writes the [`ALTITUDE_OVERRIDE`] audit row in the upload's transaction when a permit let
    /// it through. Nothing to write otherwise.
    pub fn audit(&self, tx: &Transaction<'_>) -> rusqlite::Result<()> {
        if self.permit.is_none() {
            return Ok(());
        }
        record_audit(
            tx,
            &self.actor,
            ALTITUDE_OVERRIDE,
            &format!("/api/ops/v1/vehicles/{}/mission", self.sysid),
            &self.to_json(),
        )
    }
}

impl DomainError for AltitudeRefusal {
    fn code(&self) -> &'static str {
        match self {
            AltitudeRefusal::AboveLimit { .. } => "altitude_above_limit",
            AltitudeRefusal::TerrainUnknown { .. } => "terrain_unknown",
        }
    }

    fn status(&self) -> StatusCode {
        StatusCode::CONFLICT
    }

    fn params(&self) -> Params {
        let mut params = Params::new();
        match self {
            AltitudeRefusal::AboveLimit {
                point,
                agl_m,
                limit_m,
            } => {
                params.insert("point".to_owned(), json!(point));
                params.insert("agl_m".to_owned(), json!(agl_m));
                params.insert("limit_m".to_owned(), json!(limit_m.get()));
            }
            AltitudeRefusal::TerrainUnknown {
                reason,
                point,
                target,
                extra,
            } => {
                params.insert("reason".to_owned(), json!(reason));
                params.insert("point".to_owned(), json!(point));
                if let Some(target) = target {
                    params.insert("target".to_owned(), json!(target));
                }
                params.extend(extra.clone());
            }
        }
        params
    }

    fn situations() -> &'static [&'static str] {
        &["errors_mission_terrain_altitude_limit_exceeded"]
    }
}

fn unknown(reason: &str, point: PlanPoint, target: Option<String>) -> AltitudeRefusal {
    AltitudeRefusal::TerrainUnknown {
        reason: reason.to_owned(),
        point,
        target,
        extra: Map::new(),
    }
}

/// The check would read more than it may: refused, never passed.
fn too_large(point: PlanPoint, what: &str, count: usize, max: usize) -> AltitudeRefusal {
    let mut extra = Map::new();
    extra.insert(what.to_owned(), json!(count));
    extra.insert(format!("max_{what}"), json!(max));
    AltitudeRefusal::TerrainUnknown {
        reason: "altitude_check_too_large".to_owned(),
        point,
        target: None,
        extra,
    }
}

/// Samples around every placed `LOITER_TURNS`, at its altitude: the vehicle circles out over
/// ground its centre does not show. A radius of 0 circles at the vehicle's default radius.
fn circles(
    followed: &Followed,
    default_radius_m: Option<f64>,
    resolution_m: f64,
) -> Result<Vec<Probe>, AltitudeRefusal> {
    let home_amsl = followed.home.amsl_m();
    let mut probes = Vec::new();
    for expanded in &followed.items {
        let item = &expanded.item;
        if item.command != MavCmd::MAV_CMD_NAV_LOITER_TURNS || (item.x, item.y) == (0, 0) {
            continue;
        }
        let centre = item_lonlat(item);
        let radius_m = match f64::from(item.params[2]).abs() {
            radius_m if radius_m > 0.0 => radius_m,
            _ => default_radius_m
                .ok_or_else(|| unknown("loiter_radius_unknown", plan_point(centre), None))?,
        };
        let spacing_m = spacing_m(centre, centre, resolution_m);
        let count = ((TAU * radius_m / spacing_m).ceil() as usize).max(MIN_CIRCLE_SAMPLES);
        let north_deg = (radius_m / EARTH_RADIUS_M).to_degrees();
        let east_deg = north_deg / centre.lat.to_radians().cos();
        probes.extend((0..count).map(|k| {
            let angle = TAU * k as f64 / count as f64;
            Probe {
                at: LonLat {
                    lon: centre.lon + east_deg * angle.sin(),
                    lat: centre.lat + north_deg * angle.cos(),
                },
                amsl_m: Ok(home_amsl + f64::from(item.z)),
                step: Some(expanded.from.clone()),
                target: None,
            }
        }));
    }
    Ok(probes)
}

/// A command whose effect on the path is unknown cannot be judged when it sets an altitude.
fn unknown_steps(followed: &Followed) -> Result<(), AltitudeRefusal> {
    let flight = Flight::of(&followed.items);
    for (expanded, step) in followed.items.iter().zip(&flight.steps) {
        let item = &expanded.item;
        if *step == Step::Unknown && item.z != 0.0 {
            let point = if (item.x, item.y) == (0, 0) {
                followed.home.position
            } else {
                plan_point(item_lonlat(item))
            };
            return Err(unknown("unknown_step", point, None));
        }
    }
    Ok(())
}

/// The highest altitude above sea level a straight return toward a target `return_alt_m` above
/// home may fly, from a start `start_amsl_m` high and `distance_m` from the target. ArduPilot
/// climbs at least `RTL_CLIMB_MIN`, never above the fence cap, and never descends; its cone only
/// lowers the return, so it is left out. PX4 flies toward a destination `return_alt_m -
/// RTL_RETURN_ALT` above home, or a mission landing's own altitude `landing_m`, and may start
/// above the line (L11f).
fn return_amsl(
    model: &ReturnModel,
    home_amsl: f64,
    return_alt_m: f64,
    landing_m: Option<f64>,
    start_amsl_m: f64,
    distance_m: f64,
) -> f64 {
    let planned = home_amsl + return_alt_m;
    match *model {
        ReturnModel::ArduPilot {
            fence_alt_max_m,
            climb_min_m,
            ..
        } => {
            let fence = fence_alt_max_m.map_or(f64::INFINITY, |max_m| home_amsl + max_m);
            planned
                .max(start_amsl_m + climb_min_m)
                .min(fence)
                .max(start_amsl_m)
        }
        ReturnModel::Px4 {
            return_alt_m: r,
            cone,
            ..
        } => {
            let dest_amsl_m = landing_m.unwrap_or(planned - r);
            px4_return_amsl(cone, r, dest_amsl_m, start_amsl_m, distance_m).max(start_amsl_m)
        }
    }
}

/// Each goal's mission landing altitude above sea level as the landing item gives it: above home,
/// above sea level, or above the surface under it. `Ok(None)` for every other goal, `Err` with
/// the reason when the surface is unknown.
async fn landing_amsl(
    goals: &[Goal],
    home_amsl: f64,
    terrain: &Terrain,
) -> Vec<Result<Option<f64>, String>> {
    let on_terrain: Vec<LonLat> = goals
        .iter()
        .filter(|goal| {
            goal.landing
                .is_some_and(|alt| alt.frame == AltitudeFrame::Terrain)
        })
        .map(|goal| goal.at)
        .collect();
    let mut surfaces = read(terrain, on_terrain).await.into_iter();
    goals
        .iter()
        .map(|goal| {
            let Some(alt) = goal.landing else {
                return Ok(None);
            };
            match alt.frame {
                AltitudeFrame::Relative => Ok(Some(home_amsl + alt.m)),
                AltitudeFrame::Amsl => Ok(Some(alt.m)),
                AltitudeFrame::Terrain => surfaces
                    .next()
                    .expect("one surface per terrain landing")
                    .map(|surface_m| Some(surface_m + alt.m)),
            }
        })
        .collect()
}

/// Every probe's height above the surface under it, in order, or why it is unknown. A probe
/// whose altitude is already unknown is not read.
async fn heights(terrain: &Terrain, probes: &[Probe]) -> Vec<Result<f64, String>> {
    let points: Vec<LonLat> = probes
        .iter()
        .filter(|probe| probe.amsl_m.is_ok())
        .map(|probe| probe.at)
        .collect();
    let mut surfaces = read(terrain, points).await.into_iter();
    probes
        .iter()
        .map(|probe| {
            let amsl_m = probe.amsl_m.clone()?;
            let surface_m = surfaces.next().expect("one surface per read probe")?;
            Ok(amsl_m - surface_m)
        })
        .collect()
}

/// The surface under each point, in order, read [`MAX_PATH_SAMPLES`] points a call and
/// [`CALLS_AT_ONCE`] calls at a time.
async fn read(terrain: &Terrain, points: Vec<LonLat>) -> Vec<Result<f64, String>> {
    let calls: Vec<Vec<LonLat>> = points
        .chunks(MAX_PATH_SAMPLES)
        .map(<[LonLat]>::to_vec)
        .collect();
    stream::iter(calls)
        .map(|call| async move {
            let count = call.len();
            match terrain.elevations(&call).await {
                Ok(elevations) => elevations
                    .into_iter()
                    .map(|elevation| match elevation {
                        Elevation::Known { amsl_m, .. } => Ok(amsl_m),
                        Elevation::Unknown { reason } => Err(reason_name(&json!(reason))),
                    })
                    .collect(),
                Err(refusal) => vec![Err(reason_name(&refusal_reason(refusal))); count],
            }
        })
        .buffered(CALLS_AT_ONCE)
        .flat_map(stream::iter)
        .collect()
        .await
}

fn reason_name(reason: &Value) -> String {
    reason.as_str().unwrap_or("unknown").to_owned()
}

#[cfg(test)]
mod tests {
    use simi_mavlink::WireItem;
    use simi_mavlink::mavlink::dialects::ardupilotmega::MavFrame;

    use super::*;
    use crate::expand::Expanded;
    use crate::plan::SlotRef;
    use crate::terrain_follow::HomeGround;

    const HOME: f64 = 100.0;

    fn followed(command: MavCmd, z: f32) -> Followed {
        let item = WireItem {
            frame: MavFrame::MAV_FRAME_GLOBAL_RELATIVE_ALT,
            command,
            current: 0,
            autocontinue: 1,
            params: [0.0; 4],
            x: 375_000_000,
            y: 1_270_000_000,
            z,
        };
        Followed {
            home: HomeGround {
                position: PlanPoint {
                    lat_deg: 37.5,
                    lon_deg: 127.0,
                },
                ground_amsl_m: HOME,
                above_ground_m: 0.0,
                source: HomeSource::PlannedTakeoff,
            },
            items: vec![Expanded {
                item,
                from: StepRef {
                    slot: SlotRef::Head,
                    index: 0,
                },
                patrol: None,
            }],
            added: Vec::new(),
            legs: Vec::new(),
            warnings: Vec::new(),
        }
    }

    /// A command whose effect on the path is unknown cannot be judged once it sets an altitude.
    #[test]
    fn an_unknown_step_with_an_altitude_refuses() {
        let refusal = unknown_steps(&followed(MavCmd::MAV_CMD_NAV_SPLINE_WAYPOINT, 120.0))
            .expect_err("an unknown command at 120 m");
        assert_eq!(refusal.code(), "terrain_unknown");
        assert_eq!(refusal.params()["reason"], "unknown_step");
        assert!(unknown_steps(&followed(MavCmd::MAV_CMD_NAV_SPLINE_WAYPOINT, 0.0)).is_ok());
        assert!(unknown_steps(&followed(MavCmd::MAV_CMD_NAV_WAYPOINT, 120.0)).is_ok());
    }

    fn ardupilot(climb_min_m: f64, fence_alt_max_m: Option<f64>) -> ReturnModel {
        ReturnModel::ArduPilot {
            rtl_alt_m: 30.0,
            cone_slope: Some(1.0),
            fence_alt_max_m,
            climb_min_m,
        }
    }

    #[test]
    fn ardupilot_return_climbs_but_stays_under_the_fence() {
        let at = |model, start| return_amsl(&model, HOME, 30.0, None, start, 5_000.0);
        assert_eq!(at(ardupilot(0.0, None), 110.0), 130.0, "up to RTL_ALT");
        assert_eq!(at(ardupilot(0.0, None), 200.0), 200.0, "never descends");
        assert_eq!(at(ardupilot(20.0, None), 200.0), 220.0, "climbs at least");
        assert_eq!(
            at(ardupilot(20.0, Some(110.0)), 200.0),
            210.0,
            "the fence caps the climb"
        );
        assert_eq!(
            at(ardupilot(20.0, Some(50.0)), 200.0),
            200.0,
            "a fence below the start never lowers it"
        );
    }

    #[test]
    fn px4_return_is_judged_no_lower_than_its_start() {
        let model = ReturnModel::Px4 {
            return_alt_m: 60.0,
            cone: None,
            rtl_type: 1,
        };
        assert_eq!(
            return_amsl(&model, HOME, 60.0, None, 120.0, 1_000.0),
            160.0,
            "home plus RTL_RETURN_ALT"
        );
        assert_eq!(
            return_amsl(&model, HOME, 60.0, Some(230.0), 120.0, 1_000.0),
            290.0,
            "a landing's own altitude"
        );
        assert_eq!(return_amsl(&model, HOME, 60.0, None, 300.0, 1_000.0), 300.0);
    }
}
