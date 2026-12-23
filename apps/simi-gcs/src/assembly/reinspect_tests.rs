//! G6-09d acceptance tests (frozen): rows R1 to R4 and R6 of design G6-09. A real judgment
//! service runs over a temporary `gcs.db`, whose engine answers the real judgment with scripted
//! reshoot zones and reinspection plans, and the real reinspection-flight port reads the
//! library's uploads and lineage.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use ops_api::lineage::{self, LineageNode};
use ops_api::{ArmedGuard, FleetSnapshot, Sysid, SystemClock, VehicleSnapshot, VehicleStates};
use ops_mission::Library;
use ops_mission::library::MissionKey;
use ops_records::archive_io::{ArchivedCamera, ContextPort, FlownPlanAnswer};
use ops_records::cache::CACHE_FILE;
use ops_records::clearance::{
    Ground, GroundGrid, GroundSource, SortieTerrain, TerrainTooLarge, TrackBox,
};
use ops_records::index::{
    self, ARCHIVE_DIR, Archive, DeviceId, EndReason, IndexedSortie, SortieId, SortieKey,
};
use ops_records::judgment::answer::{
    AreaRow, PlanFlight, PlanPiece, PlanRow, PlanState, Reinspect, ReshootCost, SortieJudgment,
};
use ops_records::judgment::assembly::judge;
use ops_records::judgment::inputs::{JudgmentInputs, ReinspectionPlanner};
use ops_records::judgment::service::{Engine, JudgmentParts, JudgmentPorts, Judgments};
use ops_records::judgment::vocabulary::{ReinspectionPlanReason, Verdict};
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::lineage::NodeKey;
use simi_store::{Durability, Store, StoreError};
use tempfile::TempDir;
use tokio::sync::watch;
use tower::ServiceExt as _;

use super::{ReinspectParts, routes};
use crate::assembly::records::{GcsReflights, ReshootPlanner, sortie_cache};

const DEVICE: &str = "dx-0123456789ABCDEF";
const SORTIE: &str = "3-20261208T101500Z";
const ARMED: i64 = 1_765_188_900_000;
/// Every answer the main service gives is the computed one.
const HOUR: Duration = Duration::from_secs(3600);
/// The cruise speed plan-1 flies its zone at.
const SPEED: f64 = 7.0;
/// Reshoot zone A, `(lon, lat)`, open: about 70 m by 55 m.
const ZONE_A: [(f64, f64); 4] = [
    (127.0, 37.5),
    (127.0008, 37.5),
    (127.0008, 37.5005),
    (127.0, 37.5005),
];

/// What the scripted engine puts over the real judgment of one sortie.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Script {
    /// Zone A open, zone B closed by a reflight, a warn zone and a cannot-judge zone; plan-1
    /// planned over A, plan-2 not planned.
    Reshoot,
    /// [`Script::Reshoot`] with plan-1 not planned either.
    Unplanned,
    /// One reshoot zone, closed, and a warn zone; no plan.
    AllClosed,
    /// The real judgment of capture records that name an orbit profile.
    WorldCapture,
    Panic,
    /// [`Script::Reshoot`], once the engine is released.
    Held,
}

struct ScriptedEngine {
    scripts: Mutex<HashMap<String, Script>>,
    held: Mutex<bool>,
    gate: Condvar,
}

impl Default for ScriptedEngine {
    fn default() -> Self {
        ScriptedEngine {
            scripts: Mutex::new(HashMap::new()),
            held: Mutex::new(true),
            gate: Condvar::new(),
        }
    }
}

impl ScriptedEngine {
    fn release(&self) {
        *self.held.lock().unwrap() = false;
        self.gate.notify_all();
    }
}

/// Releases a held engine however the test ends, so a failing test never leaves a judgment
/// thread waiting.
struct Release(Arc<ScriptedEngine>);

impl Drop for Release {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl Engine for ScriptedEngine {
    fn version(&self) -> String {
        "reinspect-engine-1".to_owned()
    }

