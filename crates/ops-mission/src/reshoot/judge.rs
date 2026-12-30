//! Turning a request into a plan. Each target becomes passes and is judged alone against every
//! vehicle-free check; then, in request order, the straight leg from the last kept target and the
//! budget decide whether it joins the mission. A target that fails anything is dropped with its
//! reason, and the others are judged all the same (I4).
//!
//! **Passes.** A view is a [`VIEW_LINE_M`] pass through its point along its look heading, at its
//! height above sea level, the nose along the path and the gimbal straight ahead of it. A strip is
//! one pass at the higher of its ends. A target with neither gets a local nadir grid and four
//! obliques over its region, terrain following, from [`compose`].
//!
//! **Heights.** A request gives heights above the ellipsoid; above sea level is that minus the
//! EGM2008 undulation N, the inverse of G6-18's `h = AMSL + N`. Unknown ground or an unknown
//! geoid drops the target: nothing is ever planned at 0 m (I3).
//!
//! **Checks, in the order a dropped target names.** The ground under every pass end, the kept
//! airspace (a blocking zone drops whatever the data's age), the registered fences through the
//! plan check, terrain following from the target's own first point, buildings and the terrain's
//! ceiling ([`route_clearance`]), then the request's height range. The altitude limit only flags.

use serde_json::{Map, Value, json};
use simi_geo::{LonLat, Utmk, ValidPolygon, from_utmk, to_utmk};
use simi_mavlink::mavlink::dialects::ardupilotmega::MavCmd;
use world_api::reshoot::{GeoPoint3, ReshootRequest, ReshootTarget, StripRequest, ViewRequest};
use world_api::{ReshootRequestId, reshoot::TargetId};

use super::{AltitudeFlag, DropReason, Dropped, Geoid, ReshootInputs, ReshootPlan};
use crate::airspace::{self, Coverage, ExpandedPath, ReturnTo, UnverifiedReason};
use crate::expand::{Expanded, expand_order, pass_item_count, positioned};
use crate::plan::{
    AltitudeFrame, MissionIntent, MissionItem, MissionPlan, PhotoTrigger, PlanAltitude, PlanPoint,
    PlanStep, PlanVersion, SafetyProfile, SlotRef, StepRef, SurveyCamera,
};
use crate::survey::capture_manifest::{CaptureManifest, intent_digest};
use crate::survey::capture_quality::CaptureQuality;
use crate::survey::profiles::{CaptureSegment, ProfileTag, SortieSplit, compose};
use crate::survey::structure::route_clearance;
use crate::survey::world_capture::{
    AltitudeMode, CaptureLine, CapturePass, CapturePath, CaptureProfile, CaptureTrigger,
    CaptureWorld, ExposureHint, GridSpec, PassView, WorldCaptureIntent, WorldCaptureRequest,
    WorldCaptureStep, grounds,
};
use crate::terrain_follow::{FollowConfig, HomeSource, follow, home_ground};
use crate::upload::now_ms;
use crate::validate::{self, Checks, MAX_MISSION_ITEMS, PlanFences, PlanIssue, PlanIssueCode};

/// How long a view's pass is: photos fire along it, so a few metres put the camera at the view.
pub const VIEW_LINE_M: f64 = 4.0;
/// The closest two photos come, and the trigger every reshoot mission's intent names.
pub const TRIGGER_M: f64 = 2.0;
/// The largest region a target without views or strips gets a local grid over.
pub const MAX_REGION_M2: f64 = 250_000.0;
/// What the time budget assumes the vehicle averages along the whole path.
pub const PLANNING_SPEED_MPS: f64 = 5.0;
/// The oblique camera of a local grid.
pub const GRID_PITCH_DEG: f64 = -45.0;
const GRID_HEADINGS_DEG: [f64; 4] = [0.0, 90.0, 180.0, 270.0];
/// The takeoff and the return to launch around the capture.
const SORTIE_ITEMS: usize = 2;
/// A pitch this close to straight down is a nadir view.
const NADIR_EPS_DEG: f64 = 0.5;
/// Rounding the height range check forgives.
const RANGE_TOLERANCE_M: f64 = 0.05;

/// What stops a whole plan: inputs every target needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unplannable {
    FencesUnknown,
    LimitUnknown,
    Storage,
}

