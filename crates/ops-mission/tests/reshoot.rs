//! G4-34 reshoot requests (MIS-48): intake judges each target alone, drops the ones that fail
//! with their reason, and nothing reaches the library or a vehicle without one operator decision.
//!
//! The rig is `upload_support`'s fake vehicle and saved plans, with fake terrain (one GLO-30 tile,
//! posts about 930 m apart), kept airspace, registered fences, buildings, a fake geoid that puts
//! sea level [`N_M`] above the ellipsoid, and the altitude limit. Intake reads airspace only from
//! what is kept on this PC; it never calls V-World.
//!
//! The terrain ceiling of a stretch is the highest post of every cell it crosses, so one high or
//! void post at [`SPIKE`] spoils only the four cells around it, about 1.5 by 1.9 km, far from home.

mod building_support;
mod safety_support;
mod upload_support;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, header};
use building_support::{FakeBuildings, at, feature, rect};
use ops_api::link::BoxFuture;
use ops_api::{AglLimit, AltitudeLimit, FenceKind, FenceName, LimitUnreadable};
use ops_mission::file::FileFormat;
use ops_mission::http::FenceSource;
use ops_mission::library::{ImportRequest, MissionKey};
use ops_mission::plan::{MissionPlan, PlanPoint, SurveyCamera};
use ops_mission::reshoot::{
    Arrival, Geoid, ReshootDecisions, ReshootInputs, ReshootIntake, reshoots,
};
use ops_mission::safety::FenceShape;
use ops_mission::survey::world_capture::altitude_for_gsd;
use ops_mission::validate::IssueSeverity;
use ops_mission::vworld::Bbox;
use ops_mission::vworld::client::Feature;
use ops_mission::vworld::layers::{LayerKind, layers_of};
use ops_mission::vworld::store::{FetchStatus, LayerFetch};
use ops_mission::{Checks, PlanFence, PlanFences, validate};
use safety_support::{I16, REAL, Vehicle, fence_set, int, operator, real};
use serde_json::{Value, json};
use simi_geo::{LonLat, ValidPolygon};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, Scope};
use simi_mavlink::{FenceKind as OnboardFenceKind, FencePolygon, Vertex};
use simi_store::StoreError;
use simi_store::rusqlite::params;
use tower::ServiceExt;
use upload_support::{
    GROUND_M, Ground, MAX_AGE_DAYS, Operator, PREFIX, UploadRig, call_router, flat, ground,
    request as upload_request, zone,
};
use world_api::reshoot::ReshootRequest;

const REQUESTS: &str = "/api/ops/v1/reshoot-requests";
const UPLOAD: &str = "/api/ops/v1/vehicles/1/mission";
/// Sea level above the ellipsoid, wherever the fake geoid has coverage.
const N_M: f64 = 25.0;
const GROUND: f64 = GROUND_M as f64;
/// A terrain post, far north-east of home, that a test makes high or void.
const SPIKE: PlanPoint = PlanPoint {
    lat_deg: 37.525,
    lon_deg: 127.475,
};
const M_PER_DEG_LAT: f64 = 111_195.0;

// ---------------------------------------------------------------------------------------------
// Places and requests.

fn rid(n: u32) -> String {
    format!("00000000-0000-4000-8000-{n:012}")
}

fn point(lat_deg: f64, lon_deg: f64) -> PlanPoint {
    PlanPoint { lat_deg, lon_deg }
}

/// `p` moved `east_m` east and `north_m` north.
fn offset(p: PlanPoint, east_m: f64, north_m: f64) -> PlanPoint {
    point(
        p.lat_deg + north_m / M_PER_DEG_LAT,
        p.lon_deg + east_m / (M_PER_DEG_LAT * p.lat_deg.to_radians().cos()),
    )
}

fn distance_m(a: PlanPoint, b: PlanPoint) -> f64 {
    let north = (a.lat_deg - b.lat_deg) * M_PER_DEG_LAT;
    let east = (a.lon_deg - b.lon_deg) * M_PER_DEG_LAT * a.lat_deg.to_radians().cos();
    north.hypot(east)
}

/// The square `half_m` around `p` as a request region.
fn square(p: PlanPoint, half_m: f64) -> Value {
    json!([
        geo(offset(p, -half_m, -half_m)),
        geo(offset(p, half_m, -half_m)),
        geo(offset(p, half_m, half_m)),
        geo(offset(p, -half_m, half_m)),
    ])
}

fn geo(p: PlanPoint) -> Value {
    json!({ "lat": p.lat_deg, "lon": p.lon_deg })
}

/// `p` at `amsl_m` above sea level, as the request gives it: above the ellipsoid.
fn geo3(p: PlanPoint, amsl_m: f64) -> Value {
    json!({ "lat": p.lat_deg, "lon": p.lon_deg, "h_ellipsoid_m": amsl_m + N_M })
}

/// A view of `p` from `agl_m` above flat ground, looking north 45 degrees down.
fn view(p: PlanPoint, agl_m: f64) -> Value {
    json!({
        "position": geo3(p, GROUND + agl_m),
        "look": { "heading_deg": 0.0, "pitch_deg": -45.0 },
        "gsd_m_per_px": 0.01,
    })
}

fn target_with(id: &str, p: PlanPoint, views: Vec<Value>) -> Value {
    json!({
        "id": id,
        "region": square(p, 10.0),
        "centroid": geo3(p, GROUND),
        "reason": { "kind": "few_views", "have": 1 },
        "confidence": 0.7,
        "min_new_views": 3,
        "stereo_angle_deg": [8.0, 60.0],
        "views": Value::Array(views),
        "strips": [],
    })
}

/// One view of `p` from `agl_m`.
fn target(id: &str, p: PlanPoint, agl_m: f64) -> Value {
    target_with(id, p, vec![view(p, agl_m)])
}

/// Sixteen views of `p` from 40 m, from points 8 m around it, each looking at it.
fn many_views(id: &str, p: PlanPoint) -> Value {
    let views = (0..16)
        .map(|i| {
            let bearing = f64::from(i) * 22.5;
            let from = offset(
                p,
                -8.0 * bearing.to_radians().sin(),
                -8.0 * bearing.to_radians().cos(),
            );
            let mut view = view(from, 40.0);
            view["look"]["heading_deg"] = json!(bearing);
            view
        })
        .collect();
    target_with(id, p, views)
}

/// A target with a region of `half_m` around `p` and no view or strip.
fn region_only(id: &str, p: PlanPoint, half_m: f64) -> Value {
    let mut target = target_with(id, p, Vec::new());
    target["region"] = square(p, half_m);
    target["reason"] = json!({ "kind": "gap" });
    target
}

fn camera() -> Value {
    json!({
        "label": "M3E", "sensor_width_mm": 17.3, "sensor_height_mm": 13.0,
        "focal_length_mm": 12.3, "image_width_px": 5280, "image_height_px": 3956,
    })
}

fn basis() -> Value {
    json!({
        "camera": camera(),
        "exposure": { "shutter_max_s": 0.002, "iso_max": 800 },
        "targets": {
            "gsd_m_per_px": 0.02, "front_overlap": 0.8, "side_overlap": 0.7, "min_views": 3,
            "stereo_angle_deg": [8.0, 60.0],
        },
    })
}

/// A request from the field analyser, with a budget nothing here exceeds.
fn request(id: &str, targets: Vec<Value>) -> Value {
    json!({
        "id": id,
        "world": null,
        "capture": "cap-1",
        "round": 1,
        "created_at": 1_766_390_400_000_i64,
        "source": { "kind": "gcs_field", "gcs": "field-gcs", "sorties": ["s-1"] },
        "analysis": ["geometry"],
        "budget": {
            "max_images": 500, "max_path_m": 20000.0, "max_time_s": 7200.0,
            "alt_agl_m": [20.0, 150.0],
        },
        "basis": basis(),
        "targets": Value::Array(targets),
    })
}

/// `t1` and `t2`, 200 m apart near home over flat ground, both seen from 40 m.
fn two_clean(id: &str) -> Value {
    request(
        id,
        vec![
            target("t1", at(0.0, 0.0), 40.0),
            target("t2", at(0.0, 200.0), 40.0),
        ],
    )
}

/// `t1`, `t2` and `t3` near home; `t2` stands where [`ctr_over`] puts a control zone.
fn three(id: &str) -> Value {
    request(
        id,
        vec![
            target("t1", at(0.0, 0.0), 40.0),
            target("t2", at(300.0, 0.0), 40.0),
            target("t3", at(0.0, 300.0), 40.0),
        ],
    )
}

fn typed(body: &Value) -> ReshootRequest {
    serde_json::from_value(body.clone()).expect("a well formed request")
}

/// A zone of `layer` about 55 m square around `p`.
fn zone_over(
    layer: &'static str,
    id: &str,
    p: PlanPoint,
    properties: &Value,
) -> (&'static str, Feature) {
    let side = 0.0005;
    (
        layer,
        zone(
            id,
            p.lon_deg - side / 2.0,
            p.lat_deg - side / 2.0,
            side,
            properties,
        ),
    )
}

