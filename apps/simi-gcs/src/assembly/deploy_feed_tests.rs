//! The `deploy` stream frames (G5-27, DEP-25), from a real deploy engine whose vehicles are
//! in-process fakes. Steps are ordered by what the fake kind was asked, never by elapsed time.

use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::Message;
use fleet_deploy::{
    BoxFuture, Dispatch, DispatchError, Engine, EngineParts, Finish, Gate, Job, JobKindSpec,
    NewRollout, ObserveError, Progress, RolloutId, RolloutPolicy, Strategy, Target, Transfer,
    TransferConfig, TransferTarget,
};
use fleet_models::{Observed, PortUnavailable, Refreshed, VehicleAi, VehicleFacts, VehicleKind};
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use ops_api::{
    Armed, ArmedBasis, ArmedGuard, Availabilities, Availability, Clock, FleetSnapshot, Fresh,
    GuardSite, IdentityState, LinkId, LinkState, Priority, RouteSummary, Stamp, Sysid, SystemClock,
    VehicleOrigin, VehicleSnapshot, VehicleStates,
};
use serde_json::{Value, json};
use simi_store::Store;
use tokio::sync::{Notify, watch};

use super::{VehicleAiBook, deploy_messages, vehicle_ai_book};

const WORKLOAD: &str = "camera.detection";

fn sysid(id: u8) -> Sysid {
    Sysid::new(id).unwrap()
}

/// A clock that never moves, so a disarmed vehicle stays fresh however slow the machine is.
struct FrozenClock(Stamp);

impl Clock for FrozenClock {
    fn now(&self) -> Stamp {
        self.0
    }
}

/// Disarmed vehicles on a live link, as the armed guard sees them.
struct Disarmed(watch::Sender<FleetSnapshot>);

impl Disarmed {
    fn new(ids: &[u8], at: Stamp) -> Arc<Disarmed> {
        let route = RouteSummary {
            link: LinkId::new(1),
            autopilot_component: 1,
            priority: Priority(10),
            signed: false,
        };
        let fleet: BTreeMap<Sysid, Arc<VehicleSnapshot>> = ids
            .iter()
            .map(|&id| {
                let vehicle = VehicleSnapshot {
                    armed: Fresh::observed((Armed::Disarmed, ArmedBasis::Telemetry), at),
                    ..VehicleSnapshot::unobserved(
                        sysid(id),
                        VehicleOrigin::Real,
                        LinkState::Alive {
                            route,
                            last_heartbeat: at,
                        },
                        IdentityState::Ok,
                        Availabilities::from_fn(|_| Availability::Allowed),
                        at,
                    )
                };
                (sysid(id), Arc::new(vehicle))
            })
            .collect();
        Arc::new(Disarmed(watch::Sender::new(Arc::new(fleet))))
    }
}

impl VehicleStates for Disarmed {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.0.borrow().get(&sysid).cloned()
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.0.subscribe()
    }
}

/// A job kind whose vehicles answer what the test last set, and count the reads.
#[derive(Default)]
struct FakeKind {
    progress: Mutex<HashMap<u8, Progress>>,
    reads: Mutex<HashMap<u8, usize>>,
    read: Notify,
}

fn working(word: &str) -> Progress {
    Progress::Working {
        word: word.to_owned(),
        holds_slot: false,
    }
}

impl FakeKind {
    fn set(&self, id: u8, progress: Progress) {
        self.progress.lock().unwrap().insert(id, progress);
    }

    fn reads(&self, id: u8) -> usize {
        self.reads.lock().unwrap().get(&id).copied().unwrap_or(0)
    }

    /// Waits until `id` has been read `more` times past now.
    async fn more_reads(&self, id: u8, more: usize) {
        let target = self.reads(id) + more;
        loop {
            let read = self.read.notified();
            if self.reads(id) >= target {
                return;
            }
            read.await;
        }
    }
}