    fn judge(&self, inputs: &JudgmentInputs, planner: &dyn ReinspectionPlanner) -> SortieJudgment {
        let script = self
            .scripts
            .lock()
            .unwrap()
            .get(&inputs.sortie.sortie_id)
            .copied()
            .unwrap_or(Script::Reshoot);
        match script {
            Script::Panic => panic!("the scripted engine panics"),
            Script::Held => {
                let mut held = self.held.lock().unwrap();
                while *held {
                    held = self.gate.wait(held).unwrap();
                }
            }
            Script::WorldCapture => {
                let mut orbit = inputs.clone();
                orbit.world_capture = true;
                return judge(&orbit, planner);
            }
            Script::Reshoot | Script::Unplanned | Script::AllClosed => {}
        }
        let mut judgment = judge(inputs, planner);
        let (areas, plans) = match script {
            Script::AllClosed => (
                vec![
                    area(&judgment, 1, Verdict::Reshoot, Some(closed_cost())),
                    area(&judgment, 2, Verdict::Warn, None),
                ],
                Vec::new(),
            ),
            _ => (
                vec![
                    area(&judgment, 1, Verdict::Reshoot, Some(open_cost())),
                    area(&judgment, 2, Verdict::Reshoot, Some(closed_cost())),
                    area(&judgment, 3, Verdict::Warn, None),
                    area(&judgment, 4, Verdict::CannotJudge, None),
                ],
                vec![
                    plan_row(&judgment, 1, script != Script::Unplanned),
                    plan_row(&judgment, 2, false),
                ],
            ),
        };
        let reshoot = areas
            .iter()
            .filter(|row| row.verdict == Verdict::Reshoot)
            .count();
        let open = areas
            .iter()
            .filter(|row| {
                row.reshoot
                    .as_ref()
                    .is_some_and(|cost| cost.reinspect.is_some())
            })
            .count();
        judgment.area_total = areas.len();
        judgment.reshoot_area_total = reshoot;
        judgment.remaining_reshoot_area_total = Some(open);
        judgment.areas = areas;
        judgment.reinspection_plans = plans;
        judgment
    }
}

fn zone_a() -> Reinspect {
    Reinspect {
        area: ZONE_A.to_vec(),
        altitude_m: 60.0,
        line_spacing_m: 15.0,
        angle_deg: 0.0,
        photo_distance_m: 12.0,
        gimbal_pitch_deg: Some(-90.0),
    }
}

fn open_cost() -> ReshootCost {
    ReshootCost {
        missed_shutter_total: 3,
        est_flight_min: Some(4.2),
        flight_time_reason: None,
        est_batteries: Some(1),
        battery_reason: None,
        remaining_m2: Some(3000),
        reinspect: Some(zone_a()),
        closed: Some(false),
    }
}

/// A reshoot zone a reinspection flight has filled: what the engine answers for it.
fn closed_cost() -> ReshootCost {
    ReshootCost {
        missed_shutter_total: 0,
        est_flight_min: Some(0.0),
        flight_time_reason: None,
        est_batteries: Some(0),
        battery_reason: None,
        remaining_m2: Some(10),
        reinspect: None,
        closed: Some(true),
    }
}

fn area(
    judgment: &SortieJudgment,
    number: usize,
    verdict: Verdict,
    reshoot: Option<ReshootCost>,
) -> AreaRow {
    AreaRow {
        device_id: judgment.device_id.clone(),
        sortie_id: judgment.sortie_id.clone(),
        evidence_id: format!("area-{number}"),
        area_m2: 3500,
        at_ms: None,
        lead_finding_id: format!("finding-{number}"),
        finding_total: 1,
        verdict,
        reshoot,
    }
}

fn plan_row(judgment: &SortieJudgment, vehicles: usize, planned: bool) -> PlanRow {
    let flights = if planned {
        vec![PlanFlight {
            vehicle_device_id: judgment.device_id.clone(),
            vehicle_sysid: Some(3),
            speed_m_s: SPEED,
            launch_rank: 1,
            landing_rank: 1,
            layer_m: None,
            return_to: None,
            est_flight_min: 4.2,
            est_batteries: Some(1),
            battery_reason: None,
            pieces: vec![PlanPiece {
                area_id: "area-1".to_owned(),
                reinspect: zone_a(),
                entry: ZONE_A[0],
                exit: ZONE_A[2],
                approach: true,
                depart: true,
            }],
        }]
    } else {
        Vec::new()
    };
    let one = |text: &str| if planned { text } else { "" }.to_owned();
    PlanRow {
        device_id: judgment.device_id.clone(),
        sortie_id: judgment.sortie_id.clone(),
        evidence_id: format!("plan-{vehicles}"),
        vehicles,
        state: if planned {
            PlanState::Planned
        } else {
            PlanState::NotPlanned
        },
        reason: (!planned).then_some(ReinspectionPlanReason::PlannerRejected),
        open_area_total: 1,
        route_min: None,
        flights,
        makespan_min: planned.then_some(4.2),
        total_min: planned.then_some(4.2),
        est_batteries: planned.then_some(1),
        flight_minutes: one("4.2"),
        flight_batteries: planned.then(|| "1".to_owned()),
        launch_order: one("1"),
        landing_order: one("1"),
        flight_area_totals: one("1"),
    }
}

/// No camera mount known (a permanent unknown) and no plan flown, unless a sysid's live upload
/// is set unreadable (a transient unknown).
#[derive(Default)]
struct Context {
    unreadable: Mutex<HashSet<u8>>,
}

impl ContextPort for Context {
    fn cameras(&self, _: Sysid) -> BoxFuture<'_, Option<Vec<ArchivedCamera>>> {
        Box::pin(async { None })
    }

