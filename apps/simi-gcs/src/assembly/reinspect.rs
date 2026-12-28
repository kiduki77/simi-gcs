//! Reinspection missions (G6-09d, spec REC-15): a one-vehicle survey mission over the open
//! reshoot zones of a sortie's judgment, saved into the library with its `reinspects` edge.
//!
//! The mission is built from the judgment the operator read, named by its `input_key`, and only
//! from a judgment every input of which was read: a stale, pending, failed or partly read
//! judgment is refused. Only reshoot zones a reinspection flight has not closed go in; warn and
//! cannot-judge zones never do. One vehicle flies plan-1's route; several vehicles are a
//! follow-up (design G6-09 §8). A request repeated for the same judgment answers the mission the
//! first one made, while that mission is still in the library.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, PoisonError};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ops_api::lineage;
use ops_mission::Library;
use ops_mission::library::{LibraryError, Mission, MissionKey};
use ops_mission::plan::{
    AltitudeFrame, MissionIntent, MissionItem, MissionPlan, PlanAltitude, PlanPoint, PlanStep,
    PlanVersion, SafetyProfile, SpeedType,
};
use ops_mission::survey::{AreaSurvey, SurveyPattern, plan_area_survey};
use ops_records::RecordsError;
use ops_records::index::{self, DeviceId, SortieId, SortieKey, SortieKeyRef};
use ops_records::judgment::service::{Judgments, ReflightsPort, SortieJudgmentAnswer, UnreadInput};
use ops_records::judgment::vocabulary::{ReinspectionPlanReason, Verdict};
use serde::{Deserialize, Serialize};
use simi_http::{
    Actor, ApiError, AssistantClass, Audit, Auth, DomainError, Params, Role, RouteSpec, Routes,
};
use simi_store::{Store, StoreError};
use utoipa::ToSchema;

use crate::assembly::records::GcsReflights;

/// Vehicles a request may name. Only one is planned today.
const MAX_VEHICLES: u32 = 4;

/// The mission one judgment made, taken by one request at a time.
type MadeSlot = Arc<tokio::sync::Mutex<Option<MissionKey>>>;

/// What the reinspection route reads and writes.
pub(crate) struct ReinspectParts {
    pub store: Store,
    pub library: Library,
    pub judgments: Judgments,
    /// The source sortie of the reinspection mission a sortie flew.
    pub reflights: Arc<dyn ReflightsPort>,
    /// The mission each judgment made, for a repeated request. Lost on restart.
    pub made: Mutex<HashMap<(SortieKey, String), MadeSlot>>,
}

impl ReinspectParts {
    pub fn new(store: Store, library: Library, judgments: Judgments) -> ReinspectParts {
        ReinspectParts {
            reflights: Arc::new(GcsReflights(store.clone())),
            store,
            library,
            judgments,
            made: Mutex::default(),
        }
    }

    /// The slot of the mission made from `input_key` of `key`.
    fn slot(&self, key: &SortieKey, input_key: &str) -> MadeSlot {
        let mut made = self.made.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(made.entry((key.clone(), input_key.to_owned())).or_default())
    }
}

/// `POST /sorties/{device_id}/{sortie_id}/reinspection-mission` body.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub(crate) struct ReinspectionRequest {
    /// The `input_key` of the judgment the operator read.
    #[schema(pattern = "^[0-9a-f]{64}$")]
    pub input_key: String,
    #[schema(minimum = 1, maximum = 4)]
    pub vehicles: u32,
    /// The mission name. The server names it after the sortie when it is absent.
    pub name: Option<String>,
    /// The library folder; absent is the top level.
    pub folder: Option<String>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct ReinspectionAnswer {
    /// `false` when an earlier request for the same judgment made the mission.
    pub created: bool,
    pub mission: ReinspectionMission,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub(crate) struct ReinspectionMission {
    pub key: MissionKey,
    pub revision: u32,
    pub name: String,
}

impl From<&Mission> for ReinspectionMission {
    fn from(mission: &Mission) -> Self {
        ReinspectionMission {
            key: mission.summary.key.clone(),
            revision: mission.summary.revision,
            name: mission.summary.name.clone(),
        }
    }
}

/// Why no reinspection mission was made. Nothing is written for any of them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ReinspectError {
    InvalidVehicleCount {
        vehicles: u32,
    },
    /// The judgment's inputs changed since the operator read it; `input_key` is the current one.
    JudgmentChanged {
        input_key: String,
    },
    JudgmentPending,
    JudgmentFailed,
    /// The judgment was made without these inputs, which could not be read now.
    JudgmentIncomplete {
        inputs: BTreeSet<UnreadInput>,
    },
    /// No reshoot zone is open: none was found, reinspection flights closed them, or the sortie
    /// is a world capture, which this judgment does not judge.
    NothingToReinspect,
    /// The judgment has no planned route for this many vehicles.
    ReinspectionPlanUnavailable {
        vehicles: u32,
        reason: Option<ReinspectionPlanReason>,
    },
    /// The sortie flew a reinspection mission of `root`; its zones are reinspected from there.
    ReinspectRootInstead {
        root: SortieKeyRef,
    },
}

