//! Each vehicle's AI as the GCS sees it (DEP-16 to DEP-19): the fleet list, one vehicle, the log
//! tail, and the operator's switch, over a fake registry and agents.

mod ai_support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ai_support::{Fleet, Seen, sysid};
use fleet_deploy::BoxFuture;
use fleet_deploy::ai_status::AiStatus;
use fleet_deploy::ai_vehicles::{
    AgentCallError, AiObserved, AiSwitch, AiVehicle, AiVehicleError, AiVehicleParts, AiVehiclePort,
    AiVehicles, Asked, DeliveryState, Refreshed,
};
use fleet_deploy::kinds::ai_model::FactsUnavailable;
use ops_api::Sysid;
use serde_json::{Value, json};
use simi_http::{Actor, EventKind, Role, record_audit};
use simi_store::Store;
use simi_wire::ai::{AiControlRequest, AiControlResponse, AiLogsQuery, AiLogsResponse};

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn seen(report: Value, age_s: u64) -> AiObserved {
    AiObserved::Seen {
        report: serde_json::from_value(report).unwrap(),
        at_ms: 0,
        age: Duration::from_secs(age_s),
    }
}

fn report(words: &[&str], runtime: &Value) -> Value {
    json!({
        "capabilities": words,
        "ai": {
            "schema_version": 1,
            "workloads": {
                "camera.detection": {
                    "slots": {"active": {"release_digest": A, "model_id": "people", "version": "1.2"}},
                    "runtime": runtime,
                }
            }
        }
    })
}

fn running() -> Value {
    json!({"state": "running", "fps": 20.0, "latency_ms_p95": 30.0, "enabled": true})
}

fn vehicle(id: u8, observed: AiObserved) -> AiVehicle {
    AiVehicle {
        sysid: sysid(id),
        name: Some(format!("v{id}")),
        observed,
    }
}

/// The registry and agents. When `store` is set, the agent reads the recorded switch and its audit
/// rows as it is asked, into `at_ask`.
struct FakePort {
    vehicles: Mutex<Vec<AiVehicle>>,
    asked: Mutex<Option<Asked>>,
    switch_answer: Mutex<Result<AiControlResponse, AgentCallError>>,
    switches: Mutex<Vec<(u8, String, Value)>>,
    store: Mutex<Option<Store>>,
    at_ask: Arc<Mutex<Option<(String, i64)>>>,
    logs: Mutex<Vec<(u8, String, u16)>>,
}

impl FakePort {
    fn new(vehicles: Vec<AiVehicle>) -> Arc<FakePort> {
        Arc::new(FakePort {
            vehicles: Mutex::new(vehicles),
            asked: Mutex::new(Some(Asked::Reached)),
            switch_answer: Mutex::new(Ok(AiControlResponse::default())),
            switches: Mutex::new(Vec::new()),
            store: Mutex::new(None),
            at_ask: Arc::new(Mutex::new(None)),
            logs: Mutex::new(Vec::new()),
        })
    }
}