/// A 관제권 (control zone), which blocks.
fn ctr_over(p: PlanPoint) -> (&'static str, Feature) {
    zone_over(
        "LT_C_AISCTRC",
        "ctr-1",
        p,
        &json!({ "ctr_lbl_1": "서울 CTR" }),
    )
}

/// A prohibited zone from the ground up.
fn prohibited_over(p: PlanPoint) -> (&'static str, Feature) {
    zone_over(
        "LT_C_AISPRHC",
        "p-1",
        p,
        &json!({ "prh_lbl_1": "RK P99", "prh_lbl_2": "UNL", "prh_lbl_3": "GND" }),
    )
}

/// A keep-out fence for every vehicle, `half_m` around `p`.
fn keep_out(name: &str, p: PlanPoint, half_m: f64) -> PlanFence {
    let ring = [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)]
        .iter()
        .map(|&(e, n)| {
            let q = offset(p, e * half_m, n * half_m);
            LonLat {
                lon: q.lon_deg,
                lat: q.lat_deg,
            }
        })
        .collect();
    PlanFence {
        name: FenceName::new(name).unwrap(),
        kind: FenceKind::KeepOut,
        polygon: ValidPolygon::from_ring(ring).expect("a square"),
        for_all_vehicles: true,
    }
}

/// Flat ground with the post at [`SPIKE`] 200 m higher: the ceiling of every stretch through
/// the four cells around it.
fn spiky() -> Ground {
    ground(|lat, lon| {
        if is_spike(lat, lon) {
            GROUND_M + 200.0
        } else {
            GROUND_M
        }
    })
}

/// Flat ground with no data at the post at [`SPIKE`].
fn void_spike() -> Ground {
    ground(|lat, lon| {
        if is_spike(lat, lon) {
            upload_support::VOID
        } else {
            GROUND_M
        }
    })
}

fn is_spike(lat: f64, lon: f64) -> bool {
    (lat - SPIKE.lat_deg).abs() < 1e-6 && (lon - SPIKE.lon_deg).abs() < 1e-6
}

// ---------------------------------------------------------------------------------------------
// Reading plans.

fn ids(list: &Value) -> Vec<String> {
    list.as_array()
        .expect("a list")
        .iter()
        .map(|id| id.as_str().expect("a target id").to_owned())
        .collect()
}

fn kept(plan: &Value) -> Vec<String> {
    ids(&plan["kept"])
}

/// Each dropped target: its id, its reason and the reason's params.
fn dropped(plan: &Value) -> Vec<(String, String, Value)> {
    plan["dropped"]
        .as_array()
        .expect("a dropped list")
        .iter()
        .map(|d| {
            (
                d["target"].as_str().expect("a target").to_owned(),
                d["reason"].as_str().expect("a reason").to_owned(),
                d["params"].clone(),
            )
        })
        .collect()
}

