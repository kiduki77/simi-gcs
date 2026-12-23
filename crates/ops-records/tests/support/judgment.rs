//! The judgment service over a support GCS (G6-09c): an engine hook that counts, holds and
//! panics around the real engine, fake context, terrain, reinspection-flight and planner ports, a
//! background guard whose asks a test counts, survey sorties built for the capture adapter, and
//! the archive moves that make a sortie imported.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use ops_api::{
    Armed, ArmedGuard, FleetSnapshot, Sysid, SystemClock, VehicleSnapshot, VehicleStates,
};
use ops_records::archive_io::{
    ArchivedCamera, ContextPort, Firmware, FlownPlan, FlownPlanAnswer, FlownUpload, MissionItem,
    PlanSource,
};
use ops_records::cache::SortieCache;
use ops_records::clearance::{
    Ground, GroundGrid, GroundSource, SortieTerrain, TerrainTooLarge, TrackBox,
};
use ops_records::index::{
    self, ArchiveState, EndReason, Holding, IndexedSortie, SortieIndexRow, SortieKey,
};
use ops_records::judgment::answer::SortieJudgment;
use ops_records::judgment::assembly::judge;
use ops_records::judgment::inputs::{
    FleetAnswer, FleetRequest, JudgmentInputs, ReinspectionPlanner, ReshootFlight, SortieRef,
};
use ops_records::judgment::service::{
    Engine, JudgmentParts, JudgmentPlanner, JudgmentPorts, JudgmentReady, Judgments, PortFailed,
    ReflightKeys, ReflightsPort,
};
use ops_records::judgment::vocabulary::ReinspectionPlanReason;
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::Durability;
use simi_store::rusqlite::params;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tower::ServiceExt;

use super::captures::{ARMED_FC, EPOCH_NS, Exif, MS, Pose, S, SortieDir, fc_stamp, mapping_camera};
use super::{ARMED_AT, Fleet, Gcs, PREFIX, generation, key};

/// Every judged sortie flies this long from [`ARMED_AT`], so 4001 shots a quarter second apart fit.
pub const FLIGHT_S: u64 = 1200;
pub const DISARMED: i64 = ARMED_AT + FLIGHT_S as i64 * 1000;
/// The index stamp of sorties held before a service starts; later ones are above it.
pub const T0: i64 = 1_765_100_000_000;
/// Metres per degree of latitude, near enough for test geometry.
pub const M_PER_DEG_LAT: f64 = 111_320.0;

/// The sortie id `n` (1-based), distinct per test sortie.
pub fn sortie_id(n: u32) -> String {
    format!("3-20261209T{:02}{:02}00Z", 10 + n / 60, n % 60)
}

pub fn sortie_ref(key: &SortieKey) -> SortieRef {
    SortieRef {
        device_id: key.device.as_str().to_owned(),
        sortie_id: key.sortie.as_str().to_owned(),
    }
}

pub fn key_json(key: &SortieKey) -> Value {
    json!({"device_id": key.device.as_str(), "sortie_id": key.sortie.as_str()})
}

/// `center` moved `north_m` north and `east_m` east.
pub fn moved(center: (f64, f64), north_m: f64, east_m: f64) -> (f64, f64) {
    (
        center.0 + north_m / M_PER_DEG_LAT,
        center.1 + east_m / (M_PER_DEG_LAT * center.0.to_radians().cos()),
    )
}