impl AiVehiclePort for FakePort {
    fn vehicles(&self) -> BoxFuture<'_, Result<Vec<AiVehicle>, FactsUnavailable>> {
        let vehicles = self.vehicles.lock().unwrap().clone();
        Box::pin(async move { Ok(vehicles) })
    }

    fn refresh(&self, only: Option<Sysid>) -> BoxFuture<'_, Result<Refreshed, FactsUnavailable>> {
        let asked = *self.asked.lock().unwrap();
        let rows = self
            .vehicles
            .lock()
            .unwrap()
            .iter()
            .map(|vehicle| {
                let wanted = only.is_none_or(|only| only == vehicle.sysid);
                (vehicle.clone(), if wanted { asked } else { None })
            })
            .collect();
        Box::pin(async move { Ok(rows) })
    }

    fn set_enabled(
        &self,
        sysid: Sysid,
        workload: String,
        request: AiControlRequest,
    ) -> BoxFuture<'_, Result<AiControlResponse, AgentCallError>> {
        let store = self.store.lock().unwrap().clone();
        let at_ask = self.at_ask.clone();
        self.switches.lock().unwrap().push((
            sysid.get(),
            workload,
            serde_json::to_value(&request).unwrap(),
        ));
        let answer = self.switch_answer.lock().unwrap().clone();
        Box::pin(async move {
            if let Some(store) = store {
                let recorded = store
                    .read(|conn| {
                        conn.query_row(
                            "SELECT (SELECT delivery_state FROM ai_controls WHERE sysid = 1),
                                    (SELECT count(*) FROM audit_events WHERE kind = 'fleet.ai.disable')",
                            [],
                            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                        )
                        .map_err(simi_store::StoreError::from)
                    })
                    .await
                    .unwrap();
                *at_ask.lock().unwrap() = Some(recorded);
            }
            answer
        })
    }

    fn logs(
        &self,
        sysid: Sysid,
        query: AiLogsQuery,
    ) -> BoxFuture<'_, Result<AiLogsResponse, AgentCallError>> {
        self.logs
            .lock()
            .unwrap()
            .push((sysid.get(), query.workload().to_owned(), query.lines()));
        Box::pin(async move {
            Ok(AiLogsResponse {
                workload: Some("camera.detection".to_owned()),
                lines: vec!["loaded".to_owned(), "running".to_owned()],
                truncated: true,
            })
        })
    }
}

struct World {
    _dir: tempfile::TempDir,
    store: Store,
    port: Arc<FakePort>,
    vehicles: AiVehicles,
}

async fn world(vehicles: Vec<AiVehicle>) -> World {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, fleet_deploy::MIGRATIONS])
        .await
        .unwrap();
    let fleet = Fleet::new();
    for vehicle in &vehicles {
        fleet.set(vehicle.sysid.get(), Seen::Disarmed);
    }
    let port = FakePort::new(vehicles);
    let ai = AiVehicles::new(AiVehicleParts {
        store: store.clone(),
        guard: fleet.guard(),
        port: port.clone(),
    });
    World {
        _dir: dir,
        store,
        port,
        vehicles: ai,
    }
}

fn switch(id: u8, enabled: bool, reason: Option<&str>) -> AiSwitch {
    AiSwitch {
        sysid: sysid(id),
        workload: "camera.detection".to_owned(),
        enabled,
        reason: reason.map(str::to_owned),
        actor_id: "user-7".to_owned(),
        actor_name: "kim".to_owned(),
    }
}

impl World {
    async fn set_enabled(
        &self,
        switch: AiSwitch,
    ) -> Result<fleet_deploy::ai_vehicles::AiControlView, AiVehicleError> {
        let kind = if switch.enabled {
            EventKind::setting("fleet.ai.enable")
        } else {
            EventKind::setting("fleet.ai.disable")
        };
        let actor = Actor::User {
            id: 7,
            username: "kim".to_owned(),
            role: Role::Operator,
        };
        self.vehicles
            .set_enabled(switch, move |tx, params| {
                record_audit(tx, &actor, kind, "/vehicles/1/ai", params)
            })
            .await
    }

    async fn rows(&self, sql: &'static str) -> Vec<Vec<Value>> {
        self.store
            .read(move |conn| {
                let mut statement = conn.prepare(sql)?;
                let width = statement.column_count();
                let rows = statement
                    .query_map([], |row| {
                        (0..width)
                            .map(|at| {
                                Ok(match row.get_ref(at)? {
                                    simi_store::rusqlite::types::ValueRef::Null => Value::Null,
                                    simi_store::rusqlite::types::ValueRef::Integer(n) => json!(n),
                                    simi_store::rusqlite::types::ValueRef::Text(t) => {
                                        json!(String::from_utf8_lossy(t))
                                    }
                                    other => json!(format!("{other:?}")),
                                })
                            })
                            .collect::<simi_store::rusqlite::Result<Vec<Value>>>()
                    })?
                    .collect::<simi_store::rusqlite::Result<Vec<_>>>()?;
                Ok::<_, simi_store::StoreError>(rows)
            })
            .await
            .unwrap()
    }