fn issue_codes(plan: &Value) -> Vec<String> {
    plan["issues"]
        .as_array()
        .expect("an issue list")
        .iter()
        .map(|issue| issue["code"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// Every place the value names, at any depth.
fn points(value: &Value) -> Vec<PlanPoint> {
    let mut found = Vec::new();
    collect_points(value, &mut found);
    found
}

fn collect_points(value: &Value, found: &mut Vec<PlanPoint>) {
    match value {
        Value::Object(map) => {
            if let (Some(lat), Some(lon)) = (
                map.get("lat_deg").and_then(Value::as_f64),
                map.get("lon_deg").and_then(Value::as_f64),
            ) {
                found.push(point(lat, lon));
            }
            for v in map.values() {
                collect_points(v, found);
            }
        }
        Value::Array(items) => items.iter().for_each(|v| collect_points(v, found)),
        _ => {}
    }
}

fn nearest_m(mission: &Value, p: PlanPoint) -> f64 {
    points(mission)
        .into_iter()
        .map(|q| distance_m(p, q))
        .fold(f64::INFINITY, f64::min)
}

/// Every world capture step of the mission.
fn capture_steps(value: &Value) -> Vec<Value> {
    let mut found = Vec::new();
    collect_captures(value, &mut found);
    found
}

fn collect_captures(value: &Value, found: &mut Vec<Value>) {
    match value {
        Value::Object(map) => {
            if map.get("kind").and_then(Value::as_str) == Some("world_capture") {
                found.push(value.clone());
                return;
            }
            map.values().for_each(|v| collect_captures(v, found));
        }
        Value::Array(items) => items.iter().for_each(|v| collect_captures(v, found)),
        _ => {}
    }
}

/// A plan with its request id written as `REQUEST` and the mission's name and intent digests
/// left out: what three arrivals of one body share.
fn normal(plan: &Value, id: &str) -> Value {
    let mut plan: Value = serde_json::from_str(&plan.to_string().replace(id, "REQUEST")).unwrap();
    strip(&mut plan, "intent_digest");
    plan["mission"]["name"] = Value::Null;
    plan
}

fn strip(value: &mut Value, key: &str) {
    match value {
        Value::Object(map) => {
            map.remove(key);
            map.values_mut().for_each(|v| strip(v, key));
        }
        Value::Array(items) => items.iter_mut().for_each(|v| strip(v, key)),
        _ => {}
    }
}

/// `value` as JSON text with every object's keys in reverse order, spaced out.
fn reversed_text(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let fields: Vec<String> = map
                .iter()
                .rev()
                .map(|(k, v)| format!("\n  {} :  {}", Value::from(k.as_str()), reversed_text(v)))
                .collect();
            format!("{{ {} \n}}", fields.join(" ,"))
        }
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(reversed_text).collect();
            format!("[ {} ]", items.join(" , "))
        }
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------------------------------------
// The rig.

#[derive(Default)]
struct FakeGeoid {
    /// Places outside the model's coverage, about 50 m around each.
    holes: Mutex<Vec<PlanPoint>>,
}

impl FakeGeoid {
    fn hole_at(&self, p: PlanPoint) {
        self.holes.lock().unwrap().push(p);
    }
}

impl Geoid for FakeGeoid {
    fn undulation_m(&self, lat_deg: f64, lon_deg: f64) -> Option<f64> {
        let outside =
            self.holes.lock().unwrap().iter().any(|h| {
                (h.lat_deg - lat_deg).abs() < 0.0005 && (h.lon_deg - lon_deg).abs() < 0.0005
            });
        (!outside).then_some(N_M)
    }
}

/// Every request is the paired Studio's service token.
struct Studio;

impl Authenticator for Studio {
    fn identify<'a>(&'a self, _: &'a HeaderMap) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        Box::pin(async {
            Ok(Some(Actor::Service {
                name: "studio".to_owned(),
                scope: Scope::SimAttach,
            }))
        })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

struct Reshoot {
    up: UploadRig,
    buildings: FakeBuildings,
    geoid: Arc<FakeGeoid>,
    intake: ReshootIntake,
    decisions: ReshootDecisions,
    router: Router,
}

impl Reshoot {
    /// ArduCopter on flat ground at home, every input known, no airspace kept yet.
    async fn new() -> Reshoot {
        Reshoot::over(ground(flat)).await
    }

    async fn over(ground: Ground) -> Reshoot {
        Reshoot::with(Vehicle::ardupilot(), ground).await
    }

    async fn with(vehicle: Vehicle, ground: Ground) -> Reshoot {
        let up = UploadRig::new(vehicle, ground).await;
        let buildings = FakeBuildings::none_around();
        let geoid = Arc::new(FakeGeoid::default());
        let inputs = ReshootInputs {
            terrain: up.ground.terrain.clone(),
            buildings: Arc::new(buildings.clone()),
            spatial: up.spatial.clone(),
            spatial_host: Arc::clone(&up.api.spatial_host),
            fences: Arc::clone(&up.fences) as Arc<dyn FenceSource>,
            limit: Arc::clone(&up.limit) as Arc<dyn AltitudeLimit>,
            geoid: Arc::clone(&geoid) as Arc<dyn Geoid>,
        };
        let (intake, decisions) = reshoots(up.rig.store.clone(), inputs, up.library.clone());
        let router = Api::new(ApiContext::new(up.rig.store.clone(), Arc::new(Operator)))
            .nest(PREFIX, ops_mission::upload::http::routes(up.api.clone()))
            .nest(
                PREFIX,
                ops_mission::reshoot::http::routes(intake.clone(), decisions.clone()),
            )
            .into_parts()
            .0;
        Reshoot {
            up,
            buildings,
            geoid,
            intake,
            decisions,
            router,
        }
    }

    /// The same reshoot routes reached with the paired Studio's service token.
    fn studio_router(&self) -> Router {
        Api::new(ApiContext::new(self.up.rig.store.clone(), Arc::new(Studio)))
            .nest(
                PREFIX,
                ops_mission::reshoot::http::routes(self.intake.clone(), self.decisions.clone()),
            )
            .into_parts()
            .0
    }

    async fn call(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        call_router(&self.router, method, path, body).await
    }

    /// `POST /reshoot-requests`.
    async fn post(&self, body: &Value) -> (u16, Value) {
        self.call("POST", REQUESTS, Some(body)).await
    }

    /// `POST /reshoot-requests` with these bytes as the body.
    async fn post_bytes(&self, bytes: Vec<u8>) -> (u16, Value) {
        post_bytes(&self.router, bytes).await
    }

    /// Posts a request that must be planned.
    async fn posted(&self, body: &Value) -> Value {
        let (status, answer) = self.post(body).await;
        assert_eq!(status, 201, "{answer}");
        assert_eq!(answer["status"], "planned", "{answer}");
        answer
    }

    /// `GET /reshoot-requests/{id}/plan`.
    async fn plan(&self, id: &str) -> (u16, Value) {
        self.call("GET", &format!("{REQUESTS}/{id}/plan"), None)
            .await
    }

    async fn planned(&self, id: &str) -> Value {
        let (status, plan) = self.plan(id).await;
        assert_eq!(status, 200, "{plan}");
        plan
    }

    /// `POST /reshoot-requests/{id}/approve`.
    async fn approve(&self, id: &str, body: &Value) -> (u16, Value) {
        self.call("POST", &format!("{REQUESTS}/{id}/approve"), Some(body))
            .await
    }

    /// Approves `accepted` for vehicle `sysid` and returns the approval.
    async fn approved(&self, id: &str, sysid: u8, accepted: &[&str]) -> Value {
        let (status, approval) = self
            .approve(id, &json!({ "sysid": sysid, "accepted": accepted }))
            .await;
        assert_eq!(status, 200, "{approval}");
        approval
    }

    /// `POST /reshoot-requests/{id}/reject`.
    async fn reject(&self, id: &str, body: &Value) -> (u16, Value) {
        self.call("POST", &format!("{REQUESTS}/{id}/reject"), Some(body))
            .await
    }

    /// `POST /vehicles/1/mission`.
    async fn upload(&self, body: &Value) -> (u16, Value) {
        self.call("POST", UPLOAD, Some(body)).await
    }

    /// The upload of the approved mission, the way every other mission uploads.
    fn upload_of(approval: &Value) -> Value {
        upload_request(
            approval["mission"]["key"].as_str().expect("a mission key"),
            approval["mission"]["revision"]
                .as_u64()
                .expect("a revision") as u32,
        )
    }

    async fn keep_airspace(&self, features: &[(&'static str, Feature)]) {
        self.up.keep_airspace(features).await;
    }

    /// Every airspace layer kept complete around home, but fetched `age_days` ago.
    async fn keep_airspace_aged(&self, features: &[(&'static str, Feature)], age_days: i64) {
        let now = now_ms();
        let region = self
            .up
            .spatial
            .create_region(
                "현장".into(),
                Bbox {
                    west: 127.40,
                    south: 37.47,
                    east: 127.50,
                    north: 37.53,
                },
                "admin".into(),
                now - (age_days + 1) * DAY_MS,
            )
            .await
            .unwrap()
            .id;
        for layer in
            layers_of(LayerKind::AirspaceBlocking).chain(layers_of(LayerKind::AirspaceAdvisory))
        {
            let mine: Vec<Feature> = features
                .iter()
                .filter(|(id, _)| *id == layer.id)
                .map(|(_, feature)| feature.clone())
                .collect();
            let fetch = LayerFetch {
                fetched_at: now - age_days * DAY_MS,
                source_updated_at: None,
                feature_count: mine.len() as u64,
                status: FetchStatus::Complete,
            };
            assert!(
                self.up
                    .spatial
                    .replace_layer(region, layer.id, fetch, mine)
                    .await
                    .unwrap()
            );
        }
    }

    /// The `status` column of request `id`.
    async fn status(&self, id: &str) -> Option<String> {
        self.text("SELECT status FROM reshoot_requests WHERE id = ?1", id)
            .await
    }

    async fn source(&self, id: &str) -> String {
        self.text("SELECT source FROM reshoot_requests WHERE id = ?1", id)
            .await
            .expect("a stored request")
    }

    async fn body_json(&self, id: &str) -> String {
        self.text("SELECT body_json FROM reshoot_requests WHERE id = ?1", id)
            .await
            .expect("a stored request")
    }

    async fn text(&self, sql: &'static str, id: &str) -> Option<String> {
        let id = id.to_owned();
        self.up
            .rig
            .store
            .read(move |conn| {
                let mut statement = conn.prepare(sql).map_err(StoreError::from)?;
                let mut rows = statement
                    .query_map(params![id], |row| row.get::<_, Option<String>>(0))
                    .map_err(StoreError::from)?;
                Ok::<_, StoreError>(rows.next().transpose().map_err(StoreError::from)?.flatten())
            })
            .await
            .unwrap()
    }

    async fn count(&self, sql: &'static str) -> i64 {
        self.up
            .rig
            .store
            .read(move |conn| {
                conn.query_row(sql, [], |row| row.get::<_, i64>(0))
                    .map_err(StoreError::from)
            })
            .await
            .unwrap()
    }

    async fn requests(&self) -> i64 {
        self.count("SELECT COUNT(*) FROM reshoot_requests").await
    }

    async fn approvals(&self) -> i64 {
        self.count("SELECT COUNT(*) FROM reshoot_approvals").await
    }

    /// Rows of the mission table, deleted ones included.
    async fn mission_rows(&self) -> i64 {
        self.count("SELECT COUNT(*) FROM missions").await
    }

    /// Nothing stored for request `id`: no approval, no mission, and the request still `status`.
    async fn nothing_stored(&self, id: &str, status: &str) {
        assert_eq!(self.approvals().await, 0, "no approval row");
        assert_eq!(self.mission_rows().await, 0, "no mission");
        assert_eq!(self.status(id).await.as_deref(), Some(status));
    }

    /// No PARAM_SET and no mission transaction reached the vehicle.
    fn no_vehicle_write(&self) {
        assert!(self.up.param_sets().is_empty(), "no PARAM_SET");
        assert!(
            self.up.uploads.logical().is_empty(),
            "no mission transaction"
        );
    }

    /// Saves `plan` under a new key and returns the key.
    async fn create(&self, plan: MissionPlan) -> String {
        self.up
            .library
            .create(None, plan, operator())
            .await
            .expect("the library stores the plan")
            .summary
            .key
            .as_str()
            .to_owned()
    }

    async fn stored_plan(&self, key: &str) -> MissionPlan {
        self.up
            .library
            .revision(MissionKey::parse(key).unwrap(), 1)
            .await
            .expect("a stored revision")
            .plan
    }
}

const DAY_MS: i64 = 86_400_000;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

async fn post_bytes(router: &Router, bytes: Vec<u8>) -> (u16, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(REQUESTS)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(bytes))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn code(body: &Value) -> &str {
    body["code"].as_str().unwrap_or_default()
}

/// Runs two calls on `router` at once, each on its own task.
async fn race(
    router: &Router,
    a: (&str, String, Value),
    b: (&str, String, Value),
) -> [(u16, Value); 2] {
    let spawn = |(method, path, body): (&str, String, Value)| {
        let router = router.clone();
        let method = method.to_owned();
        tokio::spawn(async move { call_router(&router, &method, &path, Some(&body)).await })
    };
    let (a, b) = (spawn(a), spawn(b));
    [a.await.unwrap(), b.await.unwrap()]
}

// ---------------------------------------------------------------------------------------------
// R1.

#[tokio::test]
async fn field_and_studio_requests_share_intake() {
    let rs = Reshoot::new().await;
    rs.keep_airspace(&[ctr_over(at(300.0, 0.0))]).await;

    let file = rs.posted(&three(&rid(1))).await;
    let studio = rs
        .intake
        .intake(
            typed(&three(&rid(2))),
            Arrival::Studio {
                service: "studio".to_owned(),
            },
        )
        .await
        .expect("the Studio request is taken in");
    let field = rs
        .intake
        .intake(typed(&three(&rid(3))), Arrival::Field)
        .await
        .expect("the field request is taken in");
    let studio = serde_json::to_value(&studio).unwrap();
    let field = serde_json::to_value(&field).unwrap();
    assert_eq!(studio["status"], "planned", "{studio}");
    assert_eq!(field["status"], "planned", "{field}");

    let by_file = normal(&file["plan"], &rid(1));
    assert_eq!(kept(&by_file), ["t1", "t3"]);
    assert_eq!(dropped(&by_file).len(), 1);
    assert_eq!(
        normal(&studio["plan"], &rid(2)),
        by_file,
        "Studio's request is judged as the file's"
    );
    assert_eq!(
        normal(&field["plan"], &rid(3)),
        by_file,
        "the field analyser's request is judged as the file's"
    );

    let mut sources = Vec::new();
    for (id, arrival) in [(rid(1), "file"), (rid(2), "studio"), (rid(3), "field")] {
        assert_eq!(
            rs.status(&id).await.as_deref(),
            Some("planned"),
            "{arrival}"
        );
        let source = rs.source(&id).await;
        assert!(source.contains(arrival), "{arrival}: {source}");
        sources.push(source);
    }
    sources.sort();
    sources.dedup();
    assert_eq!(sources.len(), 3, "each row names its own arrival");
    assert!(
        rs.up.library.list().await.unwrap().is_empty(),
        "no mission yet"
    );
}

// ---------------------------------------------------------------------------------------------
// R3, the HTTP half. The parse half is world-api's `tests/reshoot.rs`.

#[tokio::test]
async fn bad_request_refused_before_store() {
    let rs = Reshoot::new().await;
    rs.keep_airspace(&[]).await;
    let good = two_clean(&rid(1));

    let mut oversized = serde_json::to_vec(&good).unwrap();
    let end = oversized.len() - 1;
    oversized.splice(end..end, std::iter::repeat_n(b' ', 1 << 20));
    let (status, body) = rs.post_bytes(oversized).await;
    assert_eq!(status, 413, "{body}");
    assert_eq!(code(&body), "reshoot_request_too_large");
    assert_eq!(body["params"]["max_bytes"], 1_048_576);

    let mut unknown = good.clone();
    unknown["auto_upload"] = json!(true);
    let mut duplicate = good.clone();
    duplicate["targets"][1]["id"] = json!("t1");
    let mut low = good.clone();
    low["budget"]["alt_agl_m"] = json!([3.0, 100.0]);
    let mut bow_tie = good.clone();
    let p = at(0.0, 0.0);
    bow_tie["targets"][0]["region"] = json!([
        geo(offset(p, -10.0, -10.0)),
        geo(offset(p, 10.0, 10.0)),
        geo(offset(p, 10.0, -10.0)),
        geo(offset(p, -10.0, 10.0)),
    ]);
    for (bad, field) in [
        (&unknown, None),
        (&duplicate, Some("id")),
        (&low, Some("alt_agl_m")),
        (&bow_tie, Some("region")),
    ] {
        let (status, body) = rs.post(bad).await;
        assert_eq!(status, 422, "{body}");
        assert_eq!(code(&body), "invalid_reshoot_request", "{body}");
        let named = body["params"]["field"].as_str().expect("a field");
        assert!(
            body["params"]["reason"]
                .as_str()
                .is_some_and(|r| !r.is_empty()),
            "{body}"
        );
        if let Some(field) = field {
            assert!(named.contains(field), "{body}");
        }
    }

    assert_eq!(rs.requests().await, 0, "nothing refused was stored");
    assert_eq!(rs.mission_rows().await, 0);
    rs.posted(&good).await;
    assert_eq!(rs.requests().await, 1, "the id stayed free");
}

// ---------------------------------------------------------------------------------------------
// R4.

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_id_is_idempotent_or_conflict() {
    let rs = Reshoot::new().await;
    rs.keep_airspace(&[]).await;
    let body = two_clean(&rid(1));

    let first = rs.posted(&body).await;
    let stored = rs.body_json(&rid(1)).await;
    let (status, again) = rs.post_bytes(reversed_text(&body).into_bytes()).await;
    assert_eq!(status, 200, "the same request in other key order: {again}");
    assert_eq!(again["id"], rid(1));
    assert_eq!(again["status"], first["status"]);
    assert_eq!(rs.requests().await, 1);

    let mut changed = body.clone();
    changed["round"] = json!(2);
    let (status, refused) = rs.post(&changed).await;
    assert_eq!(status, 409, "{refused}");
    assert_eq!(code(&refused), "reshoot_request_conflict");
    assert_eq!(refused["params"]["id"], rid(1));
    assert_eq!(
        rs.body_json(&rid(1)).await,
        stored,
        "the stored body is kept"
    );
    assert_eq!(rs.requests().await, 1);

    let same = two_clean(&rid(2));
    let answers = race(
        &rs.router,
        ("POST", REQUESTS.to_owned(), same.clone()),
        ("POST", REQUESTS.to_owned(), same),
    )
    .await;
    let mut statuses = [answers[0].0, answers[1].0];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 201], "{answers:?}");
    assert_eq!(rs.requests().await, 2, "one row for two posts at once");

    let one = two_clean(&rid(3));
    let mut other = one.clone();
    other["round"] = json!(7);
    let answers = race(
        &rs.router,
        ("POST", REQUESTS.to_owned(), one),
        ("POST", REQUESTS.to_owned(), other),
    )
    .await;
    let mut statuses = [answers[0].0, answers[1].0];
    statuses.sort_unstable();
    assert_eq!(statuses, [201, 409], "{answers:?}");
    let loser = answers.iter().find(|(status, _)| *status == 409).unwrap();
    assert_eq!(code(&loser.1), "reshoot_request_conflict");
    assert_eq!(rs.requests().await, 3);
    let won_round = if answers[0].0 == 201 { 1 } else { 7 };
    let kept: Value = serde_json::from_str(&rs.body_json(&rid(3)).await).unwrap();
    assert_eq!(
        kept["round"], won_round,
        "the stored body is the one that won"
    );
}

// ---------------------------------------------------------------------------------------------
// R5.

#[tokio::test]
async fn target_in_prohibited_airspace_dropped_with_reason() {
    let rs = Reshoot::new().await;
    rs.keep_airspace(&[ctr_over(at(300.0, 0.0))]).await;

    rs.posted(&three(&rid(1))).await;
    let plan = rs.planned(&rid(1)).await;

    assert_eq!(kept(&plan), ["t1", "t3"]);
    let dropped = dropped(&plan);
    assert_eq!(dropped.len(), 1, "{dropped:?}");
    let (id, reason, params) = &dropped[0];
    assert_eq!((id.as_str(), reason.as_str()), ("t2", "airspace"));
    let zones = params["zones"].as_array().expect("the zones");
    assert!(!zones.is_empty());
    assert!(params["zones"].to_string().contains("ctr-1"), "{params}");

    let mission = &plan["mission"];
    assert!(
        nearest_m(mission, at(300.0, 0.0)) > 50.0,
        "nothing of t2 is planned"
    );
    assert!(nearest_m(mission, at(0.0, 0.0)) < 30.0, "t1 is planned");
    assert!(nearest_m(mission, at(0.0, 300.0)) < 30.0, "t3 is planned");
}

// ---------------------------------------------------------------------------------------------
// R6.

#[tokio::test]
async fn airspace_drop_never_revived() {
    let rs = Reshoot::new().await;
    rs.keep_airspace(&[ctr_over(at(300.0, 0.0))]).await;
    rs.posted(&three(&rid(1))).await;

    let (status, body) = rs
        .approve(
            &rid(1),
            &json!({ "sysid": 1, "accepted": ["t1", "t3"],
                     "airspace_permit": { "number": "AS-2026-1" } }),
        )
        .await;
    assert_eq!(status, 422, "approve takes no airspace permit: {body}");
    rs.nothing_stored(&rid(1), "planned").await;

    let (status, body) = rs
        .approve(&rid(1), &json!({ "sysid": 1, "accepted": ["t1", "t2"] }))
        .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(code(&body), "reshoot_target_not_kept");
    assert_eq!(
        body["params"]["targets"],
        json!([{ "id": "t2", "reason": "airspace" }])
    );
    rs.nothing_stored(&rid(1), "planned").await;

    let approval = rs.approved(&rid(1), 1, &["t1", "t3"]).await;
    let mut upload = Reshoot::upload_of(&approval);
    upload["airspace_permit"] = json!({ "number": "AS-2026-1" });
    let (status, body) = rs.upload(&upload).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(code(&body), "reshoot_airspace_permit_refused");
    assert_eq!(body["params"]["request"], rid(1));
    rs.no_vehicle_write();
}

// ---------------------------------------------------------------------------------------------
// R7.

#[tokio::test]
async fn terrain_unknown_target_dropped_never_zero() {
    let rs = Reshoot::over(void_spike()).await;
    rs.keep_airspace(&[]).await;
    // In the cell whose north-east post is void.
    let no_ground = point(37.52, 127.47);
    let no_geoid = at(200.0, 0.0);
    rs.geoid.hole_at(no_geoid);

    rs.posted(&request(
        &rid(1),
        vec![
            target("t1", at(0.0, 0.0), 40.0),
            target("void", no_ground, 40.0),
            target("geoid", no_geoid, 40.0),
            target("t3", at(0.0, 200.0), 40.0),
        ],
    ))
    .await;
    let plan = rs.planned(&rid(1)).await;

    assert_eq!(
        kept(&plan),
        ["t1", "t3"],
        "the other targets are still judged"
    );
    let dropped = dropped(&plan);
    assert_eq!(dropped.len(), 2, "{dropped:?}");
    let (id, reason, params) = &dropped[0];
    assert_eq!((id.as_str(), reason.as_str()), ("void", "terrain_unknown"));
    assert!(params["reason"].is_string(), "{params}");
    assert_ne!(params["reason"], "geoid_out_of_coverage");
    assert!(!params["point"].is_null(), "{params}");
    let (id, reason, params) = &dropped[1];
    assert_eq!((id.as_str(), reason.as_str()), ("geoid", "terrain_unknown"));
    assert_eq!(params["reason"], "geoid_out_of_coverage");
    assert!(!params["point"].is_null(), "{params}");

    let mission = &plan["mission"];
    assert!(
        nearest_m(mission, no_ground) > 100.0,
        "never planned at 0 m"
    );
    assert!(nearest_m(mission, no_geoid) > 100.0, "never planned at 0 m");
}

// ---------------------------------------------------------------------------------------------
// R8.

#[tokio::test]
async fn every_kept_target_passes_upload_checks() {
    let rs = Reshoot::over(spiky()).await;
    rs.keep_airspace(&[]).await;
    rs.up.fences.set(PlanFences::Loaded(vec![keep_out(
        "no-fly",
        at(250.0, 0.0),
        30.0,
    )]));
    rs.buildings.vworld(
        "LT_C_BLDGINFO",
        "tower",
        feature(
            &rect(490.0, -10.0, 510.0, 10.0),
            json!({ "height": "60.0", "grnd_flr": 18 }),
        ),
    );
    let mut body = request(
        &rid(1),
        vec![
            target("c1", at(0.0, 0.0), 40.0),
            target("fence", at(250.0, 0.0), 40.0),
            target("building", at(500.0, 0.0), 40.0),
            // 40 m over the ground there, below the high post's ceiling.
            target("ground", point(37.5175, 127.4675), 40.0),
            target("range", at(750.0, 0.0), 110.0),
            target("c2", at(0.0, 200.0), 40.0),
            many_views("budget", at(0.0, 400.0)),
        ],
    );
    body["budget"]["max_images"] = json!(12);
    body["budget"]["alt_agl_m"] = json!([20.0, 100.0]);
    rs.posted(&body).await;
    let plan = rs.planned(&rid(1)).await;

    assert_eq!(kept(&plan), ["c1", "c2"]);
    let dropped = dropped(&plan);
    let reasons: Vec<(&str, &str)> = dropped
        .iter()
        .map(|(t, r, _)| (t.as_str(), r.as_str()))
        .collect();
    assert_eq!(
        reasons,
        [
            ("fence", "fence"),
            ("building", "clearance"),
            ("ground", "clearance"),
            ("range", "altitude_out_of_range"),
            ("budget", "over_budget"),
        ]
    );
    assert_eq!(dropped[1].2["reason"], "building");
    assert_ne!(dropped[2].2["reason"], "building");
    assert_eq!(dropped[4].2["limit"], "max_images");

    let mission: MissionPlan = serde_json::from_value(plan["mission"].clone()).expect("a v1 plan");
    let fences = rs.up.fences.plan_fences();
    let errors: Vec<_> = validate(
        &mission,
        &Checks {
            fences: Some(&fences),
            ..Checks::default()
        },
    )
    .into_iter()
    .filter(|issue| issue.severity == IssueSeverity::Error)
    .collect();
    assert!(errors.is_empty(), "{errors:?}");

    let approval = rs.approved(&rid(1), 1, &["c1", "c2"]).await;
    let (status, record) = rs.upload(&Reshoot::upload_of(&approval)).await;
    assert_eq!(
        status, 200,
        "the kept targets pass the upload's checks: {record}"
    );
    assert_eq!(rs.up.uploads.received().len(), 1);
}

// ---------------------------------------------------------------------------------------------
// R9.

#[tokio::test]
async fn transit_leg_failure_drops_only_later_target() {
    let rs = Reshoot::over(spiky()).await;
    rs.keep_airspace(&[prohibited_over(at(300.0, 0.0))]).await;

    rs.posted(&request(
        &rid(1),
        vec![
            target("A", at(0.0, 0.0), 40.0),
            target("C", at(600.0, 0.0), 40.0),
        ],
    ))
    .await;
    let plan = rs.planned(&rid(1)).await;
    assert_eq!(kept(&plan), ["A"]);
    let dropped_ = dropped(&plan);
    assert_eq!(dropped_.len(), 1, "{dropped_:?}");
    let (id, reason, params) = &dropped_[0];
    assert_eq!((id.as_str(), reason.as_str()), ("C", "airspace"));
    assert_eq!(params["transit_from"], "A");
    assert!(params["zones"].to_string().contains("p-1"), "{params}");

    // Both in cells clear of the high post; the straight leg between them crosses two cells
    // whose ceiling is that post.
    rs.posted(&request(
        &rid(2),
        vec![
            target("A", point(37.5175, 127.462), 40.0),
            target("C", point(37.5175, 127.488), 40.0),
        ],
    ))
    .await;
    let plan = rs.planned(&rid(2)).await;
    assert_eq!(kept(&plan), ["A"]);
    let dropped_ = dropped(&plan);
    assert_eq!(dropped_.len(), 1, "{dropped_:?}");
    let (id, reason, params) = &dropped_[0];
    assert_eq!((id.as_str(), reason.as_str()), ("C", "clearance"));
    assert_eq!(params["transit_from"], "A");
}

// ---------------------------------------------------------------------------------------------
// R10.

#[tokio::test]
async fn region_only_target_gets_local_grid() {
    let rs = Reshoot::new().await;
    rs.keep_airspace(&[]).await;
    let centre = at(0.0, 0.0);
    rs.posted(&request(&rid(1), vec![region_only("gap", centre, 30.0)]))
        .await;
    let plan = rs.planned(&rid(1)).await;
    assert_eq!(kept(&plan), ["gap"]);

    let steps = capture_steps(&plan["mission"]);
    assert_eq!(steps.len(), 1, "one world capture step");
    let step = &steps[0];
    let intent = &step["intent"];
    assert_eq!(
        intent["profiles"],
        json!([{ "kind": "quality_guided_revisit", "request": rid(1) }])
    );
    assert_eq!(intent["altitude"]["kind"], "terrain_follow");
    assert_eq!(intent["trigger"], json!({ "kind": "distance", "m": 2.0 }));
    assert_eq!(intent["camera"], camera());
    assert_eq!(intent["exposure"], basis()["exposure"]);
    assert_eq!(intent["targets"], basis()["targets"]);
    assert_eq!(intent["ground_checks"], json!([]));
    assert!(intent.get("battery").is_none_or(Value::is_null));
    let corners = [(-30.0, -30.0), (30.0, -30.0), (30.0, 30.0), (-30.0, 30.0)]
        .map(|(e, n)| offset(centre, e, n));
    let site = points(&intent["site"]);
    assert_eq!(site.len(), 4, "the hull of a square region is the square");
    for corner in corners {
        assert!(
            site.iter().any(|s| distance_m(*s, corner) < 0.5),
            "{corner:?} is a site corner"
        );
    }

    let path = &step["path"];
    assert_eq!(&path["planned_for"], intent);
    assert_eq!(
        path["manifest"]["profiles"],
        json!(["quality_guided_revisit"])
    );
    let passes = path["passes"].as_array().expect("passes");
    assert!(
        passes
            .iter()
            .all(|p| p["view"]["kind"] == "nadir" || p["view"]["kind"] == "oblique"),
        "only nadir and oblique passes"
    );
    let camera: SurveyCamera = serde_json::from_value(camera()).unwrap();
    let nadir_m = altitude_for_gsd(&camera, 0.02);
    let nadirs: Vec<&Value> = passes
        .iter()
        .filter(|p| p["view"]["kind"] == "nadir")
        .collect();
    assert!(!nadirs.is_empty(), "a nadir grid");
    for nadir in &nadirs {
        assert_eq!(nadir["alt"]["frame"], "terrain");
        let m = nadir["alt"]["m"].as_f64().unwrap();
        assert!(
            (m - nadir_m).abs() < 0.5,
            "{m} keeps the basis GSD ({nadir_m})"
        );
    }
    let mut headings: Vec<i64> = Vec::new();
    for pass in passes.iter().filter(|p| p["view"]["kind"] == "oblique") {
        assert_eq!(pass["gimbal_pitch_deg"], -45.0, "{pass}");
        assert_eq!(pass["alt"]["frame"], "terrain");
        headings.push(pass["view"]["heading_deg"].as_f64().unwrap().round() as i64);
    }
    headings.sort_unstable();
    headings.dedup();
    assert_eq!(headings, [0, 90, 180, 270]);
}

// ---------------------------------------------------------------------------------------------
// R11.

#[tokio::test]
async fn above_default_ceiling_needs_approval_number() {
    let rs = Reshoot::new().await;
    rs.keep_airspace(&[]).await;
    rs.up.limit.set(Ok(AglLimit::new(150).unwrap()));
    let body = |id: &str| {
        let mut body = request(
            id,
            vec![
                target("high", at(0.0, 0.0), 200.0),
                target("low", at(0.0, 200.0), 40.0),
            ],
        );
        body["budget"]["alt_agl_m"] = json!([20.0, 300.0]);
        body
    };

    rs.posted(&body(&rid(1))).await;
    let plan = rs.planned(&rid(1)).await;
    assert_eq!(
        kept(&plan),
        ["high", "low"],
        "above the limit is kept, not dropped"
    );
    assert_eq!(plan["limit_m"], 150);
    let flags = plan["needs_altitude_approval"].as_array().expect("flags");
    assert_eq!(flags.len(), 1, "{flags:?}");
    assert_eq!(flags[0]["target"], "high");
    let max = flags[0]["max_agl_m"].as_f64().unwrap();
    assert!((195.0..=205.0).contains(&max), "{max}");

    let (status, body_) = rs
        .approve(&rid(1), &json!({ "sysid": 1, "accepted": ["high", "low"] }))
        .await;
    assert_eq!(status, 409, "{body_}");
    assert_eq!(code(&body_), "altitude_permit_required");
    assert_eq!(body_["params"]["targets"], json!(["high"]));
    assert_eq!(body_["params"]["limit_m"], 150);
    rs.nothing_stored(&rid(1), "planned").await;

    let (status, approval) = rs
        .approve(
            &rid(1),
            &json!({ "sysid": 1, "accepted": ["high", "low"],
                     "altitude_permit": { "number": "ALT-2026-7" } }),
        )
        .await;
    assert_eq!(status, 200, "{approval}");
    assert_eq!(approval["altitude_permit"]["number"], "ALT-2026-7");
    let audits = rs.up.audits("ops.mission.reshoot_approve").await;
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0]["permit"]["number"], "ALT-2026-7");
    assert_eq!(audits[0]["sysid"], 1);

    rs.up.limit.set(Ok(AglLimit::new(400).unwrap()));
    rs.posted(&body(&rid(2))).await;
    let plan = rs.planned(&rid(2)).await;
    assert_eq!(kept(&plan), ["high", "low"]);
    assert_eq!(plan["limit_m"], 400);
    assert_eq!(
        plan["needs_altitude_approval"],
        json!([]),
        "no flag under 400 m"
    );
}

// ---------------------------------------------------------------------------------------------
// R12.

#[tokio::test]
async fn approval_audited_with_sysid() {
    let rs = Reshoot::new().await;
    rs.keep_airspace(&[]).await;
    rs.posted(&two_clean(&rid(1))).await;

    let (status, approval) = rs
        .approve(
            &rid(1),
            &json!({ "sysid": 1, "accepted": ["t1", "t2"], "note": "east wall" }),
        )
        .await;
    assert_eq!(status, 200, "{approval}");
    assert_eq!(approval["request"], rid(1));
    assert_eq!(approval["sysid"], 1);
    assert_eq!(approval["accepted"], json!(["t1", "t2"]));
    assert_eq!(approval["note"], "east wall");
    assert!(approval["altitude_permit"].is_null());
    assert_eq!(approval["mission"]["revision"], 1);

    let audits = rs.up.audits("ops.mission.reshoot_approve").await;
    assert_eq!(audits.len(), 1);
    let audit = &audits[0];
    assert_eq!(audit["sysid"], 1);
    assert_eq!(audit["request"], rid(1));
    assert_eq!(audit["accepted"], json!(["t1", "t2"]));
    assert_eq!(audit["mission"], approval["mission"]["key"]);
    assert_eq!(audit["revision"], 1);
    assert!(audit["permit"].is_null(), "{audit}");

    rs.posted(&two_clean(&rid(2))).await;
    let (status, body) = rs.reject(&rid(2), &json!({ "note": "not needed" })).await;
    assert_eq!(status, 200, "{body}");
    let audits = rs.up.audits("ops.mission.reshoot_reject").await;
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0]["request"], rid(2));
    assert_eq!(audits[0]["note"], "not needed");
    assert_eq!(rs.status(&rid(2)).await.as_deref(), Some("rejected"));
}