    fn flown_plan(&self, sysid: Sysid, _: i64, _: i64) -> BoxFuture<'_, FlownPlanAnswer> {
        let plan = if self.unreadable.lock().unwrap().contains(&sysid.get()) {
            FlownPlanAnswer::Unavailable
        } else {
            FlownPlanAnswer::NoPlan
        };
        Box::pin(async move { plan })
    }
}

/// Flat ground at 30 m from one source.
struct Flat;

impl Flat {
    fn known() -> Ground {
        Ground::Known {
            amsl_m: 30.0,
            source: Arc::new(GroundSource {
                id: "test-dem".to_owned(),
                name: "Test DEM".to_owned(),
                resolution_m: Some(5.0),
                attribution: "test".to_owned(),
            }),
        }
    }
}

impl SortieTerrain for Flat {
    fn sources_key(&self) -> BoxFuture<'_, String> {
        Box::pin(async { "dem-1".to_owned() })
    }

    fn surface(
        &self,
        points: Vec<(f64, f64)>,
    ) -> BoxFuture<'_, Result<Vec<Ground>, TerrainTooLarge>> {
        Box::pin(async move { Ok(points.iter().map(|_| Flat::known()).collect()) })
    }

    fn standing(&self, _: (f64, f64)) -> BoxFuture<'_, Result<Ground, TerrainTooLarge>> {
        Box::pin(async { Ok(Flat::known()) })
    }

    fn grid(&self, bounds: TrackBox, _: u32) -> BoxFuture<'_, Result<GroundGrid, TerrainTooLarge>> {
        Box::pin(async move {
            Ok(GroundGrid {
                bounds,
                cols: 2,
                rows: 2,
                heights: vec![Flat::known(); 4],
            })
        })
    }
}

/// No vehicle is connected: the background guard is clear.
struct NoVehicles(watch::Sender<FleetSnapshot>);

impl VehicleStates for NoVehicles {
    fn snapshot(&self, _: Sysid) -> Option<Arc<VehicleSnapshot>> {
        None
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.0.subscribe()
    }
}

struct Operator;