impl DomainError for ReinspectError {
    fn code(&self) -> &'static str {
        match self {
            ReinspectError::InvalidVehicleCount { .. } => "invalid_vehicle_count",
            ReinspectError::JudgmentChanged { .. } => "judgment_changed",
            ReinspectError::JudgmentPending => "judgment_pending",
            ReinspectError::JudgmentFailed => "judgment_failed",
            ReinspectError::JudgmentIncomplete { .. } => "judgment_incomplete",
            ReinspectError::NothingToReinspect => "nothing_to_reinspect",
            ReinspectError::ReinspectionPlanUnavailable { .. } => "reinspection_plan_unavailable",
            ReinspectError::ReinspectRootInstead { .. } => "reinspect_root_instead",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            ReinspectError::InvalidVehicleCount { .. } | ReinspectError::NothingToReinspect => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            ReinspectError::JudgmentChanged { .. }
            | ReinspectError::JudgmentPending
            | ReinspectError::JudgmentFailed
            | ReinspectError::JudgmentIncomplete { .. }
            | ReinspectError::ReinspectionPlanUnavailable { .. }
            | ReinspectError::ReinspectRootInstead { .. } => StatusCode::CONFLICT,
        }
    }

    fn params(&self) -> Params {
        let value = match self {
            ReinspectError::InvalidVehicleCount { vehicles } => {
                serde_json::json!({ "vehicles": vehicles, "min": 1, "max": MAX_VEHICLES })
            }
            ReinspectError::JudgmentChanged { input_key } => {
                serde_json::json!({ "input_key": input_key })
            }
            ReinspectError::JudgmentIncomplete { inputs } => {
                serde_json::json!({ "inputs": inputs })
            }
            ReinspectError::ReinspectionPlanUnavailable { vehicles, reason } => {
                serde_json::json!({ "vehicles": vehicles, "reason": reason })
            }
            ReinspectError::ReinspectRootInstead { root } => serde_json::json!({ "root": root }),
            ReinspectError::JudgmentPending
            | ReinspectError::JudgmentFailed
            | ReinspectError::NothingToReinspect => return Params::new(),
        };
        match value {
            serde_json::Value::Object(params) => params,
            _ => Params::new(),
        }
    }

    /// The old GCS made reinspection missions in the browser; its server had no such refusal.
    fn situations() -> &'static [&'static str] {
        &[]
    }
}

/// The parts of a judgment a reinspection mission is made from, as the judgment answers them.
#[derive(Debug, Deserialize)]
struct Judged {
    areas: Vec<Area>,
    reinspection_plans: Vec<Plan>,
}

#[derive(Debug, Deserialize)]
struct Area {
    evidence_id: String,
    verdict: Verdict,
    /// Present on a reshoot zone; `null` once a reinspection flight filled it.
    #[serde(default)]
    reinspect: Option<Zone>,
    #[serde(default)]
    closed: Option<bool>,
}

impl Area {
    fn open(&self) -> bool {
        self.verdict == Verdict::Reshoot && self.reinspect.is_some() && self.closed != Some(true)
    }
}

