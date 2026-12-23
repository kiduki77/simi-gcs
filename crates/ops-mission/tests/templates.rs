//! G4-30 mission templates (MIS-45) over HTTP: inserting moves positions by the anchor's local
//! offset and gives fresh ids, the inserted steps pass the plan check, and writes are guarded by
//! revision, refused with their problems, and audited.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use ops_mission::plan::PlanStep;
use ops_mission::templates::Templates;
use ops_mission::{Checks, MissionPlan, validate};
use serde_json::{Value, json};
use simi_geo::drone::{Geodetic, LocalNed};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::{Durability, Store, StoreError};
use tempfile::TempDir;
use tower::ServiceExt;

const PREFIX: &str = "/api/ops/v1";

/// `x-test-actor: <name>` is a logged-in operator of that name.
struct FakeAuth;

impl Authenticator for FakeAuth {
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let actor = headers
            .get("x-test-actor")
            .and_then(|value| value.to_str().ok())
            .map(|name| Actor::User {
                id: 1,
                username: name.to_owned(),
                role: Role::Operator,
            });
        Box::pin(async move { Ok(actor) })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

struct Server {
    router: Router,
    store: Store,
    _dir: TempDir,
}

async fn server() -> Server {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, ops_mission::MIGRATIONS])
        .await
        .unwrap();
    let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(FakeAuth)))
        .nest(
            PREFIX,
            ops_mission::templates::http::routes(Templates::new(store.clone())),
        )
        .into_parts();
    Server {
        router,
        store,
        _dir: dir,
    }
}