    async fn insert_job(
        &self,
        id: &str,
        kind: &str,
        state: &str,
        word: Option<&str>,
        payload: Value,
        created_at: i64,
    ) {
        let (id, kind, state, word) = (
            id.to_owned(),
            kind.to_owned(),
            state.to_owned(),
            word.map(str::to_owned),
        );
        let finished = !matches!(state.as_str(), "queued" | "dispatching" | "running");
        self.store
            .write(simi_store::Durability::Normal, move |tx| {
                tx.execute(
                    "INSERT INTO rollouts (id, kind, strategy, max_concurrent, max_failures, created_by, created_at)
                     VALUES (?1, ?2, '{\"strategy\":\"all_at_once\"}', 1, 0, 'test', ?3)",
                    (format!("r-{id}"), &kind, created_at),
                )?;
                tx.execute(
                    "INSERT INTO jobs (id, rollout_id, kind, sysid, wave, position, target, payload, artifacts,
                                       state, word, created_at, updated_at, finished_at)
                     VALUES (?1, ?2, ?3, 1, 0, 0, '{\"via\":\"real\"}', ?4, '[]', ?5, ?6, ?7, ?7, ?8)",
                    (
                        &id,
                        format!("r-{id}"),
                        &kind,
                        payload.to_string(),
                        &state,
                        &word,
                        created_at,
                        finished.then_some(created_at + 1),
                    ),
                )?;
                Ok::<_, simi_store::StoreError>(())
            })
            .await
            .unwrap();
    }
}

fn model_payload(release: &str) -> Value {
    json!({
        "model_sha256": "m", "workload": "camera.detection", "release_digest": release,
        "release_sha256": "r", "release_size": 1, "blob_sha256": "b", "blob_size": 1,
        "approval_state": "approved", "max_kbps": 0
    })
}

#[tokio::test]
async fn a_switch_is_recorded_with_its_audit_row_before_the_vehicle_is_asked() {
    let w = world(vec![vehicle(
        1,
        seen(report(&["ai_control"], &running()), 1),
    )])
    .await;
    *w.port.store.lock().unwrap() = Some(w.store.clone());
    *w.port.switch_answer.lock().unwrap() = Ok(AiControlResponse {
        forced_by_env: true,
        ..AiControlResponse::default()
    });

    let view = w
        .set_enabled(switch(1, false, Some("  점검  ")))
        .await
        .unwrap();

    assert_eq!(
        *w.port.at_ask.lock().unwrap(),
        Some(("pending".to_owned(), 1)),
        "the switch and its audit row are written before the vehicle is asked"
    );
    assert!(!view.enabled);
    assert_eq!(view.delivery_state, Some(DeliveryState::Applied));
    assert!(
        view.forced_by_env,
        "the vehicle's forced state is not hidden"
    );
    assert_eq!(view.reason.as_deref(), Some("점검"));
    let sent = w.port.switches.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, 1);
    assert_eq!(sent[0].2["enabled"], json!(false));
    assert_eq!(sent[0].2["reason"], json!("점검"));
    assert_eq!(sent[0].2["actor"], json!({"id": "user-7", "name": "kim"}));
    let audit = w
        .rows("SELECT kind, params_json FROM audit_events WHERE kind LIKE 'fleet.ai.%'")
        .await;
    let params: Value = serde_json::from_str(audit[0][1].as_str().unwrap()).unwrap();
    assert_eq!(
        params["sysid"],
        json!(1),
        "every audit row about a vehicle names its sysid"
    );
    assert_eq!(params["enabled"], json!(false));
}

#[tokio::test]
async fn a_switch_the_vehicle_never_gets_stays_recorded_as_failed() {
    let w = world(vec![vehicle(
        1,
        seen(report(&["ai_control"], &running()), 1),
    )])
    .await;
    *w.port.switch_answer.lock().unwrap() = Err(AgentCallError::Unreachable);

    let view = w.set_enabled(switch(1, false, None)).await.unwrap();

    assert_eq!(view.delivery_state, Some(DeliveryState::Failed));
    assert_eq!(view.agent_error.as_deref(), Some("agent_unreachable"));
    let rows = w
        .rows("SELECT enabled, delivery_state, actor FROM ai_controls")
        .await;
    assert_eq!(rows, vec![vec![json!(0), json!("failed"), json!("kim")]]);
    let fleet = w.vehicles.fleet("camera.detection").await.unwrap();
    assert_eq!(
        fleet.vehicles[0].status,
        AiStatus::AiOff,
        "the GCS's record turns the status off"
    );
    let one = w
        .vehicles
        .vehicle(sysid(1), "camera.detection", false)
        .await
        .unwrap();
    assert_eq!(one.control.delivery_state, Some(DeliveryState::Failed));
}