/// How to shoot one reshoot zone again.
#[derive(Debug, Clone, Deserialize)]
struct Zone {
    /// `(lon, lat)`, open.
    area: Vec<(f64, f64)>,
    /// Above the vehicle's home.
    altitude_m: f64,
    line_spacing_m: f64,
    angle_deg: f64,
    photo_distance_m: f64,
    gimbal_pitch_deg: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct Plan {
    vehicles: usize,
    state: PlanState,
    reason: Option<ReinspectionPlanReason>,
    flights: Vec<Flight>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PlanState {
    Planned,
    NotPlanned,
}

#[derive(Debug, Deserialize)]
struct Flight {
    speed_m_s: f64,
    pieces: Vec<Piece>,
}

#[derive(Debug, Deserialize)]
struct Piece {
    area_id: String,
    reinspect: Zone,
}

/// The zones one vehicle flies and the speed its route was timed at, from the open zones of a
/// judgment and its plan for `vehicles`.
fn route(judged: &Judged, vehicles: u32) -> Result<(Vec<Zone>, f64), ReinspectError> {
    let open: BTreeSet<&str> = judged
        .areas
        .iter()
        .filter(|area| area.open())
        .map(|area| area.evidence_id.as_str())
        .collect();
    if open.is_empty() {
        return Err(ReinspectError::NothingToReinspect);
    }
    let plan = judged
        .reinspection_plans
        .iter()
        .find(|plan| u32::try_from(plan.vehicles) == Ok(vehicles));
    let unavailable = |reason| ReinspectError::ReinspectionPlanUnavailable { vehicles, reason };
    let Some(plan) = plan else {
        return Err(unavailable(None));
    };
    let flight = match (plan.state, plan.flights.as_slice()) {
        (PlanState::Planned, [flight]) if vehicles == 1 => flight,
        _ => return Err(unavailable(plan.reason)),
    };
    let zones: Vec<Zone> = flight
        .pieces
        .iter()
        .filter(|piece| open.contains(piece.area_id.as_str()))
        .map(|piece| piece.reinspect.clone())
        .collect();
    if zones.is_empty() {
        return Err(ReinspectError::NothingToReinspect);
    }
    Ok((zones, flight.speed_m_s))
}

fn relative(m: f64) -> PlanAltitude {
    PlanAltitude {
        m,
        frame: AltitudeFrame::Relative,
    }
}

/// The old `plannedReinspectionMission` for one vehicle: take off to the first zone's altitude,
/// fly at the speed the route was timed at, point the gimbal as the first zone was shot, survey
/// each zone in route order, and return to launch.
fn mission_plan(name: String, zones: &[Zone], speed_m_s: f64) -> Result<MissionPlan, LibraryError> {
    let first = &zones[0];
    let mut head = vec![
        PlanStep {
            id: "takeoff".to_owned(),
            item: MissionItem::Takeoff {
                alt: relative(first.altitude_m),
            },
        },
        PlanStep {
            id: "speed".to_owned(),
            item: MissionItem::ChangeSpeed {
                speed_type: SpeedType::Groundspeed,
                speed_mps: speed_m_s,
            },
        },
    ];
    if let Some(pitch_deg) = first.gimbal_pitch_deg {
        head.push(PlanStep {
            id: "gimbal".to_owned(),
            item: MissionItem::Gimbal {
                pitch_deg,
                yaw_deg: 0.0,
            },
        });
    }
    for (n, zone) in zones.iter().enumerate() {
        let survey_id = format!("reinspect-{}", n + 1);
        let planned = plan_area_survey(&AreaSurvey {
            survey_id: survey_id.clone(),
            area: zone
                .area
                .iter()
                .map(|&(lon, lat)| PlanPoint {
                    lat_deg: lat,
                    lon_deg: lon,
                })
                .collect(),
            angle_deg: zone.angle_deg,
            pattern: SurveyPattern::Spacing {
                alt_m: zone.altitude_m,
                line_spacing_m: zone.line_spacing_m,
                photo_distance_m: Some(zone.photo_distance_m),
            },
        })
        .map_err(|issue| LibraryError::InvalidPlan(vec![issue]))?;
        head.push(PlanStep {
            id: survey_id,
            item: MissionItem::Intent {
                intent: MissionIntent::Survey(Box::new(planned.intent)),
            },
        });
    }
    Ok(MissionPlan {
        version: PlanVersion,
        name,
        head,
        lanes: Vec::new(),
        tail: vec![PlanStep {
            id: "rtl".to_owned(),
            item: MissionItem::Rtl,
        }],
        fences: Vec::new(),
        safety: SafetyProfile::default(),
    })
}

/// `POST /sorties/{device_id}/{sortie_id}/reinspection-mission`, to nest under `/api/ops/v1`.
pub(crate) fn routes(parts: ReinspectParts) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(reinspection_mission),
            RouteSpec {
                auth: Auth::Session(Role::Operator),
                audit: Audit::NotAudited("audited in the library's own transaction"),
                assistant: AssistantClass::Proposal,
            },
        )
        .with_state(Arc::new(parts))
}

#[utoipa::path(post, path = "/sorties/{device_id}/{sortie_id}/reinspection-mission",
    params(("device_id" = String, Path), ("sortie_id" = String, Path)),
    request_body = ReinspectionRequest,
    responses(
        (status = 201, body = ReinspectionAnswer),
        (status = 200, body = ReinspectionAnswer,
            description = "an earlier request for the same judgment made the mission"),
        (status = 409, description = "judgment_changed, judgment_pending, judgment_failed, \
            judgment_incomplete, reinspection_plan_unavailable, reinspect_root_instead"),
        (status = 422, description = "invalid_sortie_key, invalid_vehicle_count, \
            nothing_to_reinspect, invalid_mission, invalid_mission_name, invalid_folder"),
        (status = 404, description = "sortie_not_held"),
        (status = 503, description = "records_unavailable, storage_unavailable"),
    ))]