// ---------------------------------------------------------------------------------------------
// R13.

#[tokio::test]
async fn reshoot_never_uploads_without_approval() {
    let rs = Reshoot::new().await;
    rs.keep_airspace(&[]).await;

    rs.posted(&two_clean(&rid(1))).await;
    rs.intake
        .intake(
            typed(&two_clean(&rid(2))),
            Arrival::Studio {
                service: "studio".to_owned(),
            },
        )
        .await
        .expect("taken in");
    rs.intake
        .intake(typed(&two_clean(&rid(3))), Arrival::Field)
        .await
        .expect("taken in");
    assert_eq!(rs.mission_rows().await, 0, "intake stores no mission");

    let (status, body) = rs.reject(&rid(1), &json!({})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(rs.mission_rows().await, 0, "a reject stores no mission");

    let approval = rs.approved(&rid(2), 1, &["t1", "t2"]).await;
    let key = approval["mission"]["key"].as_str().unwrap().to_owned();
    let listed = rs.up.library.list().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(
        serde_json::to_value(&listed[0]).unwrap()["source"],
        json!({ "kind": "reshoot", "request": rid(2) })
    );
    assert_eq!(
        rs.text("SELECT source_request FROM missions WHERE key = ?1", &key)
            .await,
        Some(rid(2))
    );

    let plan = rs.stored_plan(&key).await;
    let saved = rs
        .up
        .library
        .update(MissionKey::parse(&key).unwrap(), 1, plan, operator())
        .await
        .expect("the library saves the edit");
    assert_eq!(saved.summary.revision, 2);
    let (status, body) = rs.upload(&upload_request(&key, 2)).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(code(&body), "reshoot_not_approved");
    assert_eq!(
        body["params"],
        json!({ "request": rid(2), "reason": "revision_changed" })
    );

    let approval = rs.approved(&rid(3), 2, &["t1", "t2"]).await;
    let (status, body) = rs.upload(&Reshoot::upload_of(&approval)).await;
    assert_eq!(status, 409, "approved for vehicle 2, uploaded to 1: {body}");
    assert_eq!(code(&body), "reshoot_not_approved");
    assert_eq!(
        body["params"],
        json!({ "request": rid(3), "reason": "other_vehicle" })
    );
    rs.no_vehicle_write();
}

// ---------------------------------------------------------------------------------------------
// R14.

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_decision_per_request() {
    let rs = Reshoot::new().await;
    rs.keep_airspace(&[]).await;
    let approve = |id: &str| {
        (
            "POST",
            format!("{REQUESTS}/{id}/approve"),
            json!({ "sysid": 1, "accepted": ["t1", "t2"] }),
        )
    };
    let reject = |id: &str| ("POST", format!("{REQUESTS}/{id}/reject"), json!({}));

    rs.posted(&two_clean(&rid(1))).await;
    let answers = race(&rs.router, approve(&rid(1)), approve(&rid(1))).await;
    let mut statuses = [answers[0].0, answers[1].0];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 409], "{answers:?}");
    let loser = &answers.iter().find(|(s, _)| *s == 409).unwrap().1;
    assert_eq!(code(loser), "reshoot_already_decided");
    assert_eq!(loser["params"]["status"], "approved");
    assert_eq!(rs.approvals().await, 1);
    assert_eq!(rs.mission_rows().await, 1, "one mission");
    let (status, body) = rs.plan(&rid(1)).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(code(&body), "reshoot_already_decided");
    assert_eq!(body["params"]["status"], "approved");
    assert_eq!(rs.status(&rid(1)).await.as_deref(), Some("approved"));

    rs.posted(&two_clean(&rid(2))).await;
    let answers = race(&rs.router, approve(&rid(2)), reject(&rid(2))).await;
    let mut statuses = [answers[0].0, answers[1].0];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 409], "{answers:?}");
    let winner = if answers[0].0 == 200 {
        "approved"
    } else {
        "rejected"
    };
    let loser = &answers.iter().find(|(s, _)| *s == 409).unwrap().1;
    assert_eq!(code(loser), "reshoot_already_decided");
    assert_eq!(loser["params"]["status"], winner);
    let approved = i64::from(winner == "approved");
    assert_eq!(rs.approvals().await, 1 + approved);
    assert_eq!(rs.mission_rows().await, 1 + approved);
    let (status, body) = rs.plan(&rid(2)).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["params"]["status"], winner);
    assert_eq!(rs.status(&rid(2)).await.as_deref(), Some(winner));

    rs.posted(&two_clean(&rid(3))).await;
    let (status, body) = rs.reject(&rid(3), &json!({})).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = rs
        .approve(&rid(3), &json!({ "sysid": 1, "accepted": ["t1"] }))
        .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["params"]["status"], "rejected");
    let (status, _) = rs.plan(&rid(3)).await;
    assert_eq!(status, 409);
    assert_eq!(rs.status(&rid(3)).await.as_deref(), Some("rejected"));
}