impl Server {
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(format!("{PREFIX}{path}"))
            .header(header::HOST, "localhost")
            .header("x-test-actor", "kim");
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        };
        let response = self.router.clone().oneshot(request.unwrap()).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn create(&self, name: &str, template: Value) -> Value {
        let (status, body) = self
            .call(
                "POST",
                "/mission-templates",
                Some(json!({ "name": name, "template": template })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["revision"], 1, "{body}");
        body
    }

    async fn patch(
        &self,
        key: &str,
        base: u32,
        name: &str,
        template: Value,
    ) -> (StatusCode, Value) {
        let body = json!({ "base_revision": base, "name": name, "template": template });
        self.call("PATCH", &format!("/mission-templates/{key}"), Some(body))
            .await
    }

    async fn instantiate(&self, key: &str, anchor: Value) -> (StatusCode, Value) {
        self.call(
            "POST",
            &format!("/mission-templates/{key}/instantiate"),
            Some(json!({ "anchor": anchor })),
        )
        .await
    }

    async fn list(&self) -> (StatusCode, Value) {
        self.call("GET", "/mission-templates", None).await
    }

    async fn sql(&self, statement: &'static str, values: [String; 2]) {
        self.store
            .write(Durability::Normal, move |tx| {
                let changed =
                    tx.execute(statement, simi_store::rusqlite::params_from_iter(values))?;
                assert_eq!(changed, 1, "{statement}");
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
    }

    async fn stored_rows(&self) -> i64 {
        self.store
            .read(|conn| {
                Ok::<_, StoreError>(conn.query_row(
                    "SELECT count(*) FROM mission_templates",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap()
    }

    async fn audit(&self) -> Vec<(String, Value)> {
        self.store
            .read(|conn| {
                let mut statement =
                    conn.prepare("SELECT kind, params_json FROM audit_events ORDER BY id")?;
                let rows = statement
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
            .into_iter()
            .map(|(kind, params)| (kind, serde_json::from_str(&params).unwrap()))
            .collect()
    }
}

fn point(lat_deg: f64, lon_deg: f64) -> Value {
    json!({ "lat_deg": lat_deg, "lon_deg": lon_deg })
}

fn ground(at: &Value) -> Geodetic {
    Geodetic::new(
        at["lat_deg"].as_f64().unwrap(),
        at["lon_deg"].as_f64().unwrap(),
        0.0,
    )
    .unwrap()
}

/// The point `north` and `east` metres from `anchor` in its local frame, at ellipsoid height 0.
fn offset(anchor: &Value, north: f64, east: f64) -> Value {
    let at = LocalNed::new(ground(anchor))
        .to_geodetic([north, east, 0.0])
        .unwrap();
    point(at.lat_deg(), at.lon_deg())
}

/// `at` in `anchor`'s local frame, both at ellipsoid height 0.
fn ned(anchor: &Value, at: &Value) -> [f64; 3] {
    LocalNed::new(ground(anchor)).to_ned(ground(at))
}

fn rel(m: f64) -> Value {
    json!({ "m": m, "frame": "relative" })
}

fn step(id: &str, item: Value) -> Value {
    let mut step = json!({ "id": id });
    step["item"] = item;
    step
}

fn waypoint(id: &str, at: Value, alt: Value) -> Value {
    let mut item = json!({ "kind": "waypoint", "hold_s": 0.0, "accept_radius_m": 0.0 });
    item["at"] = at;
    item["alt"] = alt;
    step(id, item)
}

fn delay(id: &str) -> Value {
    step(id, json!({ "kind": "delay", "delay_s": 2.0 }))
}

fn template(anchor: &Value, steps: Vec<Value>) -> Value {
    let mut template = json!({ "anchor": anchor });
    template["steps"] = Value::Array(steps);
    template
}

/// A plain template near `anchor`: one waypoint 100 m east.
fn simple(anchor: &Value) -> Value {
    template(
        anchor,
        vec![waypoint("w", offset(anchor, 0.0, 100.0), rel(30.0))],
    )
}

/// `(code, step_index, params)` of each problem of a 422 `invalid_template`.
fn problems(status: StatusCode, body: &Value) -> Vec<(String, Value, Value)> {
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["code"], "invalid_template", "{body}");
    body["params"]["problems"]
        .as_array()
        .unwrap_or_else(|| panic!("problems listed: {body}"))
        .iter()
        .map(|problem| {
            (
                problem["code"].as_str().unwrap().to_owned(),
                problem["step_index"].clone(),
                problem["params"].clone(),
            )
        })
        .collect()
}

/// Whether a problem `code` names `step_index`; `None` is the template as a whole.
fn has_problem(found: &[(String, Value, Value)], code: &str, step_index: Option<u64>) -> bool {
    found.iter().any(|(c, index, _)| {
        c == code && index.as_u64() == step_index && (step_index.is_some() || index.is_null())
    })
}

fn key_of(stored: &Value) -> String {
    stored["key"].as_str().unwrap().to_owned()
}

fn without_position(item: &Value) -> Value {
    let mut item = item.clone();
    if let Some(at) = item.get_mut("at") {
        *at = Value::Null;
    }
    item
}

#[tokio::test]
async fn instantiate_moves_positions_by_anchor() {
    let server = server().await;
    let old = point(33.0, 126.5);
    let new = point(38.0, 128.0);
    let terrain = json!({ "m": 30.0, "frame": "terrain" });
    let steps = vec![
        step("t", json!({ "kind": "takeoff", "alt": rel(20.0) })),
        step(
            "s",
            json!({ "kind": "change_speed", "speed_type": "groundspeed", "speed_mps": 5.0 }),
        ),
        step(
            "w",
            json!({ "kind": "waypoint", "at": offset(&old, 0.0, 1000.0), "alt": rel(40.0),
                    "hold_s": 5.0, "accept_radius_m": 2.0 }),
        ),
        step(
            "g",
            json!({ "kind": "gimbal", "pitch_deg": -90.0, "yaw_deg": 0.0 }),
        ),
        step(
            "l",
            json!({ "kind": "loiter_turns", "at": offset(&old, 300.0, 0.0), "alt": terrain,
                    "turns": 2.0, "radius_m": 15.0 }),
        ),
        step("d", json!({ "kind": "delay", "delay_s": 3.0 })),
        step(
            "r",
            json!({ "kind": "set_roi", "at": offset(&old, -141.421, -141.421), "alt": rel(10.0) }),
        ),
        step("land", json!({ "kind": "land" })),
        step("home", json!({ "kind": "rtl" })),
    ];
    let stored = server
        .create("inspect", template(&old, steps.clone()))
        .await;

    let (status, out) = server.instantiate(&key_of(&stored), new.clone()).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let out = out.as_array().expect("a JSON array of plan steps");
    assert_eq!(out.len(), steps.len(), "{out:?}");
    for (index, (was, now)) in steps.iter().zip(out).enumerate() {
        let (was, now) = (&was["item"], &now["item"]);
        assert_eq!(
            without_position(now),
            without_position(was),
            "step {index} keeps everything but its position"
        );
        match (was.get("at"), now.get("at")) {
            (None, None) => {}
            (Some(was_at), Some(now_at)) => {
                let before = ned(&old, was_at);
                let after = ned(&new, now_at);
                for axis in 0..3 {
                    assert!(
                        (after[axis] - before[axis]).abs() < 1e-3,
                        "step {index} axis {axis}: {after:?} from the new anchor, {before:?} from the old"
                    );
                }
            }
            other => panic!("step {index} changed whether it has a position: {other:?}"),
        }
    }
}

#[tokio::test]
async fn inserted_steps_pass_plan_check() {
    let server = server().await;
    let anchor = point(36.35, 127.38);
    let steps = vec![
        waypoint("a", offset(&anchor, 50.0, 0.0), rel(30.0)),
        step(
            "g",
            json!({ "kind": "gimbal", "pitch_deg": -90.0, "yaw_deg": 0.0 }),
        ),
        step(
            "b",
            json!({ "kind": "loiter_time", "at": offset(&anchor, 0.0, 80.0), "alt": rel(30.0),
                    "time_s": 5.0 }),
        ),
        step("j", json!({ "kind": "jump", "target": "a", "repeat": 1 })),
        waypoint("c", offset(&anchor, -40.0, -40.0), rel(30.0)),
    ];
    let key = key_of(&server.create("orbit", template(&anchor, steps)).await);

    let mut head = vec![step("t", json!({ "kind": "takeoff", "alt": rel(20.0) }))];
    for at in [point(36.351, 127.381), point(36.352, 127.383)] {
        let (status, inserted) = server.instantiate(&key, at).await;
        assert_eq!(status, StatusCode::OK, "{inserted}");
        head.extend(inserted.as_array().unwrap().iter().cloned());
    }
    let plan: MissionPlan = serde_json::from_value(json!({
        "version": 1, "name": "two orbits", "fences": [], "safety": {}, "lanes": [],
        "head": head,
        "tail": [step("end", json!({ "kind": "rtl" }))],
    }))
    .expect("inserted steps are plan steps");
    let issues = validate(&plan, &Checks::default());
    assert!(issues.is_empty(), "{issues:?}");
}

#[tokio::test]
async fn instantiate_rewrites_ids_and_jump_targets() {
    let server = server().await;
    let anchor = point(36.35, 127.38);
    let own = ["a", "b", "j"];
    let steps = vec![
        waypoint(own[0], offset(&anchor, 30.0, 30.0), rel(30.0)),
        delay(own[1]),
        step(
            own[2],
            json!({ "kind": "jump", "target": "a", "repeat": 2 }),
        ),
    ];
    let key = key_of(&server.create("loop", template(&anchor, steps)).await);

    let mut calls = Vec::new();
    for at in [point(36.36, 127.39), point(36.36, 127.39)] {
        let (status, out) = server.instantiate(&key, at).await;
        assert_eq!(status, StatusCode::OK, "{out}");
        let out: Vec<PlanStep> = serde_json::from_value(out).unwrap();
        assert_eq!(out.len(), 3);
        calls.push(out);
    }
    let ids = |steps: &[PlanStep]| -> Vec<String> { steps.iter().map(|s| s.id.clone()).collect() };
    for steps in &calls {
        let these = ids(steps);
        for id in &these {
            assert!(!own.contains(&id.as_str()), "{id} is a template id");
        }
        let mut unique = these.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), these.len(), "{these:?}");
        match &steps[2].item {
            ops_mission::plan::MissionItem::Jump { target, repeat } => {
                assert_eq!(target, &steps[0].id, "the jump names this call's `a`");
                assert_eq!(*repeat, 2);
            }
            other => panic!("step 2 is still the jump: {other:?}"),
        }
    }
    let (first, second) = (ids(&calls[0]), ids(&calls[1]));
    for id in &first {
        assert!(!second.contains(id), "{id} is in both inserts");
    }
}

#[tokio::test]
async fn template_patch_conflicts() {
    let server = server().await;
    let anchor = point(36.35, 127.38);
    let key = key_of(&server.create("facade", simple(&anchor)).await);
    let first = template(
        &anchor,
        vec![waypoint("w", offset(&anchor, 200.0, 0.0), rel(40.0))],
    );
    let second = template(
        &anchor,
        vec![waypoint("w", offset(&anchor, 0.0, -300.0), rel(50.0))],
    );

    let (status, saved) = server.patch(&key, 1, "facade", first.clone()).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["revision"], 2);
    let (status, refused) = server.patch(&key, 1, "facade", second).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "revision_conflict");
    assert_eq!(refused["params"]["current_revision"], 2);

    let (status, list) = server.list().await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let stored = &list["templates"][0];
    assert_eq!(stored["revision"], 2);
    assert_eq!(
        stored["template"], first,
        "the refused edit changed nothing"
    );
}

#[tokio::test]
async fn deleted_template_stays_gone() {
    let server = server().await;
    let anchor = point(36.35, 127.38);
    let key = key_of(&server.create("gone", simple(&anchor)).await);
    let path = format!("/mission-templates/{key}");
    let (status, _) = server.call("DELETE", &path, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, body) = server.patch(&key, 1, "gone", simple(&anchor)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "unknown_template");
    let (status, body) = server.instantiate(&key, point(36.4, 127.4)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "unknown_template");
    let (status, body) = server.call("DELETE", &path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "unknown_template");

    let (status, list) = server.list().await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["templates"], json!([]));
    assert_eq!(server.stored_rows().await, 0, "nothing recreated");
}

#[tokio::test]
async fn template_refuses_intent_steps() {
    let server = server().await;
    let anchor = point(36.35, 127.38);
    let alt = rel(60.0);
    let capture = json!({ "photo": { "kind": "off" }, "video": false });
    let area = json!([
        offset(&anchor, 0.0, 0.0),
        offset(&anchor, 0.0, 100.0),
        offset(&anchor, 100.0, 100.0)
    ]);
    let intent = |intent: Value| json!({ "kind": "intent", "intent": intent });
    let intents = [
        intent(json!({
            "kind": "survey",
            "geometry": { "area": area, "alt": alt, "line_spacing_m": 20.0, "angle_deg": 0.0 },
            "capture": capture, "path": null, "basis": null,
        })),
        intent(json!({
            "kind": "corridor",
            "geometry": {
                "centerline": [offset(&anchor, 0.0, 0.0), offset(&anchor, 0.0, 300.0)],
                "width_m": 40.0, "alt": alt, "line_spacing_m": 20.0,
            },
            "capture": capture, "path": null, "basis": null,
        })),
        intent(json!({
            "kind": "world_capture",
            "intent": {
                "site": area,
                "profiles": [{ "kind": "nadir", "angle_deg": 20.0 }],
                "altitude": { "kind": "fixed" },
                "camera": {
                    "label": "Mavic 3E", "sensor_width_mm": 17.3, "sensor_height_mm": 13.0,
                    "focal_length_mm": 12.29, "image_width_px": 5280, "image_height_px": 3956,
                },
                "trigger": { "kind": "distance", "m": 2.0 },
                "exposure": { "shutter_max_s": 0.002, "iso_max": 400 },
                "targets": {
                    "gsd_m_per_px": 0.02, "front_overlap": 0.8, "side_overlap": 0.7,
                    "min_views": 9, "stereo_angle_deg": [5.0, 45.0],
                },
                "ground_checks": [],
            },
            "path": null,
        })),
        intent(json!({
            "kind": "patrol",
            "points": [{
                "id": "p0", "position": offset(&anchor, 50.0, 0.0), "alt": rel(40.0),
                "dwell_s": 0.0, "actions": [],
            }],
            "repeat": { "kind": "times", "laps": 2 }, "speed_mps": null,
        })),
    ];
    let intent_steps: Vec<Value> = intents.into_iter().map(|item| step("i", item)).collect();
    for (n, intent_step) in intent_steps.iter().enumerate() {
        serde_json::from_value::<PlanStep>(intent_step.clone())
            .unwrap_or_else(|error| panic!("intent {n} is a plan step: {error}"));
    }
    let kept = server.create("kept", simple(&anchor)).await;
    let key = key_of(&kept);

    for (n, intent_step) in intent_steps.into_iter().enumerate() {
        let steps = vec![
            waypoint("w", offset(&anchor, 0.0, 10.0), rel(30.0)),
            intent_step,
        ];

        let (status, body) = server
            .call(
                "POST",
                "/mission-templates",
                Some(json!({ "name": "intent", "template": template(&anchor, steps.clone()) })),
            )
            .await;
        let found = problems(status, &body);
        assert!(
            has_problem(&found, "intent_step", Some(1)),
            "intent {n}: {found:?}"
        );

        let (status, body) = server
            .patch(&key, 1, "kept", template(&anchor, steps))
            .await;
        let found = problems(status, &body);
        assert!(
            has_problem(&found, "intent_step", Some(1)),
            "intent {n}: {found:?}"
        );
    }

    let (status, list) = server.list().await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(
        list["templates"].as_array().unwrap().len(),
        1,
        "nothing stored: {list}"
    );
    assert_eq!(list["templates"][0]["revision"], 1, "revision unchanged");
    assert_eq!(list["templates"][0]["template"], kept["template"]);
}

#[tokio::test]
async fn template_refuses_amsl_altitude() {
    let server = server().await;
    let anchor = point(36.35, 127.38);
    let at = |east: f64| offset(&anchor, 0.0, east);
    let with_frame = |frame: &str| {
        let alt = json!({ "m": 40.0, "frame": frame });
        vec![
            waypoint("w", at(10.0), alt.clone()),
            step("t", json!({ "kind": "takeoff", "alt": alt.clone() })),
            step(
                "r",
                json!({ "kind": "set_roi", "at": at(20.0), "alt": alt }),
            ),
        ]
    };

    let (status, body) = server
        .call(
            "POST",
            "/mission-templates",
            Some(json!({ "name": "sea level", "template": template(&anchor, with_frame("amsl")) })),
        )
        .await;
    let found = problems(status, &body);
    for index in 0..3 {
        assert!(
            has_problem(&found, "amsl_altitude", Some(index)),
            "step {index}: {found:?}"
        );
    }
    assert_eq!(server.stored_rows().await, 0, "nothing stored");

    for frame in ["relative", "terrain"] {
        server
            .create(frame, template(&anchor, with_frame(frame)))
            .await;
    }
}

#[tokio::test]
async fn template_refuses_far_points() {
    let server = server().await;
    let anchor = point(36.35, 127.38);
    let far = offset(&anchor, 0.0, 10_001.0);
    let [north, east, _] = ned(&anchor, &far);
    let distance = north.hypot(east);

    let (status, body) = server
        .call(
            "POST",
            "/mission-templates",
            Some(json!({ "name": "far", "template": template(&anchor, vec![waypoint("w", far, rel(30.0))]) })),
        )
        .await;
    let found = problems(status, &body);
    let (_, _, params) = found
        .iter()
        .find(|(code, index, _)| code == "too_far" && *index == json!(0))
        .unwrap_or_else(|| panic!("too_far at step 0: {found:?}"));
    assert_eq!(params["max_m"].as_f64(), Some(10_000.0), "{params}");
    let reported = params["distance_m"].as_f64().unwrap();
    assert!(
        (reported - distance).abs() < 1e-6,
        "distance_m {reported} is the local horizontal norm {distance}"
    );
    assert_eq!(server.stored_rows().await, 0, "nothing stored");

    let side = 9_999.0 / 2f64.sqrt();
    let near = offset(&anchor, side, side);
    let [north, east, _] = ned(&anchor, &near);
    assert!(
        north.hypot(east) < 10_000.0,
        "the near point is inside the cap"
    );
    server
        .create(
            "near",
            template(&anchor, vec![waypoint("w", near, rel(30.0))]),
        )
        .await;
}

#[tokio::test]
async fn template_problems_are_listed() {
    let server = server().await;
    let anchor = point(36.35, 127.38);
    let at = |east: f64| offset(&anchor, 0.0, east);
    let steps = vec![
        waypoint("dup", at(10.0), rel(30.0)),
        step(
            "j",
            json!({ "kind": "jump", "target": "elsewhere", "repeat": 1 }),
        ),
        waypoint("dup", at(20.0), rel(30.0)),
        waypoint("nowhere", Value::Null, rel(30.0)),
        step(
            "pole",
            json!({ "kind": "loiter_time", "at": point(91.0, 127.38), "alt": rel(30.0), "time_s": 5.0 }),
        ),
    ];
    let post = |template: Value| {
        server.call(
            "POST",
            "/mission-templates",
            Some(json!({ "name": "broken", "template": template })),
        )
    };

    let (status, body) = post(template(&anchor, steps)).await;
    let found = problems(status, &body);
    let jump = found
        .iter()
        .find(|(code, index, _)| code == "jump_outside" && *index == json!(1));
    assert_eq!(
        jump.map(|(_, _, params)| params["target"].clone()),
        Some(json!("elsewhere")),
        "{found:?}"
    );
    assert!(
        found
            .iter()
            .any(|(code, _, params)| code == "duplicate_step_id" && params["id"] == "dup"),
        "{found:?}"
    );
    assert!(has_problem(&found, "needs_position", Some(3)), "{found:?}");
    assert!(
        has_problem(&found, "invalid_position", Some(4)),
        "{found:?}"
    );

    let bad_anchor = point(91.0, 127.38);
    let steps = vec![waypoint("nowhere", Value::Null, rel(30.0))];
    let (status, body) = post(template(&bad_anchor, steps)).await;
    let found = problems(status, &body);
    assert!(has_problem(&found, "invalid_anchor", None), "{found:?}");
    assert!(has_problem(&found, "needs_position", Some(0)), "{found:?}");

    let (status, body) = post(template(&anchor, vec![])).await;
    let found = problems(status, &body);
    assert!(has_problem(&found, "empty", None), "{found:?}");

    let many: Vec<Value> = (0..751).map(|n| delay(&format!("d{n}"))).collect();
    let (status, body) = post(template(&anchor, many)).await;
    let found = problems(status, &body);
    let too_many = found
        .iter()
        .find(|(code, index, _)| code == "too_many_steps" && index.is_null())
        .unwrap_or_else(|| panic!("too_many_steps: {found:?}"));
    assert_eq!(too_many.2["count"], 751);
    assert_eq!(too_many.2["max"], 750);

    assert_eq!(server.stored_rows().await, 0, "nothing stored");
}

#[tokio::test]
async fn instantiate_refuses_bad_anchor_and_key() {
    let server = server().await;
    let anchor = point(36.35, 127.38);
    let key = key_of(&server.create("good", simple(&anchor)).await);

    for bad in [point(91.0, 127.38), point(36.35, 181.0)] {
        let (status, body) = server.instantiate(&key, bad.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
        assert_eq!(body["code"], "invalid_anchor", "{bad}: {body}");
    }
    for missing in ["0123456789abcdef0123456789abcdef", "not-a-key"] {
        let (status, body) = server.instantiate(missing, anchor.clone()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{missing}: {body}");
        assert_eq!(body["code"], "unknown_template", "{missing}: {body}");
    }
}

#[tokio::test]
async fn instantiate_reads_current_revision() {
    let server = server().await;
    let anchor = point(36.35, 127.38);
    let key = key_of(&server.create("moving", simple(&anchor)).await);
    let revised = template(
        &anchor,
        vec![waypoint("w", offset(&anchor, 500.0, 0.0), rel(30.0))],
    );
    let (status, saved) = server.patch(&key, 1, "moving", revised).await;
    assert_eq!(status, StatusCode::OK, "{saved}");

    let site = point(37.0, 127.0);
    let (status, out) = server.instantiate(&key, site.clone()).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let [north, east, _] = ned(&site, &out[0]["item"]["at"]);
    assert!(
        (north - 500.0).abs() < 1e-3 && east.abs() < 1e-3,
        "revision 2's point, 500 m north: north {north}, east {east}"
    );
}

#[tokio::test]
async fn template_writes_are_audited() {
    let server = server().await;
    let anchor = point(36.35, 127.38);
    let key = key_of(&server.create("audited", simple(&anchor)).await);
    let (status, body) = server.patch(&key, 1, "audited 2", simple(&anchor)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = server.patch(&key, 1, "stale", simple(&anchor)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = server.instantiate(&key, point(36.4, 127.4)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = server
        .call("DELETE", &format!("/mission-templates/{key}"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let audit = server.audit().await;
    let kinds: Vec<&str> = audit.iter().map(|(kind, _)| kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "ops.mission_template.create",
            "ops.mission_template.update",
            "ops.mission_template.delete"
        ]
    );
    let expected = [
        json!({ "key": key, "name": "audited", "revision": 1 }),
        json!({ "key": key, "name": "audited 2", "revision": 2, "base_revision": 1 }),
        json!({ "key": key, "name": "audited 2", "revision": 2 }),
    ];
    for ((kind, params), expected) in audit.iter().zip(expected) {
        for (name, value) in expected.as_object().unwrap() {
            assert_eq!(&params[name], value, "{kind} {name}: {params}");
        }
    }
}

#[tokio::test]
async fn unreadable_template_is_unavailable() {
    let server = server().await;
    let anchor = point(36.35, 127.38);
    let good = key_of(&server.create("good", simple(&anchor)).await);
    let bad = key_of(&server.create("bad", simple(&anchor)).await);
    let unavailable = |(status, body): (StatusCode, Value), what: &str| {
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{what}: {body}");
        assert_eq!(body["code"], "storage_unavailable", "{what}: {body}");
    };

    server
        .sql(
            "UPDATE mission_templates SET steps_json = ?2 WHERE key = ?1",
            [bad.clone(), r#"{"not":"steps"}"#.to_owned()],
        )
        .await;
    unavailable(server.list().await, "list with bad steps");
    unavailable(server.instantiate(&bad, anchor.clone()).await, "bad steps");
    let (status, body) = server.patch(&bad, 1, "bad fixed", simple(&anchor)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a patch replaces unreadable steps: {body}"
    );
    assert_eq!(body["revision"], 2);
    let (status, list) = server.list().await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["templates"].as_array().unwrap().len(), 2, "{list}");

    server
        .sql(
            "UPDATE mission_templates SET anchor = ?2 WHERE key = ?1",
            [good.clone(), r#""nowhere""#.to_owned()],
        )
        .await;
    unavailable(server.list().await, "list with a bad anchor");
    unavailable(
        server.instantiate(&good, anchor.clone()).await,
        "bad anchor",
    );
    let (status, body) = server
        .call("DELETE", &format!("/mission-templates/{good}"), None)
        .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "a delete removes an unreadable row: {body}"
    );
    let (status, list) = server.list().await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let keys: Vec<&str> = list["templates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, [bad.as_str()]);
}