impl Authenticator for Operator {
    fn identify<'a>(&'a self, _: &'a HeaderMap) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        Box::pin(async { Ok(Some(operator())) })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

fn operator() -> Actor {
    Actor::User {
        id: 1,
        username: "operator".to_owned(),
        role: Role::Operator,
    }
}

fn sortie_key(sortie: &str) -> SortieKey {
    SortieKey {
        device: DeviceId::parse(DEVICE).unwrap(),
        sortie: SortieId::parse(sortie).unwrap(),
    }
}

fn held(sortie: &str, sysid: u8, armed_at_ms: i64) -> IndexedSortie {
    IndexedSortie {
        row: index::SortieIndexRow {
            key: sortie_key(sortie),
            generation: NonZeroU64::MIN,
            origin: ops_records::RecordOrigin::Real,
            sysid: Some(Sysid::new(sysid).unwrap()),
            armed_at_ms: Some(armed_at_ms),
            disarmed_at_ms: Some(armed_at_ms + 600_000),
            end: EndReason::Disarm,
            holding: index::Holding::All,
            archive: index::ArchiveState::Ok,
        },
        files: Vec::new(),
    }
}

/// `<device>.<sortie>`, the id of the sortie's lineage node.
fn sortie_id_of(key: &SortieKey) -> String {
    let sortie = lineage::Sortie::new(key.device.as_str(), key.sortie.as_str()).unwrap();
    format!("{}.{}", sortie.device_id(), sortie.sortie_id())
}

fn sortie_node(key: &SortieKey) -> String {
    LineageNode::Sortie(lineage::Sortie::new(key.device.as_str(), key.sortie.as_str()).unwrap())
        .key()
}

fn first_revision_node(mission: &MissionKey) -> NodeKey {
    let revision = lineage::MissionRevision::new(mission.as_str(), NonZeroU32::MIN).unwrap();
    NodeKey::parse(&LineageNode::MissionRevision(revision).key()).unwrap()
}

fn request(input_key: &str, vehicles: u32) -> Value {
    json!({ "input_key": input_key, "vehicles": vehicles })
}

/// A judgment service and the reinspection route over one temporary `gcs.db`.
struct Rig {
    _dir: TempDir,
    store: Store,
    library: Library,
    judgments: Judgments,
    engine: Arc<ScriptedEngine>,
    context: Arc<Context>,
    router: Router,
}

impl Rig {
    async fn start(answer_wait: Duration) -> Rig {
        let dir = TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[
                simi_http::MIGRATIONS,
                catalog::MIGRATIONS,
                fleet_registry::MIGRATIONS,
                ops_mission::MIGRATIONS,
                ops_records::MIGRATIONS,
                simi_store::lineage::MIGRATIONS,
            ])
            .await
            .unwrap();
        let (cache, _) = sortie_cache(&dir.path().join(CACHE_FILE)).await.unwrap();
        let engine = Arc::new(ScriptedEngine::default());
        let context = Arc::new(Context::default());
        let vehicles = NoVehicles(watch::channel(Arc::new(BTreeMap::new())).0);
        let mut parts = JudgmentParts::new(JudgmentPorts {
            index: store.clone(),
            cache,
            archive: Archive::new(dir.path().join(ARCHIVE_DIR)),
            context: context.clone(),
            terrain: Arc::new(Flat),
            reflights: Arc::new(GcsReflights(store.clone())),
            planner: Arc::new(ReshootPlanner),
            guard: ArmedGuard::new(Arc::new(vehicles), Arc::new(SystemClock)),
            registered: Arc::new(Vec::new),
        });
        parts.engine = engine.clone();
        parts.answer_wait = answer_wait;
        let judgments = Judgments::start(parts).await.unwrap();
        let library = Library::new(store.clone());
        let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(Operator)))
            .nest(
                "/api/ops/v1",
                routes(ReinspectParts::new(
                    store.clone(),
                    library.clone(),
                    judgments.clone(),
                )),
            )
            .into_parts();
        Rig {
            _dir: dir,
            store,
            library,
            judgments,
            engine,
            context,
            router,
        }
    }

    /// Holds sortie `sortie` of `sysid`, judged as `script` says.
    async fn hold(&self, sortie: &str, sysid: u8, armed_at_ms: i64, script: Script) -> SortieKey {
        self.engine
            .scripts
            .lock()
            .unwrap()
            .insert(sortie.to_owned(), script);
        let held = held(sortie, sysid, armed_at_ms);
        let key = held.row.key.clone();
        self.store
            .write(Durability::Normal, move |tx| index::put(tx, &held, 0))
            .await
            .unwrap();
        key
    }

    /// The `GET /sorties/{key}/judgment` answer.
    async fn answer(&self, key: &SortieKey) -> Value {
        serde_json::to_value(self.judgments.sortie(key).await.unwrap()).unwrap()
    }

    /// The input key of the answer, which must be in `state`.
    async fn input_key(&self, key: &SortieKey, state: &str) -> String {
        let answer = self.answer(key).await;
        assert_eq!(answer["state"], state, "{answer}");
        answer["input_key"].as_str().unwrap().to_owned()
    }

    async fn post(&self, key: &SortieKey, body: Value) -> (StatusCode, Value) {
        let path = format!(
            "/api/ops/v1/sorties/{}/{}/reinspection-mission",
            key.device.as_str(),
            key.sortie.as_str()
        );
        let response = self
            .router
            .clone()
            .oneshot(
                Request::post(path)
                    .header("host", "localhost")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (status, body)
    }

    async fn count(&self, sql: &'static str) -> i64 {
        self.store
            .read(move |conn| Ok::<_, StoreError>(conn.query_row(sql, [], |row| row.get(0))?))
            .await
            .unwrap()
    }

    /// The params of every accepted `ops.mission.create` audit row, oldest first.
    async fn created_audits(&self) -> Vec<Value> {
        self.store
            .read(|conn| {
                let mut select = conn.prepare(
                    "SELECT params_json FROM audit_events \
                     WHERE kind = 'ops.mission.create' AND result = 'accepted' ORDER BY id",
                )?;
                let rows = select.query_map([], |row| row.get::<_, String>(0))?;
                Ok::<_, StoreError>(rows.collect::<Result<Vec<_>, _>>()?)
            })
            .await
            .unwrap()
            .iter()
            .map(|params| serde_json::from_str(params).unwrap())
            .collect()
    }

    /// The `reinspects` edges on revision 1 of `mission`, as `(parent, relation)`.
    async fn first_revision_parents(&self, mission: &MissionKey) -> Vec<(String, String)> {
        let node = first_revision_node(mission);
        self.store
            .read(move |conn| simi_store::lineage::ancestors(conn, &[(node, 0)], 0))
            .await
            .unwrap()
            .into_iter()
            .map(|edge| (edge.parent, edge.relation))
            .collect()
    }

    /// Nothing at all of a mission was written: no mission, revision, edge or audit row.
    async fn assert_nothing_written(&self, what: &str) {
        assert_eq!(
            self.count("SELECT COUNT(*) FROM missions").await,
            0,
            "{what}"
        );
        assert_eq!(
            self.count("SELECT COUNT(*) FROM mission_revisions").await,
            0,
            "{what}"
        );
        assert_eq!(
            self.count("SELECT COUNT(*) FROM lineage_parents").await,
            0,
            "{what}"
        );
        assert!(self.created_audits().await.is_empty(), "{what}");
    }
}