// ---------------------------------------------------------------------------------------------
// R15.

#[tokio::test]
async fn approve_replans_and_refuses_changed_target() {
    let rs = Reshoot::new().await;
    rs.keep_airspace(&[prohibited_over(at(450.0, 0.0))]).await;

    rs.posted(&two_clean(&rid(1))).await;
    rs.up.fences.set(PlanFences::Loaded(vec![keep_out(
        "new",
        at(0.0, 200.0),
        30.0,
    )]));
    let (status, body) = rs
        .approve(&rid(1), &json!({ "sysid": 1, "accepted": ["t1", "t2"] }))
        .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(code(&body), "reshoot_target_not_kept");
    assert_eq!(
        body["params"]["targets"],
        json!([{ "id": "t2", "reason": "fence" }])
    );
    rs.nothing_stored(&rid(1), "planned").await;

    rs.up.fences.set(PlanFences::Loaded(Vec::new()));
    // A to B to C passes north of the zone; A to C runs straight through it.
    rs.posted(&request(
        &rid(2),
        vec![
            target("A", at(300.0, 0.0), 40.0),
            target("B", at(450.0, 150.0), 40.0),
            target("C", at(600.0, 0.0), 40.0),
        ],
    ))
    .await;
    let plan = rs.planned(&rid(2)).await;
    assert_eq!(kept(&plan), ["A", "B", "C"]);
    let (status, body) = rs
        .approve(&rid(2), &json!({ "sysid": 1, "accepted": ["A", "C"] }))
        .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(code(&body), "reshoot_target_not_kept");
    assert_eq!(
        body["params"]["targets"],
        json!([{ "id": "C", "reason": "airspace" }])
    );
    assert_eq!(rs.approvals().await, 0);
    assert_eq!(rs.mission_rows().await, 0);
    assert_eq!(rs.status(&rid(2)).await.as_deref(), Some("planned"));

    rs.approved(&rid(2), 1, &["A", "B", "C"]).await;
}