impl JobKindSpec for FakeKind {
    fn name(&self) -> &'static str {
        "fake"
    }

    fn gate(&self, _: &Job) -> Gate {
        Gate::Site(GuardSite::AiActivate)
    }

    fn dispatch<'a>(
        &'a self,
        send: Dispatch<'a>,
    ) -> BoxFuture<'a, Result<Progress, DispatchError>> {
        let id = send.job.sysid.get();
        let progress = self
            .progress
            .lock()
            .unwrap()
            .entry(id)
            .or_insert_with(|| working("downloading"))
            .clone();
        Box::pin(async move { Ok(progress) })
    }

    fn observe<'a>(&'a self, job: &'a Job) -> BoxFuture<'a, Result<Progress, ObserveError>> {
        let id = job.sysid.get();
        let progress = self.progress.lock().unwrap().get(&id).cloned();
        *self.reads.lock().unwrap().entry(id).or_default() += 1;
        self.read.notify_waiters();
        Box::pin(async move { progress.ok_or(ObserveError::NotFound) })
    }

    fn poll_interval(&self) -> Duration {
        Duration::from_millis(5)
    }
}

struct Gcs {
    _dir: tempfile::TempDir,
    engine: Engine,
    kind: Arc<FakeKind>,
}

impl Gcs {
    async fn new(ids: &[u8]) -> Gcs {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store.migrate(&[fleet_deploy::MIGRATIONS]).await.unwrap();
        let transfer = Transfer::new(
            store.clone(),
            Arc::new(SystemClock),
            TransferConfig {
                binds: Vec::new(),
                advertised: None,
            },
        );
        let now = Stamp::now();
        let guard = ArmedGuard::new(Disarmed::new(ids, now), Arc::new(FrozenClock(now)));
        let kind = Arc::new(FakeKind::default());
        let engine = Engine::open(EngineParts {
            store,
            guard,
            clock: Arc::new(SystemClock),
            transfer,
            kinds: vec![kind.clone()],
        })
        .await
        .unwrap();
        Gcs {
            _dir: dir,
            engine,
            kind,
        }
    }

    async fn start(&self, ids: &[u8]) -> RolloutId {
        self.engine
            .start(NewRollout {
                kind: "fake".to_owned(),
                policy: RolloutPolicy {
                    strategy: Strategy::AllAtOnce,
                    max_concurrent: NonZeroU32::new(16).unwrap(),
                    max_failures: 0,
                    scheduled_at: None,
                },
                targets: ids
                    .iter()
                    .map(|&id| Target {
                        sysid: sysid(id),
                        transfer: TransferTarget::Real,
                        payload: json!({ "workload": WORKLOAD }),
                        artifacts: Vec::new(),
                    })
                    .collect(),
                created_by: "user:admin".to_owned(),
            })
            .await
            .unwrap()
    }