/// One target as planned, before the transit and the budget.
struct Planned {
    id: TargetId,
    passes: Vec<CapturePass>,
    /// Every point the mission's site encloses for it: its region, views and strip ends.
    outline: Vec<Utmk>,
    first: Waypoint,
    last: Waypoint,
    images: u64,
    length_m: f64,
    items: usize,
    max_agl_m: f64,
    quality: Option<CaptureQuality>,
    unverified: Vec<UnverifiedReason>,
}

/// A flown point: where, its altitude as the pass gives it, and above sea level.
#[derive(Debug, Clone, Copy)]
struct Waypoint {
    at: PlanPoint,
    alt: PlanAltitude,
    amsl_m: f64,
}

struct Refusal {
    reason: DropReason,
    params: Map<String, Value>,
}

impl Refusal {
    fn new(reason: DropReason, params: Value) -> Refusal {
        Refusal {
            reason,
            params: match params {
                Value::Object(map) => map,
                _ => Map::new(),
            },
        }
    }

    /// The drop a plan check issue stands for.
    fn of_issue(issue: PlanIssue) -> Refusal {
        let mut params = issue.params;
        let reason = match issue.code {
            PlanIssueCode::TerrainUnknown | PlanIssueCode::HomeUnknown => {
                DropReason::TerrainUnknown
            }
            PlanIssueCode::TerrainClearance => {
                params.insert("reason".to_owned(), json!("terrain"));
                DropReason::Clearance
            }
            PlanIssueCode::StructureClearanceViolation => {
                if let Some(Value::String(why)) = params.get("reason")
                    && why.starts_with("neighbour")
                {
                    params.insert("reason".to_owned(), json!("building"));
                }
                DropReason::Clearance
            }
            PlanIssueCode::TooManyItems => {
                params.insert("limit".to_owned(), json!("items"));
                DropReason::OverBudget
            }
            other => {
                params.insert("reason".to_owned(), json!(other));
                DropReason::OverBudget
            }
        };
        Refusal { reason, params }
    }
}

/// What a plan spends, kept so far.
#[derive(Default)]
struct Spent {
    images: u64,
    path_m: f64,
    items: usize,
}

/// Plans `request`, or only the targets of `accepted` in request order. Every target is judged
/// again each call, against what is known now.
pub(crate) async fn plan(
    inputs: &ReshootInputs,
    request: &ReshootRequest,
    accepted: Option<&[TargetId]>,
) -> Result<ReshootPlan, Unplannable> {
    let registered = inputs.fences.plan_fences();
    if matches!(registered, PlanFences::NotLoaded) {
        return Err(Unplannable::FencesUnknown);
    }
    let limit_m = inputs
        .limit
        .max_agl()
        .await
        .map_err(|_| Unplannable::LimitUnknown)?
        .get();
    let judge = Judge {
        inputs,
        request,
        registered: &registered,
        max_age_days: inputs.spatial_host.max_age_days().await,
        now: now_ms(),
    };

    let mut kept: Vec<Planned> = Vec::new();
    let mut dropped: Vec<Dropped> = Vec::new();
    let mut unverified: Vec<UnverifiedReason> = Vec::new();
    let mut spent = Spent::default();
    let targets = request
        .targets
        .iter()
        .filter(|t| accepted.is_none_or(|ids| ids.contains(&t.id)));
    for target in targets {
        let mut refuse = |refusal: Refusal| {
            dropped.push(Dropped {
                target: target.id.clone(),
                reason: refusal.reason,
                params: refusal.params,
            });
        };
        let planned = match judge.target(target).await? {
            Ok(planned) => planned,
            Err(refused) => {
                refuse(refused);
                continue;
            }
        };
        let mut transit_m = 0.0;
        let mut transit_unverified = Vec::new();
        if let Some(previous) = kept.last() {
            transit_m = distance_m(previous.last.at, planned.first.at);
            match judge.transit(previous.last, planned.first).await? {
                Ok(reasons) => transit_unverified = reasons,
                Err(mut refused) => {
                    refused
                        .params
                        .insert("transit_from".to_owned(), json!(previous.id));
                    refuse(refused);
                    continue;
                }
            }
        }
        if let Some(limit) = over_budget(request, &spent, &planned, transit_m) {
            refuse(Refusal::new(
                DropReason::OverBudget,
                json!({ "limit": limit }),
            ));
            continue;
        }
        spent.images += planned.images;
        spent.path_m += transit_m + planned.length_m;
        spent.items += planned.items;
        for reason in planned.unverified.iter().chain(&transit_unverified) {
            if !unverified.contains(reason) {
                unverified.push(reason.clone());
            }
        }
        kept.push(planned);
    }

    let mut issues = Vec::new();
    if !unverified.is_empty() {
        issues.push(PlanIssue::new(
            PlanIssueCode::AirspaceUnverified,
            None,
            None,
            json!({ "reasons": unverified }),
        ));
    }
    Ok(ReshootPlan {
        request: request.id,
        mission: mission(request, &kept),
        kept: kept.iter().map(|k| k.id.clone()).collect(),
        needs_altitude_approval: kept
            .iter()
            .filter(|k| k.max_agl_m > f64::from(limit_m))
            .map(|k| AltitudeFlag {
                target: k.id.clone(),
                max_agl_m: k.max_agl_m,
            })
            .collect(),
        limit_m,
        dropped,
        issues,
    })
}