/// A survey flight over `center`: `shutters` shots a quarter second apart from 60 s after arming,
/// zigzagging along 100 m north, each bracketed by poses at 50 m above home, with the shutter's
/// `capture.photo_adopted`. Only the first `held` photo files are in the bundle.
pub fn survey_dir(center: (f64, f64), shutters: u32, held: u32) -> SortieDir {
    let mut dir = SortieDir::new(Some(EPOCH_NS), ARMED_FC, ARMED_FC + FLIGHT_S * S);
    dir.pose(ARMED_FC, &pose_at(center, 0.0));
    for i in 0..shutters {
        let fc = ARMED_FC + 60 * S + u64::from(i) * 250 * MS;
        let at = moved(center, f64::from(i % 20) * 5.0 - 50.0, 0.0);
        dir.bracket(fc, &pose_at(at, 50.0));
        let seq = i + 1;
        let path = format!("photos/{seq:05}.jpg");
        if i < held {
            dir.shot(
                fc,
                seq,
                fc_stamp(fc, Some(MS)),
                &path,
                &Exif::exposure_only(),
            );
        } else {
            dir.shutter(i128::from(fc), seq, fc_stamp(fc, Some(MS)));
            dir.event(
                i128::from(fc) + 1,
                "capture.photo_adopted",
                json!({"t_ns": 0, "domain": "companion_monotonic", "method": "unknown", "sigma_ns": null}),
                json!({"file": path, "image_index": 1, "photo_time_utc_us": null, "seq": seq, "lag_ms": 120}),
            );
        }
    }
    dir
}

pub fn pose_at(at: (f64, f64), alt_rel_m: f64) -> Pose {
    Pose {
        lat: at.0,
        lon: at.1,
        alt_amsl_m: 30.0 + alt_rel_m,
        alt_rel_m,
        ..Pose::good()
    }
}

/// Writes `dir` as generation 1 of `sortie` and indexes it for `sysid` at `indexed_at`.
pub async fn hold_sortie(
    gcs: &Gcs,
    sortie: &str,
    sysid: u8,
    dir: &SortieDir,
    holding: Holding,
    indexed_at: i64,
) -> SortieKey {
    let key = key(sortie);
    dir.write_to(&gcs.generation_dir(&key, 1));
    let indexed = IndexedSortie {
        row: SortieIndexRow {
            key: key.clone(),
            generation: generation(1),
            origin: ops_records::RecordOrigin::Real,
            sysid: Sysid::new(sysid),
            armed_at_ms: Some(ARMED_AT),
            disarmed_at_ms: Some(DISARMED),
            end: EndReason::Disarm,
            holding,
            archive: ArchiveState::Ok,
        },
        files: dir.files(),
    };
    gcs.put_row(indexed, indexed_at).await;
    key
}

/// A survey sortie of `sysid` over `center` with every photo held.
pub async fn hold_survey(
    gcs: &Gcs,
    n: u32,
    sysid: u8,
    center: (f64, f64),
    shutters: u32,
    indexed_at: i64,
) -> SortieKey {
    let dir = survey_dir(center, shutters, shutters);
    hold_sortie(gcs, &sortie_id(n), sysid, &dir, Holding::All, indexed_at).await
}

/// Indexes the held sortie again, unchanged, at `indexed_at`.
pub async fn reindex(gcs: &Gcs, key: &SortieKey, indexed_at: i64) {
    let held = gcs.held(key).await.expect("the sortie is held");
    gcs.put_row(held, indexed_at).await;
}

/// Forgets the sortie in the index, as a delete commit does.
pub async fn unhold(gcs: &Gcs, key: &SortieKey) {
    let key = key.clone();
    gcs.store
        .write(Durability::Normal, move |tx| index::remove(tx, &key))
        .await
        .unwrap();
}