// ---------------------------------------------------------------------------------------------
// R16.

#[tokio::test]
async fn unknown_inputs_plan_nothing() {
    let rs = Reshoot::new().await;
    rs.keep_airspace(&[]).await;

    rs.up.fences.set(PlanFences::NotLoaded);
    let (status, body) = rs.post(&two_clean(&rid(1))).await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(body["status"], "received");
    assert!(body["plan"].is_null(), "{body}");
    let (status, body) = rs.plan(&rid(1)).await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(code(&body), "fences_unknown");
    assert_eq!(rs.status(&rid(1)).await.as_deref(), Some("received"));
    let (status, body) = rs
        .approve(&rid(1), &json!({ "sysid": 1, "accepted": ["t1", "t2"] }))
        .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(code(&body), "reshoot_not_planned");
    assert_eq!(body["params"]["status"], "received");
    let (status, body) = rs.reject(&rid(1), &json!({})).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(code(&body), "reshoot_not_planned");
    rs.nothing_stored(&rid(1), "received").await;

    rs.up.fences.set(PlanFences::Loaded(Vec::new()));
    rs.up.limit.set(Err(LimitUnreadable));
    let (status, body) = rs.post(&two_clean(&rid(2))).await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(body["status"], "received");
    let (status, body) = rs.plan(&rid(2)).await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(code(&body), "altitude_limit_unknown");
    assert_eq!(rs.status(&rid(2)).await.as_deref(), Some("received"));
    let (status, body) = rs
        .approve(&rid(2), &json!({ "sysid": 1, "accepted": ["t1", "t2"] }))
        .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(code(&body), "reshoot_not_planned");
    assert_eq!(rs.approvals().await, 0);
    assert_eq!(rs.mission_rows().await, 0);

    rs.up.limit.set(Ok(AglLimit::new(120).unwrap()));
    rs.planned(&rid(1)).await;
    assert_eq!(
        rs.status(&rid(1)).await.as_deref(),
        Some("planned"),
        "planned once its inputs are known"
    );
}