/// The first budget `planned` would exceed after the targets kept so far and its transit.
fn over_budget(
    request: &ReshootRequest,
    spent: &Spent,
    planned: &Planned,
    transit_m: f64,
) -> Option<&'static str> {
    let budget = &request.budget;
    let path_m = spent.path_m + transit_m + planned.length_m;
    if spent.images + planned.images > u64::from(budget.max_images) {
        Some("max_images")
    } else if path_m > budget.max_path_m {
        Some("max_path_m")
    } else if path_m / PLANNING_SPEED_MPS > budget.max_time_s {
        Some("max_time_s")
    } else if SORTIE_ITEMS + spent.items + planned.items > MAX_MISSION_ITEMS {
        Some("items")
    } else {
        None
    }
}

struct Judge<'a> {
    inputs: &'a ReshootInputs,
    request: &'a ReshootRequest,
    registered: &'a PlanFences,
    max_age_days: u32,
    now: Option<i64>,
}

impl Judge<'_> {
    /// Plans one target and runs every check on it alone.
    async fn target(
        &self,
        target: &ReshootTarget,
    ) -> Result<Result<Planned, Refusal>, Unplannable> {
        let (passes, quality) = match self.passes(target).await {
            Ok(planned) => planned,
            Err(refused) => return Ok(Err(refused)),
        };
        let ends: Vec<(PlanPoint, PlanAltitude)> = passes
            .iter()
            .flat_map(|pass| pass.waypoints().map(move |p| (p, pass.alt)))
            .collect();
        let ground = match grounds(
            &self.inputs.terrain,
            ends.iter().map(|(p, _)| utmk(*p)).collect(),
        )
        .await
        {
            Ok(ground) => ground,
            Err(issue) => return Ok(Err(Refusal::of_issue(issue))),
        };
        let route: Vec<Waypoint> = ends
            .iter()
            .zip(&ground)
            .map(|(&(at, alt), ground)| Waypoint {
                at,
                alt,
                amsl_m: match alt.frame {
                    AltitudeFrame::Amsl => alt.m,
                    AltitudeFrame::Terrain | AltitudeFrame::Relative => ground + alt.m,
                },
            })
            .collect();
        let agl: Vec<f64> = route
            .iter()
            .zip(&ground)
            .map(|(w, ground)| w.amsl_m - ground)
            .collect();
        let (Some(first), Some(last)) = (route.first().copied(), route.last().copied()) else {
            return Ok(Err(Refusal::new(
                DropReason::OverBudget,
                json!({ "reason": "no_pass" }),
            )));
        };

        let step = capture_step(self.request, &passes, outline(target), None);
        let order = [(head(0), &step)];
        let items = expand_order(&order, None, None);
        let unverified = match self.airspace(&items).await? {
            Ok(unverified) => unverified,
            Err(refused) => return Ok(Err(refused)),
        };
        if let Err(refused) = self.fences(vec![step.clone()]) {
            return Ok(Err(refused));
        }
        if let Err(refused) = self.terrain(&items, first.at).await {
            return Ok(Err(refused));
        }
        if let Err(refused) = self.buildings(&route).await {
            return Ok(Err(refused));
        }
        let min_agl_m = agl.iter().copied().fold(f64::INFINITY, f64::min);
        let max_agl_m = agl.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let (low, high) = self.request.budget.alt_agl_m;
        if min_agl_m < low - RANGE_TOLERANCE_M || max_agl_m > high + RANGE_TOLERANCE_M {
            return Ok(Err(Refusal::new(
                DropReason::AltitudeOutOfRange,
                json!({ "min_agl_m": min_agl_m, "max_agl_m": max_agl_m, "range_m": [low, high] }),
            )));
        }

        Ok(Ok(Planned {
            id: target.id.clone(),
            images: passes.iter().map(photos).sum(),
            length_m: route
                .windows(2)
                .map(|pair| distance_m(pair[0].at, pair[1].at))
                .sum(),
            items: passes.iter().map(pass_item_count).sum(),
            outline: outline(target),
            passes,
            first,
            last,
            max_agl_m,
            quality,
            unverified,
        }))
    }

    /// The straight leg from the last kept target's last point to the next one's first, and
    /// what the airspace leaves unchecked on it.
    async fn transit(
        &self,
        from: Waypoint,
        to: Waypoint,
    ) -> Result<Result<Vec<UnverifiedReason>, Refusal>, Unplannable> {
        let items = transit_items(from, to);
        let unverified = match self.airspace(&items).await? {
            Ok(unverified) => unverified,
            Err(refused) => return Ok(Err(refused)),
        };
        let step = |n: usize, w: Waypoint| PlanStep {
            id: format!("transit-{n}"),
            item: MissionItem::Waypoint {
                at: Some(w.at),
                alt: w.alt,
                hold_s: 0.0,
                accept_radius_m: 0.0,
            },
        };
        if let Err(refused) = self.fences(vec![step(0, from), step(1, to)]) {
            return Ok(Err(refused));
        }
        if let Err(refused) = self.terrain(&items, from.at).await {
            return Ok(Err(refused));
        }
        Ok(self.buildings(&[from, to]).await.map(|()| unverified))
    }

    /// A blocking zone drops; otherwise every reason the kept data leaves the path unchecked,
    /// but for the home and the return targets, which are upload's to judge.
    async fn airspace(
        &self,
        items: &[Expanded],
    ) -> Result<Result<Vec<UnverifiedReason>, Refusal>, Unplannable> {
        let path = ExpandedPath {
            start: None,
            items,
            returns: ReturnTo::Unread,
        };
        let verdict = airspace::judge(&path, &self.inputs.spatial, self.max_age_days, self.now)
            .await
            .map_err(|error| {
                tracing::error!(%error, "kept airspace for a reshoot");
                Unplannable::Storage
            })?;
        let blocking: Vec<Value> = verdict
            .hits
            .iter()
            .filter(|hit| hit.kind == crate::vworld::layers::LayerKind::AirspaceBlocking)
            .map(|hit| {
                json!({ "layer": hit.layer, "zone_name": hit.zone_name, "feature_id": hit.feature_id })
            })
            .collect();
        if !blocking.is_empty() {
            return Ok(Err(Refusal::new(
                DropReason::Airspace,
                json!({ "zones": blocking }),
            )));
        }
        Ok(Ok(match verdict.coverage {
            Coverage::Verified { .. } => Vec::new(),
            Coverage::Unverified { reasons } => reasons
                .into_iter()
                .filter(|reason| {
                    !matches!(
                        reason,
                        UnverifiedReason::HomeUnknown | UnverifiedReason::ReturnUnknown
                    )
                })
                .collect(),
        }))
    }

    /// The registered fences through the plan check, on `steps` alone.
    fn fences(&self, steps: Vec<PlanStep>) -> Result<(), Refusal> {
        let plan = MissionPlan {
            version: PlanVersion,
            name: "fence check".to_owned(),
            head: steps,
            lanes: Vec::new(),
            tail: vec![PlanStep {
                id: "rtl".to_owned(),
                item: MissionItem::Rtl,
            }],
            fences: Vec::new(),
            safety: SafetyProfile::default(),
        };
        let checks = Checks {
            firmware: None,
            launch: None,
            fences: Some(self.registered),
        };
        let fenced = validate::for_lane(&plan, None, &checks)
            .into_iter()
            .find(|issue| {
                matches!(
                    issue.code,
                    PlanIssueCode::InsideKeepOut
                        | PlanIssueCode::OutsideKeepIn
                        | PlanIssueCode::PathCrossesKeepOut
                        | PlanIssueCode::PathLeavesKeepIn
                        | PlanIssueCode::OutsideFenceArea
                )
            });
        match fenced {
            None => Ok(()),
            Some(issue) => {
                let mut refused = Refusal::new(DropReason::Fence, Value::Object(issue.params));
                refused.params.insert("code".to_owned(), json!(issue.code));
                Err(refused)
            }
        }
    }

    /// Terrain following from `start`, taken as home on the ground there.
    async fn terrain(&self, items: &[Expanded], start: PlanPoint) -> Result<(), Refusal> {
        let terrain = &self.inputs.terrain;
        let home = home_ground(terrain, start, 0.0, HomeSource::PlannedTakeoff)
            .await
            .map_err(Refusal::of_issue)?;
        follow(items, &home, terrain, &FollowConfig::default())
            .await
            .map(|_| ())
            .map_err(|issues| Refusal::of_issue(first_of(issues)))
    }

    async fn buildings(&self, route: &[Waypoint]) -> Result<(), Refusal> {
        let route: Vec<(Utmk, f64)> = route.iter().map(|w| (utmk(w.at), w.amsl_m)).collect();
        route_clearance(&self.inputs.terrain, self.inputs.buildings.as_ref(), &route)
            .await
            .map_err(Refusal::of_issue)
    }

    /// The target's passes, and for a local grid its quality report.
    async fn passes(
        &self,
        target: &ReshootTarget,
    ) -> Result<(Vec<CapturePass>, Option<CaptureQuality>), Refusal> {
        let geoid = self.inputs.geoid.as_ref();
        if target.views.is_empty() && target.strips.is_empty() {
            return self.grid(target).await;
        }
        let mut passes = Vec::with_capacity(target.views.len() + target.strips.len());
        for view in &target.views {
            passes.push(view_pass(view, amsl(geoid, &view.position)?));
        }
        for strip in &target.strips {
            let high = amsl(geoid, &strip.start)?.max(amsl(geoid, &strip.end)?);
            passes.push(strip_pass(strip, high));
        }
        Ok((passes, None))
    }

    /// A local nadir grid and four obliques over the region, terrain following.
    async fn grid(
        &self,
        target: &ReshootTarget,
    ) -> Result<(Vec<CapturePass>, Option<CaptureQuality>), Refusal> {
        let region: Vec<LonLat> = target
            .region
            .iter()
            .map(|p| LonLat {
                lon: p.lon,
                lat: p.lat,
            })
            .collect();
        let area_m2 = ValidPolygon::from_ring(region).map_or(f64::INFINITY, |p| p.area_m2());
        if area_m2 > MAX_REGION_M2 {
            return Err(Refusal::new(
                DropReason::OverBudget,
                json!({ "reason": "region_too_large", "area_m2": area_m2, "max_m2": MAX_REGION_M2 }),
            ));
        }
        let mut intent = intent(self.request, Vec::new());
        intent.site = target
            .region
            .iter()
            .map(|p| PlanPoint {
                lat_deg: p.lat,
                lon_deg: p.lon,
            })
            .collect();
        intent.profiles = vec![CaptureProfile::FiveDirOblique {
            grid: GridSpec { angle_deg: 0.0 },
            pitch_deg: GRID_PITCH_DEG,
            headings: GRID_HEADINGS_DEG,
        }];
        let world = CaptureWorld {
            terrain: self.inputs.terrain.clone(),
            buildings: self.inputs.buildings.clone(),
            limit: self.inputs.limit.clone(),
        };
        let planned = compose(&world, WorldCaptureRequest { intent, home: None })
            .await
            .map_err(Refusal::of_issue)?;
        let path = planned.step.path.expect("compose plans a path");
        Ok((path.passes, Some(path.manifest.quality)))
    }
}