/// `(lon, lat)` points as the plan's `{lat_deg, lon_deg}`.
fn plan_points(points: &[(f64, f64)]) -> Value {
    points
        .iter()
        .map(|&(lon, lat)| json!({ "lat_deg": lat, "lon_deg": lon }))
        .collect()
}

fn kinds(steps: &Value) -> Vec<&str> {
    steps
        .as_array()
        .unwrap()
        .iter()
        .map(|step| step["item"]["kind"].as_str().unwrap())
        .collect()
}

/// R1.
#[tokio::test]
async fn reinspection_mission_saved_with_edge() {
    let rig = Rig::start(HOUR).await;
    let source = rig.hold(SORTIE, 3, ARMED, Script::Reshoot).await;
    let answer = rig.answer(&source).await;
    assert_eq!(answer["state"], "judged", "{answer}");
    let verdicts: Vec<&str> = answer["judgment"]["areas"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["verdict"].as_str().unwrap())
        .collect();
    assert_eq!(
        verdicts,
        ["reshoot", "reshoot", "warn", "cannot_judge"],
        "the scripted zones are what the route reads: {answer}"
    );
    let input_key = answer["input_key"].as_str().unwrap();

    let mut body = request(input_key, 1);
    body["name"] = json!("north reshoot");
    body["folder"] = json!("reinspection");
    let (status, created) = rig.post(&source, body).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["created"], true, "{created}");
    assert_eq!(created["mission"]["revision"], 1, "{created}");
    assert_eq!(created["mission"]["name"], "north reshoot", "{created}");
    let key = MissionKey::parse(created["mission"]["key"].as_str().unwrap())
        .expect("the answer names a library key");

    let listed = rig.library.list().await.unwrap();
    assert_eq!(listed.len(), 1, "one mission in the library");
    assert_eq!(listed[0].key, key);
    assert_eq!(listed[0].folder.as_deref(), Some("reinspection"));
    let mission = rig.library.get(key.clone()).await.unwrap();
    let plan = serde_json::to_value(&mission.plan).unwrap();
    assert_eq!(
        kinds(&plan["head"]),
        ["takeoff", "change_speed", "gimbal", "intent"],
        "one survey, of open zone A only: {plan}"
    );
    assert_eq!(plan["head"][0]["item"]["alt"]["m"], 60.0, "{plan}");
    assert_eq!(plan["head"][1]["item"]["speed_mps"], SPEED, "{plan}");
    assert_eq!(
        plan["head"][1]["item"]["speed_type"], "groundspeed",
        "{plan}"
    );
    assert_eq!(plan["head"][2]["item"]["pitch_deg"], -90.0, "{plan}");
    assert_eq!(plan["head"][2]["item"]["yaw_deg"], 0.0, "{plan}");
    let survey = &plan["head"][3]["item"]["intent"];
    assert_eq!(survey["kind"], "survey", "{plan}");
    assert_eq!(survey["geometry"]["area"], plan_points(&ZONE_A), "{plan}");
    assert_eq!(survey["geometry"]["alt"]["m"], 60.0, "{plan}");
    assert_eq!(survey["geometry"]["line_spacing_m"], 15.0, "{plan}");
    assert_eq!(survey["geometry"]["angle_deg"], 0.0, "{plan}");
    assert_eq!(
        survey["capture"],
        json!({ "photo": { "kind": "distance", "m": 12.0 }, "video": false }),
        "{plan}"
    );
    assert_eq!(
        survey["path"]["planned_for"], survey["geometry"],
        "the survey is planned for its own geometry: {plan}"
    );
    assert!(
        survey["path"]["waypoints"]
            .as_array()
            .is_some_and(|points| !points.is_empty()),
        "the survey carries its planned lines: {plan}"
    );
    assert_eq!(plan["lanes"], json!([]), "{plan}");
    assert_eq!(kinds(&plan["tail"]), ["rtl"], "{plan}");
    rig.library
        .update(key.clone(), 1, mission.plan.clone(), operator())
        .await
        .expect("the saved plan passes the plan check, as the planning screen saves it");

    assert_eq!(
        rig.first_revision_parents(&key).await,
        [(sortie_node(&source), "reinspects".to_owned())],
        "revision 1 names the source sortie"
    );
    let audits = rig.created_audits().await;
    assert_eq!(audits.len(), 1, "{audits:?}");
    let params = &audits[0];
    assert_eq!(params["key"], key.as_str(), "{params}");
    assert_eq!(params["name"], "north reshoot", "{params}");
    assert_eq!(params["folder"], "reinspection", "{params}");
    assert_eq!(params["revision"], 1, "{params}");
    assert_eq!(params["reinspects"], sortie_id_of(&source), "{params}");
    assert_eq!(params["sysid"], 3, "{params}");
}