// ---------------------------------------------------------------------------------------------
// R17.

#[tokio::test]
async fn airspace_unverified_kept_for_upload_ack() {
    let rs = Reshoot::new().await;
    rs.posted(&two_clean(&rid(1))).await;
    let plan = rs.planned(&rid(1)).await;
    assert_eq!(kept(&plan), ["t1", "t2"], "no airspace kept, no hit");
    let issue = plan["issues"]
        .as_array()
        .unwrap()
        .iter()
        .find(|issue| issue["code"] == "airspace_unverified")
        .unwrap_or_else(|| panic!("an unverified airspace issue: {plan}"));
    assert!(
        issue["params"]["reasons"]
            .as_array()
            .is_some_and(|r| !r.is_empty()),
        "{issue}"
    );

    let approval = rs.approved(&rid(1), 1, &["t1", "t2"]).await;
    let mut upload = Reshoot::upload_of(&approval);
    upload["airspace_unverified_ack"] = json!(false);
    let (status, body) = rs.upload(&upload).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(code(&body), "airspace_unverified");
    rs.no_vehicle_write();
    let (status, body) = rs.upload(&Reshoot::upload_of(&approval)).await;
    assert_eq!(status, 200, "acknowledged: {body}");

    let rs = Reshoot::new().await;
    rs.keep_airspace_aged(
        &[prohibited_over(at(0.0, 200.0))],
        i64::from(MAX_AGE_DAYS) + 10,
    )
    .await;
    rs.posted(&two_clean(&rid(2))).await;
    let plan = rs.planned(&rid(2)).await;
    assert_eq!(kept(&plan), ["t1"]);
    let dropped = dropped(&plan);
    assert_eq!(dropped.len(), 1, "{dropped:?}");
    let (id, reason, params) = &dropped[0];
    assert_eq!(
        (id.as_str(), reason.as_str()),
        ("t2", "airspace"),
        "a hit in stale data still drops"
    );
    assert!(params["zones"].to_string().contains("p-1"), "{params}");
    assert!(issue_codes(&plan).contains(&"airspace_unverified".to_owned()));
}

// ---------------------------------------------------------------------------------------------
// R18.

#[tokio::test]
async fn approval_permit_carries_to_upload() {
    let rs = Reshoot::new().await;
    rs.keep_airspace(&[]).await;
    let mut body = request(
        &rid(1),
        vec![
            target("high", at(0.0, 0.0), 140.0),
            target("low", at(0.0, 200.0), 40.0),
        ],
    );
    body["budget"]["alt_agl_m"] = json!([20.0, 200.0]);
    rs.posted(&body).await;
    let (status, approval) = rs
        .approve(
            &rid(1),
            &json!({ "sysid": 1, "accepted": ["high", "low"],
                     "altitude_permit": { "number": "ALT-A" } }),
        )
        .await;
    assert_eq!(status, 200, "{approval}");

    let (status, record) = rs.upload(&Reshoot::upload_of(&approval)).await;
    assert_eq!(
        status, 200,
        "the approval's number lets it above the limit: {record}"
    );
    assert_eq!(record["altitude"]["permit"]["number"], "ALT-A");
    let audits = rs.up.audits("ops.mission.altitude_override").await;
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0]["permit"]["number"], "ALT-A");
    assert_eq!(audits[0]["sysid"], 1);

    let mut upload = Reshoot::upload_of(&approval);
    upload["altitude_permit"] = json!({ "number": "ALT-B" });
    let (status, record) = rs.upload(&upload).await;
    assert_eq!(status, 200, "{record}");
    assert_eq!(record["altitude"]["permit"]["number"], "ALT-B");
    let audits = rs.up.audits("ops.mission.altitude_override").await;
    assert_eq!(audits.len(), 2);
    assert_eq!(audits[1]["permit"]["number"], "ALT-B");
    assert_eq!(audits[1]["sysid"], 1);

    let mut body = request(&rid(2), vec![target("mid", at(0.0, 0.0), 100.0)]);
    body["budget"]["alt_agl_m"] = json!([20.0, 200.0]);
    rs.posted(&body).await;
    let plan = rs.planned(&rid(2)).await;
    assert_eq!(
        plan["needs_altitude_approval"],
        json!([]),
        "100 m is under 120 m"
    );
    let approval = rs.approved(&rid(2), 1, &["mid"]).await;
    rs.up.rig.forget_sends();
    let sent = rs.up.uploads.logical().len();
    rs.up.limit.set(Ok(AglLimit::new(80).unwrap()));
    let (status, body) = rs.upload(&Reshoot::upload_of(&approval)).await;
    assert_eq!(status, 409, "the limit fell after the approval: {body}");
    assert_eq!(code(&body), "altitude_above_limit");
    assert!(rs.up.param_sets().is_empty(), "no PARAM_SET");
    assert_eq!(
        rs.up.uploads.logical().len(),
        sent,
        "no mission transaction"
    );
}

// ---------------------------------------------------------------------------------------------
// R19.