#[tokio::test]
async fn each_switch_replaces_the_record_with_its_own_outcome() {
    let w = world(vec![vehicle(
        1,
        seen(report(&["ai_control"], &running()), 1),
    )])
    .await;
    let first = w
        .set_enabled(switch(1, false, Some("first")))
        .await
        .unwrap();
    assert_eq!(first.delivery_state, Some(DeliveryState::Applied));
    *w.port.switch_answer.lock().unwrap() = Err(AgentCallError::TimedOut);
    let second = w
        .set_enabled(switch(1, true, Some("second")))
        .await
        .unwrap();
    assert_eq!(second.delivery_state, Some(DeliveryState::Failed));
    let rows = w
        .rows("SELECT enabled, reason, delivery_state, agent_error FROM ai_controls")
        .await;
    assert_eq!(
        rows,
        vec![vec![
            json!(1),
            json!("second"),
            json!("failed"),
            json!("agent_timeout")
        ]]
    );
}

#[tokio::test]
async fn switches_the_vehicle_cannot_take_are_refused_and_leave_nothing() {
    let w = world(vec![
        vehicle(1, AiObserved::NoCompanion),
        vehicle(2, seen(report(&["ai_deploy"], &running()), 1)),
        vehicle(3, AiObserved::Never),
        vehicle(4, seen(report(&["ai_control"], &running()), 1)),
    ])
    .await;
    *w.port.asked.lock().unwrap() = Some(Asked::Unreachable);

    assert_eq!(
        w.set_enabled(switch(1, false, None)).await,
        Err(AiVehicleError::NotPaired)
    );
    assert_eq!(
        w.set_enabled(switch(2, false, None)).await,
        Err(AiVehicleError::AgentTooOld)
    );
    assert_eq!(
        w.set_enabled(switch(3, false, None)).await,
        Err(AiVehicleError::AgentUnreachable)
    );
    assert_eq!(
        w.set_enabled(switch(9, false, None)).await,
        Err(AiVehicleError::UnknownVehicle)
    );
    assert_eq!(
        w.set_enabled(switch(4, false, Some("two\nlines"))).await,
        Err(AiVehicleError::InvalidReason)
    );
    assert_eq!(
        w.set_enabled(switch(4, false, Some(&"x".repeat(201))))
            .await,
        Err(AiVehicleError::InvalidReason)
    );
    assert!(w.port.switches.lock().unwrap().is_empty());
    assert!(w.rows("SELECT * FROM ai_controls").await.is_empty());
    assert!(
        w.rows("SELECT * FROM audit_events WHERE kind LIKE 'fleet.ai.%'")
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn the_fleet_list_judges_every_vehicle_most_urgent_first() {
    let failed = json!({"state": "failed", "last_error": "cuda oom"});
    let w = world(vec![
        vehicle(1, seen(report(&[], &running()), 1)),
        vehicle(2, seen(report(&[], &running()), 31)),
        vehicle(3, AiObserved::Never),
        vehicle(4, AiObserved::NoCompanion),
        vehicle(5, seen(report(&[], &failed), 2)),
    ])
    .await;

    let page = w.vehicles.fleet("camera.detection").await.unwrap();

    let order: Vec<(u8, AiStatus)> = page
        .vehicles
        .iter()
        .map(|row| (row.sysid, row.status))
        .collect();
    assert_eq!(
        order,
        vec![
            (2, AiStatus::NoResponse),
            (3, AiStatus::NoResponse),
            (4, AiStatus::NoResponse),
            (5, AiStatus::RuntimeError),
            (1, AiStatus::Normal),
        ]
    );
    assert_eq!(
        serde_json::to_value(page.counts).unwrap(),
        json!({"needs_attention": 1, "deploying": 0, "offline_or_off": 3, "normal": 1, "total": 5})
    );
    let stale = &page.vehicles[0];
    assert_eq!(
        serde_json::to_value(&stale.detail).unwrap()["cause"],
        json!("stale")
    );
    assert_eq!(
        page.vehicles[4]
            .running
            .as_ref()
            .unwrap()
            .model_id
            .as_deref(),
        Some("people")
    );
}

#[tokio::test]
async fn deploy_jobs_set_the_status_and_the_target() {
    let w = world(vec![vehicle(1, seen(report(&[], &running()), 1))]).await;
    w.insert_job(
        "j1",
        "ai_model",
        "running",
        Some("downloading"),
        model_payload(B),
        1_000,
    )
    .await;
    let one = w
        .vehicles
        .vehicle(sysid(1), "camera.detection", false)
        .await
        .unwrap();
    assert_eq!(one.status, AiStatus::Installing);
    assert_eq!(one.recent_jobs.len(), 1);

    let w = world(vec![vehicle(1, seen(report(&[], &running()), 1))]).await;
    w.insert_job(
        "j1",
        "ai_model",
        "failed",
        Some("reverted"),
        model_payload(B),
        1_000,
    )
    .await;
    let one = w
        .vehicles
        .vehicle(sysid(1), "camera.detection", false)
        .await
        .unwrap();
    assert_eq!(
        one.status,
        AiStatus::Normal,
        "a reverted deploy leaves the vehicle on the model it had"
    );
    assert_eq!(one.target_release, None);
    assert!(one.matches_target);

    let w = world(vec![vehicle(1, seen(report(&[], &running()), 1))]).await;
    w.insert_job("j1", "ai_model", "failed", None, model_payload(B), 1_000)
        .await;
    w.insert_job(
        "j2",
        "ai_rollback",
        "succeeded",
        None,
        json!({"workload": "camera.detection", "from_release": B, "to_release": A}),
        2_000,
    )
    .await;
    let one = w
        .vehicles
        .vehicle(sysid(1), "camera.detection", false)
        .await
        .unwrap();
    assert_eq!(
        one.status,
        AiStatus::Normal,
        "a rollback to the running model settles it"
    );

    let w = world(vec![vehicle(1, seen(report(&[], &running()), 1))]).await;
    w.insert_job("j1", "ai_model", "canceled", None, model_payload(B), 1_000)
        .await;
    let one = w
        .vehicles
        .vehicle(sysid(1), "camera.detection", false)
        .await
        .unwrap();
    assert_eq!(
        one.status,
        AiStatus::Normal,
        "a canceled deploy is no target"
    );
}

#[tokio::test]
async fn asking_again_reports_how_the_ask_went() {
    let w = world(vec![vehicle(1, seen(report(&[], &running()), 1))]).await;
    *w.port.asked.lock().unwrap() = Some(Asked::TimedOut);
    let one = w
        .vehicles
        .vehicle(sysid(1), "camera.detection", true)
        .await
        .unwrap();
    assert_eq!(one.refreshed, Some(Asked::TimedOut));
    let one = w
        .vehicles
        .vehicle(sysid(1), "camera.detection", false)
        .await
        .unwrap();
    assert_eq!(one.refreshed, None);
    assert_eq!(
        w.vehicles
            .vehicle(sysid(2), "camera.detection", false)
            .await,
        Err(AiVehicleError::UnknownVehicle)
    );
}

#[tokio::test]
async fn logs_come_from_an_agent_that_offers_them() {
    let w = world(vec![
        vehicle(1, seen(report(&["ai_logs"], &running()), 1)),
        vehicle(2, seen(report(&[], &running()), 1)),
        vehicle(3, AiObserved::NoCompanion),
    ])
    .await;
    let logs = w
        .vehicles
        .logs(sysid(1), "camera.detection".to_owned(), 50)
        .await
        .unwrap();
    assert_eq!(logs.lines, vec!["loaded", "running"]);
    assert!(logs.truncated);
    assert_eq!(
        *w.port.logs.lock().unwrap(),
        vec![(1, "camera.detection".to_owned(), 50)]
    );
    assert_eq!(
        w.vehicles
            .logs(sysid(2), "camera.detection".to_owned(), 50)
            .await,
        Err(AiVehicleError::AgentTooOld)
    );
    assert_eq!(
        w.vehicles
            .logs(sysid(3), "camera.detection".to_owned(), 50)
            .await,
        Err(AiVehicleError::NotPaired)
    );
    assert_eq!(
        w.vehicles
            .logs(sysid(1), "camera.detection".to_owned(), 501)
            .await,
        Err(AiVehicleError::InvalidLogsRequest)
    );
}

#[tokio::test]
async fn the_chip_follows_the_operator_switch() {
    let w = world(vec![vehicle(
        1,
        seen(report(&["ai_control"], &running()), 1),
    )])
    .await;
    let chip = w.vehicles.chip(sysid(1)).await.unwrap();
    assert!(chip.enabled);
    assert_eq!(chip.model_id.as_deref(), Some("people"));
    w.set_enabled(switch(1, false, None)).await.unwrap();
    let chip = w.vehicles.chip(sysid(1)).await.unwrap();
    assert!(!chip.enabled);
    assert_eq!(chip.status, AiStatus::AiOff);
    assert_eq!(w.vehicles.chip(sysid(9)).await, None);
}

#[tokio::test]
async fn a_vehicle_without_a_model_has_ai_switched_on() {
    let empty =
        json!({"capabilities": ["ai_control"], "ai": {"schema_version": 1, "workloads": {}}});
    let w = world(vec![vehicle(1, seen(empty, 1))]).await;
    let chip = w.vehicles.chip(sysid(1)).await.unwrap();
    assert_eq!(chip.status, AiStatus::AiOff);
    assert!(chip.enabled, "no model is not the switch turned off");
    assert_eq!(chip.model_id, None);
}

fn report_on(words: &[&str], slots: &Value, runtime: &Value) -> Value {
    json!({
        "capabilities": words,
        "ai": {
            "schema_version": 1,
            "workloads": {"camera.detection": {"slots": slots, "runtime": runtime}}
        }
    })
}

#[tokio::test]
async fn a_rollback_leaves_the_vehicle_on_the_model_it_went_back_to() {
    const STALE: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    // The rollback payload holds the slots cached when it started, which a deploy does not refresh.
    let cases = [
        (&["ai_deploy", "ai_control"][..], json!(null)),
        (&[][..], json!(null)),
        (&["ai_deploy", "ai_control"][..], json!(STALE)),
    ];
    for (words, cached_previous) in cases {
        let w = world(vec![vehicle(1, seen(report(words, &running()), 1))]).await;
        w.insert_job("j1", "ai_model", "succeeded", None, model_payload(B), 1_000)
            .await;
        w.insert_job(
            "j2",
            "ai_rollback",
            "succeeded",
            None,
            json!({"workload": "camera.detection", "from_release": STALE, "to_release": cached_previous}),
            2_000,
        )
        .await;

        let one = w
            .vehicles
            .vehicle(sysid(1), "camera.detection", false)
            .await
            .unwrap();
        let case = format!("words {words:?}, cached previous {cached_previous}");
        assert_eq!(one.status, AiStatus::Normal, "{case}");
        assert!(one.matches_target, "{case}");
        assert_eq!(one.target_release, None, "{case}");
        let page = w.vehicles.fleet("camera.detection").await.unwrap();
        assert_eq!(page.vehicles[0].status, AiStatus::Normal, "{case}");
        assert_eq!(page.counts.needs_attention, 0, "{case}");
    }
}

#[tokio::test]
async fn a_reverted_deploy_points_the_target_back_at_the_model_it_left() {
    const C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    let slots = json!({"active": {"release_digest": B}, "previous": {"release_digest": A}});
    let cases = [
        ("reverted", AiStatus::Normal, None, 0),
        ("revert_failed", AiStatus::DeployFailed, Some(C), 1),
        ("failed", AiStatus::DeployFailed, Some(C), 1),
    ];
    for (word, status, target, needs_attention) in cases {
        let w = world(vec![vehicle(
            1,
            seen(report_on(&["ai_deploy"], &slots, &running()), 1),
        )])
        .await;
        w.insert_job("j1", "ai_model", "succeeded", None, model_payload(B), 1_000)
            .await;
        w.insert_job(
            "j2",
            "ai_model",
            "failed",
            Some(word),
            model_payload(C),
            2_000,
        )
        .await;

        let one = w
            .vehicles
            .vehicle(sysid(1), "camera.detection", false)
            .await
            .unwrap();
        assert_eq!(one.status, status, "{word}");
        assert_eq!(one.target_release.as_deref(), target, "{word}");
        assert_eq!(one.matches_target, target.is_none(), "{word}");
        let page = w.vehicles.fleet("camera.detection").await.unwrap();
        assert_eq!(page.vehicles[0].status, status, "{word}");
        assert_eq!(page.counts.needs_attention, needs_attention, "{word}");
    }
}

#[tokio::test]
async fn a_failed_rollback_leaves_the_deploy_as_the_target() {
    let slots = json!({"active": {"release_digest": B}, "previous": {"release_digest": A}});
    let w = world(vec![vehicle(
        1,
        seen(report_on(&["ai_deploy"], &slots, &running()), 1),
    )])
    .await;
    w.insert_job("j1", "ai_model", "succeeded", None, model_payload(B), 1_000)
        .await;
    w.insert_job(
        "j2",
        "ai_rollback",
        "failed",
        None,
        json!({"workload": "camera.detection", "from_release": B, "to_release": A}),
        2_000,
    )
    .await;

    let one = w
        .vehicles
        .vehicle(sysid(1), "camera.detection", false)
        .await
        .unwrap();
    assert_eq!(one.status, AiStatus::Normal);
    assert!(one.matches_target);
    assert_eq!(one.target_release, None);
}

#[tokio::test]
async fn the_resource_carries_each_slot_and_the_engine_as_reported() {
    let slots = json!({
        "active": {
            "release_digest": A, "model_id": "people", "version": "1.2",
            "backend": "onnxruntime", "provider": "tensorrt", "precision": "fp16",
            "installed_at": "2026-12-01T10:00:00Z", "test": {"passed": true, "detail": "12 ms"}
        },
        "previous": {
            "release_digest": B, "installed_at": "2026-11-01T10:00:00Z",
            "test": {"passed": false, "detail": "no boxes"}
        }
    });
    let mut engine_running = running();
    engine_running["engine"] = json!({
        "backend": "onnxruntime", "provider": "tensorrt", "precision": "fp16",
        "version": "1.18", "cached": true
    });
    let mut on_board = report_on(&["ai_deploy"], &slots, &engine_running);
    on_board["compute"] = json!({"board": "orin-nx", "tensorrt": "8.6.2"});
    let w = world(vec![
        vehicle(1, seen(on_board, 1)),
        vehicle(2, seen(report_on(&["ai_deploy"], &slots, &running()), 1)),
    ])
    .await;

    let one = serde_json::to_value(
        w.vehicles
            .vehicle(sysid(1), "camera.detection", false)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        one["slots"]["active"],
        json!({
            "release_digest": A, "model_id": "people", "version": "1.2",
            "backend": "onnxruntime", "provider": "tensorrt", "precision": "fp16",
            "installed_at": "2026-12-01T10:00:00Z", "test": {"passed": true, "detail": "12 ms"}
        })
    );
    assert_eq!(
        one["slots"]["previous"]["installed_at"],
        json!("2026-11-01T10:00:00Z")
    );
    assert_eq!(
        one["slots"]["previous"]["test"],
        json!({"passed": false, "detail": "no boxes"})
    );
    assert_eq!(
        one["environment"]["engine"],
        json!({
            "backend": "onnxruntime", "provider": "tensorrt", "precision": "fp16",
            "version": "8.6.2", "cached": true
        }),
        "the board's TensorRT version names a TensorRT engine"
    );

    let two = serde_json::to_value(
        w.vehicles
            .vehicle(sysid(2), "camera.detection", false)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        two["environment"]["engine"],
        json!({
            "backend": "onnxruntime", "provider": "tensorrt", "precision": "fp16",
            "version": null, "cached": null
        }),
        "a runtime that reports no engine runs what the active model was built for"
    );
}