fn first_of(issues: Vec<PlanIssue>) -> PlanIssue {
    issues.into_iter().next().expect("a refusal names an issue")
}

/// Above sea level at `p`, or the drop when the geoid does not cover it.
fn amsl(geoid: &dyn Geoid, p: &GeoPoint3) -> Result<f64, Refusal> {
    match geoid.undulation_m(p.lat, p.lon) {
        Some(n) => Ok(p.h_ellipsoid_m - n),
        None => Err(Refusal::new(
            DropReason::TerrainUnknown,
            json!({
                "reason": "geoid_out_of_coverage",
                "point": PlanPoint { lat_deg: p.lat, lon_deg: p.lon },
            }),
        )),
    }
}

fn view_pass(view: &ViewRequest, amsl_m: f64) -> CapturePass {
    let at = to_utmk(LonLat {
        lon: view.position.lon,
        lat: view.position.lat,
    });
    let heading = view.look.heading_deg.to_radians();
    let half = VIEW_LINE_M / 2.0;
    let (dx, dy) = (heading.sin() * half, heading.cos() * half);
    let line = CaptureLine {
        from: plan_point(Utmk {
            x: at.x - dx,
            y: at.y - dy,
        }),
        to: plan_point(Utmk {
            x: at.x + dx,
            y: at.y + dy,
        }),
        gimbal_yaw_deg: 0.0,
        nose_deg: None,
    };
    one_line_pass(
        line,
        view_of(view.look.pitch_deg, view.look.heading_deg),
        amsl_m,
        view.look.pitch_deg,
        TRIGGER_M,
    )
}