#[tokio::test]
async fn copied_reshoot_plan_never_uploads() {
    let rs = Reshoot::new().await;
    rs.keep_airspace(&[]).await;
    rs.posted(&two_clean(&rid(1))).await;
    let approval = rs.approved(&rid(1), 1, &["t1", "t2"]).await;
    let approved = rs
        .stored_plan(approval["mission"]["key"].as_str().unwrap())
        .await;
    rs.posted(&two_clean(&rid(2))).await;
    let (status, body) = rs.reject(&rid(2), &json!({})).await;
    assert_eq!(status, 200, "{body}");

    let refused = |body: &Value, request: &str| {
        assert_eq!(code(body), "reshoot_not_approved", "{body}");
        assert_eq!(
            body["params"],
            json!({ "request": request, "reason": "not_from_approval" })
        );
    };

    let copy = rs.create(approved.clone()).await;
    let (status, body) = rs.upload(&upload_request(&copy, 1)).await;
    assert_eq!(status, 409, "a copy under a new key: {body}");
    refused(&body, &rid(1));

    let imported = rs
        .up
        .library
        .import(
            ImportRequest {
                format: FileFormat::Simi,
                bytes: serde_json::to_vec(&approved).unwrap(),
                name: Some("imported copy".to_owned()),
                folder: None,
            },
            operator(),
        )
        .await
        .expect("the library imports the file");
    let (status, body) = rs
        .upload(&upload_request(imported.mission.summary.key.as_str(), 1))
        .await;
    assert_eq!(status, 409, "an imported copy: {body}");
    refused(&body, &rid(1));

    for named in [rid(2), rid(9)] {
        let text = serde_json::to_string(&approved)
            .unwrap()
            .replace(&rid(1), &named);
        let plan: MissionPlan = serde_json::from_str(&text).unwrap();
        let key = rs.create(plan).await;
        let (status, body) = rs.upload(&upload_request(&key, 1)).await;
        assert_eq!(status, 409, "a plan naming {named}: {body}");
        refused(&body, &named);
    }
    rs.no_vehicle_write();
}

// ---------------------------------------------------------------------------------------------
// R20.

#[tokio::test]
async fn approve_body_refused_before_store() {
    let rs = Reshoot::new().await;
    rs.keep_airspace(&[]).await;
    rs.posted(&two_clean(&rid(1))).await;

    for (approval, field) in [
        (json!({ "sysid": 1, "accepted": [] }), "accepted"),
        (json!({ "sysid": 1, "accepted": ["t1", "t1"] }), "accepted"),
        (json!({ "sysid": 0, "accepted": ["t1"] }), "sysid"),
        (json!({ "sysid": 251, "accepted": ["t1"] }), "sysid"),
    ] {
        let (status, body) = rs.approve(&rid(1), &approval).await;
        assert_eq!(status, 422, "{approval}: {body}");
        assert_eq!(code(&body), "invalid_approval");
        assert_eq!(body["params"]["field"], field);
        assert!(
            body["params"]["reason"]
                .as_str()
                .is_some_and(|r| !r.is_empty()),
            "{body}"
        );
        rs.nothing_stored(&rid(1), "planned").await;
    }

    let (status, body) = rs
        .approve(&rid(1), &json!({ "sysid": 1, "accepted": ["t1", "zz"] }))
        .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(code(&body), "reshoot_target_not_kept");
    assert_eq!(
        body["params"]["targets"],
        json!([{ "id": "zz", "reason": "unknown_target" }])
    );
    rs.nothing_stored(&rid(1), "planned").await;

    let approval = rs.approved(&rid(1), 7, &["t1"]).await;
    assert_eq!(
        approval["sysid"], 7,
        "no vehicle 7 is connected; upload checks that"
    );
}

// ---------------------------------------------------------------------------------------------
// R21.

#[tokio::test]
async fn service_cannot_decide() {
    let rs = Reshoot::new().await;
    rs.keep_airspace(&[]).await;
    rs.posted(&two_clean(&rid(1))).await;
    let studio = rs.studio_router();

    let (status, body) = call_router(
        &studio,
        "POST",
        &format!("{REQUESTS}/{}/approve", rid(1)),
        Some(&json!({ "sysid": 1, "accepted": ["t1", "t2"] })),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    let (status, body) = call_router(
        &studio,
        "POST",
        &format!("{REQUESTS}/{}/reject", rid(1)),
        Some(&json!({})),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    rs.nothing_stored(&rid(1), "planned").await;
}

// ---------------------------------------------------------------------------------------------
// R22.

#[tokio::test]
async fn budget_drops_in_request_order() {
    let rs = Reshoot::new().await;
    rs.keep_airspace(&[]).await;

    let mut images = request(
        &rid(1),
        vec![
            target("t1", at(0.0, 0.0), 40.0),
            many_views("t2", at(0.0, 150.0)),
            target("t3", at(0.0, 300.0), 40.0),
        ],
    );
    images["budget"]["max_images"] = json!(12);
    let far = || {
        request(
            &rid(0),
            vec![
                target("t1", at(0.0, 0.0), 40.0),
                target("t2", at(2000.0, 0.0), 40.0),
                target("t3", at(0.0, 100.0), 40.0),
            ],
        )
    };
    let mut path = far();
    path["id"] = json!(rid(2));
    path["budget"]["max_path_m"] = json!(1000.0);
    let mut time = far();
    time["id"] = json!(rid(3));
    time["budget"]["max_time_s"] = json!(200.0);

    for (id, body, limit) in [
        (rid(1), images, "max_images"),
        (rid(2), path, "max_path_m"),
        (rid(3), time, "max_time_s"),
    ] {
        rs.posted(&body).await;
        let plan = rs.planned(&id).await;
        assert_eq!(
            kept(&plan),
            ["t1", "t3"],
            "{limit}: a later smaller one still fits"
        );
        let dropped = dropped(&plan);
        assert_eq!(dropped.len(), 1, "{limit}: {dropped:?}");
        let (target_id, reason, params) = &dropped[0];
        assert_eq!((target_id.as_str(), reason.as_str()), ("t2", "over_budget"));
        assert_eq!(params["limit"], limit);
        assert_eq!(rs.planned(&id).await, plan, "{limit}: the same plan again");
    }
}

// ---------------------------------------------------------------------------------------------
// R23.

/// ArduCopter with its polygon fence on, breach action RTL, holding one exclusion square
/// `half_m` around `p`.
fn fenced(p: PlanPoint, half_m: f64) -> Vehicle {
    let mut vehicle = Vehicle::ardupilot();
    vehicle.put("FENCE_ENABLE", int(1));
    vehicle.put("FENCE_TYPE", int(0b100));
    vehicle.put("FENCE_ACTION", int(1));
    vehicle.set("FENCE_RADIUS", real(1000.0), REAL);
    vehicle.set("FENCE_ALT_MIN", real(-10.0), REAL);
    vehicle.set("FENCE_OPTIONS", int(0), I16);
    vehicle.set("FENCE_MARGIN", real(2.0), REAL);
    let vertices = [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)]
        .iter()
        .map(|&(e, n)| {
            let q = offset(p, e * half_m, n * half_m);
            Vertex {
                lat_e7: (q.lat_deg * 1e7).round() as i32,
                lon_e7: (q.lon_deg * 1e7).round() as i32,
            }
        })
        .collect();
    vehicle.onboard = Some(fence_set(
        vec![FenceShape::Polygon(FencePolygon {
            kind: OnboardFenceKind::Exclusion,
            vertices,
        })],
        1,
    ));
    vehicle
}

#[tokio::test]
async fn return_checks_stay_at_upload() {
    let home = upload_support::HOME;
    let a = at(0.0, 300.0);
    let between = point(
        f64::midpoint(home.lat_deg, a.lat_deg),
        f64::midpoint(home.lon_deg, a.lon_deg),
    );
    let rs = Reshoot::with(fenced(between, 15.0), ground(flat)).await;
    rs.keep_airspace(&[]).await;

    rs.posted(&request(
        &rid(1),
        vec![target("a", a, 40.0), target("b", at(0.0, 400.0), 40.0)],
    ))
    .await;
    let plan = rs.planned(&rid(1)).await;
    assert_eq!(kept(&plan), ["a", "b"], "intake knows no vehicle's fence");
    let approval = rs.approved(&rid(1), 1, &["a", "b"]).await;

    let (status, body) = rs.upload(&Reshoot::upload_of(&approval)).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(code(&body), "rtl_leaves_fence");
    rs.no_vehicle_write();
    assert_eq!(rs.status(&rid(1)).await.as_deref(), Some("approved"));
    assert_eq!(rs.approvals().await, 1);
    let key = approval["mission"]["key"].as_str().unwrap();
    assert_eq!(
        rs.text(
            "SELECT mission_key FROM reshoot_approvals WHERE request = ?1",
            &rid(1)
        )
        .await
        .as_deref(),
        Some(key),
        "the approval is unchanged"
    );
}