/// A nadir (`pitch_deg` -90) or oblique survey line over `center` at 50 m: home, takeoff, gimbal,
/// a 100 m capture span north with a 10 m trigger distance, RTL. ArduPilot numbering.
pub fn survey_plan(
    center: (f64, f64),
    pitch_deg: f64,
    library_key: &str,
    revision: u32,
) -> FlownPlan {
    let point = |at: (f64, f64)| ((at.0 * 1e7).round() as i32, (at.1 * 1e7).round() as i32);
    let item =
        |seq: u16, frame: u8, command: u16, params: [f64; 4], at: (i32, i32), z: f64| MissionItem {
            seq,
            frame,
            command,
            current: 0,
            autocontinue: 1,
            param1: params[0],
            param2: params[1],
            param3: params[2],
            param4: params[3],
            x: at.0,
            y: at.1,
            z,
            mission_type: 0,
        };
    let (home, start, end) = (
        point(center),
        point(moved(center, -50.0, 0.0)),
        point(moved(center, 50.0, 0.0)),
    );
    FlownPlan {
        firmware: Firmware::Ardupilot,
        uploaded_at_ms: ARMED_AT - 60_000,
        source: Some(PlanSource {
            library_key: library_key.to_owned(),
            revision,
        }),
        items: vec![
            item(0, 0, 16, [0.0; 4], home, 0.0),
            item(1, 3, 22, [0.0; 4], home, 50.0),
            item(2, 2, 205, [pitch_deg, 0.0, 0.0, 0.0], (0, 0), 2.0),
            item(3, 3, 16, [0.0; 4], start, 50.0),
            item(4, 0, 206, [10.0, 0.0, 1.0, 0.0], (0, 0), 0.0),
            item(5, 3, 16, [0.0; 4], end, 50.0),
            item(6, 0, 206, [0.0; 4], (0, 0), 0.0),
            item(7, 0, 20, [0.0; 4], (0, 0), 0.0),
        ],
    }
}

pub fn flown(plan: FlownPlan, upload_id: i64) -> FlownUpload {
    FlownUpload {
        plan: FlownPlanAnswer::Flown(plan),
        upload_id: Some(upload_id),
    }
}

/// The engine: the real one, entered, counted and recorded, held while a test holds it, and
/// panicking instead while a test says so.
pub struct HookEngine {
    version: Mutex<String>,
    panics: AtomicBool,
    held: Mutex<bool>,
    gate: Condvar,
    entered: watch::Sender<usize>,
    seen: Mutex<Vec<JudgmentInputs>>,
}

impl Default for HookEngine {
    fn default() -> Self {
        HookEngine {
            version: Mutex::new("hook-1".to_owned()),
            panics: AtomicBool::new(false),
            held: Mutex::new(false),
            gate: Condvar::new(),
            entered: watch::channel(0).0,
            seen: Mutex::new(Vec::new()),
        }
    }
}

impl HookEngine {
    /// Every judgment entered from now on waits until [`HookEngine::release`].
    pub fn hold(&self) {
        *self.held.lock().unwrap() = true;
    }

    pub fn release(&self) {
        *self.held.lock().unwrap() = false;
        self.gate.notify_all();
    }

    pub fn panic_from_now(&self, panics: bool) {
        self.panics.store(panics, Ordering::SeqCst);
    }

    pub fn set_version(&self, version: &str) {
        *self.version.lock().unwrap() = version.to_owned();
    }

    /// Judgments entered so far, held, panicked or finished.
    pub fn calls(&self) -> usize {
        *self.entered.borrow()
    }

    /// Resolves once `n` judgments have entered.
    pub async fn entered(&self, n: usize) {
        self.entered
            .subscribe()
            .wait_for(|entered| *entered >= n)
            .await
            .unwrap();
    }

    /// The inputs of every judgment entered, in order.
    pub fn inputs(&self) -> Vec<JudgmentInputs> {
        self.seen.lock().unwrap().clone()
    }

    /// The inputs of the latest judgment answered for `sortie`.
    pub fn last_for(&self, sortie: &SortieKey) -> JudgmentInputs {
        let wanted = sortie_ref(sortie);
        self.inputs()
            .into_iter()
            .rev()
            .find(|inputs| inputs.sortie == wanted)
            .unwrap_or_else(|| panic!("no judgment entered for {wanted:?}"))
    }
}

impl Engine for HookEngine {
    fn version(&self) -> String {
        self.version.lock().unwrap().clone()
    }