async fn reinspection_mission(
    State(parts): State<Arc<ReinspectParts>>,
    actor: Actor,
    Path((device_id, sortie_id)): Path<(String, String)>,
    Json(request): Json<ReinspectionRequest>,
) -> Result<(StatusCode, Json<ReinspectionAnswer>), ApiError> {
    let key = DeviceId::parse(&device_id)
        .zip(SortieId::parse(&sortie_id))
        .map(|(device, sortie)| SortieKey { device, sortie })
        .ok_or_else(|| RecordsError::InvalidSortieKey {
            value: format!("{device_id}/{sortie_id}"),
        })?;
    if !(1..=MAX_VEHICLES).contains(&request.vehicles) {
        return Err(ReinspectError::InvalidVehicleCount {
            vehicles: request.vehicles,
        }
        .into());
    }
    match parts.reflights.root_of(&key).await {
        Ok(Some(root)) if root != key => {
            return Err(ReinspectError::ReinspectRootInstead {
                root: SortieKeyRef {
                    device_id: root.device.as_str().to_owned(),
                    sortie_id: root.sortie.as_str().to_owned(),
                },
            }
            .into());
        }
        Ok(_) => {}
        Err(_) => return Err(RecordsError::RecordsUnavailable.into()),
    }
    let (answer, unread) = parts.judgments.sortie_and_unread(&key).await?;
    let (SortieJudgmentAnswer::Judged { input_key, .. }
    | SortieJudgmentAnswer::Pending { input_key, .. }
    | SortieJudgmentAnswer::Failed { input_key, .. }) = &answer;
    if *input_key != request.input_key {
        return Err(ReinspectError::JudgmentChanged {
            input_key: input_key.clone(),
        }
        .into());
    }
    let body = match answer {
        SortieJudgmentAnswer::Judged { .. } if !unread.is_empty() => {
            return Err(ReinspectError::JudgmentIncomplete { inputs: unread }.into());
        }
        SortieJudgmentAnswer::Judged { judgment, .. } => judgment,
        SortieJudgmentAnswer::Pending { .. } => return Err(ReinspectError::JudgmentPending.into()),
        SortieJudgmentAnswer::Failed { .. } => return Err(ReinspectError::JudgmentFailed.into()),
    };
    let judged: Judged = serde_json::from_str(body.get()).map_err(|error| {
        tracing::error!(%error, "a judgment does not read as a reinspection source");
        RecordsError::RecordsUnavailable
    })?;
    let (zones, speed_m_s) = route(&judged, request.vehicles)?;

    let slot = parts.slot(&key, &request.input_key);
    let mut made = slot.lock().await;
    if let Some(mission) = made.as_ref() {
        match parts.library.get(mission.clone()).await {
            Ok(mission) => {
                return Ok((
                    StatusCode::OK,
                    Json(ReinspectionAnswer {
                        created: false,
                        mission: ReinspectionMission::from(&mission),
                    }),
                ));
            }
            Err(LibraryError::UnknownMission) => {}
            Err(error) => return Err(error.into()),
        }
    }
    let name = request
        .name
        .unwrap_or_else(|| format!("재점검 {} · {}곳", key.sortie.as_str(), zones.len()));
    let plan = mission_plan(name, &zones, speed_m_s)?;
    let wanted = key.clone();
    let sysid = parts
        .store
        .read(move |conn| index::get(conn, &wanted))
        .await
        .map_err(|error: StoreError| {
            tracing::warn!(%error, "the sortie index is unreadable");
            RecordsError::RecordsUnavailable
        })?
        .ok_or(RecordsError::SortieNotHeld)?
        .row
        .sysid;
    let of = lineage::Sortie::new(key.device.as_str(), key.sortie.as_str())
        .ok_or(RecordsError::RecordsUnavailable)?;
    let mission = parts
        .library
        .create_reinspection(request.folder, plan, of, sysid, actor)
        .await?;
    *made = Some(mission.summary.key.clone());
    Ok((
        StatusCode::CREATED,
        Json(ReinspectionAnswer {
            created: true,
            mission: ReinspectionMission::from(&mission),
        }),
    ))
}

#[cfg(test)]
#[path = "reinspect_tests.rs"]
mod tests;

/// The old `reinspection_mission_document.test.ts` and `reinspectionDraft` cases.
#[cfg(test)]
mod route_tests {
    use serde_json::{Value, json};