/// R2.
#[tokio::test]
async fn reinspection_write_is_atomic() {
    let rig = Rig::start(HOUR).await;
    let source = rig.hold(SORTIE, 3, ARMED, Script::Reshoot).await;
    let input_key = rig.input_key(&source, "judged").await;
    rig.store
        .write(Durability::Normal, |tx| {
            tx.execute_batch(
                "CREATE TRIGGER refuse_edges BEFORE INSERT ON lineage_parents \
                 BEGIN SELECT RAISE(ABORT, 'the edge write fails'); END;",
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();

    let (status, body) = rig.post(&source, request(&input_key, 1)).await;
    assert!(status.is_server_error(), "{status} {body}");
    rig.assert_nothing_written("a failed edge write leaves no mission")
        .await;
    assert!(rig.library.list().await.unwrap().is_empty());

    rig.store
        .write(Durability::Normal, |tx| {
            tx.execute_batch("DROP TRIGGER refuse_edges;")?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    let (status, body) = rig.post(&source, request(&input_key, 1)).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "the failed attempt made nothing a retry could find: {body}"
    );
    assert_eq!(body["created"], true, "{body}");
    assert_eq!(rig.count("SELECT COUNT(*) FROM missions").await, 1);
    assert_eq!(rig.count("SELECT COUNT(*) FROM mission_revisions").await, 1);
    assert_eq!(rig.count("SELECT COUNT(*) FROM lineage_parents").await, 1);
    assert_eq!(rig.created_audits().await.len(), 1);
}

/// R3.
#[tokio::test]
async fn reinspection_refusals() {
    let rig = Rig::start(HOUR).await;
    let source = rig.hold(SORTIE, 3, ARMED, Script::Reshoot).await;
    let current = rig.input_key(&source, "judged").await;

    let stale = "f".repeat(64);
    assert_ne!(stale, current);
    let (status, body) = rig.post(&source, request(&stale, 1)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "judgment_changed", "{body}");
    assert_eq!(body["params"]["input_key"], current.as_str(), "{body}");

    let (status, body) = rig.post(&source, request(&current, 2)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "reinspection_plan_unavailable", "{body}");
    assert_eq!(body["params"]["vehicles"], 2, "{body}");

    let failed = rig
        .hold("5-20261208T101500Z", 5, ARMED, Script::Panic)
        .await;
    let failed_key = rig.input_key(&failed, "failed").await;
    let (status, body) = rig.post(&failed, request(&failed_key, 1)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "judgment_failed", "{body}");

    rig.context.unreadable.lock().unwrap().insert(8);
    let partial = rig
        .hold("8-20261208T101500Z", 8, ARMED, Script::Reshoot)
        .await;
    let partial_key = rig.input_key(&partial, "judged").await;
    let (status, body) = rig.post(&partial, request(&partial_key, 1)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "judgment_incomplete", "{body}");
    assert!(
        body["params"]["inputs"]
            .as_array()
            .is_some_and(|inputs| !inputs.is_empty()),
        "names the transient inputs: {body}"
    );

    let closed = rig
        .hold("6-20261208T101500Z", 6, ARMED, Script::AllClosed)
        .await;
    let closed_key = rig.input_key(&closed, "judged").await;
    let (status, body) = rig.post(&closed, request(&closed_key, 1)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["code"], "nothing_to_reinspect", "{body}");

    let unplanned = rig
        .hold("7-20261208T101500Z", 7, ARMED, Script::Unplanned)
        .await;
    let unplanned_key = rig.input_key(&unplanned, "judged").await;
    let (status, body) = rig.post(&unplanned, request(&unplanned_key, 1)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "reinspection_plan_unavailable", "{body}");
    assert_eq!(body["params"]["vehicles"], 1, "{body}");
    assert_eq!(body["params"]["reason"], "planner_rejected", "{body}");

    rig.assert_nothing_written("a refused request writes nothing")
        .await;

    let slow = Rig::start(Duration::ZERO).await;
    let _release = Release(slow.engine.clone());
    let pending = slow.hold(SORTIE, 3, ARMED, Script::Held).await;
    let pending_key = slow.input_key(&pending, "pending").await;
    let (status, body) = slow.post(&pending, request(&pending_key, 1)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "judgment_pending", "{body}");
    slow.assert_nothing_written("a pending judgment writes nothing")
        .await;
}

/// R4.
#[tokio::test]
async fn reinspection_double_submit_one_mission() {
    let rig = Rig::start(HOUR).await;
    let source = rig.hold(SORTIE, 3, ARMED, Script::Reshoot).await;
    let input_key = rig.input_key(&source, "judged").await;
    let body = request(&input_key, 1);

    let (first, second) = tokio::join!(
        rig.post(&source, body.clone()),
        rig.post(&source, body.clone())
    );
    let mut statuses = [first.0.as_u16(), second.0.as_u16()];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 201], "{} {}", first.1, second.1);
    let (created, repeated) = if first.0 == StatusCode::CREATED {
        (&first.1, &second.1)
    } else {
        (&second.1, &first.1)
    };
    assert_eq!(created["created"], true, "{created}");
    assert_eq!(repeated["created"], false, "{repeated}");
    assert_eq!(
        repeated["mission"]["key"], created["mission"]["key"],
        "the repeat names the mission the first made"
    );
    let key = MissionKey::parse(created["mission"]["key"].as_str().unwrap()).unwrap();
    let listed = rig.library.list().await.unwrap();
    assert_eq!(listed.len(), 1, "one mission");
    assert_eq!(listed[0].key, key);
    assert_eq!(rig.count("SELECT COUNT(*) FROM missions").await, 1);
    assert_eq!(rig.count("SELECT COUNT(*) FROM lineage_parents").await, 1);
    assert_eq!(rig.created_audits().await.len(), 1);

    rig.library.delete(key.clone(), operator()).await.unwrap();
    let (status, again) = rig.post(&source, body).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "a deleted mission is made again: {again}"
    );
    assert_eq!(again["created"], true, "{again}");
    let remade = MissionKey::parse(again["mission"]["key"].as_str().unwrap()).unwrap();
    assert_ne!(remade, key, "{again}");
    let listed = rig.library.list().await.unwrap();
    assert_eq!(listed.len(), 1, "only the new mission is listed");
    assert_eq!(listed[0].key, remade);
    assert_eq!(
        rig.first_revision_parents(&remade).await,
        [(sortie_node(&source), "reinspects".to_owned())]
    );
    assert_eq!(rig.created_audits().await.len(), 2);
}

/// R6.
#[tokio::test]
async fn reinspection_of_reflight_refused() {
    let rig = Rig::start(HOUR).await;
    let root = rig.hold(SORTIE, 3, ARMED, Script::Reshoot).await;
    let root_key = rig.input_key(&root, "judged").await;
    let (status, created) = rig.post(&root, request(&root_key, 1)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let mission = created["mission"]["key"].as_str().unwrap().to_owned();

    let uploaded = ARMED + 3_600_000;
    let wire = json!([
        {"seq": 0, "frame": 0, "command": 16, "current": 0, "autocontinue": 1,
         "param1": 0.0, "param2": 0.0, "param3": 0.0, "param4": 0.0,
         "x": 375_000_000, "y": 1_270_000_000, "z": 100.0},
    ]);
    rig.store
        .write(Durability::Normal, move |tx| {
            tx.execute(
                "INSERT INTO mission_uploads (sysid, library_key, revision, actor, \
                 started_at_ms, finished_at_ms, outcome, record_json, wire_json) \
                 VALUES (4, ?1, 1, 'operator', ?2, ?3, 'uploaded', ?4, ?5)",
                simi_store::rusqlite::params![
                    mission,
                    uploaded - 2_000,
                    uploaded,
                    json!({"firmware": "ardupilot"}).to_string(),
                    wire.to_string(),
                ],
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    let flight = rig
        .hold("4-20261208T111500Z", 4, uploaded + 60_000, Script::Reshoot)
        .await;
    let flight_key = rig.input_key(&flight, "judged").await;
    let (status, body) = rig.post(&flight, request(&flight_key, 1)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "reinspect_root_instead", "{body}");
    assert_eq!(
        body["params"]["root"],
        json!({ "device_id": root.device.as_str(), "sortie_id": root.sortie.as_str() }),
        "{body}"
    );

    let orbit = rig
        .hold(
            "5-20261208T121500Z",
            5,
            ARMED + 7_200_000,
            Script::WorldCapture,
        )
        .await;
    let answer = rig.answer(&orbit).await;
    assert_eq!(answer["state"], "judged", "{answer}");
    assert_eq!(answer["judgment"]["reshoot_area_total"], 0, "{answer}");
    assert!(
        answer["judgment"]["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|finding| finding["reason"] == "profile_not_supported"),
        "a world-capture sortie is not judged here: {answer}"
    );
    let orbit_key = answer["input_key"].as_str().unwrap();
    let (status, body) = rig.post(&orbit, request(orbit_key, 1)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["code"], "nothing_to_reinspect", "{body}");

    assert_eq!(
        rig.count("SELECT COUNT(*) FROM missions").await,
        1,
        "only the root's mission"
    );
    assert_eq!(rig.count("SELECT COUNT(*) FROM lineage_parents").await, 1);
    assert_eq!(rig.created_audits().await.len(), 1);
}