    fn judge(&self, inputs: &JudgmentInputs, planner: &dyn ReinspectionPlanner) -> SortieJudgment {
        self.seen.lock().unwrap().push(inputs.clone());
        self.entered.send_modify(|entered| *entered += 1);
        let mut held = self.held.lock().unwrap();
        while *held {
            held = self.gate.wait(held).unwrap();
        }
        drop(held);
        if self.panics.load(Ordering::SeqCst) {
            panic!("the engine hook panics");
        }
        judge(inputs, planner)
    }
}

/// What this GCS knows of its own vehicles: per sysid the mounted cameras (the mapping camera
/// unless set) and the upload flown (no plan unless set).
#[derive(Default)]
pub struct JudgedContext {
    cameras: Mutex<HashMap<u8, Option<Vec<ArchivedCamera>>>>,
    uploads: Mutex<HashMap<u8, FlownUpload>>,
}

impl JudgedContext {
    pub fn set_cameras(&self, sysid: u8, cameras: Option<Vec<ArchivedCamera>>) {
        self.cameras.lock().unwrap().insert(sysid, cameras);
    }

    pub fn set_upload(&self, sysid: u8, upload: FlownUpload) {
        self.uploads.lock().unwrap().insert(sysid, upload);
    }

    fn upload(&self, sysid: Sysid) -> FlownUpload {
        self.uploads
            .lock()
            .unwrap()
            .get(&sysid.get())
            .cloned()
            .unwrap_or(FlownUpload {
                plan: FlownPlanAnswer::NoPlan,
                upload_id: None,
            })
    }
}

impl ContextPort for JudgedContext {
    fn cameras(&self, sysid: Sysid) -> BoxFuture<'_, Option<Vec<ArchivedCamera>>> {
        let cameras = self
            .cameras
            .lock()
            .unwrap()
            .get(&sysid.get())
            .cloned()
            .unwrap_or_else(|| Some(vec![mapping_camera()]));
        Box::pin(async move { cameras })
    }

    fn flown_plan(&self, sysid: Sysid, _: i64, _: i64) -> BoxFuture<'_, FlownPlanAnswer> {
        let plan = self.upload(sysid).plan;
        Box::pin(async move { plan })
    }

    fn flown_upload(&self, sysid: Sysid, _: i64, _: i64) -> BoxFuture<'_, FlownUpload> {
        let upload = self.upload(sysid);
        Box::pin(async move { upload })
    }
}

/// Flat ground at 30 m from one source whose key a test changes. While offline one cell of each
/// grid is `Offline`. A test can make the sources change right after the next grid.
pub struct FakeTerrain {
    sources: Mutex<String>,
    offline: AtomicBool,
    change_after_grid: AtomicBool,
}

impl Default for FakeTerrain {
    fn default() -> Self {
        FakeTerrain {
            sources: Mutex::new("dem-1".to_owned()),
            offline: AtomicBool::new(false),
            change_after_grid: AtomicBool::new(false),
        }
    }
}

impl FakeTerrain {
    pub fn set_sources(&self, sources: &str) {
        *self.sources.lock().unwrap() = sources.to_owned();
    }

    pub fn set_offline(&self, offline: bool) {
        self.offline.store(offline, Ordering::SeqCst);
    }

    pub fn change_sources_after_next_grid(&self) {
        self.change_after_grid.store(true, Ordering::SeqCst);
    }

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

impl SortieTerrain for FakeTerrain {
    fn sources_key(&self) -> BoxFuture<'_, String> {
        let sources = self.sources.lock().unwrap().clone();
        Box::pin(async move { sources })
    }