    use super::*;

    fn zone(lon: f64, altitude_m: f64, pitch: Option<f64>) -> Value {
        json!({
            "area": [[lon, 37.5], [lon + 0.0008, 37.5], [lon + 0.0008, 37.5005], [lon, 37.5005]],
            "altitude_m": altitude_m, "line_spacing_m": 15.0, "angle_deg": 0.0,
            "photo_distance_m": 12.0, "gimbal_pitch_deg": pitch,
        })
    }

    fn reshoot(id: &str, reinspect: Value, closed: bool) -> Value {
        let mut row = json!({ "evidence_id": id, "verdict": "reshoot", "closed": closed });
        row["reinspect"] = reinspect;
        row
    }

    fn planned(vehicles: usize, pieces: &[(&str, Value)]) -> Value {
        let pieces: Vec<Value> = pieces
            .iter()
            .map(|(id, zone)| json!({ "area_id": id, "reinspect": zone }))
            .collect();
        json!({
            "vehicles": vehicles, "state": "planned", "reason": null,
            "flights": [{ "speed_m_s": 6.5, "pieces": pieces }],
        })
    }

    fn judged(areas: Vec<Value>, plans: Vec<Value>) -> Judged {
        let mut judgment = json!({});
        judgment["areas"] = Value::Array(areas);
        judgment["reinspection_plans"] = Value::Array(plans);
        serde_json::from_value(judgment).unwrap()
    }

    #[test]
    fn only_open_reshoot_zones_are_flown_in_route_order() {
        let (a, c) = (
            zone(127.0, 60.0, Some(-90.0)),
            zone(127.01, 50.0, Some(-80.0)),
        );
        let judgment = judged(
            vec![
                reshoot("area-1", a.clone(), false),
                reshoot("area-2", Value::Null, true),
                reshoot("area-3", c.clone(), false),
                reshoot("area-4", zone(127.02, 60.0, None), true),
                json!({ "evidence_id": "area-5", "verdict": "warn" }),
                json!({ "evidence_id": "area-6", "verdict": "cannot_judge" }),
            ],
            vec![planned(
                1,
                &[
                    ("area-3", c),
                    ("area-4", zone(127.02, 60.0, None)),
                    ("area-1", a),
                ],
            )],
        );
        let (zones, speed) = route(&judgment, 1).unwrap();
        assert_eq!(speed, 6.5);
        let altitudes: Vec<f64> = zones.iter().map(|zone| zone.altitude_m).collect();
        assert_eq!(
            altitudes,
            [50.0, 60.0],
            "area-3 then area-1; closed area-4 left out"
        );
    }

    #[test]
    fn no_open_zone_or_no_route_is_refused() {
        let closed = judged(vec![reshoot("area-1", Value::Null, true)], Vec::new());
        assert_eq!(
            route(&closed, 1).unwrap_err(),
            ReinspectError::NothingToReinspect
        );
        let open = vec![reshoot("area-1", zone(127.0, 60.0, None), false)];
        assert_eq!(
            route(&judged(open, Vec::new()), 1).unwrap_err(),
            ReinspectError::ReinspectionPlanUnavailable {
                vehicles: 1,
                reason: None
            },
            "a judgment without plans has no route"
        );
        let open = vec![reshoot("area-1", zone(127.0, 60.0, None), false)];
        let two = planned(2, &[("area-1", zone(127.0, 60.0, None))]);
        assert_eq!(
            route(&judged(open, vec![two]), 2).unwrap_err(),
            ReinspectError::ReinspectionPlanUnavailable {
                vehicles: 2,
                reason: None
            },
            "several vehicles are not flown from here"
        );
    }

    #[test]
    fn the_first_zone_sets_takeoff_and_gimbal() {
        let zones: Vec<Zone> = [zone(127.0, 45.0, None), zone(127.01, 60.0, Some(-70.0))]
            .into_iter()
            .map(|zone| serde_json::from_value(zone).unwrap())
            .collect();
        let plan = mission_plan("north".to_owned(), &zones, 5.0).unwrap();
        let plan = serde_json::to_value(&plan).unwrap();
        let kinds: Vec<&str> = plan["head"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| step["item"]["kind"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            ["takeoff", "change_speed", "intent", "intent"],
            "no gimbal step when the first zone names no pitch: {plan}"
        );
        assert_eq!(
            plan["head"][0]["item"]["alt"],
            json!({ "m": 45.0, "frame": "relative" })
        );
        assert_eq!(
            plan["head"][3]["item"]["intent"]["geometry"]["alt"]["m"],
            60.0
        );
    }
}