fn strip_pass(strip: &StripRequest, amsl_m: f64) -> CapturePass {
    let [from, to] = [strip.start, strip.end].map(|p| PlanPoint {
        lat_deg: p.lat,
        lon_deg: p.lon,
    });
    let (a, b) = (utmk(from), utmk(to));
    let heading = (b.x - a.x).atan2(b.y - a.y).to_degrees();
    let line = CaptureLine {
        from,
        to,
        gimbal_yaw_deg: 0.0,
        nose_deg: None,
    };
    one_line_pass(
        line,
        view_of(strip.gimbal_pitch_deg, heading),
        amsl_m,
        strip.gimbal_pitch_deg,
        strip.spacing_m.max(TRIGGER_M),
    )
}

fn one_line_pass(
    line: CaptureLine,
    view: PassView,
    amsl_m: f64,
    pitch_deg: f64,
    photo_m: f64,
) -> CapturePass {
    CapturePass {
        view,
        alt: PlanAltitude {
            m: amsl_m,
            frame: AltitudeFrame::Amsl,
        },
        gimbal_pitch_deg: pitch_deg,
        photo: PhotoTrigger::Distance { m: photo_m },
        speed_mps: None,
        line_spacing_m: 0.0,
        lines: vec![line],
    }
}

fn view_of(pitch_deg: f64, heading_deg: f64) -> PassView {
    if pitch_deg <= -90.0 + NADIR_EPS_DEG {
        PassView::Nadir
    } else {
        PassView::Oblique {
            heading_deg: heading_deg.rem_euclid(360.0),
        }
    }
}