    fn surface(
        &self,
        points: Vec<(f64, f64)>,
    ) -> BoxFuture<'_, Result<Vec<Ground>, TerrainTooLarge>> {
        Box::pin(async move { Ok(points.iter().map(|_| FakeTerrain::known()).collect()) })
    }

    fn standing(&self, _: (f64, f64)) -> BoxFuture<'_, Result<Ground, TerrainTooLarge>> {
        Box::pin(async move { Ok(FakeTerrain::known()) })
    }

    fn grid(&self, bounds: TrackBox, _: u32) -> BoxFuture<'_, Result<GroundGrid, TerrainTooLarge>> {
        let mut heights = vec![FakeTerrain::known(); 4];
        if self.offline.load(Ordering::SeqCst) {
            heights[3] = Ground::Offline;
        }
        if self.change_after_grid.swap(false, Ordering::SeqCst) {
            self.sources.lock().unwrap().push_str("+changed");
        }
        Box::pin(async move {
            Ok(GroundGrid {
                bounds,
                cols: 2,
                rows: 2,
                heights,
            })
        })
    }
}

/// Reinspection flights as `gcs.db` would resolve them: each flight's root, each root's flights
/// newest first.
#[derive(Default)]
pub struct FakeReflights {
    roots: Mutex<HashMap<SortieKey, SortieKey>>,
    flights: Mutex<HashMap<SortieKey, Vec<SortieKey>>>,
}

impl FakeReflights {
    /// `flight` flew a reinspection mission of `root`, after every flight linked before.
    pub fn link(&self, flight: &SortieKey, root: &SortieKey) {
        self.roots
            .lock()
            .unwrap()
            .insert(flight.clone(), root.clone());
        self.flights
            .lock()
            .unwrap()
            .entry(root.clone())
            .or_default()
            .insert(0, flight.clone());
    }
}

impl ReflightsPort for FakeReflights {
    fn root_of(&self, flight: &SortieKey) -> BoxFuture<'_, Result<Option<SortieKey>, PortFailed>> {
        let root = self.roots.lock().unwrap().get(flight).cloned();
        Box::pin(async move { Ok(root) })
    }

    fn flights_of(&self, root: &SortieKey) -> BoxFuture<'_, Result<ReflightKeys, PortFailed>> {
        let judged = self
            .flights
            .lock()
            .unwrap()
            .get(root)
            .cloned()
            .unwrap_or_default();
        let total = judged.len();
        Box::pin(async move { Ok(ReflightKeys { judged, total }) })
    }
}

/// Every reshoot shape takes 4 minutes; every fleet request is rejected.
pub struct TestPlanner;

impl ReinspectionPlanner for TestPlanner {
    fn route_minutes(&self, _: &[(f64, f64)], _: &ReshootFlight) -> Option<f64> {
        Some(4.0)
    }

    fn plan_fleet(&self, _: &FleetRequest<'_>) -> FleetAnswer {
        FleetAnswer::Rejected(ReinspectionPlanReason::PlannerRejected)
    }
}

impl JudgmentPlanner for TestPlanner {
    fn version(&self) -> String {
        "planner-1".to_owned()
    }
}

/// The fleet the service's background guard reads: vehicle 3, disarmed until a test blocks.
/// Every guard check reads it once, so its asks count the checks.
pub struct GuardFleet {
    fleet: Fleet,
    asks: watch::Sender<usize>,
}

impl Default for GuardFleet {
    fn default() -> Self {
        let fleet = Fleet(watch::channel(Arc::new(Default::default())).0);
        fleet.put(&[(3, Armed::Disarmed)]);
        GuardFleet {
            fleet,
            asks: watch::channel(0).0,
        }
    }
}

impl GuardFleet {
    /// Vehicle 3 armed: `BackgroundDefer` blocks.
    pub fn block(&self) {
        self.fleet.put(&[(3, Armed::Armed)]);
    }

    pub fn clear(&self) {
        self.fleet.put(&[(3, Armed::Disarmed)]);
    }

    pub fn asks(&self) -> usize {
        *self.asks.borrow()
    }

