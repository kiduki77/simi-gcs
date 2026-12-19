//! The rehearsal routes (G4-27) over `upload_support`'s fake vehicle, with a fake paired Studio,
//! a fake design link and no imported world.
//!
//! The fake Studio answers at the wire: the real `sim_api` rehearsal client parses what it says,
//! so a test can send Studio's error envelope, a result with a field nobody knows, or no answer at
//! all. Its `start` and `progress` can be held, so a test acts while one is in flight without
//! sleeping. A test waits for a rehearsal to move on the book the stream reads.
//!
//! Shared with `apps/simi-gcs` tests through `#[path]`, so it uses no crate `simi-gcs` lacks, and
//! reaches `safety_support` and `upload_support` as sibling modules.

#![allow(dead_code)]

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::Router;
use design_api::VehicleDesignRef;
use ops_api::Sysid;
use ops_api::link::BoxFuture;
use ops_mission::rehearsal::{
    DEADLINE, DesignUnavailable, PairedStudio, Pairing, PairingUnavailable, RehearsalApi,
    RehearsalDesigns, RehearsalWorlds, Rehearsals, StudioPairing, WorldPackage, WorldsUnavailable,
};
use serde_json::{Value, json};
use sim_api::client::{Method, RehearsalClient, Request, Response, Transport, TransportError};
use sim_api::rehearsal::{REHEARSALS_PATH, RehearsalPort};
use simi_http::{Api, ApiContext};
use simi_store::StoreError;
use tokio::sync::watch;

use super::safety_support::Vehicle;
use super::upload_support::{
    Ground, Operator, PREFIX, UploadRig, call_router, flat, ground, plan, step, takeoff, waypoint,
};

/// `/api/ops/v1/missions/{key}/rehearsals`.
pub fn rehearsals_path(key: &str) -> String {
    format!("{PREFIX}/missions/{key}/rehearsals")
}

// ---------------------------------------------------------------------------------------------
// Plans and bodies.

/// The plan's link-loss suggestion, which the rehearsal takes, is the upload request's choice, so
/// both judge the same safety values.
pub fn safety() -> Value {
    json!({ "rtl_alt_m": 40.0, "link_loss": { "action": "rtl", "gcs_timeout_s": 10 } })
}

/// `upload_support::hop` with [`safety`]: no lanes.
pub fn hop() -> Value {
    plan(
        &[
            takeoff(30.0),
            waypoint("w0", 37.505, 127.445, 50.0, "relative"),
            waypoint("w1", 37.505, 127.45, 50.0, "relative"),
        ],
        "rtl",
        &safety(),
    )
}

/// Two lanes, `a` and `b`, after a shared takeoff, with [`safety`].
pub fn laned() -> Value {
    json!({
        "version": 1, "name": "lanes", "fences": [], "safety": safety(),
        "head": [takeoff(30.0)],
        "lanes": [
            { "id": "a", "name": "A", "steps": [waypoint("a0", 37.505, 127.445, 50.0, "relative")] },
            { "id": "b", "name": "B", "steps": [waypoint("b0", 37.505, 127.45, 50.0, "relative")] },
        ],
        "tail": [step("end", json!({ "kind": "rtl" }))],
    })
}

/// A rehearsal of `revision` (and `lane`) for vehicle 1.
pub fn body(revision: u32, lane: Option<&str>) -> Value {
    let mut body = json!({ "revision": revision, "sysid": 1 });
    if let Some(lane) = lane {
        body["lane_id"] = json!(lane);
    }
    body
}

/// The upload of `key` at `revision` (and `lane`), as `upload_support::request` makes it.
pub fn upload_request(key: &str, revision: u32, lane: Option<&str>) -> Value {
    let mut body = super::upload_support::request(key, revision);
    if let Some(lane) = lane {
        body["lane_id"] = json!(lane);
    }
    body
}

// ---------------------------------------------------------------------------------------------
// Studio's results.

/// A run that landed with nothing breached and room everywhere.
pub fn completed() -> Value {
    json!({
        "outcome": { "kind": "completed" },
        "min_terrain_clearance_m": 24.5,
        "min_structure_clearance_m": null,
        "fence_breaches": [],
        "airspace_hits": [],
        "landing_battery_pct": 61.5,
        "duration_s": 312.0,
        "run_id": "run-1",
    })
}

/// A run the simulation ended early.
pub fn crashed() -> Value {
    json!({
        "outcome": { "kind": "failed", "event": { "code": "crash", "message": "hit the ground" } },
        "min_terrain_clearance_m": -2.0,
        "min_structure_clearance_m": null,
        "fence_breaches": [],
        "airspace_hits": [],
        "landing_battery_pct": null,
        "duration_s": 95.0,
        "run_id": "run-2",
    })
}