/// The photos a pass takes: the first at its start, then one each photo distance along it, the
/// turns between its lines included.
fn photos(pass: &CapturePass) -> u64 {
    let PhotoTrigger::Distance { m } = pass.photo else {
        return 0;
    };
    let points: Vec<PlanPoint> = pass.waypoints().collect();
    let length: f64 = points
        .windows(2)
        .map(|pair| distance_m(pair[0], pair[1]))
        .sum();
    (length / m).floor() as u64 + 1
}

fn transit_items(from: Waypoint, to: Waypoint) -> Vec<Expanded> {
    [from, to]
        .into_iter()
        .enumerate()
        .map(|(n, w)| Expanded {
            item: positioned(MavCmd::MAV_CMD_NAV_WAYPOINT, w.at, w.alt, [0.0; 4]),
            from: head(n),
            patrol: None,
        })
        .collect()
}

fn head(index: usize) -> StepRef {
    StepRef {
        slot: SlotRef::Head,
        index,
    }
}

/// The target's region, view points and strip ends.
fn outline(target: &ReshootTarget) -> Vec<Utmk> {
    target
        .region
        .iter()
        .map(|p| LonLat {
            lon: p.lon,
            lat: p.lat,
        })
        .chain(target.views.iter().map(|v| LonLat {
            lon: v.position.lon,
            lat: v.position.lat,
        }))
        .chain(target.strips.iter().flat_map(|s| {
            [s.start, s.end].map(|p| LonLat {
                lon: p.lon,
                lat: p.lat,
            })
        }))
        .map(to_utmk)
        .collect()
}