    /// Waits until every job of `rollout` is running.
    async fn running(&self, rollout: &RolloutId) {
        loop {
            let view = self.engine.rollout(rollout).await.unwrap().unwrap();
            if view
                .jobs
                .iter()
                .all(|job| job.state == fleet_deploy::JobState::Running)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

/// `(message type, data)` of a `deploy` frame.
async fn next_deploy(stream: &mut BoxStream<'static, Message>) -> (String, Value) {
    let Some(message) = stream.next().await else {
        panic!("the deploy frames ended");
    };
    let Message::Text(text) = message else {
        panic!("expected a text frame, got {message:?}");
    };
    let frame: Value = serde_json::from_str(text.as_str()).unwrap();
    assert_eq!(frame["type"], "deploy", "{frame}");
    let kind = frame["data"]["type"].as_str().unwrap().to_owned();
    (kind, frame["data"]["data"].clone())
}

async fn next_of(stream: &mut BoxStream<'static, Message>, kind: &str) -> Value {
    loop {
        let (found, data) = next_deploy(stream).await;
        if found == kind {
            return data;
        }
    }
}

fn status_word(summary: &Value) -> String {
    match &summary["status"] {
        Value::String(word) => word.clone(),
        Value::Object(status) => status["status"].as_str().unwrap_or_default().to_owned(),
        other => panic!("no status in {summary}: {other}"),
    }
}

fn no_vehicles() -> watch::Receiver<VehicleAiBook> {
    let (sender, receiver) = watch::channel(VehicleAiBook::default());
    std::mem::forget(sender);
    receiver
}

#[tokio::test]
async fn deploy_frames_follow_changes() {
    let gcs = Gcs::new(&[1, 2]).await;
    let rollout = gcs.start(&[1, 2]).await;
    gcs.running(&rollout).await;
    let view = gcs.engine.rollout(&rollout).await.unwrap().unwrap();
    let (first, second) = (view.jobs[0].id.clone(), view.jobs[1].id.clone());
    let mut book = gcs.engine.subscribe();
    loop {
        let all_running = {
            let current = book.borrow_and_update();
            current.jobs.len() == 2
                && current
                    .jobs
                    .iter()
                    .all(|job| job.state == fleet_deploy::JobState::Running)
        };
        if all_running {
            break;
        }
        book.changed().await.unwrap();
    }

    let mut frames = deploy_messages(gcs.engine.subscribe(), no_vehicles());
    let mut rollouts = Vec::new();
    let mut jobs = Vec::new();
    for _ in 0..3 {
        let (kind, data) = next_deploy(&mut frames).await;
        match kind.as_str() {
            "rollout" => rollouts.push(data),
            "job" => jobs.push(data),
            other => panic!("unexpected {other} frame: {data}"),
        }
    }
    assert_eq!(
        rollouts.len(),
        1,
        "one frame per book rollout: {rollouts:?}"
    );
    assert_eq!(rollouts[0]["id"], rollout.as_str());
    assert_eq!(status_word(&rollouts[0]), "running");
    let mut ids: Vec<&str> = jobs
        .iter()
        .map(|job| job["job_id"].as_str().unwrap())
        .collect();
    ids.sort_unstable();
    let mut expected = vec![first.as_str(), second.as_str()];
    expected.sort_unstable();
    assert_eq!(ids, expected, "one frame per book job");

    // Every poll rewrites the jobs' updated_at; none of those writes is a frame.
    gcs.kind.more_reads(1, 3).await;
    gcs.kind.more_reads(2, 3).await;
    gcs.kind.set(1, working("verifying"));
    let (kind, data) = next_deploy(&mut frames).await;
    assert_eq!(kind, "job", "{data}");
    assert_eq!(data["job_id"], first.as_str());
    assert_eq!(data["word"], "verifying", "{data}");

    gcs.kind.more_reads(1, 3).await;
    gcs.kind.set(2, working("testing"));
    let (kind, data) = next_deploy(&mut frames).await;
    assert_eq!(kind, "job", "{data}");
    assert_eq!(data["job_id"], second.as_str());
    assert_eq!(data["word"], "testing", "one frame per change: {data}");

    for id in [1, 2] {
        gcs.kind.set(
            id,
            Progress::Done {
                finish: Finish::Succeeded,
                word: "committed".to_owned(),
                reason: None,
                detail: String::new(),
            },
        );
    }
    let mut succeeded = Vec::new();
    let finished = loop {
        let (kind, data) = next_deploy(&mut frames).await;
        match kind.as_str() {
            "job" if data["state"] == "succeeded" => {
                succeeded.push(data["job_id"].as_str().unwrap().to_owned());
            }
            "rollout" if status_word(&data) == "finished" => break data,
            _ => {}
        }
    };
    assert_eq!(finished["id"], rollout.as_str());
    assert_eq!(finished["counts"]["succeeded"], 2, "{finished}");
    while succeeded.len() < 2 {
        let data = next_of(&mut frames, "job").await;
        if data["state"] == "succeeded" {
            succeeded.push(data["job_id"].as_str().unwrap().to_owned());
        }
    }
    succeeded.sort_unstable();
    assert_eq!(succeeded, expected);
}

/// Capability reports as the model registry caches them. Every read is older than the last.
struct FakeFacts {
    vehicles: Mutex<Vec<VehicleAi>>,
    reads: Mutex<u64>,
}

fn seen(id: u8, active: &str, previous: Option<&str>) -> VehicleAi {
    let slot = |digest: &str| json!({ "release_digest": digest, "model_id": "detector", "version": digest });
    let mut workloads = serde_json::Map::new();
    workloads.insert(
        WORKLOAD.to_owned(),
        json!({ "slots": { "active": slot(active), "previous": previous.map(slot) } }),
    );
    let report = json!({
        "capabilities": ["ai_deploy"],
        "ai": { "schema_version": 1, "workloads": workloads },
    });
    VehicleAi {
        sysid: id,
        name: Some(format!("Survey-{id}")),
        origin: VehicleKind::Real,
        observed: Observed::Seen {
            report: serde_json::from_value(report).unwrap(),
            at_ms: 1_000,
            age: Duration::ZERO,
        },
    }
}

impl FakeFacts {
    fn set(&self, vehicles: Vec<VehicleAi>) {
        *self.vehicles.lock().unwrap() = vehicles;
    }
}

impl VehicleFacts for FakeFacts {
    fn known(&self) -> BoxFuture<'_, Result<Vec<VehicleAi>, PortUnavailable>> {
        let age = {
            let mut reads = self.reads.lock().unwrap();
            *reads += 1;
            Duration::from_secs(*reads)
        };
        let vehicles = self
            .vehicles
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .map(|mut vehicle| {
                if let Observed::Seen { age: seen_age, .. } = &mut vehicle.observed {
                    *seen_age = age;
                }
                vehicle
            })
            .collect();
        Box::pin(async move { Ok(vehicles) })
    }

    fn refresh(
        &self,
        _per_vehicle: Duration,
        _overall: Duration,
    ) -> BoxFuture<'_, Result<Refreshed, PortUnavailable>> {
        Box::pin(async { Err(PortUnavailable) })
    }
}

fn slot_digest(frame: &Value, which: &str) -> Value {
    frame["workloads"]
        .as_array()
        .unwrap_or_else(|| panic!("no workloads in {frame}"))
        .iter()
        .find(|workload| workload["workload"] == WORKLOAD)
        .map_or(Value::Null, |workload| {
            workload[which]["release_digest"].clone()
        })
}

async fn next_vehicle(stream: &mut BoxStream<'static, Message>, id: u8) -> Value {
    loop {
        let frame = next_of(stream, "vehicle_ai").await;
        if frame["sysid"] == id {
            return frame;
        }
    }
}

#[tokio::test]
async fn vehicle_ai_frame_follows_job_and_report() {
    let gcs = Gcs::new(&[1]).await;
    let facts = Arc::new(FakeFacts {
        vehicles: Mutex::new(vec![seen(1, "release-a", None)]),
        reads: Mutex::new(0),
    });
    let book = vehicle_ai_book(gcs.engine.subscribe(), facts.clone());
    let mut frames = deploy_messages(gcs.engine.subscribe(), book);

    let first = next_vehicle(&mut frames, 1).await;
    assert_eq!(first["observed"], "seen", "{first}");
    assert_eq!(first["job"], Value::Null, "{first}");
    assert_eq!(slot_digest(&first, "active"), "release-a");
    assert_eq!(slot_digest(&first, "previous"), Value::Null);

    // The job ref follows the engine.
    let rollout = gcs.start(&[1]).await;
    gcs.running(&rollout).await;
    let job_id = gcs.engine.rollout(&rollout).await.unwrap().unwrap().jobs[0]
        .id
        .clone();
    let running = loop {
        let frame = next_vehicle(&mut frames, 1).await;
        if frame["job"]["state"] == "running" {
            break frame;
        }
    };
    assert_eq!(running["job"]["job_id"], job_id.as_str(), "{running}");
    assert_eq!(running["job"]["rollout_id"], rollout.as_str());
    assert_eq!(running["job"]["kind"], "fake");
    assert_eq!(slot_digest(&running, "active"), "release-a");

    // Reads of an unchanged report, each one older, are no frame; a changed report is one.
    gcs.kind.more_reads(1, 3).await;
    let reads = *facts.reads.lock().unwrap();
    while *facts.reads.lock().unwrap() < reads + 2 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    facts.set(vec![seen(1, "release-b", Some("release-a"))]);
    let changed = next_vehicle(&mut frames, 1).await;
    assert_eq!(slot_digest(&changed, "active"), "release-b", "{changed}");
    assert_eq!(slot_digest(&changed, "previous"), "release-a", "{changed}");
    assert_eq!(changed["job"]["job_id"], job_id.as_str());

    gcs.kind.set(
        1,
        Progress::Done {
            finish: Finish::Succeeded,
            word: "committed".to_owned(),
            reason: None,
            detail: String::new(),
        },
    );
    let ended = loop {
        let frame = next_vehicle(&mut frames, 1).await;
        let state = frame["job"]["state"].as_str().unwrap_or_default();
        if frame["job"].is_null() || ["succeeded", "failed", "canceled"].contains(&state) {
            break frame;
        }
        assert_eq!(frame["job"]["job_id"], job_id.as_str(), "{frame}");
    };
    assert_eq!(
        ended["job"],
        Value::Null,
        "an ended job is no open job: {ended}"
    );
    assert_eq!(slot_digest(&ended, "active"), "release-b");
}