    /// Resolves once the guard was asked more than `n` times in all.
    pub async fn asked_beyond(&self, n: usize) {
        self.asks
            .subscribe()
            .wait_for(|asks| *asks > n)
            .await
            .unwrap();
    }
}

impl VehicleStates for GuardFleet {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.fleet.snapshot(sysid)
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.asks.send_modify(|asks| *asks += 1);
        self.fleet.subscribe()
    }
}

/// The fakes a service runs on, kept across a restart.
#[derive(Clone, Default)]
pub struct Fakes {
    pub engine: Arc<HookEngine>,
    pub context: Arc<JudgedContext>,
    pub terrain: Arc<FakeTerrain>,
    pub reflights: Arc<FakeReflights>,
    pub guard: Arc<GuardFleet>,
}

struct Operator;

impl Authenticator for Operator {
    fn identify<'a>(&'a self, _: &'a HeaderMap) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        Box::pin(async move {
            Ok(Some(Actor::User {
                id: 8,
                username: "operator".to_owned(),
                role: Role::Operator,
            }))
        })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

/// A running judgment service over `gcs`, its routes, and the ready messages since it started.
pub struct Judging {
    pub service: Judgments,
    pub fakes: Fakes,
    pub router: Router,
    pub ready: broadcast::Receiver<JudgmentReady>,
    pub cache: SortieCache,
}

/// A service over `gcs` and `fakes` that waits an hour for an answer, so every answer in a test
/// that does not set `answer_wait` is the computed one.
pub async fn start_judging(gcs: &Gcs, fakes: &Fakes) -> Judging {
    start_judging_with(gcs, fakes, |_| {}).await
}

pub async fn start_judging_with(
    gcs: &Gcs,
    fakes: &Fakes,
    edit: impl FnOnce(&mut JudgmentParts),
) -> Judging {
    let registered: ops_records::cache::Registered = Arc::new(Vec::new);
    let mut parts = JudgmentParts::new(JudgmentPorts {
        index: gcs.store.clone(),
        cache: gcs.cache.clone(),
        archive: gcs.archive.clone(),
        context: fakes.context.clone(),
        terrain: fakes.terrain.clone(),
        reflights: fakes.reflights.clone(),
        planner: Arc::new(TestPlanner),
        guard: ArmedGuard::new(fakes.guard.clone(), Arc::new(SystemClock)),
        registered,
    });
    parts.engine = fakes.engine.clone();
    parts.answer_wait = Duration::from_secs(3600);
    parts.defer_recheck = Duration::from_millis(20);
    edit(&mut parts);
    let service = Judgments::start(parts).await.unwrap();
    let ready = service.ready();
    let (router, _) = Api::new(ApiContext::new(gcs.store.clone(), Arc::new(Operator)))
        .nest(PREFIX, ops_records::judgment_routes(service.clone()))
        .into_parts();
    Judging {
        service,
        fakes: fakes.clone(),
        router,
        ready,
        cache: gcs.cache.clone(),
    }
}