pub fn finished(result: &Value) -> Value {
    json!({ "state": "finished", "result": result })
}

/// Studio's error envelope.
pub fn envelope(status: u16, code: &str) -> Value {
    json!({ "code": code, "status": status, "params": {} })
}

// ---------------------------------------------------------------------------------------------
// The fake Studio.

/// What Studio does with one exchange.
#[derive(Debug, Clone)]
pub enum Answer {
    Status(u16, Value),
    /// No answer comes: the exchange fails as unreachable.
    Silent,
}

/// One exchange as it reached Studio.
#[derive(Debug, Clone)]
pub struct Call {
    pub method: Method,
    pub path: String,
    pub authorization: Option<String>,
    pub body: Value,
}

struct Script {
    queued: VecDeque<Answer>,
    otherwise: Answer,
}

impl Script {
    fn new(otherwise: Answer) -> Mutex<Script> {
        Mutex::new(Script {
            queued: VecDeque::new(),
            otherwise,
        })
    }

    fn next(&mut self) -> Answer {
        self.queued
            .pop_front()
            .unwrap_or_else(|| self.otherwise.clone())
    }
}

/// A gate an exchange passes before it answers, and how many reached it.
struct Gate {
    open: watch::Sender<bool>,
    reached: watch::Sender<usize>,
}

impl Gate {
    fn new() -> Gate {
        Gate {
            open: watch::Sender::new(true),
            reached: watch::Sender::new(0),
        }
    }

    async fn pass(&self) {
        self.reached.send_modify(|reached| *reached += 1);
        let mut open = self.open.subscribe();
        let _ = open.wait_for(|open| *open).await;
    }

    /// Gives up as [`RehearsalRig::until`] does.
    async fn reached(&self, count: usize) {
        let mut reached = self.reached.subscribe();
        let wait = reached.wait_for(|reached| *reached >= count);
        if tokio::time::timeout(DEADLINE * 2, wait).await.is_err() {
            panic!("Studio never got exchange {count}");
        }
    }
}

/// Starts answer 202; progress answers `running` until a test says otherwise.
pub struct FakeStudio {
    calls: Mutex<Vec<Call>>,
    starts: Mutex<Script>,
    progress: Mutex<Script>,
    start_gate: Gate,
    progress_gate: Gate,
}

impl FakeStudio {
    pub fn new() -> Arc<FakeStudio> {
        Arc::new(FakeStudio {
            calls: Mutex::new(Vec::new()),
            starts: Script::new(Answer::Status(202, json!({}))),
            progress: Script::new(Answer::Status(
                200,
                json!({ "state": "running", "elapsed_s": 1.0 }),
            )),
            start_gate: Gate::new(),
            progress_gate: Gate::new(),
        })
    }

    /// Every later progress answers this.
    pub fn progress_answers(&self, answer: Answer) {
        let mut script = self.progress.lock().unwrap();
        script.queued.clear();
        script.otherwise = answer;
    }

    /// Every later progress answers `finished` with `result`.
    pub fn finish_with(&self, result: &Value) {
        self.progress_answers(Answer::Status(200, finished(result)));
    }

    /// Every later start answers this.
    pub fn start_answers(&self, answer: Answer) {
        let mut script = self.starts.lock().unwrap();
        script.queued.clear();
        script.otherwise = answer;
    }

    pub fn hold_starts(&self) {
        self.start_gate.open.send_replace(false);
    }

    pub fn release_starts(&self) {
        self.start_gate.open.send_replace(true);
    }

    /// Waits until `count` starts reached Studio.
    pub async fn starts_reached(&self, count: usize) {
        self.start_gate.reached(count).await;
    }

    pub fn hold_progress(&self) {
        self.progress_gate.open.send_replace(false);
    }

    pub fn release_progress(&self) {
        self.progress_gate.open.send_replace(true);
    }

    /// Waits until `count` progress reads reached Studio.
    pub async fn progress_reached(&self, count: usize) {
        self.progress_gate.reached(count).await;
    }

    pub fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    /// The bodies of every `start`, in order.
    pub fn starts(&self) -> Vec<Value> {
        self.calls()
            .into_iter()
            .filter(|call| call.method == Method::Post)
            .map(|call| call.body)
            .collect()
    }

    pub fn progress_reads(&self) -> usize {
        self.calls()
            .iter()
            .filter(|call| call.method == Method::Get)
            .count()
    }