/// The intent every reshoot capture names, over `site`.
fn intent(request: &ReshootRequest, site: Vec<PlanPoint>) -> WorldCaptureIntent {
    let basis = &request.basis;
    WorldCaptureIntent {
        site,
        profiles: vec![CaptureProfile::QualityGuidedRevisit {
            request: request.id,
        }],
        altitude: AltitudeMode::TerrainFollow(FollowConfig::default()),
        camera: SurveyCamera {
            label: basis.camera.label.clone(),
            sensor_width_mm: basis.camera.sensor_width_mm,
            sensor_height_mm: basis.camera.sensor_height_mm,
            focal_length_mm: basis.camera.focal_length_mm,
            image_width_px: basis.camera.image_width_px,
            image_height_px: basis.camera.image_height_px,
        },
        trigger: CaptureTrigger::Distance { m: TRIGGER_M },
        exposure: ExposureHint {
            shutter_max_s: basis.exposure.shutter_max_s,
            iso_max: basis.exposure.iso_max,
        },
        targets: basis.targets,
        ground_checks: Vec::new(),
        battery: None,
    }
}

/// One world capture step flying `passes` in one sortie, its site the hull of `outline`.
/// `quality` is the local grids' report; without one the report holds only the photo count.
fn capture_step(
    request: &ReshootRequest,
    passes: &[CapturePass],
    outline: Vec<Utmk>,
    quality: Option<CaptureQuality>,
) -> PlanStep {
    let intent = intent(request, hull(outline).into_iter().map(plan_point).collect());
    let count = u32::try_from(passes.len()).unwrap_or(u32::MAX);
    let expected_photos = u32::try_from(passes.iter().map(photos).sum::<u64>()).unwrap_or(u32::MAX);
    let items = SORTIE_ITEMS + passes.iter().map(pass_item_count).sum::<usize>();
    let quality = quality.unwrap_or(CaptureQuality {
        surfaces: Vec::new(),
        gaps: Vec::new(),
        expected_photos,
        meets_targets: true,
        rings: Vec::new(),
    });
    let manifest = CaptureManifest {
        intent_digest: intent_digest(&intent),
        camera: intent.camera.clone(),
        trigger: intent.trigger,
        exposure: intent.exposure,
        expected_photos,
        ground_checks: Vec::new(),
        rtk_expected: true,
        quality,
        profiles: vec![ProfileTag::QualityGuidedRevisit],
        sortie: None,
    };
    PlanStep {
        id: "reshoot".to_owned(),
        item: MissionItem::Intent {
            intent: MissionIntent::WorldCapture(Box::new(WorldCaptureStep {
                path: Some(CapturePath {
                    planned_for: intent.clone(),
                    passes: passes.to_vec(),
                    manifest,
                    segments: vec![CaptureSegment {
                        profile: ProfileTag::QualityGuidedRevisit,
                        first_pass: 0,
                        passes: count,
                        merged_photos: 0,
                    }],
                    sorties: vec![SortieSplit {
                        first_pass: 0,
                        passes: count,
                        items: u32::try_from(items).unwrap_or(u32::MAX),
                        estimated_s: None,
                    }],
                }),
                intent,
                sortie: 0,
            })),
        },
    }
}