impl Judging {
    pub async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        self.call_detached(method, path, body).await.unwrap()
    }

    pub fn call_detached(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> JoinHandle<(StatusCode, Value)> {
        let mut request = Request::builder()
            .method(method)
            .uri(format!("{PREFIX}{path}"))
            .header("host", "localhost");
        let body = match body {
            Some(body) => {
                request = request.header("content-type", "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let (router, request) = (self.router.clone(), request.body(body).unwrap());
        tokio::spawn(async move {
            let response = router.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 64 << 20)
                .await
                .unwrap();
            let value = serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)));
            (status, value)
        })
    }

    pub async fn get(&self, key: &SortieKey) -> (StatusCode, Value) {
        self.call("GET", &judgment_path(key), None).await
    }

    pub fn get_detached(&self, key: &SortieKey) -> JoinHandle<(StatusCode, Value)> {
        self.call_detached("GET", &judgment_path(key), None)
    }

    /// A GET that must answer 200 `judged`.
    pub async fn judged(&self, key: &SortieKey) -> Value {
        let (status, answer) = self.get(key).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["state"], "judged", "{answer}");
        answer
    }

    /// `POST /sorties/judgments` naming `keys` in this order.
    pub async fn group(&self, keys: &[&SortieKey]) -> (StatusCode, Value) {
        let sorties: Vec<Value> = keys.iter().map(|key| key_json(key)).collect();
        self.call(
            "POST",
            "/sorties/judgments",
            Some(json!({ "sorties": sorties })),
        )
        .await
    }

    /// The next ready message naming exactly `sorties`, skipping others.
    pub async fn ready_for(&mut self, sorties: &[&SortieKey]) -> JudgmentReady {
        let wanted: Vec<Value> = sorties.iter().map(|key| key_json(key)).collect();
        loop {
            let ready = self.ready.recv().await.unwrap();
            if serde_json::to_value(&ready.sorties).unwrap() == json!(wanted) {
                return ready;
            }
        }
    }

    /// The next single-sortie ready message of each of `keys`, in any order.
    pub async fn ready_each(&mut self, keys: &[&SortieKey]) -> HashMap<SortieKey, JudgmentReady> {
        let mut found = HashMap::new();
        while found.len() < keys.len() {
            let ready = self.ready.recv().await.unwrap();
            for key in keys {
                if serde_json::to_value(&ready.sorties).unwrap() == json!([key_json(key)]) {
                    found.entry((*key).clone()).or_insert_with(|| ready.clone());
                }
            }
        }
        found
    }

    /// Every ready message up to and including the next one naming exactly `sorties`.
    pub async fn ready_until(&mut self, sorties: &[&SortieKey]) -> Vec<JudgmentReady> {
        let wanted: Vec<Value> = sorties.iter().map(|key| key_json(key)).collect();
        let mut seen = Vec::new();
        loop {
            let ready = self.ready.recv().await.unwrap();
            let last = serde_json::to_value(&ready.sorties).unwrap() == json!(wanted);
            seen.push(ready);
            if last {
                return seen;
            }
        }
    }

    pub async fn stop(self) -> Fakes {
        self.service.stop().await;
        self.fakes
    }
}

pub fn judgment_path(key: &SortieKey) -> String {
    format!(
        "/sorties/{}/{}/judgment",
        key.device.as_str(),
        key.sortie.as_str()
    )
}

/// The input keys of every stored judgment, sorted.
pub async fn stored_keys(cache: &SortieCache) -> Vec<String> {
    cache
        .store()
        .read(|conn| {
            let mut statement =
                conn.prepare("SELECT input_key FROM judgments ORDER BY input_key")?;
            let keys = statement
                .query_map([], |row| row.get(0))?
                .collect::<Result<Vec<String>, _>>()?;
            Ok::<_, simi_store::StoreError>(keys)
        })
        .await
        .unwrap()
}

/// The input keys of the stored judgments `key` is a member of, sorted.
pub async fn keys_naming(cache: &SortieCache, key: &SortieKey) -> Vec<String> {
    let (device, sortie) = (
        key.device.as_str().to_owned(),
        key.sortie.as_str().to_owned(),
    );
    cache
        .store()
        .read(move |conn| {
            let mut statement = conn.prepare(
                "SELECT input_key FROM judgment_members WHERE device_id = ?1 AND sortie_id = ?2
                 ORDER BY input_key",
            )?;
            let keys = statement
                .query_map(params![device, sortie], |row| row.get(0))?
                .collect::<Result<Vec<String>, _>>()?;
            Ok::<_, simi_store::StoreError>(keys)
        })
        .await
        .unwrap()
}