    async fn answer(&self, request: Request) -> Result<Response, TransportError> {
        let body = request
            .body
            .as_deref()
            .map_or(Value::Null, |body| serde_json::from_slice(body).unwrap());
        let call = Call {
            method: request.method,
            path: request.path.clone(),
            authorization: request.authorization.clone(),
            body,
        };
        self.calls.lock().unwrap().push(call);
        let answer = match request.method {
            Method::Post => {
                assert_eq!(request.path, REHEARSALS_PATH);
                self.start_gate.pass().await;
                self.starts.lock().unwrap().next()
            }
            Method::Get => {
                assert!(
                    request.path.starts_with(&format!("{REHEARSALS_PATH}/")),
                    "{}",
                    request.path
                );
                self.progress_gate.pass().await;
                self.progress.lock().unwrap().next()
            }
            Method::Delete => panic!("a rehearsal never deletes"),
        };
        match answer {
            Answer::Status(status, body) => Ok(Response {
                status,
                body: body.to_string().into_bytes(),
            }),
            Answer::Silent => Err(TransportError::Unreachable("no answer".to_owned())),
        }
    }
}

struct StudioWire(Arc<FakeStudio>);

impl Transport for StudioWire {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(self.0.answer(request))
    }
}

// ---------------------------------------------------------------------------------------------
// The pairing, the design link, the worlds.

pub fn studio_a() -> PairedStudio {
    PairedStudio {
        name: "studio-a".to_owned(),
        fingerprint: "a".repeat(64),
        addr: "127.0.0.1:47443".parse::<SocketAddr>().unwrap(),
    }
}

pub fn studio_b() -> PairedStudio {
    PairedStudio {
        name: "studio-b".to_owned(),
        fingerprint: "b".repeat(64),
        addr: "127.0.0.1:47443".parse::<SocketAddr>().unwrap(),
    }
}

/// Paired with [`studio_a`] until a test says otherwise. Every port reaches the one fake Studio.
pub struct FakePairing {
    pairing: Mutex<Result<Pairing, PairingUnavailable>>,
    studio: Arc<FakeStudio>,
    /// Every Studio a port was made for.
    pub ports: Mutex<Vec<PairedStudio>>,
}

impl FakePairing {
    pub fn set(&self, pairing: Pairing) {
        *self.pairing.lock().unwrap() = Ok(pairing);
    }
}

impl StudioPairing for FakePairing {
    fn paired(&self) -> BoxFuture<'_, Result<Pairing, PairingUnavailable>> {
        let pairing = self.pairing.lock().unwrap().clone();
        Box::pin(async move { pairing })
    }

    fn port(&self, studio: &PairedStudio) -> Box<dyn RehearsalPort> {
        self.ports.lock().unwrap().push(studio.clone());
        Box::new(RehearsalClient::new(StudioWire(Arc::clone(&self.studio))))
    }
}

pub fn design_ref() -> VehicleDesignRef {
    serde_json::from_value(json!({
        "id": "quad-x",
        "revision": 3,
        "content_hash": "c".repeat(64),
    }))
    .expect("a design reference")
}

/// Vehicle 1 is linked to [`design_ref`] until a test says otherwise.
pub struct FakeDesigns(Mutex<Result<Option<VehicleDesignRef>, DesignUnavailable>>);

impl FakeDesigns {
    pub fn set(&self, linked: Result<Option<VehicleDesignRef>, DesignUnavailable>) {
        *self.0.lock().unwrap() = linked;
    }
}

impl RehearsalDesigns for FakeDesigns {
    fn linked(
        &self,
        sysid: Sysid,
    ) -> BoxFuture<'_, Result<Option<VehicleDesignRef>, DesignUnavailable>> {
        assert_eq!(sysid.get(), 1);
        let linked = self.0.lock().unwrap().clone();
        Box::pin(async move { linked })
    }
}

struct NoWorlds;

impl RehearsalWorlds for NoWorlds {
    fn packages(&self) -> BoxFuture<'_, Result<Vec<WorldPackage>, WorldsUnavailable>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

// ---------------------------------------------------------------------------------------------
// The rig.

pub struct RehearsalRig {
    pub up: UploadRig,
    pub studio: Arc<FakeStudio>,
    pub pairing: Arc<FakePairing>,
    pub designs: Arc<FakeDesigns>,
    pub rehearsals: Rehearsals,
    router: Router,
}

impl RehearsalRig {
    /// ArduCopter 4.6.3 on flat ground, paired with [`studio_a`].
    pub async fn ardupilot() -> RehearsalRig {
        RehearsalRig::new(Vehicle::ardupilot(), ground(flat)).await
    }