/// The mission of the kept targets: a takeoff to the request's lowest height, one world capture
/// step, and a return to launch. Nothing but the takeoff and the return when nothing is kept.
fn mission(request: &ReshootRequest, kept: &[Planned]) -> MissionPlan {
    let mut head = vec![PlanStep {
        id: "takeoff".to_owned(),
        item: MissionItem::Takeoff {
            alt: PlanAltitude {
                m: request.budget.alt_agl_m.0,
                frame: AltitudeFrame::Relative,
            },
        },
    }];
    if !kept.is_empty() {
        let passes: Vec<CapturePass> = kept.iter().flat_map(|k| k.passes.clone()).collect();
        let outline = kept.iter().flat_map(|k| k.outline.clone()).collect();
        let quality = union(kept);
        head.push(capture_step(request, &passes, outline, Some(quality)));
    }
    MissionPlan {
        version: PlanVersion,
        name: mission_name(request),
        head,
        lanes: Vec::new(),
        tail: vec![PlanStep {
            id: "rtl".to_owned(),
            item: MissionItem::Rtl,
        }],
        fences: Vec::new(),
        safety: SafetyProfile::default(),
    }
}

fn mission_name(request: &ReshootRequest) -> String {
    let id = request.id.to_string();
    format!(
        "재촬영 {} {}회차 {}",
        request.capture.as_str(),
        request.round,
        &id[..8]
    )
}

/// The local grids' quality reports together. A view or strip has none: the field analyser
/// judges those photos after the flight (G6-20).
fn union(kept: &[Planned]) -> CaptureQuality {
    let mut quality = CaptureQuality {
        surfaces: Vec::new(),
        gaps: Vec::new(),
        expected_photos: u32::try_from(kept.iter().map(|k| k.images).sum::<u64>())
            .unwrap_or(u32::MAX),
        meets_targets: true,
        rings: Vec::new(),
    };
    for part in kept.iter().filter_map(|k| k.quality.clone()) {
        quality.surfaces.extend(part.surfaces);
        quality.gaps.extend(part.gaps);
        quality.rings.extend(part.rings);
        quality.meets_targets &= part.meets_targets;
    }
    quality
}

/// The convex hull, counter-clockwise, collinear points left out.
fn hull(mut points: Vec<Utmk>) -> Vec<Utmk> {
    points.sort_by(|a, b| a.x.total_cmp(&b.x).then(a.y.total_cmp(&b.y)));
    points.dedup_by(|a, b| a.x == b.x && a.y == b.y);
    if points.len() < 3 {
        return points;
    }
    let cross = |o: Utmk, a: Utmk, b: Utmk| (a.x - o.x) * (b.y - o.y) - (a.y - o.y) * (b.x - o.x);
    let mut lower: Vec<Utmk> = Vec::new();
    for &p in &points {
        while lower.len() >= 2 && cross(lower[lower.len() - 2], lower[lower.len() - 1], p) <= 0.0 {
            lower.pop();
        }
        lower.push(p);
    }
    let mut upper: Vec<Utmk> = Vec::new();
    for &p in points.iter().rev() {
        while upper.len() >= 2 && cross(upper[upper.len() - 2], upper[upper.len() - 1], p) <= 0.0 {
            upper.pop();
        }
        upper.push(p);
    }
    lower.pop();
    upper.pop();
    lower.extend(upper);
    lower
}

fn utmk(p: PlanPoint) -> Utmk {
    to_utmk(LonLat {
        lon: p.lon_deg,
        lat: p.lat_deg,
    })
}

fn plan_point(p: Utmk) -> PlanPoint {
    let p = from_utmk(p);
    PlanPoint {
        lat_deg: p.lat,
        lon_deg: p.lon,
    }
}

fn distance_m(a: PlanPoint, b: PlanPoint) -> f64 {
    let (a, b) = (utmk(a), utmk(b));
    (b.x - a.x).hypot(b.y - a.y)
}

/// The request id a step's world capture names, when it is a quality guided revisit.
pub(crate) fn revisits(plan: &MissionPlan) -> Vec<ReshootRequestId> {
    plan.slots()
        .flat_map(|(_, steps)| steps.iter())
        .filter_map(|step| match &step.item {
            MissionItem::Intent {
                intent: MissionIntent::WorldCapture(capture),
            } => Some(capture),
            _ => None,
        })
        .flat_map(|capture| {
            let planned = capture
                .path
                .iter()
                .flat_map(|path| path.planned_for.profiles.iter());
            capture.intent.profiles.iter().chain(planned)
        })
        .filter_map(|profile| match profile {
            CaptureProfile::QualityGuidedRevisit { request } => Some(*request),
            _ => None,
        })
        .collect()
}