/// The `(device_id, sortie_id)` members stored for `input_key`, sorted.
pub async fn members_of(cache: &SortieCache, input_key: &str) -> Vec<(String, String)> {
    let input_key = input_key.to_owned();
    cache
        .store()
        .read(move |conn| {
            let mut statement = conn.prepare(
                "SELECT device_id, sortie_id FROM judgment_members WHERE input_key = ?1
                 ORDER BY device_id, sortie_id",
            )?;
            let members = statement
                .query_map([input_key], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<Vec<(String, String)>, _>>()?;
            Ok::<_, simi_store::StoreError>(members)
        })
        .await
        .unwrap()
}

/// Exports `keys` with photos from `from` and imports them into `into`, accepting `from`'s key.
pub async fn import_into(from: &Gcs, into: &Gcs, keys: &[&SortieKey]) {
    let sorties: Vec<Value> = keys.iter().map(|key| key_json(key)).collect();
    let export = Request::builder()
        .method("POST")
        .uri(format!("{PREFIX}/sorties/export"))
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"keys": sorties, "media": {"photos": true, "video": false}}).to_string(),
        ))
        .unwrap();
    let response = from.router.clone().oneshot(export).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let archive = axum::body::to_bytes(response.into_body(), 1 << 30)
        .await
        .unwrap();
    let import = Request::builder()
        .method("POST")
        .uri(format!(
            "{PREFIX}/sorties/import?accept_signer={}",
            from.signer.fingerprint()
        ))
        .header("host", "localhost")
        .header("content-type", "application/octet-stream")
        .header("content-length", archive.len().to_string())
        .body(Body::from(archive))
        .unwrap();
    let response = into.router.clone().oneshot(import).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let answer: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert_eq!(status, StatusCode::OK, "{answer}");
    for key in keys {
        assert!(into.held(key).await.is_some(), "{answer}");
    }
}

/// The `captures.jsonl` text the import kept for `key`, if any.
pub async fn stored_captures(gcs: &Gcs, key: &SortieKey) -> Option<String> {
    let (device, sortie) = (
        key.device.as_str().to_owned(),
        key.sortie.as_str().to_owned(),
    );
    gcs.store
        .read(move |conn| {
            Ok::<_, simi_store::StoreError>(conn.query_row(
                "SELECT captures FROM sortie_context WHERE device_id = ?1 AND sortie_id = ?2",
                params![device, sortie],
                |row| row.get::<_, Option<String>>(0),
            )?)
        })
        .await
        .unwrap()
}

/// Replaces the kept `captures.jsonl` text of `key`.
pub async fn set_stored_captures(gcs: &Gcs, key: &SortieKey, captures: &str) {
    let (device, sortie, captures) = (
        key.device.as_str().to_owned(),
        key.sortie.as_str().to_owned(),
        captures.to_owned(),
    );
    gcs.store
        .write(Durability::Normal, move |tx| {
            let changed = tx.execute(
                "UPDATE sortie_context SET captures = ?3 WHERE device_id = ?1 AND sortie_id = ?2",
                params![device, sortie, captures],
            )?;
            assert_eq!(changed, 1, "the sortie was imported");
            Ok::<_, simi_store::StoreError>(())
        })
        .await
        .unwrap();
}

/// Every record of a kept `captures.jsonl`, edited by `edit`, written back as JSONL.
pub async fn edit_stored_records(gcs: &Gcs, key: &SortieKey, edit: impl Fn(usize, &mut Value)) {
    let text = stored_captures(gcs, key)
        .await
        .expect("the import kept the capture records");
    let mut lines = Vec::new();
    for (at, line) in text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .enumerate()
    {
        let mut record: Value = serde_json::from_str(line).unwrap();
        edit(at, &mut record);
        lines.push(record.to_string());
    }
    let mut edited = lines.join("\n");
    edited.push('\n');
    set_stored_captures(gcs, key, &edited).await;
}

/// 64 lowercase hex digits.
pub fn is_input_key(value: &Value) -> bool {
    value.as_str().is_some_and(|key| {
        key.len() == 64 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}