    pub async fn new(vehicle: Vehicle, ground: Ground) -> RehearsalRig {
        RehearsalRig::over(UploadRig::new(vehicle, ground).await, None)
    }

    /// The rehearsal routes over `up`'s vehicle and store. `pairing` replaces the fake pairing,
    /// as the assembly's own does in the app's tests.
    pub fn over(up: UploadRig, pairing: Option<Arc<dyn StudioPairing>>) -> RehearsalRig {
        let studio = FakeStudio::new();
        let fake = Arc::new(FakePairing {
            pairing: Mutex::new(Ok(Pairing::Paired(studio_a()))),
            studio: Arc::clone(&studio),
            ports: Mutex::new(Vec::new()),
        });
        let designs = Arc::new(FakeDesigns(Mutex::new(Ok(Some(design_ref())))));
        let rehearsals = Rehearsals::new(RehearsalApi {
            upload: up.api.clone(),
            pairing: pairing.unwrap_or_else(|| Arc::clone(&fake) as Arc<dyn StudioPairing>),
            designs: Arc::clone(&designs) as Arc<dyn RehearsalDesigns>,
            worlds: Arc::new(NoWorlds),
        });
        let (router, _) = Api::new(ApiContext::new(up.rig.store.clone(), Arc::new(Operator)))
            .nest(PREFIX, rehearsals.routes())
            .into_parts();
        RehearsalRig {
            up,
            studio,
            pairing: fake,
            designs,
            rehearsals,
            router,
        }
    }

    /// `POST /missions/{key}/rehearsals`.
    pub async fn rehearse(&self, key: &str, body: &Value) -> (u16, Value) {
        call_router(&self.router, "POST", &rehearsals_path(key), Some(body)).await
    }

    /// Asks for a rehearsal that must be accepted, and returns its id.
    pub async fn accepted(&self, key: &str, body: &Value) -> String {
        let (status, view) = self.rehearse(key, body).await;
        assert_eq!(status, 202, "{view}");
        assert_eq!(view["status"]["state"], "running", "{view}");
        view["id"].as_str().expect("an id").to_owned()
    }

    /// `GET /missions/{key}/rehearsals` with `query` (`""` or `?...`), newest first.
    pub async fn list(&self, key: &str, query: &str) -> Vec<Value> {
        let path = format!("{}{query}", rehearsals_path(key));
        let (status, body) = call_router(&self.router, "GET", &path, None).await;
        assert_eq!(status, 200, "{body}");
        body.as_array().expect("a list of rehearsals").clone()
    }

    /// The view of `id` on the book the stream reads, once `done` holds for it. Gives up after
    /// twice the rehearsal's [`DEADLINE`], which a stopped clock reaches at once when nothing
    /// else can move.
    pub async fn until(&self, id: &str, done: impl Fn(&Value) -> bool) -> Value {
        let mut book = self.rehearsals.subscribe();
        let wait = book.wait_for(|book| {
            book.views().iter().any(|view| {
                let view = serde_json::to_value(view).unwrap();
                view["id"] == id && done(&view)
            })
        });
        let found = tokio::time::timeout(DEADLINE * 2, wait)
            .await
            .unwrap_or_else(|_| panic!("rehearsal {id} never reached the state on the book"))
            .expect("the book lives as long as the rig");
        found
            .views()
            .iter()
            .map(|view| serde_json::to_value(view).unwrap())
            .find(|view| view["id"] == id)
            .unwrap()
    }

    /// The view of `id` once it is no longer running.
    pub async fn settled(&self, id: &str) -> Value {
        self.until(id, |view| view["status"]["state"] != "running")
            .await
    }

    /// Saves `plan`, rehearses `revision` 1 (and `lane`) with Studio answering `result`, and
    /// returns the key and the settled view.
    pub async fn rehearsed(
        &self,
        plan: Value,
        lane: Option<&str>,
        result: &Value,
    ) -> (String, Value) {
        let key = self.up.save(plan).await;
        self.studio.finish_with(result);
        let id = self.accepted(&key, &body(1, lane)).await;
        let view = self.settled(&id).await;
        (key, view)
    }

    /// The `request_json` column of `id`.
    pub async fn request_json(&self, id: &str) -> Value {
        let id = id.to_owned();
        let text: String = self
            .up
            .rig
            .store
            .read(move |conn| {
                conn.query_row(
                    "SELECT request_json FROM rehearsals WHERE id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .map_err(StoreError::from)
            })
            .await
            .unwrap();
        serde_json::from_str(&text).unwrap()
    }
}
